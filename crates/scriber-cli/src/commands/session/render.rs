use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::{SessionModelUsageRow, StopReasonRow, ToolRow, TurnStatsRow};
use scriber::parser::{ModelSessionStats, SessionStats};

use super::json::model_stats_rows;

pub(super) fn print_kv(label: &str, value: &str) {
    ui::print_kv(label, 15, value);
}

pub(super) fn parse_extras_display(raw: Option<&str>) -> (Option<String>, Option<String>) {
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

pub(super) fn print_tokens(input: u64, output: u64, cache_write: u64, cache_read: u64) {
    let total = input + output + cache_write + cache_read;
    section("Tokens");
    print_token_line("Input:", input, false);
    print_token_line("Output:", output, false);
    print_token_line("Cache write:", cache_write, false);
    print_token_line("Cache read:", cache_read, false);
    print_token_line("Total:", total, true);
}

pub(super) fn print_token_line(label: &str, value: u64, bold: bool) {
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

pub(super) fn print_models_indexed(rows: &[SessionModelUsageRow]) {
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

pub(super) fn print_models_file(rows: &std::collections::BTreeMap<String, ModelSessionStats>) {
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

pub(super) fn print_turn_stats(turn_stats: &TurnStatsRow) {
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

pub(super) fn print_tools(tools: &[ToolRow]) {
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

pub(super) fn print_subagents(files: &[String]) {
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

pub(super) fn print_files(files: &[String]) {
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

pub(super) fn longest_common_dir_prefix(paths: &[String]) -> Option<String> {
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

pub(super) fn print_prs(prs: &[scriber::index::PrLinkRow]) {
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

pub(super) fn print_prs_file(
    project: &str,
    session_id: Option<&str>,
    prs: &[(i64, String, String, String)],
) {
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

pub(super) fn print_stop_reasons(rows: &[StopReasonRow]) {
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

pub(super) fn print_attachments_indexed(rows: &[scriber::index::AttachmentRow]) {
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

pub(super) fn print_attachments_file(rows: &[(String, String)]) {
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

pub(super) fn print_permission_changes_indexed(rows: &[scriber::index::PermissionChangeRow]) {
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

pub(super) fn print_permission_changes_file(rows: &[(String, String)]) {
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

pub(super) fn short_session_id(session_id: Option<&str>) -> &str {
    session_id.unwrap_or("-")
}

pub(super) fn display_session_model(model: &str) -> String {
    if model == "mixed" {
        "Mixed".to_string()
    } else if model.is_empty() {
        "-".to_string()
    } else {
        model.trim_start_matches("claude-").to_string()
    }
}

pub(super) fn section(title: &str) {
    ui::print_section_header(title, false);
}
