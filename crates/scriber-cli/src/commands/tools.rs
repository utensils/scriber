use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::commands::open_fresh_index;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::parser::parse_session;
use scriber::providers::enabled_default;
use scriber::stats::canonical_tool_name;
use scriber::store::{SessionStore, decode_project_name, display_project_name};

pub fn run(
    project: Option<&str>,
    per_session: bool,
    canonical: bool,
    limit: usize,
    json: bool,
    no_index: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    if no_index {
        return run_from_files(project, per_session, canonical, limit, json, filter);
    }
    run_indexed(project, per_session, canonical, limit, json, filter)
}

fn run_indexed(
    project: Option<&str>,
    per_session: bool,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;

    if per_session {
        return run_indexed_per_session(&idx, project, canonical, limit, json, filter);
    }
    run_indexed_aggregate(&idx, project, canonical, limit, json, filter)
}

fn run_indexed_per_session(
    idx: &scriber::index::IndexStore,
    project: Option<&str>,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let mut rows = idx.query_tools_per_session(project, filter, limit)?;
    if canonical {
        for r in &mut rows {
            let mut grouped: HashMap<String, i64> = HashMap::new();
            for (name, count) in &r.tools {
                *grouped
                    .entry(canonical_tool_name(name).to_string())
                    .or_insert(0) += *count;
            }
            r.tools = grouped;
        }
    }

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                let date = r
                    .first_timestamp_ms
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| d.to_rfc3339());
                serde_json::json!({
                    "project": r.project,
                    "session_id": r.session_id,
                    "date": date,
                    "tools": r.tools,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("tool usage data", project, None, filter);
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_project("Project", 14),
        Col::fixed("Session"),
        Col::fixed("Date").priority(1),
        Col::flex_end("Top Tools", 16).priority(1),
        Col::fixed_right("Calls"),
    ]);

    for r in &rows {
        let sid = idx.unique_short_session_id(r.session_id.as_deref());
        let total: i64 = r.tools.values().sum();
        let mut sorted: Vec<_> = r.tools.iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let date = r
            .first_timestamp_ms
            .map(ui::fmt_date_local)
            .unwrap_or_else(|| "-".to_string());
        let top: Vec<_> = sorted
            .iter()
            .take(3)
            .map(|(k, v)| format!("{} ({})", k, ui::fmt_count(**v as u64)))
            .collect();
        table.add_row(vec![
            SmartCell::project(ui::display_project(&r.project)),
            SmartCell::session_id(sid),
            SmartCell::dim(date),
            SmartCell::plain(top.join(", ")),
            SmartCell::count(total as u64),
        ]);
    }
    println!("{table}");
    Ok(())
}

fn run_indexed_aggregate(
    idx: &scriber::index::IndexStore,
    project: Option<&str>,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let all_rows = if canonical {
        let raw_rows = idx.query_all_tools_aggregate(project, filter)?;
        let mut grouped: HashMap<&'static str, i64> = HashMap::new();
        for r in raw_rows {
            *grouped
                .entry(canonical_tool_name(&r.tool_name))
                .or_insert(0) += r.count;
        }
        let mut merged: Vec<scriber::index::ToolRow> = grouped
            .into_iter()
            .map(|(name, count)| scriber::index::ToolRow {
                tool_name: name.to_string(),
                count,
            })
            .collect();
        merged.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.tool_name.cmp(&b.tool_name))
        });
        merged
    } else {
        idx.query_all_tools_aggregate(project, filter)?
    };
    let total_calls: i64 = all_rows.iter().map(|r| r.count).sum();
    let total_tools = all_rows.len();
    let mut rows = all_rows;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| serde_json::json!({"tool": r.tool_name, "count": r.count}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("tool usage data", project, None, filter);
        return Ok(());
    }

    let max_count = rows.iter().map(|r| r.count).max().unwrap_or(1) as f64;
    let show_bars = !ui::is_piped();
    let mut cols = vec![
        Col::flex_end("Tool", 12).max_width(30),
        Col::fixed_right("Calls"),
        Col::fixed_right("Call %").priority(1),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(2));
    }
    let mut table = SmartTable::new(cols);
    for r in &rows {
        let share = if total_calls > 0 {
            r.count as f64 / total_calls as f64 * 100.0
        } else {
            0.0
        };
        let mut cells = vec![
            SmartCell::tool(&r.tool_name),
            SmartCell::count(r.count as u64),
            SmartCell::dim(format!("{share:.1}%")),
        ];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(r.count as f64, max_count, 16),
                16,
            ));
        }
        table.add_row(cells);
    }
    println!("{table}");
    if total_tools > rows.len() {
        ui::print_advisory_note(&format!(
            "Showing top {} of {} tools · {} total calls · pass -l {} for more.",
            ui::fmt_count(rows.len() as u64),
            ui::fmt_count(total_tools as u64),
            ui::fmt_count(total_calls as u64),
            rows.len().saturating_mul(2).max(20),
        ));
    }
    if !canonical {
        let mut seen = std::collections::HashSet::new();
        if rows
            .iter()
            .any(|r| !seen.insert(canonical_tool_name(&r.tool_name)))
        {
            ui::print_advisory_note(
                "Tip: use --canonical to merge equivalent tools & stop reasons across harnesses.",
            );
        }
    }
    Ok(())
}

fn run_from_files(
    project: Option<&str>,
    per_session: bool,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let files = store.all_session_files(project)?;
    if per_session {
        run_per_session(files, canonical, limit, json, filter)
    } else {
        run_aggregate(files, canonical, limit, json, filter)
    }
}

fn run_aggregate(
    files: Vec<(String, PathBuf)>,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let mut counts: HashMap<String, u64> = HashMap::new();

    for (_, path) in &files {
        let stats = match parse_session(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        for name in stats.tool_names {
            let key = if canonical {
                canonical_tool_name(&name).to_string()
            } else {
                name
            };
            *counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut rows: Vec<(String, u64)> = counts.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total_calls: u64 = rows.iter().map(|(_, c)| *c).sum();
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|(name, count)| serde_json::json!({"tool": name, "count": count}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty(
            "tool usage data",
            Some("Try broadening --since or removing --project filters."),
        );
        return Ok(());
    }

    let max_count = rows.iter().map(|(_, c)| *c).max().unwrap_or(1) as f64;
    let mut table = SmartTable::new(vec![
        Col::flex_end("Tool", 12).max_width(30),
        Col::fixed_right("Calls"),
        Col::fixed_right("Share").priority(1),
        Col::fixed("Relative").priority(2),
    ]);
    for (name, count) in &rows {
        let share = if total_calls > 0 {
            *count as f64 / total_calls as f64 * 100.0
        } else {
            0.0
        };
        let bar = ui::proportion_bar(*count as f64, max_count, 16);
        table.add_row(vec![
            SmartCell::tool(name),
            SmartCell::count(*count),
            SmartCell::dim(format!("{share:.1}%")),
            SmartCell::pre_styled(bar, 16),
        ]);
    }
    println!("{table}");
    Ok(())
}

fn run_per_session(
    files: Vec<(String, PathBuf)>,
    canonical: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let mut rows = Vec::new();
    for (project_raw, path) in &files {
        let stats = match parse_session(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if stats.tool_names.is_empty() {
            continue;
        }
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        let mut counts: HashMap<String, u64> = HashMap::new();
        for name in &stats.tool_names {
            let key = if canonical {
                canonical_tool_name(name).to_string()
            } else {
                name.clone()
            };
            *counts.entry(key).or_insert(0) += 1;
        }
        rows.push((
            display_project_name(&decode_project_name(project_raw)),
            stats.session_id,
            stats.first_timestamp,
            counts,
        ));
    }
    rows.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|(project, session_id, date, counts)| {
                serde_json::json!({
                    "project": project,
                    "session_id": session_id,
                    "date": date.map(|d| d.to_rfc3339()),
                    "tools": counts,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty(
            "tool usage data",
            Some("Try broadening --since or removing --project filters."),
        );
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_middle("Project", 14),
        Col::fixed("Session"),
        Col::fixed("Date").priority(1),
        Col::flex_end("Top Tools", 16).priority(1),
        Col::fixed_right("Calls"),
    ]);

    for (project, session_id, date, counts) in &rows {
        let sid = ui::fmt_short_id(session_id.as_deref());
        let date = date
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "-".to_string());
        let total: u64 = counts.values().sum();
        let mut sorted: Vec<_> = counts.iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let top: Vec<_> = sorted
            .iter()
            .take(3)
            .map(|(k, v)| format!("{} ({})", k, ui::fmt_count(**v)))
            .collect();
        table.add_row(vec![
            SmartCell::project(ui::display_project(project)),
            SmartCell::dim(sid),
            SmartCell::dim(date),
            SmartCell::plain(top.join(", ")),
            SmartCell::count(total),
        ]);
    }
    println!("{table}");
    Ok(())
}
