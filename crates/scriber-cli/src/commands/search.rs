use std::collections::HashMap;

use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::ui;
use scriber::index::SearchFtsOptions;
use scriber::parser::{parse_session, stream_records};
use scriber::providers::enabled_default;
use scriber::store::{SessionStore, decode_project_name};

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
        return Ok(());
    }

    if hits.is_empty() {
        let total_indexed = idx
            .query_sessions_count(None, None, &ResolvedFilter::default())
            .unwrap_or(1);
        if total_indexed == 0 {
            ui::print_empty_filtered("sessions", None, None, &ResolvedFilter::default());
        } else {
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
        return Ok(());
    }

    let width = ui::term_width();
    let snippet_width = width.saturating_sub(4).max(36);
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
        // Pipe-grade non-TTY output: strictly 1 record per line, stable columns,
        // untruncated single-line snippets, zero ANSI, advisories on stderr.
        for hit in &hits {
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
        return Ok(());
    }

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
            for ctx in &hit.context_before {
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
            let wrapped = render_wrapped_indexed_snippet(&hit.snippet, snippet_width, 3);
            for (line_idx, line) in wrapped.iter().enumerate() {
                if line_idx == 0 {
                    println!("  {}  {line}", ui::role(&hit.message_type));
                } else {
                    let indent = " ".repeat(ui::char_width(&hit.message_type) + 4);
                    println!("{indent}{line}");
                }
            }
            for ctx in &hit.context_after {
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
    Ok(())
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

    'outer: for (project_raw, path) in &files {
        let stats = if !opts.filter.is_unfiltered()
            || opts.tool.is_some()
            || opts.file.is_some()
            || opts.pr.is_some()
        {
            match parse_session(path) {
                Ok(stats) => Some(stats),
                Err(_) => continue,
            }
        } else {
            None
        };
        if let Some(stats) = &stats
            && !opts.filter.matches("claude", stats, false)
        {
            continue;
        }
        if let Some(tool) = opts.tool
            && stats.as_ref().is_none_or(|s| {
                !s.tool_names
                    .iter()
                    .any(|name| name.to_lowercase().contains(&tool.to_lowercase()))
            })
        {
            continue;
        }
        if let Some(file) = opts.file
            && stats.as_ref().is_none_or(|s| {
                !s.file_paths_modified
                    .iter()
                    .any(|path| path.to_lowercase().contains(&file.to_lowercase()))
            })
        {
            continue;
        }
        if let Some(pr) = opts.pr
            && stats.as_ref().is_none_or(|s| {
                let needle = pr.to_lowercase();
                !s.pr_links.iter().any(|(number, url, repo, _)| {
                    number.to_string().contains(&needle)
                        || url.to_lowercase().contains(&needle)
                        || repo.to_lowercase().contains(&needle)
                })
            })
        {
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

            let (role, text) = match record["type"].as_str().unwrap_or("") {
                "user" => {
                    let content = record["message"]["content"].as_str().unwrap_or("");
                    ("user", content.to_string())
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
                    ("assistant", text)
                }
                _ => return true,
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
                if line_cmp.contains(&query_cmp) {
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
            }
            true
        })?;

        if stop {
            break 'outer;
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

fn context_json(ctx: &scriber::index::SearchContextMessage) -> serde_json::Value {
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

fn clean_snippet_text(raw: &str) -> String {
    let mut tokens = Vec::new();
    for tok in raw.split_whitespace() {
        // Strip raw Markdown heading markers (`#`, `##`, `###`, `####`) that leak
        // when newlines are flattened into single-line snippets.
        if tok.chars().all(|c| c == '#') && tok.len() <= 6 {
            continue;
        }
        // Normalize ASCII `...` ellipses to single-glyph `…` consistently.
        let cleaned = tok.replace("...", "…");
        tokens.push(cleaned);
    }
    let joined = tokens.join(" ");
    // Strip noisy shell-tool wrapper prefixes (`Completed At: ... Command exited
    // with code 0. Command output:`) when actual matched content follows.
    if let Some(pos) = joined.find("Command output:") {
        let after = joined[pos + "Command output:".len()..].trim();
        if !after.is_empty() && after.contains("[[") {
            return format!("…{after}");
        }
    }
    joined
}

/// Center a snippet around the first `[[match]]` marker, wrap it cleanly to
/// `max_width` columns, cap at `max_lines` lines, and apply match highlighting
/// without distorting line lengths.
fn render_wrapped_indexed_snippet(
    snippet: &str,
    max_width: usize,
    max_lines: usize,
) -> Vec<String> {
    let body_width = max_width.saturating_sub(11).max(30);
    let max_chars = body_width * max_lines;

    // Parse into plain text + highlighted byte ranges.
    let compact = clean_snippet_text(snippet);
    let mut plain = String::with_capacity(compact.len());
    let mut highlights: Vec<(usize, usize)> = Vec::new();
    let mut rest = compact.as_str();
    while let Some(start) = rest.find("[[") {
        let (before, after_start) = rest.split_at(start);
        plain.push_str(before);
        let after_start = &after_start[2..];
        if let Some(end) = after_start.find("]]") {
            let (matched, after_end) = after_start.split_at(end);
            let h_start = plain.chars().count();
            plain.push_str(matched);
            let h_end = plain.chars().count();
            highlights.push((h_start, h_end));
            rest = &after_end[2..];
        } else {
            plain.push_str(after_start);
            rest = "";
        }
    }
    plain.push_str(rest);

    if ui::is_piped() {
        return vec![plain];
    }

    let chars: Vec<char> = plain.chars().collect();
    let total = chars.len();
    let (win_start, win_end) = if total <= max_chars {
        (0, total)
    } else if let Some(&(h_start, h_end)) = highlights.first() {
        let center = (h_start + h_end) / 2;
        let half = max_chars / 2;
        let mut s = center.saturating_sub(half);
        let mut e = (s + max_chars).min(total);
        if e - s < max_chars {
            s = e.saturating_sub(max_chars);
        }
        // Snap to word boundaries where possible.
        if s > 0
            && let Some(rel) = chars[s..e].iter().position(|&c| c == ' ')
            && rel < 16
        {
            s += rel + 1;
        }
        if e < total
            && let Some(rel) = chars[s..e].iter().rposition(|&c| c == ' ')
            && (e - s) - rel < 16
        {
            e = s + rel;
        }
        (s, e)
    } else {
        (0, max_chars)
    };

    // Rebuild a windowed string with `[[...]]` markers intact so we can wrap
    // cleanly on plain widths and then style the matched spans.
    let prefix = if win_start > 0 { "…" } else { "" };
    let suffix = if win_end < total { "…" } else { "" };

    let mut tagged_words: Vec<(String, usize)> = Vec::new();
    let mut cur_styled = String::new();
    let mut cur_len = 0usize;
    if !prefix.is_empty() {
        cur_styled.push_str(&ui::note(prefix));
        cur_len += 1;
    }

    let is_highlighted =
        |idx: usize| -> bool { highlights.iter().any(|&(hs, he)| idx >= hs && idx < he) };

    let mut i = win_start;
    while i < win_end {
        if chars[i] == ' ' {
            if cur_len > 0 {
                tagged_words.push((std::mem::take(&mut cur_styled), cur_len));
                cur_len = 0;
            }
            i += 1;
            continue;
        }
        // Collect a whole whitespace-delimited token so long filenames/paths
        // never split mid-extension (e.g. `...publications.` / `sql`) across lines.
        let tok_start = i;
        while i < win_end && chars[i] != ' ' {
            i += 1;
        }
        let tok_len = i - tok_start;
        if cur_len + tok_len <= body_width {
            let mut k = tok_start;
            while k < i {
                let hl = is_highlighted(k);
                let run_start = k;
                while k < i && is_highlighted(k) == hl {
                    k += 1;
                }
                let run: String = chars[run_start..k].iter().collect();
                if hl {
                    cur_styled.push_str(&ui::match_highlight(&run));
                } else {
                    cur_styled.push_str(&run);
                }
                cur_len += k - run_start;
            }
        } else {
            // Single token exceeds line width: middle-elide cleanly preserving
            // both the start and file extension, and highlight ONLY matched
            // characters (never the entire file path).
            let budget = body_width.saturating_sub(cur_len).max(16);
            let keep = budget.saturating_sub(1);
            let head_n = keep.div_ceil(2);
            let tail_n = keep - head_n;
            let head_end = (tok_start + head_n).min(i);
            let tail_start = i.saturating_sub(tail_n).max(head_end);

            for (seg_idx, (start, end)) in [(tok_start, head_end), (tail_start, i)]
                .into_iter()
                .enumerate()
            {
                if seg_idx == 1 {
                    cur_styled.push('…');
                    cur_len += 1;
                }
                let mut k = start;
                while k < end {
                    let hl = is_highlighted(k);
                    let run_start = k;
                    while k < end && is_highlighted(k) == hl {
                        k += 1;
                    }
                    let run: String = chars[run_start..k].iter().collect();
                    if hl {
                        cur_styled.push_str(&ui::match_highlight(&run));
                    } else {
                        cur_styled.push_str(&run);
                    }
                    cur_len += k - run_start;
                }
            }
        }
    }
    if !suffix.is_empty() {
        cur_styled.push_str(&ui::note(suffix));
        cur_len += 1;
    }
    if cur_len > 0 {
        tagged_words.push((cur_styled, cur_len));
    }

    // Wrap tagged words into lines <= body_width, capped at max_lines.
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_len = 0usize;
    for (word, wlen) in tagged_words {
        if line_len == 0 {
            line.push_str(&word);
            line_len = wlen;
        } else if line_len + 1 + wlen <= body_width {
            line.push(' ');
            line.push_str(&word);
            line_len += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut line));
            if lines.len() >= max_lines {
                // Append ellipsis to last line if truncated early.
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                {
                    last.push_str(&ui::note("…"));
                }
                return lines;
            }
            line.push_str(&word);
            line_len = wlen;
        }
    }
    if !line.is_empty() && lines.len() < max_lines {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn build_file_scan_snippet(line: &str, query: &str, case_sensitive: bool) -> String {
    const CONTEXT: usize = 80;
    let haystack = if case_sensitive {
        line.to_string()
    } else {
        line.to_lowercase()
    };
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let Some(pos) = haystack.find(&needle) else {
        return line.to_string();
    };
    let match_end = pos + needle.len();

    let mut window_start = pos.saturating_sub(CONTEXT);
    while window_start > 0 && !line.is_char_boundary(window_start) {
        window_start -= 1;
    }
    let mut window_end = (match_end + CONTEXT).min(line.len());
    while window_end < line.len() && !line.is_char_boundary(window_end) {
        window_end += 1;
    }
    let prefix = if window_start > 0 { "…" } else { "" };
    let suffix = if window_end < line.len() { "…" } else { "" };

    if line.is_char_boundary(pos) && line.is_char_boundary(match_end) {
        format!(
            "{prefix}{}[[{}]]{}{suffix}",
            &line[window_start..pos],
            &line[pos..match_end],
            &line[match_end..window_end],
        )
    } else {
        format!("{prefix}{}{suffix}", &line[window_start..window_end])
    }
}
