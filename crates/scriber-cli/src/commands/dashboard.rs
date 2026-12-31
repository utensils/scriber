//! Default executive dashboard rendered by bare `scriber` (no subcommand).

use anyhow::Result;

use crate::commands::open_fresh_index;
use crate::commands::projects::rollup_projects;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::filter::{ResolvedFilter, parse_when};
use scriber::providers::enabled_default;

pub fn run() -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;

    let all_filter = ResolvedFilter::default();
    let all_summary = idx.query_summary(&all_filter)?;

    if all_summary.total_sessions == 0 {
        println!("{}  No sessions indexed yet.", ui::section_title("scriber"));
        ui::print_note_wrapped(
            "Checked default transcript directories (~/.claude, ~/.codex, ~/.copilot, ~/.gemini, ...). Run 'scriber sync --status --deep' to inspect all 21 providers, or pass '--session-dir <provider>=<path>'.",
        );
        return Ok(());
    }

    let week_filter = ResolvedFilter {
        since_ms: parse_when("7d", false).ok(),
        ..Default::default()
    };
    let week_summary = idx.query_summary(&week_filter)?;
    let raw_top_projects = idx.query_projects(None, &week_filter, usize::MAX)?;
    let mut top_projects = rollup_projects(raw_top_projects);
    top_projects.truncate(5);
    let recent_sessions = idx.query_sessions(None, None, &all_filter, 5)?;

    let width = ui::term_width();
    let total_n = all_summary.total_sessions as u64;
    let left_kpi = format!(
        "{} {} ({} today · {} last 7d)",
        ui::emphasis(&ui::fmt_count(total_n)),
        ui::plural(total_n, "session", "sessions"),
        ui::fmt_count(all_summary.sessions_today as u64),
        ui::fmt_count(week_summary.total_sessions as u64),
    );
    let right_kpi = format!(
        "{} total ({} last 7d)",
        ui::cost_bold(all_summary.total_cost),
        ui::cost(week_summary.total_cost),
    );
    let single_line_len = 9
        + ui::fmt_count(all_summary.total_sessions as u64).len()
        + ui::fmt_count(all_summary.sessions_today as u64).len()
        + ui::fmt_count(week_summary.total_sessions as u64).len()
        + ui::fmt_cost(all_summary.total_cost).len()
        + ui::fmt_cost(week_summary.total_cost).len()
        + 42;
    if single_line_len <= width {
        println!(
            "{}  {left_kpi}  {}  {right_kpi}",
            ui::section_title("scriber"),
            ui::note("·"),
        );
    } else {
        println!("{}  {left_kpi}", ui::section_title("scriber"));
        println!("         {right_kpi}");
    }

    if !top_projects.is_empty() {
        ui::print_section_header("Top Projects (7d)", false);
        let mut table = SmartTable::new(vec![
            Col::flex_project("Project", 18),
            Col::fixed_right("Worktrees").priority(1),
            Col::fixed_right("Sessions"),
            Col::flex_list("Providers", 14).max_width(28).priority(1),
            Col::fixed_right("Cost"),
        ]);
        for p in &top_projects {
            let wt_cell = if p.worktree_count > 0 {
                SmartCell::dim(ui::fmt_count(p.worktree_count as u64))
            } else {
                SmartCell::dim("-")
            };
            table.add_row(vec![
                SmartCell::project(&p.display_name),
                wt_cell,
                SmartCell::count(p.session_count as u64),
                SmartCell::provider_list(p.providers.clone()),
                SmartCell::cost(p.cost_usd),
            ]);
        }
        println!("{table}");
        table.print_hidden_hint();
    }

    if !recent_sessions.is_empty() {
        ui::print_section_header("Recent Sessions", false);
        let show_host = if ui::is_piped() {
            idx.has_multiple_hosts()
        } else {
            ui::spans_hosts(recent_sessions.iter().map(|r| r.host.as_str()))
        };
        let show_provider = if ui::is_piped() {
            idx.has_multiple_providers()
        } else {
            ui::spans_providers(recent_sessions.iter().map(|r| r.provider.as_str()))
        };

        let mut cols = Vec::new();
        if show_host {
            cols.push(Col::fixed("Host").priority(2));
        }
        if show_provider {
            cols.push(Col::fixed("Provider"));
        }
        cols.push(Col::flex_project("Project", 14));
        cols.push(Col::fixed("Session"));
        cols.push(Col::fixed("Started").priority(1));
        cols.push(Col::fixed_right("Msgs").priority(3));
        cols.push(Col::fixed_right("Dur").priority(2));
        cols.push(Col::flex_model("Model", 11).max_width(20).priority(1));
        cols.push(Col::fixed_right("Cost"));

        let mut table = SmartTable::new(cols);
        for s in &recent_sessions {
            let sid = crate::commands::sessions::display_session_selector(
                &idx,
                s.session_id.as_deref(),
                &s.file_path,
            );
            let date = s
                .first_timestamp_ms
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
            table.add_row(cells);
        }
        println!("{table}");
        table.print_hidden_hint();
    }

    if !ui::is_piped() {
        println!();
    }
    ui::print_advisory_note(
        "Try: scriber projects --worktrees · cost --by model · search <query> · --help",
    );
    Ok(())
}
