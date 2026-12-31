use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use chrono::{DateTime, Local, Utc};

use crate::commands::open_fresh_index;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::{
    IndexStore, SessionDetail, SessionModelUsageRow, StopReasonRow, StoredMessage, ToolRow,
    TurnStatsRow,
};
use scriber::parser::{ModelSessionStats, SessionStats, parse_session};
use scriber::providers::enabled_default;
use scriber::stats::percentile_sorted;
use scriber::store::{
    SessionStore, decode_project_name, display_project_name, find_matching_sessions,
    subagent_transcripts_for,
};
use scriber::types::ModelPricing;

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

fn resolve_one_session(
    store: &SessionStore,
    selector: &str,
    project_filter: Option<&str>,
) -> Result<(String, PathBuf)> {
    let all_files = store.all_session_files(project_filter)?;
    let matches = find_matching_sessions(&all_files, selector);
    match matches.as_slice() {
        [] => bail!(
            "no sessions found matching {:?}\n\nTry 'scriber sessions' or 'scriber search <query>' to find a session.",
            selector
        ),
        [single] => Ok((single.0.clone(), single.1.clone())),
        many => {
            let mut preview = Vec::new();
            for (project_raw, path) in many.iter().take(8) {
                let sid = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "?".to_string());
                preview.push(format!(
                    "{}  {}",
                    short_session_id(Some(&sid)),
                    ui::display_project(&display_project_name(&decode_project_name(project_raw))),
                ));
            }
            bail!(
                "selector {:?} matched {} sessions; refine it:\n{}",
                selector,
                many.len(),
                preview.join("\n")
            )
        }
    }
}

fn resolve_indexed_session(
    idx: &IndexStore,
    selector: &str,
    project_filter: Option<&str>,
    provider_filter: Option<&str>,
    host_filter: Option<&str>,
) -> Result<Option<(i64, SessionDetail)>> {
    let mut matches = idx.query_session_matches(selector, project_filter)?;
    if let Some(prov) = provider_filter {
        matches.retain(|row| row.provider == prov);
    }
    if let Some(host_raw) = host_filter {
        let norm = scriber::normalize_host_name(host_raw)?;
        let local = idx.local_host();
        matches.retain(|row| row.host == norm || (norm == "local" && row.host == local));
    }
    // When a parent session has Claude subagent transcripts sharing its UUID,
    // selecting the shared UUID should open the parent session directly (which
    // already lists its subagents) instead of failing as ambiguous.
    if matches.len() > 1 {
        let first_sid = matches[0].session_id.as_deref();
        if first_sid.is_some() && matches.iter().all(|m| m.session_id.as_deref() == first_sid) {
            let parents: Vec<_> = matches
                .iter()
                .filter(|m| !is_subagent_file(&m.file_path))
                .cloned()
                .collect();
            if parents.len() == 1 {
                matches = parents;
            }
        }
    }

    let selected = match matches.as_slice() {
        [] => return Ok(None),
        [single] => single,
        many => {
            let shown = many.len().min(8);
            let mut preview = Vec::new();
            let mut has_subagents = false;
            for row in many.iter().take(shown) {
                let date = row
                    .first_timestamp_ms
                    .map(ui::fmt_date_local)
                    .unwrap_or_else(|| "-".to_string());
                let stem = Path::new(&row.file_path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let is_sub = is_subagent_file(&row.file_path);
                if is_sub {
                    has_subagents = true;
                }
                let display_id = if is_sub && !stem.is_empty() {
                    stem
                } else {
                    idx.unique_short_session_id(row.session_id.as_deref())
                };
                let proj = ui::truncate_project(&ui::display_project(&row.project_name), 24);
                preview.push(format!(
                    "  {display_id:<18}  {:<10}  {:<11}  {proj:<24}  {date}",
                    ui::truncate_end(&row.host, 10),
                    ui::truncate_end(&row.provider, 11),
                ));
            }
            let suffix = if many.len() > shown {
                format!(
                    "\n  ... and {} more",
                    ui::fmt_count((many.len() - shown) as u64)
                )
            } else {
                String::new()
            };
            let hint = if has_subagents {
                "pass an agent-… ID, a longer ID prefix, --host, or --provider"
            } else {
                "pass a longer ID prefix, --host, or --provider"
            };
            bail!(
                "selector {:?} matched {} sessions (showing {shown}); {hint}:\n{}{suffix}",
                selector,
                ui::fmt_count(many.len() as u64),
                preview.join("\n")
            )
        }
    };
    Ok(idx
        .query_session_detail(&selected.file_path)?
        .map(|detail| (selected.rowid, detail)))
}

fn is_subagent_file(file_path: &str) -> bool {
    if file_path.contains("/subagents/") || file_path.contains("\\subagents\\") {
        return true;
    }
    Path::new(file_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.starts_with("agent-"))
}

fn indexed_json(detail: &SessionDetail) -> serde_json::Value {
    serde_json::json!({
        "host": detail.host,
        "provider": detail.provider,
        "project": detail.project,
        "file_path": detail.file_path,
        "session_id": detail.session_id,
        "date": detail.first_timestamp_ms.and_then(DateTime::from_timestamp_millis).map(|d| d.to_rfc3339()),
        "last_activity": detail.last_timestamp_ms.and_then(DateTime::from_timestamp_millis).map(|d| d.to_rfc3339()),
        "duration_ms": detail.duration_ms,
        "message_count": detail.message_count,
        "model": detail.model,
        "extras": detail.extras.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
        "present_on_disk": detail.present_on_disk,
        "archived_at": detail.archived_at.and_then(|s| DateTime::from_timestamp(s, 0)).map(|d| d.to_rfc3339()),
        "input_tokens": detail.input_tokens,
        "output_tokens": detail.output_tokens,
        "cache_creation_tokens": detail.cache_creation_tokens,
        "cache_write_coverage": detail.cache_write_coverage,
        "cache_read_tokens": detail.cache_read_tokens,
        "total_tokens": detail.input_tokens + detail.output_tokens + detail.cache_creation_tokens + detail.cache_read_tokens,
        "cost_usd": detail.cost_usd,
        "thinking_block_count": detail.thinking_block_count,
        "turn_stats": detail.turn_stats.as_ref().map(turn_stats_json),
        "models": detail.model_usage.iter().map(indexed_model_json).collect::<Vec<_>>(),
        "tools": detail.tools.iter().map(|t| serde_json::json!({"tool": t.tool_name, "count": t.count})).collect::<Vec<_>>(),
        "files_modified": detail.files_modified,
        "pr_links": detail.pr_links.iter().map(|p| serde_json::json!({
            "pr_number": p.pr_number,
            "pr_url": p.pr_url,
            "pr_repository": p.pr_repository,
            "timestamp": p.timestamp,
        })).collect::<Vec<_>>(),
        "stop_reasons": detail.stop_reasons.iter().map(|r| serde_json::json!({"stop_reason": r.stop_reason, "count": r.count})).collect::<Vec<_>>(),
        "attachments": detail.attachments.iter().map(|a| serde_json::json!({"filename": a.filename, "mime_type": a.mime_type})).collect::<Vec<_>>(),
        "permission_changes": detail.permission_changes.iter().map(|p| serde_json::json!({"mode": p.mode, "timestamp": p.timestamp})).collect::<Vec<_>>(),
        "subagent_files": detail.subagent_files,
    })
}

fn file_json(
    project: &str,
    path: &Path,
    stats: &SessionStats,
    model_label: &Option<String>,
    subagent_files: &[String],
) -> serde_json::Value {
    let turn_stats = build_turn_stats(project, &stats.turn_durations);
    let stop_reasons = stop_reason_rows(&stats.stop_reason_counts);
    let tools = tool_rows_from_names(&stats.tool_names);
    serde_json::json!({
        "project": project,
        "file_path": path.to_string_lossy().into_owned(),
        "session_id": stats.session_id.clone().or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())),
        "date": stats.first_timestamp.map(|d| d.to_rfc3339()),
        "last_activity": stats.last_timestamp.map(|d| d.to_rfc3339()),
        "duration_ms": stats.total_duration_ms,
        "message_count": stats.message_count,
        "model": model_label,
        "input_tokens": stats.usage.input_tokens,
        "output_tokens": stats.usage.output_tokens,
        "cache_creation_tokens": stats.usage.cache_creation_tokens,
        "cache_write_coverage": stats.cache_write_coverage,
        "cache_read_tokens": stats.usage.cache_read_tokens,
        "total_tokens": stats.usage.total_tokens(),
        "cost_usd": stats.cost_usd(),
        "thinking_block_count": stats.thinking_block_count,
        "turn_stats": turn_stats.as_ref().map(turn_stats_json),
        "models": model_stats_rows(stats).iter().map(file_model_json).collect::<Vec<_>>(),
        "tools": tools.iter().map(|t| serde_json::json!({"tool": t.tool_name, "count": t.count})).collect::<Vec<_>>(),
        "files_modified": stats.file_paths_modified,
        "pr_links": stats.pr_links.iter().map(|(pr_number, pr_url, pr_repository, timestamp)| serde_json::json!({
            "pr_number": pr_number,
            "pr_url": pr_url,
            "pr_repository": pr_repository,
            "timestamp": timestamp,
        })).collect::<Vec<_>>(),
        "stop_reasons": stop_reasons.iter().map(|r| serde_json::json!({"stop_reason": r.stop_reason, "count": r.count})).collect::<Vec<_>>(),
        "attachments": stats.attachments.iter().map(|(filename, mime_type)| serde_json::json!({"filename": filename, "mime_type": mime_type})).collect::<Vec<_>>(),
        "permission_changes": stats.permission_modes.iter().map(|(mode, timestamp)| serde_json::json!({"mode": mode, "timestamp": timestamp})).collect::<Vec<_>>(),
        "subagent_files": subagent_files,
    })
}

fn indexed_model_json(row: &SessionModelUsageRow) -> serde_json::Value {
    serde_json::json!({
        "model": row.model,
        "model_family": ModelPricing::name(Some(&row.model)),
        "assistant_message_count": row.assistant_message_count,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "cache_creation_tokens": row.cache_creation_tokens,
        "cache_write_coverage": row.cache_write_coverage,
        "cache_read_tokens": row.cache_read_tokens,
        "cost_usd": row.cost_usd,
        "inference_geos": row.inference_geos,
        "service_tiers": row.service_tiers,
        "avg_speed": row.avg_speed,
        "iterations": row.iterations,
    })
}

fn file_model_json((model, stats): &(String, ModelSessionStats)) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "model_family": ModelPricing::name(Some(model)),
        "assistant_message_count": stats.assistant_message_count,
        "input_tokens": stats.usage.input_tokens,
        "output_tokens": stats.usage.output_tokens,
        "cache_creation_tokens": stats.usage.cache_creation_tokens,
        "cache_write_coverage": stats.cache_write_coverage,
        "cache_read_tokens": stats.usage.cache_read_tokens,
        "cost_usd": stats.usage.cost_with_fast_usage(Some(model), &stats.fast_usage),
        "inference_geos": stats.inference_geos.iter().cloned().collect::<Vec<_>>(),
        "service_tiers": stats.service_tiers.iter().cloned().collect::<Vec<_>>(),
        "avg_speed": stats.avg_speed(),
        "iterations": stats.iterations,
    })
}

fn turn_stats_json(turn_stats: &TurnStatsRow) -> serde_json::Value {
    serde_json::json!({
        "turn_count": turn_stats.turn_count,
        "avg_duration_ms": turn_stats.avg_duration_ms,
        "p50_duration_ms": turn_stats.p50_duration_ms,
        "p95_duration_ms": turn_stats.p95_duration_ms,
        "max_duration_ms": turn_stats.max_duration_ms,
    })
}

fn model_stats_rows(stats: &SessionStats) -> Vec<(String, ModelSessionStats)> {
    let mut rows = stats
        .model_usage
        .iter()
        // Skip zero-token rows to match the index, which never persists them
        // (e.g. a `<synthetic>` model that carried no usage). Without this the
        // `--no-index` per-model breakdown would show phantom rows the indexed
        // drill-down omits.
        .filter(|(_, detail)| detail.usage.total_tokens() > 0)
        .map(|(model, detail)| (model.clone(), detail.clone()))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.1.usage
            .cost_with_fast_usage(Some(&b.0), &b.1.fast_usage)
            .partial_cmp(&a.1.usage.cost_with_fast_usage(Some(&a.0), &a.1.fast_usage))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

fn tool_rows_from_names(names: &[String]) -> Vec<ToolRow> {
    let mut counts = HashMap::new();
    for name in names {
        *counts.entry(name.clone()).or_insert(0i64) += 1;
    }
    let mut rows = counts
        .into_iter()
        .map(|(tool_name, count)| ToolRow { tool_name, count })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });
    rows
}

fn stop_reason_rows(counts: &HashMap<String, u64>) -> Vec<StopReasonRow> {
    let mut rows = counts
        .iter()
        .map(|(stop_reason, count)| StopReasonRow {
            stop_reason: stop_reason.clone(),
            count: *count as i64,
        })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.stop_reason.cmp(&b.stop_reason))
    });
    rows
}

fn build_turn_stats(project: &str, turns: &[(u64, String)]) -> Option<TurnStatsRow> {
    if turns.is_empty() {
        return None;
    }
    let mut durations = turns.iter().map(|(dur, _)| *dur as i64).collect::<Vec<_>>();
    durations.sort_unstable();
    let turn_count = durations.len() as i64;
    let avg_duration_ms = durations.iter().sum::<i64>() as f64 / turn_count as f64;
    Some(TurnStatsRow {
        project: project.to_string(),
        turn_count,
        avg_duration_ms,
        p50_duration_ms: percentile_sorted(&durations, 50),
        p95_duration_ms: percentile_sorted(&durations, 95),
        max_duration_ms: *durations.last().unwrap_or(&0),
    })
}

fn print_kv(label: &str, value: &str) {
    ui::print_kv(label, 15, value);
}

fn parse_extras_display(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(s) else {
        return (None, Some(s.to_string()));
    };
    let Some(obj) = val.as_object() else {
        return (None, Some(s.to_string()));
    };
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToString::to_string);
    let mut pairs = Vec::new();
    for (k, v) in obj {
        if k == "title" {
            continue;
        }
        let v_str = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => continue,
            other => other.to_string(),
        };
        pairs.push(format!("{k}={v_str}"));
    }
    let meta = if pairs.is_empty() {
        None
    } else {
        Some(pairs.join(" · "))
    };
    (title, meta)
}

fn print_tokens(input: u64, output: u64, cache_write: u64, cache_read: u64) {
    let total = input + output + cache_write + cache_read;
    section("Tokens");
    print_token_line("Input:", input, false);
    print_token_line("Output:", output, false);
    print_token_line("Cache write:", cache_write, false);
    print_token_line("Cache read:", cache_read, false);
    print_token_line("Total:", total, true);
}

fn print_token_line(label: &str, value: u64, bold: bool) {
    let formatted = ui::fmt_tokens(value);
    let val = if bold {
        ui::emphasis(&format!("{formatted:>8}"))
    } else if value == 0 {
        ui::note(&format!("{formatted:>8}"))
    } else {
        format!("{formatted:>8}")
    };
    ui::print_kv(label, 15, &val);
}

fn print_models_indexed(rows: &[SessionModelUsageRow]) {
    println!("\n{}", ui::section_title("Models"));
    let mut table = SmartTable::new(vec![
        Col::flex_end("Model", 12).max_width(28),
        Col::fixed_right("Calls"),
        Col::fixed_right("Input"),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read").priority(1),
        Col::fixed_right("Cost"),
    ]);
    for row in rows {
        table.add_row(vec![
            SmartCell::model(display_session_model(&row.model)),
            SmartCell::count(row.assistant_message_count as u64),
            SmartCell::tokens(row.input_tokens as u64),
            SmartCell::tokens(row.output_tokens as u64),
            SmartCell::tokens(row.cache_creation_tokens as u64),
            SmartCell::tokens(row.cache_read_tokens as u64),
            SmartCell::cost(row.cost_usd),
        ]);
    }
    println!("{table}");
}

fn print_models_file(rows: &std::collections::BTreeMap<String, ModelSessionStats>) {
    let rows = model_stats_rows(&SessionStats {
        model_usage: rows.clone(),
        ..SessionStats::default()
    });
    println!("\n{}", ui::section_title("Models"));
    let mut table = SmartTable::new(vec![
        Col::flex_end("Model", 12).max_width(28),
        Col::fixed_right("Calls"),
        Col::fixed_right("Input"),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read").priority(1),
        Col::fixed_right("Cost"),
    ]);
    for (model, row) in rows {
        table.add_row(vec![
            SmartCell::model(display_session_model(&model)),
            SmartCell::count(row.assistant_message_count),
            SmartCell::tokens(row.usage.input_tokens),
            SmartCell::tokens(row.usage.output_tokens),
            SmartCell::tokens(row.usage.cache_creation_tokens),
            SmartCell::tokens(row.usage.cache_read_tokens),
            SmartCell::cost(
                row.usage
                    .cost_with_fast_usage(Some(&model), &row.fast_usage),
            ),
        ]);
    }
    println!("{table}");
}

fn print_turn_stats(turn_stats: &TurnStatsRow) {
    section("Turns");
    print_kv("Turns:", &ui::fmt_count(turn_stats.turn_count as u64));
    print_kv(
        "Avg / P50:",
        &format!(
            "{} / {}",
            ui::fmt_duration(turn_stats.avg_duration_ms as u64),
            ui::fmt_duration(turn_stats.p50_duration_ms as u64),
        ),
    );
    print_kv(
        "P95 / Max:",
        &format!(
            "{} / {}",
            ui::fmt_duration(turn_stats.p95_duration_ms as u64),
            ui::fmt_duration(turn_stats.max_duration_ms as u64),
        ),
    );
}

fn print_tools(tools: &[ToolRow]) {
    if tools.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Tools"));
    let show_bars = tools.len() > 1 && !ui::is_piped();
    let max_c = tools.iter().map(|r| r.count).max().unwrap_or(1) as f64;
    let mut cols = vec![
        Col::flex_end("Tool", 12).max_width(28),
        Col::fixed_right("Calls"),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(1));
    }
    let mut table = SmartTable::new(cols);
    for row in tools {
        let mut cells = vec![
            SmartCell::tool(&row.tool_name),
            SmartCell::count(row.count as u64),
        ];
        if show_bars {
            let bar = ui::proportion_bar(row.count as f64, max_c, 12);
            cells.push(SmartCell::pre_styled(bar, 12));
        }
        table.add_row(cells);
    }
    println!("{table}");
}

fn print_subagents(files: &[String]) {
    if files.is_empty() {
        return;
    }
    section("Subagents");
    let max_w = ui::term_width().saturating_sub(4).max(24);
    for file in files {
        println!(
            "  {}",
            ui::note(&ui::truncate_middle(&ui::shorten_home(file), max_w))
        );
    }
}

fn print_files(files: &[String]) {
    if files.is_empty() {
        return;
    }
    let cleaned: Vec<String> = files
        .iter()
        .map(|f| ui::shorten_home(f.trim().trim_matches('"').trim_matches('\'')))
        .collect();
    let common_root = longest_common_dir_prefix(&cleaned);
    let piped = ui::is_piped();
    let max_w = ui::term_width().saturating_sub(4).max(24);

    if let Some(ref root) = common_root {
        let root_display = if piped {
            root.clone()
        } else {
            let avail = ui::term_width().saturating_sub(18).max(20);
            ui::truncate_middle(root, avail)
        };
        println!(
            "\n{}  {}",
            ui::section_title("Files"),
            ui::note(&format!("({} · {root_display})", cleaned.len())),
        );
    } else {
        println!(
            "\n{}  {}",
            ui::section_title("Files"),
            ui::note(&format!("({})", cleaned.len())),
        );
    }

    let limit = if piped { cleaned.len() } else { 12 };
    for path in cleaned.iter().take(limit) {
        let display = common_root
            .as_deref()
            .and_then(|r| path.strip_prefix(r))
            .filter(|s| !s.is_empty())
            .unwrap_or(path.as_str());
        if piped {
            println!("  {display}");
        } else {
            println!(
                "  {}",
                ui::project_raw(&ui::truncate_middle(display, max_w))
            );
        }
    }
    if cleaned.len() > limit {
        let rem = cleaned.len() - limit;
        println!(
            "  {}",
            ui::note(&format!(
                "+{rem} more {} (pipe or pass --json for all)",
                ui::plural(rem as u64, "file", "files"),
            ))
        );
    }
}

fn longest_common_dir_prefix(paths: &[String]) -> Option<String> {
    if paths.len() < 2 {
        return None;
    }
    let first = paths[0].as_str();
    let mut prefix_end = 0usize;
    for (idx, ch) in first.char_indices() {
        if ch == '/' {
            let candidate = &first[..=idx];
            if paths[1..].iter().all(|p| p.starts_with(candidate)) {
                prefix_end = idx + 1;
            } else {
                break;
            }
        }
    }
    let prefix = &first[..prefix_end];
    // Require at least two directory segments (avoid returning just `/` or `~/`).
    if prefix.matches('/').count() >= 2 && prefix.len() > 3 {
        Some(prefix.to_string())
    } else {
        None
    }
}

fn print_prs(prs: &[scriber::index::PrLinkRow]) {
    if prs.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("PR Links"));
    let mut table = SmartTable::new(vec![
        Col::fixed_right("PR"),
        Col::flex_middle("Repository", 16),
    ]);
    for pr in prs {
        let repo = if pr.pr_repository.is_empty() {
            "-".to_string()
        } else {
            pr.pr_repository.clone()
        };
        table.add_row(vec![
            SmartCell::bold(ui::fmt_pr(pr.pr_number)).with_href(&pr.pr_url),
            SmartCell::project(&repo).with_href(&pr.pr_url),
        ]);
    }
    println!("{table}");
}

fn print_prs_file(project: &str, session_id: Option<&str>, prs: &[(i64, String, String, String)]) {
    let rows = prs
        .iter()
        .map(
            |(pr_number, pr_url, pr_repository, timestamp)| scriber::index::PrLinkRow {
                host: scriber::local_host_name(),
                provider: String::new(),
                project: project.to_string(),
                session_id: session_id.map(|s| s.to_string()),
                pr_number: *pr_number,
                pr_url: pr_url.clone(),
                pr_repository: pr_repository.clone(),
                timestamp: timestamp.clone(),
            },
        )
        .collect::<Vec<_>>();
    print_prs(&rows);
}

fn print_stop_reasons(rows: &[StopReasonRow]) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Stop Reasons"));
    let mut table = SmartTable::new(vec![
        Col::flex_end("Reason", 12).max_width(24),
        Col::fixed_right("Count"),
    ]);
    for row in rows {
        table.add_row(vec![
            SmartCell::styled(&row.stop_reason, ui::Style::Role),
            SmartCell::count(row.count as u64),
        ]);
    }
    println!("{table}");
}

fn print_attachments_indexed(rows: &[scriber::index::AttachmentRow]) {
    if rows.is_empty() {
        return;
    }
    section("Attachments");
    for row in rows {
        if row.mime_type.is_empty() {
            println!("  {}", row.filename);
        } else {
            println!("  {}  {}", row.filename, ui::timestamp(&row.mime_type));
        }
    }
}

fn print_attachments_file(rows: &[(String, String)]) {
    if rows.is_empty() {
        return;
    }
    section("Attachments");
    for (filename, mime) in rows {
        if mime.is_empty() {
            println!("  {}", filename);
        } else {
            println!("  {}  {}", filename, ui::timestamp(mime));
        }
    }
}

fn print_permission_changes_indexed(rows: &[scriber::index::PermissionChangeRow]) {
    if rows.is_empty() {
        return;
    }
    section("Permission Changes");
    for row in rows {
        if row.timestamp.is_empty() {
            println!("  {}", row.mode);
        } else {
            println!("  {}  {}", row.mode, ui::timestamp(&row.timestamp));
        }
    }
}

fn print_permission_changes_file(rows: &[(String, String)]) {
    if rows.is_empty() {
        return;
    }
    section("Permission Changes");
    for (mode, timestamp) in rows {
        if timestamp.is_empty() {
            println!("  {}", mode);
        } else {
            println!("  {}  {}", mode, ui::timestamp(timestamp));
        }
    }
}

fn short_session_id(session_id: Option<&str>) -> &str {
    session_id.unwrap_or("-")
}

fn display_session_model(model: &str) -> String {
    if model == "mixed" {
        "Mixed".to_string()
    } else if model.is_empty() {
        "-".to_string()
    } else {
        model.trim_start_matches("claude-").to_string()
    }
}

fn section(title: &str) {
    ui::print_section_header(title, false);
}
