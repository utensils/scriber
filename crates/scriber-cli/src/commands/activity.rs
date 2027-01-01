use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::providers::enabled_default;

pub fn run(limit: usize, json: bool, filter: &ResolvedFilter) -> Result<()> {
    let providers = enabled_default()?;
    let mut idx = crate::commands::open_fresh_index(&providers)?;
    idx.ensure_pr_links_fresh(&providers)?;

    if json {
        let summary = idx.query_summary(filter)?;
        let recent_sessions = idx.query_sessions(None, None, filter, limit)?;
        let recent_prs = idx.query_pr_links(None, filter, limit)?;
        let hot_files = idx.query_file_mods(None, None, filter, limit)?;
        let mut slow_projects = crate::commands::turns::canonical_turn_stats(&idx, None, filter)?;
        slow_projects.truncate(limit);
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "summary": {
                    "sessions": summary.total_sessions,
                    "cost_usd": summary.total_cost,
                    "tokens": summary.total_input_tokens + summary.total_output_tokens + summary.total_cache_creation + summary.total_cache_read,
                    "pr_count": summary.pr_count,
                    "files_modified_count": summary.files_modified_count,
                    "avg_turn_duration_ms": summary.avg_turn_duration_ms,
                },
                "recent_sessions": recent_sessions.iter().map(|s| serde_json::json!({
                    "provider": s.provider,
                    "project": s.project_name,
                    "session_id": s.session_id,
                    "date": s.last_timestamp_ms.or(s.first_timestamp_ms).and_then(DateTime::from_timestamp_millis).map(|d| d.to_rfc3339()),
                    "model": s.model,
                    "cost_known": true,
                })).collect::<Vec<_>>(),
                "recent_prs": recent_prs.iter().map(|p| serde_json::json!({
                    "provider": p.provider,
                    "project": p.project,
                    "session_id": p.session_id,
                    "timestamp": p.timestamp,
                    "pr_number": p.pr_number,
                    "pr_repository": p.pr_repository,
                    "pr_url": p.pr_url,
                })).collect::<Vec<_>>(),
                "hot_files": hot_files.iter().map(|f| serde_json::json!({
                    "file_path": f.file_path,
                    "modification_count": f.modification_count,
                    "distinct_session_count": f.distinct_session_count,
                    "top_project": f.top_project,
                })).collect::<Vec<_>>(),
                "slow_projects": slow_projects.iter().map(|t| serde_json::json!({
                    "project": t.project,
                    "turn_count": t.turn_count,
                    "avg_duration_ms": t.avg_duration_ms,
                    "p95_duration_ms": t.p95_duration_ms,
                })).collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }

    // Human view only needs total sessions/cost/tokens + the four focused lists
    // — avoids running the 13-query `query_summary` and duplicate `query_turn_stats`.
    let totals = idx.query_cost_summary(None, filter)?;
    let recent_sessions = idx.query_sessions(None, None, filter, limit)?;
    let recent_prs = idx.query_pr_links(None, filter, limit)?;
    let hot_files = idx.query_file_mods(None, None, filter, limit)?;

    let total_tokens = (totals.input_tokens
        + totals.output_tokens
        + totals.cache_creation_tokens
        + totals.cache_read_tokens) as u64;
    let width = ui::term_width();

    if totals.session_count == 0
        && recent_sessions.is_empty()
        && recent_prs.is_empty()
        && hot_files.is_empty()
    {
        ui::print_empty_filtered("activity", None, None, filter);
        return Ok(());
    }

    let mut slow_projects = crate::commands::turns::canonical_turn_stats(&idx, None, filter)?;
    slow_projects.truncate(limit);

    println!(
        "{}  Sessions: {}  {}  Cost: {}  {}  Tokens: {}",
        ui::section_title("Activity"),
        ui::emphasis(&ui::fmt_count(totals.session_count as u64)),
        ui::note("·"),
        ui::cost_bold(totals.cost_usd),
        ui::note("·"),
        ui::emphasis(&ui::fmt_tokens(total_tokens)),
    );

    print_sessions(&idx, &recent_sessions, width);
    print_prs(&recent_prs, width);
    print_files(&hot_files);
    print_slow(&slow_projects);
    Ok(())
}

fn print_sessions(
    idx: &scriber::index::IndexStore,
    rows: &[scriber::index::IndexedSession],
    width: usize,
) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Recent Sessions"));
    let show_host = ui::spans_hosts(rows.iter().map(|r| r.host.as_str()));
    let mut cols = Vec::new();
    if show_host {
        cols.push(Col::fixed("Host").priority(2));
    }
    cols.push(Col::fixed("Provider"));
    cols.push(Col::flex_project("Project", 14));
    cols.push(Col::fixed("Session"));
    cols.push(Col::fixed("Started").priority(1));
    cols.push(Col::flex_model("Model", 11).max_width(20).priority(1));
    cols.push(Col::fixed_right("Cost").priority(1));

    let mut table = SmartTable::new(cols);
    for s in rows {
        // Display first_timestamp to match sort order (descending) and dashboard/sessions.
        let when = s
            .first_timestamp_ms
            .or(s.last_timestamp_ms)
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
        cells.push(SmartCell::provider(&s.provider));
        cells.push(SmartCell::project(ui::display_project(&s.project_name)));
        cells.push(SmartCell::session_id(
            crate::commands::sessions::display_session_selector(
                idx,
                s.session_id.as_deref(),
                &s.file_path,
            ),
        ));
        cells.push(SmartCell::dim(when));
        cells.push(SmartCell::model(model));
        cells.push(SmartCell::cost(s.cost_usd));
        table.add_row(cells);
    }
    println!("{table}");
}

fn print_prs(rows: &[scriber::index::PrLinkRow], width: usize) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Recent PRs"));
    let mut table = SmartTable::new(vec![
        Col::fixed("Provider"),
        Col::flex_project("Repository", 16),
        Col::fixed_right("PR"),
        Col::fixed("Date").priority(1),
    ]);
    for p in rows {
        table.add_row(vec![
            SmartCell::provider(&p.provider),
            SmartCell::project(&p.pr_repository).with_href(&p.pr_url),
            SmartCell::bold(ui::fmt_pr(p.pr_number)).with_href(&p.pr_url),
            SmartCell::dim(ui::fmt_rfc3339_compact(&p.timestamp, width)),
        ]);
    }
    println!("{table}");
}

fn print_files(rows: &[scriber::index::FileModRow]) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Hot Files"));
    let show_sessions = rows
        .iter()
        .any(|f| f.modification_count != f.distinct_session_count);
    let mut cols = vec![
        Col::flex_middle("File Path", 20).max_width(52),
        Col::fixed_right("Modifications"),
    ];
    if show_sessions {
        cols.push(Col::fixed_right("Sessions"));
    }
    cols.push(
        Col::flex_project("Top Project", 14)
            .max_width(28)
            .priority(1),
    );

    let mut table = SmartTable::new(cols);
    for row in crate::commands::files::prepare_display_rows(rows) {
        let mut cells = vec![
            SmartCell::project(row.display_file),
            SmartCell::count(row.mod_count as u64),
        ];
        if show_sessions {
            cells.push(SmartCell::count(row.sess_count as u64));
        }
        cells.push(SmartCell::dim(row.top_proj));
        table.add_row(cells);
    }
    println!("{table}");
}

fn print_slow(rows: &[scriber::index::TurnStatsRow]) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", ui::section_title("Slow Projects"));
    let mut table = SmartTable::new(vec![
        Col::flex_project("Project", 16),
        Col::fixed_right("Turns"),
        Col::fixed_right("Avg"),
        Col::fixed_right("P95"),
    ]);
    for t in rows {
        table.add_row(vec![
            SmartCell::project(&t.project),
            SmartCell::count(t.turn_count as u64),
            SmartCell::plain(ui::fmt_duration(t.avg_duration_ms.round() as u64)),
            SmartCell::plain(ui::fmt_duration(t.p95_duration_ms.round() as u64)),
        ]);
    }
    println!("{table}");
}
