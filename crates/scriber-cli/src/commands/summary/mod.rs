use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::DatabaseInfo;
use scriber::plan::Plan;
use scriber::stats::canonical_tool_name;

mod data;

use data::{run_from_files, run_indexed};

pub fn run(
    json: bool,
    no_index: bool,
    canonical: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    if no_index {
        return run_from_files(json, canonical, plan, filter);
    }
    run_indexed(json, canonical, plan, filter)
}

pub(super) struct SummaryRenderData {
    pub(super) total_sessions: u64,
    pub(super) sessions_today: u64,
    pub(super) sessions_this_week: u64,
    pub(super) total_cost: f64,
    pub(super) week_cost: f64,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) top_projects: Vec<(String, u64)>,
    pub(super) top_tools: Vec<(String, u64)>,
    pub(super) top_stop_reasons: Vec<(String, u64)>,
    pub(super) model_distribution: Vec<(String, u64, f64)>,
    pub(super) thinking_block_count: u64,
    turn_p50_ms: Option<f64>,
    pub(super) pr_count: u64,
    pub(super) files_modified_count: u64,
    pub(super) most_recent: Option<MostRecentRender>,
    pub(super) database: Option<DatabaseInfo>,
}

pub(super) struct MostRecentRender {
    pub(super) project: String,
    pub(super) timestamp_ms: Option<i64>,
    pub(super) session_id: String,
    pub(super) model: Option<String>,
    pub(super) message_count: u64,
}

fn fmt_kv_line(label: &str, label_width: usize, value: &str) -> String {
    let pad = label_width.saturating_sub(ui::char_width(label));
    format!("  {}{}{value}", ui::note(label), " ".repeat(pad))
}

fn build_overview_block(data: &SummaryRenderData, plan: Plan) -> String {
    let mut lines = vec![
        ui::section_title("Sessions & Cost"),
        fmt_kv_line(
            "Total:",
            15,
            &ui::emphasis(&ui::fmt_count(data.total_sessions)),
        ),
        fmt_kv_line("Today:", 15, &ui::fmt_count(data.sessions_today)),
        fmt_kv_line("Calendar wk:", 15, &ui::fmt_count(data.sessions_this_week)),
    ];
    match plan {
        Plan::Api => {
            lines.push(fmt_kv_line(
                "Total spend:",
                15,
                &ui::cost_bold(data.total_cost),
            ));
            lines.push(fmt_kv_line("Week spend:", 15, &ui::cost(data.week_cost)));
        }
        Plan::FlatMonthly { usd_per_month } => {
            lines.push(fmt_kv_line(
                "Plan:",
                22,
                &format!("flat-monthly  {}/mo", ui::cost(usd_per_month)),
            ));
            lines.push(fmt_kv_line(
                "API equivalent (all):",
                22,
                &ui::cost_bold(data.total_cost),
            ));
            lines.push(fmt_kv_line(
                "API equivalent (wk):",
                22,
                &ui::cost(data.week_cost),
            ));
            match plan.leverage_this_week(data.week_cost) {
                Some(lev) => lines.push(fmt_kv_line(
                    "Leverage this week:",
                    22,
                    &format!("{lev:.1}x"),
                )),
                None => lines.push(fmt_kv_line(
                    "Leverage this week:",
                    22,
                    &ui::note("— (no usage yet)"),
                )),
            }
        }
    }
    lines.join("\n")
}

fn build_tokens_block(data: &SummaryRenderData) -> String {
    let total_tokens =
        data.input_tokens + data.output_tokens + data.cache_write_tokens + data.cache_read_tokens;
    let tok = |v: u64, bold: bool| -> String {
        let s = ui::fmt_tokens(v);
        if bold {
            ui::emphasis(&format!("{s:>8}"))
        } else if v == 0 {
            ui::note(&format!("{s:>8}"))
        } else {
            format!("{s:>8}")
        }
    };
    let lines = [
        ui::section_title("Tokens"),
        fmt_kv_line("Input:", 14, &tok(data.input_tokens, false)),
        fmt_kv_line("Output:", 14, &tok(data.output_tokens, false)),
        fmt_kv_line("Cache write:", 14, &tok(data.cache_write_tokens, false)),
        fmt_kv_line("Cache read:", 14, &tok(data.cache_read_tokens, false)),
        fmt_kv_line("Total:", 14, &tok(total_tokens, true)),
    ];
    lines.join("\n")
}

fn build_activity_line(data: &SummaryRenderData) -> Option<String> {
    let mut extras = Vec::new();
    if let Some(med) = data.turn_p50_ms {
        let secs = med / 1000.0;
        let val = if secs < 60.0 {
            format!("{secs:.1}s")
        } else {
            format!("{:.1}m", secs / 60.0)
        };
        extras.push(format!("p50 turn {val}"));
    }
    if data.pr_count > 0 {
        extras.push(format!("{} PRs", ui::fmt_count(data.pr_count)));
    }
    if data.files_modified_count > 0 {
        extras.push(format!(
            "{} files",
            ui::fmt_count(data.files_modified_count)
        ));
    }
    if data.thinking_block_count > 0 {
        extras.push(format!(
            "{} thinking blocks",
            ui::fmt_tokens_compact(data.thinking_block_count)
        ));
    }
    if extras.is_empty() {
        None
    } else {
        Some(extras.join(" · "))
    }
}

pub(super) fn render_summary(
    data: &SummaryRenderData,
    plan: Plan,
    canonical: bool,
    filter: &ResolvedFilter,
) {
    if data.total_sessions == 0 {
        ui::print_empty_filtered("sessions", None, None, filter);
        return;
    }

    let width = ui::term_width();
    render_overview_and_tokens(data, plan, width);

    let show_bars = !ui::is_piped();
    render_top_projects_section(data, show_bars);
    render_model_distribution_section(data, show_bars);
    render_tools_and_stops_sections(data, show_bars, width, canonical);

    if let Some(r) = &data.most_recent {
        render_most_recent_section(r, width);
    }
    if let Some(db) = &data.database {
        render_database_footer(db);
    }
}

fn render_overview_and_tokens(data: &SummaryRenderData, plan: Plan, width: usize) {
    let overview_block = build_overview_block(data, plan);
    let tokens_block = build_tokens_block(data);

    let left_w = overview_block
        .lines()
        .map(ui::visible_width)
        .max()
        .unwrap_or(0);
    let right_w = tokens_block
        .lines()
        .map(ui::visible_width)
        .max()
        .unwrap_or(0);
    if left_w + right_w + 4 <= width {
        println!(
            "{}",
            ui::render_two_columns(&overview_block, &tokens_block, 4)
        );
    } else {
        println!("{overview_block}");
        println!();
        println!("{tokens_block}");
    }
    if let Some(act) = build_activity_line(data) {
        println!("  {} {}", ui::note("Activity:"), ui::note(&act));
    }
}

fn render_top_projects_section(data: &SummaryRenderData, show_bars: bool) {
    if data.top_projects.is_empty() {
        return;
    }
    ui::print_section_header("Top Projects", false);
    let max_c = data.top_projects.iter().map(|(_, c)| *c).max().unwrap_or(1) as f64;
    let denom = data.total_sessions.max(1) as f64;
    let mut cols = vec![
        Col::flex_project("Project", 18),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Sess %").priority(1),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(2));
    }
    let mut table = SmartTable::new(cols);
    for (proj, count) in &data.top_projects {
        let pct = *count as f64 / denom * 100.0;
        let mut cells = vec![
            SmartCell::project(proj),
            SmartCell::count(*count),
            SmartCell::dim(format!("{pct:.1}%")),
        ];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(*count as f64, max_c, 12),
                12,
            ));
        }
        table.add_row(cells);
    }
    println!("{table}");
}

fn render_model_distribution_section(data: &SummaryRenderData, show_bars: bool) {
    if data.model_distribution.is_empty() {
        return;
    }
    ui::print_section_header("Model Distribution", false);
    let max_cost = data
        .model_distribution
        .iter()
        .map(|(_, _, c)| *c)
        .fold(0.0f64, f64::max);
    let denom_cost = data.total_cost.max(1e-9);
    let mut cols = vec![
        Col::flex_end("Model", 12).max_width(22),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Cost"),
        Col::fixed_right("Cost %").priority(1),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(2));
    }
    let mut table = SmartTable::new(cols);
    for (model, sessions, c) in &data.model_distribution {
        let pct = *c / denom_cost * 100.0;
        let mut cells = vec![
            SmartCell::model(model),
            SmartCell::count(*sessions),
            SmartCell::cost(*c),
            SmartCell::dim(format!("{pct:.1}%")),
        ];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(*c, max_cost, 12),
                12,
            ));
        }
        table.add_row(cells);
    }
    println!("{table}");
}

fn build_top_tools_block(
    data: &SummaryRenderData,
    show_bars: bool,
    width: usize,
) -> Option<String> {
    if data.top_tools.is_empty() {
        return None;
    }
    let max_c = data.top_tools.iter().map(|(_, c)| *c).max().unwrap_or(1) as f64;
    let mut cols = vec![
        Col::flex_end("Tool", 12).max_width(24),
        Col::fixed_right("Calls"),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(1));
    }
    let mut table = SmartTable::new(cols);
    for (tool, count) in &data.top_tools {
        let mut cells = vec![SmartCell::tool(tool), SmartCell::count(*count)];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(*count as f64, max_c, 10),
                10,
            ));
        }
        table.add_row(cells);
    }
    Some(format!(
        "{}\n{}",
        ui::section_title("Top Tools"),
        table.render_width(if ui::is_piped() {
            usize::MAX
        } else {
            width.min(44)
        })
    ))
}

fn build_stop_reasons_block(
    data: &SummaryRenderData,
    show_bars: bool,
    width: usize,
) -> Option<String> {
    if data.top_stop_reasons.is_empty() {
        return None;
    }
    let max_c = data
        .top_stop_reasons
        .iter()
        .map(|(_, c)| *c)
        .max()
        .unwrap_or(1) as f64;
    let mut cols = vec![
        Col::flex_end("Reason", 12).max_width(22),
        Col::fixed_right("Count"),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(1));
    }
    let mut table = SmartTable::new(cols);
    for (reason, count) in &data.top_stop_reasons {
        let mut cells = vec![
            SmartCell::styled(reason.clone(), ui::Style::Role),
            SmartCell::count(*count),
        ];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(*count as f64, max_c, 10),
                10,
            ));
        }
        table.add_row(cells);
    }
    Some(format!(
        "{}\n{}",
        ui::section_title("Top Stop Reasons"),
        table.render_width(if ui::is_piped() {
            usize::MAX
        } else {
            width.min(44)
        })
    ))
}

fn render_tools_and_stops_sections(
    data: &SummaryRenderData,
    show_bars: bool,
    width: usize,
    canonical: bool,
) {
    let tools_block = build_top_tools_block(data, show_bars, width);
    let stops_block = build_stop_reasons_block(data, show_bars, width);

    match (tools_block, stops_block) {
        (Some(tb), Some(sb)) => {
            let tw = tb.lines().map(ui::visible_width).max().unwrap_or(0);
            let sw = sb.lines().map(ui::visible_width).max().unwrap_or(0);
            println!();
            if width >= 92 && tw + sw + 4 <= width {
                println!("{}", ui::render_two_columns(&tb, &sb, 4));
            } else {
                println!("{tb}\n\n{sb}");
            }
            if !canonical && has_tool_aliases(&data.top_tools) {
                ui::print_note_wrapped(
                    "Tip: use --canonical to merge equivalent tools & stop reasons across harnesses.",
                );
            }
        }
        (Some(tb), None) => {
            println!("\n{tb}");
            if !canonical && has_tool_aliases(&data.top_tools) {
                ui::print_note_wrapped(
                    "Tip: use --canonical to merge equivalent tools & stop reasons across harnesses.",
                );
            }
        }
        (None, Some(sb)) => println!("\n{sb}"),
        (None, None) => {}
    }
}

fn render_most_recent_section(r: &MostRecentRender, width: usize) {
    let model = r
        .model
        .as_deref()
        .map(ui::fmt_model_short)
        .unwrap_or_else(|| "-".to_string());
    let when = r
        .timestamp_ms
        .map(|ms| ui::fmt_timestamp_compact(ms, width))
        .unwrap_or_else(|| "-".to_string());
    let line = format!(
        "{}  {}  {}  {}  {}  {}",
        ui::section_title("Most Recent:"),
        ui::project(&r.project),
        ui::session_id(&r.session_id),
        ui::model_name(&model),
        ui::note(&format!("{} msgs", ui::fmt_count(r.message_count))),
        ui::note(&when),
    );
    println!();
    if ui::visible_width(&line) <= width {
        println!("{line}");
    } else {
        ui::print_section_header("Most Recent Session", true);
        ui::print_kv("Project:", 12, &ui::project(&r.project));
        ui::print_kv("Started:", 12, &ui::note(&when));
        ui::print_kv("Session:", 12, &ui::session_id(&r.session_id));
        ui::print_kv("Model:", 12, &ui::model_name(&model));
        ui::print_kv("Messages:", 12, &ui::fmt_count(r.message_count));
    }
}

fn render_database_footer(db: &DatabaseInfo) {
    let display_path = ui::shorten_home(&db.path);
    let mut details = vec![format!("schema v{}", db.schema_version)];
    if db.wal_bytes >= 1_048_576 {
        details.push(format!("+ {} WAL", ui::fmt_bytes(db.wal_bytes)));
    }
    if db.reclaimable_bytes >= 10_485_760
        && db.reclaimable_bytes.saturating_mul(10) >= db.size_bytes
    {
        details.push(format!(
            "{} reclaimable via scriber sync --vacuum",
            ui::fmt_bytes(db.reclaimable_bytes)
        ));
    }
    println!(
        "{}  {}  {}  {}",
        ui::section_title("Index:"),
        ui::note(&display_path),
        ui::emphasis(&ui::fmt_bytes(db.total_bytes)),
        ui::note(&format!("({})", details.join(" · "))),
    );
}

fn has_tool_aliases(tools: &[(String, u64)]) -> bool {
    let mut seen = std::collections::HashSet::new();
    for (name, _) in tools {
        if !seen.insert(canonical_tool_name(name)) {
            return true;
        }
    }
    false
}
