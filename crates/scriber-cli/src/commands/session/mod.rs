use std::path::Path;

use anyhow::{Result, bail};
use chrono::{DateTime, Local, Utc};

use crate::commands::open_fresh_index;
use crate::ui;
use scriber::index::{SessionDetail, StoredMessage};
use scriber::parser::{SessionStats, parse_session};
use scriber::providers::enabled_default;
use scriber::store::{
    SessionStore, decode_project_name, display_project_name, subagent_transcripts_for,
};

mod json;
mod render;
mod resolve;

use json::{build_turn_stats, file_json, indexed_json, stop_reason_rows, tool_rows_from_names};
use render::{
    display_session_model, parse_extras_display, print_attachments_file, print_attachments_indexed,
    print_files, print_kv, print_models_file, print_models_indexed, print_permission_changes_file,
    print_permission_changes_indexed, print_prs, print_prs_file, print_stop_reasons,
    print_subagents, print_tokens, print_tools, print_turn_stats, section, short_session_id,
};
use resolve::{resolve_indexed_session, resolve_one_session};

pub struct ShowOptions<'a> {
    pub selector: &'a str,
    pub project_filter: Option<&'a str>,
    pub provider_filter: Option<&'a str>,
    pub host_filter: Option<&'a str>,
    pub messages: bool,
    pub json: bool,
    pub no_index: bool,
}

pub fn run_show(opts: ShowOptions<'_>) -> Result<()> {
    if opts.no_index {
        if opts.provider_filter.is_some_and(|p| p != "claude") {
            bail!(
                "--no-index only scans Claude transcripts; remove --no-index to use indexed provider data, or use --provider claude"
            );
        }
        if opts.host_filter.is_some() {
            bail!(
                "--no-index only scans local Claude transcripts; remove --no-index to filter by --host"
            );
        }
        if opts.messages {
            bail!("--messages requires the index; remove --no-index");
        }
    } else {
        let providers = enabled_default()?;
        let idx = open_fresh_index(&providers)?;
        if let Some((rowid, detail)) = resolve_indexed_session(
            &idx,
            opts.selector,
            opts.project_filter,
            opts.provider_filter,
            opts.host_filter,
        )? {
            let msgs = if opts.messages {
                Some(idx.query_session_messages(rowid)?)
            } else {
                None
            };
            return render_indexed(detail, msgs.as_deref(), opts.json);
        }
        if opts.provider_filter.is_some_and(|p| p != "claude")
            || opts.host_filter.is_some()
            || opts.messages
        {
            bail!(
                "no sessions found matching {:?}\n\nTry 'scriber sessions' or 'scriber search <query>' to find a session.",
                opts.selector
            );
        }
    }

    let store = SessionStore::new()?;
    let (project_raw, path) = resolve_one_session(&store, opts.selector, opts.project_filter)?;
    let project = display_project_name(&decode_project_name(&project_raw));

    let mut stats = parse_session(&path)?;
    // Roll up subagent transcripts the way the indexed path does, so the
    // `--no-index` drill-down reports the same Subagents / Cost / Tokens. The
    // top-line model stays the parent's own label (captured before merging),
    // while the per-model breakdown spans children.
    let parent_model_label = stats.model_label();
    let mut subagents: Vec<(Option<DateTime<Utc>>, String)> = Vec::new();
    for child_path in subagent_transcripts_for(&path)? {
        let child = parse_session(&child_path)?;
        subagents.push((
            child.first_timestamp,
            child_path.to_string_lossy().into_owned(),
        ));
        stats.merge(child);
    }
    // Match the indexed `ORDER BY first_timestamp, file_path`.
    subagents.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let subagent_files: Vec<String> = subagents.into_iter().map(|(_, p)| p).collect();
    // The indexed drill-down lists modified files `ORDER BY file_path ASC`; sort
    // here so the file-scan path renders them in the same order.
    stats.file_paths_modified.sort();
    render_from_file(
        &project,
        &path,
        stats,
        parent_model_label,
        &subagent_files,
        opts.json,
    )
}

fn render_indexed(
    detail: SessionDetail,
    messages: Option<&[StoredMessage]>,
    json: bool,
) -> Result<()> {
    if json {
        let mut out = indexed_json(&detail);
        if let Some(msgs) = messages {
            out["messages"] = serde_json::json!(
                msgs.iter()
                    .map(|m| {
                        serde_json::json!({
                            "role": m.message_type,
                            "content": m.content,
                            "timestamp": m
                                .timestamp_ms
                                .and_then(DateTime::from_timestamp_millis)
                                .map(|d| d.to_rfc3339()),
                        })
                    })
                    .collect::<Vec<_>>()
            );
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let width = ui::term_width();
    let (title_opt, formatted_meta) = parse_extras_display(detail.extras.as_deref());
    let has_title = if let Some(title) = &title_opt {
        for line in ui::wrap_text(title, width) {
            println!("{}", ui::section_title(&line));
        }
        true
    } else {
        false
    };

    ui::print_section_header("Overview", !has_title);
    print_kv("Host:", &ui::host(&detail.host));
    print_kv("Provider:", &ui::provider(&detail.provider));
    print_kv("Project:", &ui::project(&detail.project));
    let short_file = ui::shorten_home(&detail.file_path);
    let file_display = if ui::is_piped() {
        short_file
    } else {
        let max_file_w = width.saturating_sub(17).max(24);
        ui::truncate_middle(&short_file, max_file_w)
    };
    print_kv("File:", &ui::note(&file_display));
    print_kv(
        "Source:",
        &if detail.present_on_disk {
            ui::good("live")
        } else {
            ui::warn("retained")
        },
    );
    print_kv(
        "Session:",
        &ui::session_id(short_session_id(detail.session_id.as_deref())),
    );
    if let Some(ms) = detail.first_timestamp_ms {
        let ts = ui::fmt_datetime_local(ms);
        let rel = ui::fmt_relative_age(ms);
        if rel == "just now" || rel.ends_with("ago") {
            print_kv(
                "Started:",
                &format!("{ts} {}", ui::note(&format!("({rel})"))),
            );
        } else {
            print_kv("Started:", &ts);
        }
    }
    if let Some(ms) = detail.last_timestamp_ms {
        print_kv("Last activity:", &ui::fmt_datetime_local(ms));
    }
    print_kv("Duration:", &ui::fmt_duration(detail.duration_ms as u64));
    print_kv("Messages:", &ui::fmt_count(detail.message_count as u64));
    print_kv(
        "Model:",
        &ui::model_name(
            &detail
                .model
                .as_deref()
                .map(display_session_model)
                .unwrap_or_else(|| "-".to_string()),
        ),
    );
    print_kv("Cost:", &ui::cost(detail.cost_usd));
    if detail.thinking_block_count > 0 {
        let n = detail.thinking_block_count as u64;
        print_kv(
            "Thinking:",
            &format!("{} {}", ui::fmt_count(n), ui::plural(n, "block", "blocks")),
        );
    }
    if !detail.subagent_files.is_empty() {
        print_kv(
            "Subagents:",
            &ui::fmt_count(detail.subagent_files.len() as u64),
        );
    }
    if let Some(meta_str) = formatted_meta {
        let meta_display = if ui::is_piped() {
            meta_str
        } else {
            let max_meta_w = width.saturating_sub(17).max(24);
            ui::truncate_end(&meta_str, max_meta_w)
        };
        print_kv("Metadata:", &ui::note(&meta_display));
    }

    if detail.model_usage.len() != 1 {
        print_tokens(
            detail.input_tokens as u64,
            detail.output_tokens as u64,
            detail.cache_creation_tokens as u64,
            detail.cache_read_tokens as u64,
        );
    }

    if !detail.model_usage.is_empty() {
        print_models_indexed(&detail.model_usage);
    }
    if let Some(turn_stats) = &detail.turn_stats {
        print_turn_stats(turn_stats);
    }
    print_tools(&detail.tools);
    print_files(&detail.files_modified);
    print_prs(&detail.pr_links);
    print_stop_reasons(&detail.stop_reasons);
    print_attachments_indexed(&detail.attachments);
    print_permission_changes_indexed(&detail.permission_changes);
    print_subagents(&detail.subagent_files);

    if let Some(msgs) = messages {
        section("Messages");
        if msgs.is_empty() {
            println!("  (none)");
        } else {
            for m in msgs {
                let ts = m
                    .timestamp_ms
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| format!(" [{}]", d.with_timezone(&Local).format("%H:%M:%S")))
                    .unwrap_or_default();
                println!("  {}{}", ui::role(&m.message_type), ui::timestamp(&ts));
                for line in m.content.lines() {
                    println!("    {line}");
                }
            }
        }
    }

    println!();
    Ok(())
}

fn render_from_file(
    project: &str,
    path: &Path,
    stats: SessionStats,
    model_label: Option<String>,
    subagent_files: &[String],
    json: bool,
) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&file_json(
                project,
                path,
                &stats,
                &model_label,
                subagent_files
            ))?
        );
        return Ok(());
    }

    let width = ui::term_width();
    ui::print_section_header("Overview", true);
    print_kv("Project:", &ui::project(project));
    let short_file = ui::shorten_home(&path.display().to_string());
    let max_file_w = width.saturating_sub(17).max(24);
    print_kv(
        "File:",
        &ui::note(&ui::truncate_middle(&short_file, max_file_w)),
    );
    print_kv(
        "Session:",
        &ui::session_id(short_session_id(
            stats
                .session_id
                .as_deref()
                .or_else(|| path.file_stem().and_then(|s| s.to_str())),
        )),
    );
    if let Some(date) = stats.first_timestamp {
        print_kv("Started:", &ui::fmt_datetime_local(date.timestamp_millis()));
    }
    if let Some(date) = stats.last_timestamp {
        print_kv(
            "Last activity:",
            &ui::fmt_datetime_local(date.timestamp_millis()),
        );
    }
    print_kv("Duration:", &ui::fmt_duration(stats.total_duration_ms));
    print_kv("Messages:", &ui::fmt_count(stats.message_count as u64));
    print_kv(
        "Model:",
        &ui::model_name(
            &model_label
                .as_deref()
                .map(display_session_model)
                .unwrap_or_else(|| "-".to_string()),
        ),
    );
    print_kv("Cost:", &ui::cost(stats.cost_usd()));
    if stats.thinking_block_count > 0 {
        let n = stats.thinking_block_count;
        print_kv(
            "Thinking:",
            &format!("{} {}", ui::fmt_count(n), ui::plural(n, "block", "blocks")),
        );
    }
    if !subagent_files.is_empty() {
        print_kv("Subagents:", &ui::fmt_count(subagent_files.len() as u64));
    }

    if stats.model_usage.len() != 1 {
        print_tokens(
            stats.usage.input_tokens,
            stats.usage.output_tokens,
            stats.usage.cache_creation_tokens,
            stats.usage.cache_read_tokens,
        );
    }

    if !stats.model_usage.is_empty() {
        print_models_file(&stats.model_usage);
    }
    if let Some(turn_stats) = build_turn_stats(project, &stats.turn_durations) {
        print_turn_stats(&turn_stats);
    }

    let tools = tool_rows_from_names(&stats.tool_names);
    print_tools(&tools);
    print_files(&stats.file_paths_modified);
    print_prs_file(project, stats.session_id.as_deref(), &stats.pr_links);
    let stop_reasons = stop_reason_rows(&stats.stop_reason_counts);
    print_stop_reasons(&stop_reasons);
    print_attachments_file(&stats.attachments);
    print_permission_changes_file(&stats.permission_modes);
    print_subagents(subagent_files);

    println!();
    Ok(())
}
