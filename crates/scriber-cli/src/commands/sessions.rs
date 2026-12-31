use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::commands::open_fresh_index;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::parser::parse_session;
use scriber::providers::enabled_default;
pub use scriber::stats::format_duration;
use scriber::store::{SessionStore, decode_project_name, display_project_name};
use scriber::types::SessionInfo;

pub fn run(
    project: Option<&str>,
    file: Option<&str>,
    limit: usize,
    json: bool,
    no_index: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    if no_index {
        return run_from_files(project, file, limit, json, filter);
    }
    run_indexed(project, file, limit, json, filter)
}

fn extract_session_title(extras: Option<&str>) -> Option<String> {
    let raw = extras?.trim();
    if raw.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    val.get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn run_indexed(
    project: Option<&str>,
    file: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    let mut rows = idx.query_sessions(project, file, filter, limit)?;
    let time_filtered = filter.since_ms.is_some() || filter.until_ms.is_some();
    if time_filtered {
        rows.sort_by(|a, b| {
            let ta = a.last_timestamp_ms.or(a.first_timestamp_ms);
            let tb = b.last_timestamp_ms.or(b.first_timestamp_ms);
            tb.cmp(&ta)
        });
    }

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|s| {
                let date = s
                    .first_timestamp_ms
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| d.to_rfc3339());
                serde_json::json!({
                    "host": s.host,
                    "provider": s.provider,
                    "project": s.project_name,
                    "session_id": s.session_id,
                    "file_path": s.file_path,
                    "date": date,
                    "message_count": s.message_count,
                    "duration_ms": s.duration_ms,
                    "model": s.model,
                    "cost_usd": s.cost_usd,
                    "extras": s.extras.as_deref().and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok()),
                    "present_on_disk": s.present_on_disk,
                    "archived_at": s.archived_at.and_then(|secs| DateTime::from_timestamp(secs, 0)).map(|d| d.to_rfc3339()),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        let has_any = idx
            .query_sessions_count(None, None, &ResolvedFilter::default())
            .unwrap_or(0)
            > 0;
        ui::print_empty_filtered_with_index("sessions", project, file, filter, has_any);
        return Ok(());
    }

    let total_count = idx.query_sessions_count(project, file, filter)? as usize;
    let width = ui::term_width();
    // When piped, base column presence on the entire index (not just the top-N
    // rows) so scripted column positions stay 100% stable across runs.
    let show_host = if ui::is_piped() {
        idx.has_multiple_hosts()
    } else {
        ui::spans_hosts(rows.iter().map(|r| r.host.as_str()))
    };
    let show_provider = if ui::is_piped() {
        idx.has_multiple_providers()
    } else {
        ui::spans_providers(rows.iter().map(|r| r.provider.as_str()))
    };
    let titles: Vec<Option<String>> = rows
        .iter()
        .map(|r| extract_session_title(r.extras.as_deref()))
        .collect();
    let titled_count = titles.iter().filter(|t| t.is_some()).count();
    let show_title = width >= 120 && titled_count * 2 >= rows.len();

    let date_header = if time_filtered { "Active" } else { "Started" };

    let mut cols = Vec::new();
    if show_host {
        cols.push(Col::fixed("Host").priority(2));
    }
    if show_provider {
        cols.push(Col::fixed("Provider"));
    }
    cols.push(Col::flex_project("Project", 14));
    cols.push(Col::fixed("Session"));
    cols.push(Col::fixed(date_header).priority(1));
    cols.push(Col::fixed_right("Msgs").priority(3));
    cols.push(Col::fixed_right("Dur").priority(2));
    cols.push(Col::flex_model("Model", 11).max_width(20).priority(1));
    cols.push(Col::fixed_right("Cost"));
    if show_title {
        cols.push(Col::flex_end("Title", 14).max_width(30).priority(4));
    }

    let mut table = SmartTable::new(cols);
    for (s, title) in rows.iter().zip(titles) {
        let sid = display_session_selector(&idx, s.session_id.as_deref(), &s.file_path);
        let ts_ms = if time_filtered {
            s.last_timestamp_ms.or(s.first_timestamp_ms)
        } else {
            s.first_timestamp_ms.or(s.last_timestamp_ms)
        };
        let date = ts_ms
            .map(|ms| ui::fmt_timestamp_compact(ms, width))
            .unwrap_or_else(|| "-".to_string());
        let model = s
            .model
            .as_deref()
            .map(ui::fmt_model_short)
            .unwrap_or_else(|| "-".to_string());
        let mut cells = Vec::new();
        if show_host {
            cells.push(SmartCell::host(&s.host));
        }
        if show_provider {
            cells.push(SmartCell::provider(&s.provider));
        }
        cells.push(SmartCell::project(ui::display_project(&s.project_name)));
        cells.push(SmartCell::session_id(sid));
        cells.push(SmartCell::dim(date));
        cells.push(SmartCell::count(s.message_count as u64));
        cells.push(SmartCell::plain(ui::fmt_duration(s.duration_ms as u64)));
        cells.push(SmartCell::model(model));
        cells.push(SmartCell::cost(s.cost_usd));
        if show_title {
            cells.push(
                title
                    .map(SmartCell::plain)
                    .unwrap_or_else(|| SmartCell::dim("-")),
            );
        }
        table.add_row(cells);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_count_footer(rows.len(), total_count, "transcripts (incl. subagents)");
    Ok(())
}

/// Choose a selector guaranteed to resolve cleanly in `scriber show`: for
/// Claude subagent transcripts (`agent-*.jsonl` sharing their parent's UUID),
/// display their unique `agent-...` stem prefix instead of the parent UUID.
pub(crate) fn display_session_selector(
    idx: &scriber::index::IndexStore,
    session_id: Option<&str>,
    file_path: &str,
) -> String {
    if let Some(stem) = std::path::Path::new(file_path)
        .file_stem()
        .and_then(|s| s.to_str())
        && stem.starts_with("agent-")
    {
        return stem.chars().take(14).collect();
    }
    idx.unique_short_session_id(session_id)
}

fn run_from_files(
    project: Option<&str>,
    file: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let mut sessions: Vec<SessionInfo> = Vec::new();

    for (project_raw, path) in store.all_session_files(project)? {
        let stats = match parse_session(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        if let Some(file_filter) = file
            && !stats
                .file_paths_modified
                .iter()
                .any(|p| p.contains(file_filter))
        {
            continue;
        }
        let session_id = stats
            .session_id
            .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_default();
        sessions.push(SessionInfo {
            project: display_project_name(&decode_project_name(&project_raw)),
            session_id,
            file_path: Some(path.to_string_lossy().into_owned()),
            date: stats.first_timestamp,
            message_count: stats.message_count,
            duration_ms: stats.total_duration_ms,
            model: stats.model,
        });
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.date));
    let total_count = sessions.len();
    sessions.truncate(limit);

    if json {
        let output: Vec<_> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "provider": "claude",
                    "project": s.project,
                    "session_id": s.session_id,
                    "file_path": s.file_path,
                    "date": s.date.map(|d| d.to_rfc3339()),
                    "message_count": s.message_count,
                    "duration_ms": s.duration_ms,
                    "model": s.model,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if sessions.is_empty() {
        ui::print_empty(
            "matching sessions",
            Some("Try broadening --since or removing --project / --file filters."),
        );
        return Ok(());
    }

    let width = ui::term_width();
    let mut table = SmartTable::new(vec![
        Col::flex_middle("Project", 14),
        Col::fixed("Session"),
        Col::fixed("Date").priority(1),
        Col::fixed_right("Msgs").priority(2),
        Col::fixed_right("Dur").priority(1),
        Col::flex_end("Model", 10).max_width(22).priority(1),
    ]);

    for s in &sessions {
        let sid = ui::fmt_short_id(Some(&s.session_id));
        let date = s
            .date
            .map(|d| ui::fmt_timestamp_compact(d.timestamp_millis(), width))
            .unwrap_or_else(|| "-".to_string());
        let proj = ui::display_project(&s.project);
        let model = s
            .model
            .as_deref()
            .map(ui::fmt_model_short)
            .unwrap_or_else(|| "-".to_string());
        table.add_row(vec![
            SmartCell::project(proj),
            SmartCell::dim(sid),
            SmartCell::dim(date),
            SmartCell::count(s.message_count as u64),
            SmartCell::plain(format_duration(s.duration_ms)),
            SmartCell::model(model),
        ]);
    }
    println!("{table}");
    ui::print_count_footer(sessions.len(), total_count, "sessions");
    Ok(())
}
