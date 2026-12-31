use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::ui;
use scriber::index::{IndexStore, SearchContextMessage, SearchFtsOptions, SearchHit};
use scriber::parser::{parse_session, stream_records};
use scriber::providers::enabled_default;
use scriber::store::{SessionStore, decode_project_name};

mod render;

use render::{build_file_scan_snippet, clean_snippet_text, render_wrapped_indexed_snippet};

pub struct SearchCommand<'a> {
    pub query: &'a str,
    pub project: Option<&'a str>,
    pub limit: usize,
    pub json: bool,
    pub case_sensitive: bool,
    pub role: Option<&'a str>,
    pub tool: Option<&'a str>,
    pub file: Option<&'a str>,
    pub pr: Option<&'a str>,
    pub context: usize,
    pub no_index: bool,
    pub filter: &'a ResolvedFilter,
}

pub fn run(opts: SearchCommand<'_>) -> Result<()> {
    if opts.no_index {
        return run_from_files(&opts);
    }
    run_indexed(&opts)
}

fn run_indexed(opts: &SearchCommand<'_>) -> Result<()> {
    let providers = enabled_default()?;
    let mut idx = crate::commands::open_fresh_index(&providers)?;
    if opts.pr.is_some() {
        idx.ensure_pr_links_fresh(&providers)?;
    }

    let fts_opts = SearchFtsOptions {
        query: opts.query,
        project_filter: opts.project,
        filter: opts.filter,
        role_filter: opts.role,
        tool_filter: opts.tool,
        file_filter: opts.file,
        pr_filter: opts.pr,
        context: opts.context,
        limit: opts.limit,
    };
    let hits = if opts.case_sensitive {
        idx.search_fts_case_sensitive(fts_opts)?
    } else {
        idx.search_fts(fts_opts)?
    };

    if opts.json {
        return print_indexed_json(&hits);
    }

    if hits.is_empty() {
        print_indexed_empty(&idx, opts);
        return Ok(());
    }

    let piped = ui::is_piped();
    let show_host = if piped {
        idx.has_multiple_hosts()
    } else {
        ui::spans_hosts(hits.iter().map(|h| h.host.as_str()))
    };
    let show_provider = if piped {
        idx.has_multiple_providers()
    } else {
        ui::spans_providers(hits.iter().map(|h| h.provider.as_str()))
    };

    if piped {
        print_indexed_piped(&idx, &hits, show_host, show_provider);
        return Ok(());
    }

    print_indexed_grouped(&idx, opts, &hits, show_host, show_provider);
    Ok(())
}

fn print_indexed_json(hits: &[SearchHit]) -> Result<()> {
    let output: Vec<_> = hits
        .iter()
        .map(|hit| {
            let message_timestamp = hit
                .message_timestamp_ms
                .and_then(DateTime::from_timestamp_millis)
                .map(|d| d.to_rfc3339());
            serde_json::json!({
                "host": hit.host,
                "provider": hit.provider,
                "project": hit.project_name,
                "session_id": hit.session_id,
                "message_timestamp": message_timestamp,
                "message_type": hit.message_type,
                "snippet": hit.snippet,
                "rank": hit.rank,
                "context_before": hit.context_before.iter().map(context_json).collect::<Vec<_>>(),
                "context_after": hit.context_after.iter().map(context_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn print_indexed_empty(idx: &IndexStore, opts: &SearchCommand<'_>) {
    let total_indexed = idx
        .query_sessions_count(None, None, &ResolvedFilter::default())
        .unwrap_or(1);
    if total_indexed == 0 {
        ui::print_empty_filtered("sessions", None, None, &ResolvedFilter::default());
        return;
    }
    ui::print_advisory_note(&format!("No matches found for {:?}.", opts.query));
    let has_filters = opts.project.is_some()
        || opts.role.is_some()
        || opts.tool.is_some()
        || opts.file.is_some()
        || opts.pr.is_some()
        || !opts.filter.is_unfiltered();
    if has_filters {
        ui::print_advisory_note(
            "Try broadening or removing active filters (--since, --project, --provider, --role).",
        );
    } else {
        ui::print_advisory_note(
            "Try a shorter keyword or run 'scriber sessions' to browse recent sessions.",
        );
    }
}

fn print_indexed_piped(idx: &IndexStore, hits: &[SearchHit], show_host: bool, show_provider: bool) {
    // Pipe-grade non-TTY output: strictly 1 record per line, stable columns,
    // untruncated single-line snippets, zero ANSI, advisories on stderr.
    for hit in hits {
        let date_str = hit
            .message_timestamp_ms
            .map(ui::fmt_date_local)
            .unwrap_or_else(|| "-".to_string());
        let sid = idx.unique_short_session_id(hit.session_id.as_deref());
        let project_display = ui::display_project(&hit.project_name);
        let snippet = render_wrapped_indexed_snippet(&hit.snippet, usize::MAX, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        let emit_row = |role: &str, text: &str| {
            let mut fields = Vec::new();
            if show_host {
                fields.push(hit.host.as_str());
            }
            if show_provider {
                fields.push(hit.provider.as_str());
            }
            fields.push(&project_display);
            fields.push(&sid);
            fields.push(&date_str);
            fields.push(role);
            fields.push(text);
            println!("{}", fields.join("\t"));
        };
        for ctx in &hit.context_before {
            let ctx_text = clean_snippet_text(&ctx.content);
            emit_row(&ctx.message_type, &ctx_text);
        }
        emit_row(&hit.message_type, &snippet);
        for ctx in &hit.context_after {
            let ctx_text = clean_snippet_text(&ctx.content);
            emit_row(&ctx.message_type, &ctx_text);
        }
    }
    let sample_sid = hits
        .first()
        .and_then(|h| h.session_id.as_deref())
        .map(|s| idx.unique_short_session_id(Some(s)))
        .unwrap_or_else(|| "<id>".to_string());
    eprintln!(
        "Showing {} {} · Inspect: scriber show {sample_sid}",
        hits.len(),
        ui::plural(hits.len() as u64, "match", "matches"),
    );
}

fn print_context_messages(messages: &[SearchContextMessage], snippet_width: usize) {
    for ctx in messages {
        let ctx_text = clean_snippet_text(&ctx.content);
        let body_w = snippet_width
            .saturating_sub(ui::char_width(&ctx.message_type) + 4)
            .max(24);
        for (line_idx, line) in ui::wrap_text(&ctx_text, body_w)
            .into_iter()
            .take(2)
            .enumerate()
        {
            if line_idx == 0 {
                println!("  {}  {}", ui::note(&ctx.message_type), ui::note(&line));
            } else {
                let indent = " ".repeat(ui::char_width(&ctx.message_type) + 4);
                println!("{indent}{}", ui::note(&line));
            }
        }
    }
}

fn print_indexed_grouped(
    idx: &IndexStore,
    opts: &SearchCommand<'_>,
    hits: &[SearchHit],
    show_host: bool,
    show_provider: bool,
) {
    let width = ui::term_width();
    let snippet_width = width.saturating_sub(4).max(36);

    // Group hits belonging to the same session while preserving relevance order
    // of first appearance.
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx_i, hit) in hits.iter().enumerate() {
        let key = format!(
            "{}\x1f{}\x1f{}",
            hit.host,
            hit.provider,
            hit.session_id.as_deref().unwrap_or(&hit.project_name)
        );
        if !groups.contains_key(&key) {
            group_order.push(key.clone());
        }
        groups.entry(key).or_default().push(idx_i);
    }

    let sample_sid = hits
        .first()
        .and_then(|h| h.session_id.as_deref())
        .map(|s| idx.unique_short_session_id(Some(s)))
        .unwrap_or_else(|| "<id>".to_string());

    for key in &group_order {
        let indices = &groups[key];
        let first = &hits[indices[0]];
        let date_str = first
            .message_timestamp_ms
            .map(ui::fmt_date_local)
            .unwrap_or_else(|| "-".to_string());
        let sid = idx.unique_short_session_id(first.session_id.as_deref());
        let project_display = ui::display_project(&first.project_name);

        let mut meta = Vec::new();
        if show_host {
            meta.push(ui::host(&first.host));
        }
        if show_provider {
            meta.push(ui::provider(&first.provider));
        }
        meta.push(ui::project_headline(&project_display));
        meta.push(ui::session_id(&sid));
        meta.push(ui::timestamp(&date_str));
        if indices.len() > 1 {
            meta.push(ui::note(&format!("({} matches)", indices.len())));
        }
        println!("{}", meta.join("  "));

        for &i in indices {
            let hit = &hits[i];
            print_context_messages(&hit.context_before, snippet_width);
            let wrapped = render_wrapped_indexed_snippet(&hit.snippet, snippet_width, 3);
            for (line_idx, line) in wrapped.iter().enumerate() {
                if line_idx == 0 {
                    println!("  {}  {line}", ui::role(&hit.message_type));
                } else {
                    let indent = " ".repeat(ui::char_width(&hit.message_type) + 4);
                    println!("{indent}{line}");
                }
            }
            print_context_messages(&hit.context_after, snippet_width);
        }
        println!();
    }

    let limit_hint = if hits.len() >= opts.limit {
        format!(
            " · pass -l {} for more",
            opts.limit.saturating_mul(2).max(20)
        )
    } else {
        String::new()
    };
    let count_line = format!(
        "Showing {} {} in {} {}{}",
        hits.len(),
        if hits.len() == 1 { "match" } else { "matches" },
        group_order.len(),
        if group_order.len() == 1 {
            "session"
        } else {
            "sessions"
        },
        limit_hint,
    );
    let inspect_cmd = format!("Inspect: scriber show {sample_sid}");
    let combined = format!("{count_line} · {inspect_cmd}");
    if ui::is_piped() {
        eprintln!("{combined}");
    } else if ui::char_width(&combined) <= width {
        println!("{}", ui::note(&combined));
    } else {
        ui::print_note_wrapped(&format!("{count_line}."));
        println!("{}", ui::note(&inspect_cmd));
    }
}

fn matches_file_filters(path: &Path, opts: &SearchCommand<'_>) -> bool {
    let needs_stats = !opts.filter.is_unfiltered()
        || opts.tool.is_some()
        || opts.file.is_some()
        || opts.pr.is_some();
    if !needs_stats {
        return true;
    }
    let Ok(stats) = parse_session(path) else {
        return false;
    };
    if !opts.filter.matches("claude", &stats, false) {
        return false;
    }
    if let Some(tool) = opts.tool {
        let needle = tool.to_lowercase();
        if !stats
            .tool_names
            .iter()
            .any(|name| name.to_lowercase().contains(&needle))
        {
            return false;
        }
    }
    if let Some(file) = opts.file {
        let needle = file.to_lowercase();
        if !stats
            .file_paths_modified
            .iter()
            .any(|p| p.to_lowercase().contains(&needle))
        {
            return false;
        }
    }
    if let Some(pr) = opts.pr {
        let needle = pr.to_lowercase();
        if !stats.pr_links.iter().any(|(number, url, repo, _)| {
            number.to_string().contains(&needle)
                || url.to_lowercase().contains(&needle)
                || repo.to_lowercase().contains(&needle)
        }) {
            return false;
        }
    }
    true
}

fn extract_record_role_and_text(record: &serde_json::Value) -> Option<(&'static str, String)> {
    match record["type"].as_str().unwrap_or("") {
        "user" => {
            let content = record["message"]["content"].as_str().unwrap_or("");
            Some(("user", content.to_string()))
        }
        "assistant" => {
            let blocks = record["message"]["content"].as_array();
            let text = blocks
                .map(|arr| {
                    arr.iter()
                        .filter(|b| b["type"].as_str() == Some("text"))
                        .map(|b| b["text"].as_str().unwrap_or("").to_string())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            Some(("assistant", text))
        }
        _ => None,
    }
}

fn run_from_files(opts: &SearchCommand<'_>) -> Result<()> {
    opts.filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let files = store.all_session_files(opts.project)?;

    let query_cmp = if opts.case_sensitive {
        opts.query.to_string()
    } else {
        opts.query.to_lowercase()
    };

    let width = ui::term_width();
    let snippet_width = width.saturating_sub(4).max(36);
    let mut found = 0usize;
    let mut json_hits = Vec::new();

    for (project_raw, path) in &files {
        if !matches_file_filters(path, opts) {
            continue;
        }

        let project_display = ui::display_project(&decode_project_name(project_raw));
        let mut session_date = None;
        let mut session_id: Option<String> = None;
        let mut stop = false;

        stream_records(path, |record| {
            if session_id.is_none()
                && let Some(sid) = record["sessionId"].as_str()
            {
                session_id = Some(sid.to_string());
            }
            if session_date.is_none()
                && let Some(ts) = record["timestamp"].as_str()
            {
                session_date = DateTime::parse_from_rfc3339(ts)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc));
            }

            let Some((role, text)) = extract_record_role_and_text(record) else {
                return true;
            };
            if let Some(role_filter) = opts.role
                && role != role_filter
            {
                return true;
            }
            if text.is_empty() {
                return true;
            }

            let haystack = if opts.case_sensitive {
                text.as_str().to_string()
            } else {
                text.to_lowercase()
            };
            if !haystack.contains(&query_cmp) {
                return true;
            }

            let date_str = session_date
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "-".to_string());
            let sid = ui::fmt_short_id(session_id.as_deref());

            for line in text.lines() {
                let line_cmp = if opts.case_sensitive {
                    line.to_string()
                } else {
                    line.to_lowercase()
                };
                if !line_cmp.contains(&query_cmp) {
                    continue;
                }
                let snippet = build_file_scan_snippet(line, opts.query, opts.case_sensitive);
                if opts.json {
                    json_hits.push(serde_json::json!({
                        "project": decode_project_name(project_raw),
                        "session_id": session_id,
                        "message_timestamp": session_date.map(|d| d.to_rfc3339()),
                        "message_type": role,
                        "snippet": snippet,
                        "rank": serde_json::Value::Null,
                    }));
                } else {
                    println!(
                        "{}  {}  {}  {}",
                        ui::project_headline(&project_display),
                        ui::session_id(&sid),
                        ui::timestamp(&date_str),
                        ui::role(role),
                    );
                    for wrapped in render_wrapped_indexed_snippet(&snippet, snippet_width, 3) {
                        println!("  {wrapped}");
                    }
                    println!();
                }
                found += 1;
                if found >= opts.limit {
                    stop = true;
                    return false;
                }
            }
            true
        })?;

        if stop {
            break;
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&json_hits)?);
        return Ok(());
    }

    if found == 0 {
        println!(
            "{}",
            ui::note(&format!("No matches found for {:?}.", opts.query))
        );
        println!(
            "{}",
            ui::note("Try broadening --since or removing --project / --role filters.")
        );
    }
    Ok(())
}

fn context_json(ctx: &SearchContextMessage) -> serde_json::Value {
    let message_timestamp = ctx
        .timestamp_ms
        .and_then(DateTime::from_timestamp_millis)
        .map(|d| d.to_rfc3339());
    serde_json::json!({
        "message_timestamp": message_timestamp,
        "message_type": ctx.message_type,
        "content": ctx.content,
    })
}
