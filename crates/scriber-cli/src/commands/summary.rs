use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, Local, Utc};

use crate::cli::ResolvedFilter;
use crate::commands::open_fresh_index;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::parser::parse_session;
use scriber::plan::Plan;
use scriber::providers::enabled_default;
use scriber::stats::{canonical_stop_reason, canonical_tool_name};
use scriber::store::{SessionStore, decode_project_name, display_project_name};
use scriber::time_utils::local_day_start_ms;
use scriber::types::{ModelPricing, TokenUsage};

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

struct SummaryRenderData {
    total_sessions: u64,
    sessions_today: u64,
    sessions_this_week: u64,
    total_cost: f64,
    week_cost: f64,
    input_tokens: u64,
    output_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
    top_projects: Vec<(String, u64)>,
    top_tools: Vec<(String, u64)>,
    top_stop_reasons: Vec<(String, u64)>,
    model_distribution: Vec<(String, u64, f64)>,
    thinking_block_count: u64,
    turn_p50_ms: Option<f64>,
    pr_count: u64,
    files_modified_count: u64,
    most_recent: Option<MostRecentRender>,
}

struct MostRecentRender {
    project: String,
    timestamp_ms: Option<i64>,
    session_id: String,
    model: Option<String>,
    message_count: u64,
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

fn render_summary(data: &SummaryRenderData, plan: Plan, canonical: bool, filter: &ResolvedFilter) {
    if data.total_sessions == 0 {
        ui::print_empty_filtered("sessions", None, None, filter);
        return;
    }

    let width = ui::term_width();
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

    let show_bars = !ui::is_piped();

    if !data.top_projects.is_empty() {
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

    if !data.model_distribution.is_empty() {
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

    let tools_block = if !data.top_tools.is_empty() {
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
    } else {
        None
    };

    let stops_block = if !data.top_stop_reasons.is_empty() {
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
    } else {
        None
    };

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

    if let Some(r) = &data.most_recent {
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

fn run_indexed(json: bool, canonical: bool, plan: Plan, filter: &ResolvedFilter) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    // Canonicalize tools and stop reasons for human display by default so
    // `Bash`/`bash`/`exec` and `tool_use`/`toolUse` don't duplicate top-5 slots.
    // Pass `canonical_tools_and_stops` + `include_raw_top_projects: json` into
    // `query_summary_with_options` so we scan `tool_calls`, `stop_reasons`, and
    // `sessions` only ONCE instead of twice.
    let effective_canonical = canonical || !json;
    let data = idx.query_summary_with_options(filter, effective_canonical, json)?;

    if json {
        let mut out = serde_json::json!({
            "total_sessions": data.total_sessions,
            "sessions_today": data.sessions_today,
            "sessions_this_week": data.sessions_this_week,
            "total_input_tokens": data.total_input_tokens,
            "total_output_tokens": data.total_output_tokens,
            "total_cache_creation_tokens": data.total_cache_creation,
            "cache_write_coverage": data.cache_write_coverage,
            "total_cache_read_tokens": data.total_cache_read,
            "total_tokens": data.total_input_tokens + data.total_output_tokens
                            + data.total_cache_creation + data.total_cache_read,
            "thinking_block_count": data.thinking_block_count,
            "avg_turn_duration_ms": data.avg_turn_duration_ms,
            "median_turn_duration_ms": data.median_turn_duration_ms,
            "pr_count": data.pr_count,
            "files_modified_count": data.files_modified_count,
            "top_projects": data.top_projects.iter()
                .map(|(p, c)| serde_json::json!({"project": p, "sessions": c}))
                .collect::<Vec<_>>(),
            "top_tools": data.top_tools.iter()
                .map(|(t, c)| serde_json::json!({"tool": t, "calls": c}))
                .collect::<Vec<_>>(),
            "top_stop_reasons": data.top_stop_reasons.iter()
                .map(|(reason, count)| serde_json::json!({"stop_reason": reason, "count": count}))
                .collect::<Vec<_>>(),
            "model_distribution": data.model_distribution.iter()
                .map(|(m, s, c)| serde_json::json!({"model": m, "sessions": s, "cost_usd": c}))
                .collect::<Vec<_>>(),
            "most_recent": data.most_recent.as_ref().map(|r| {
                let date = DateTime::from_timestamp_millis(r.first_timestamp_ms)
                    .map(|d| d.to_rfc3339());
                serde_json::json!({
                    "project": r.project,
                    "session_id": r.session_id,
                    "date": date,
                    "model": r.model,
                    "message_count": r.message_count,
                })
            }),
        });
        out.as_object_mut()
            .expect("json! macro produces a JSON object")
            .extend(plan.cost_fields(data.total_cost, data.week_cost));
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    // Lightweight session-count rollup (no token_usage/worktrees join) so
    // `stats` Top Projects matches `projects` canonical names in ~15ms.
    let raw_counts = idx.query_project_session_counts(filter)?;
    let mut basename_to_canonical: HashMap<String, Option<String>> = HashMap::new();
    for (proj, remote, _) in &raw_counts {
        let key = ui::canonical_repo_key(proj, remote.as_deref());
        if key.starts_with("basename:") {
            continue;
        }
        if let Some((_, repo)) = key.rsplit_once('/') {
            let repo_key = repo.to_string();
            match basename_to_canonical.get(&repo_key) {
                None => {
                    basename_to_canonical.insert(repo_key, Some(key));
                }
                Some(Some(existing)) if existing != &key => {
                    basename_to_canonical.insert(repo_key, None);
                }
                _ => {}
            }
        }
    }
    let mut proj_merged: HashMap<String, (String, u64)> = HashMap::new();
    for (proj, remote, cnt) in raw_counts {
        let raw_key = ui::canonical_repo_key(&proj, remote.as_deref());
        let group_key = if let Some(base) = raw_key.strip_prefix("basename:") {
            basename_to_canonical
                .get(base)
                .and_then(|v| v.clone())
                .unwrap_or(raw_key)
        } else {
            raw_key
        };
        let nice = ui::smart_project(&proj, remote.as_deref());
        let entry = proj_merged.entry(group_key).or_insert((nice.clone(), 0));
        if entry.0.contains("(wt:") && !nice.contains("(wt:") {
            entry.0 = nice;
        }
        entry.1 += cnt.max(0) as u64;
    }
    let mut top_projects_rolled: Vec<(String, u64)> = proj_merged.into_values().collect();
    top_projects_rolled.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_projects_rolled.truncate(5);

    let render = SummaryRenderData {
        total_sessions: data.total_sessions as u64,
        sessions_today: data.sessions_today as u64,
        sessions_this_week: data.sessions_this_week as u64,
        total_cost: data.total_cost,
        week_cost: data.week_cost,
        input_tokens: data.total_input_tokens as u64,
        output_tokens: data.total_output_tokens as u64,
        cache_write_tokens: data.total_cache_creation as u64,
        cache_read_tokens: data.total_cache_read as u64,
        top_projects: top_projects_rolled,
        top_tools: data
            .top_tools
            .into_iter()
            .map(|(t, c)| (t, c as u64))
            .collect(),
        top_stop_reasons: data
            .top_stop_reasons
            .into_iter()
            .map(|(r, c)| (r, c as u64))
            .collect(),
        model_distribution: data
            .model_distribution
            .into_iter()
            .map(|(m, s, c)| (m, s as u64, c))
            .collect(),
        thinking_block_count: data.thinking_block_count as u64,
        turn_p50_ms: data.median_turn_duration_ms.or(data.avg_turn_duration_ms),
        pr_count: data.pr_count as u64,
        files_modified_count: data.files_modified_count as u64,
        most_recent: data.most_recent.map(|r| MostRecentRender {
            project: r.project,
            timestamp_ms: Some(r.first_timestamp_ms),
            session_id: idx.unique_short_session_id(Some(&r.session_id)),
            model: r.model,
            message_count: r.message_count as u64,
        }),
    };
    render_summary(&render, plan, effective_canonical, filter);
    Ok(())
}

fn run_from_files(json: bool, canonical: bool, plan: Plan, filter: &ResolvedFilter) -> Result<()> {
    filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let files = store.all_session_files(None)?;

    let today = Local::now().date_naive();
    let days_since_monday = today.weekday().num_days_from_monday() as i64;
    let week_start = today - Duration::days(days_since_monday);
    let today_start_ms = local_day_start_ms(today);
    let week_start_ms = local_day_start_ms(week_start);

    let mut total_sessions = 0usize;
    let mut sessions_today = 0usize;
    let mut sessions_this_week = 0usize;
    let mut total_cost = 0.0f64;
    let mut week_cost = 0.0f64;
    let mut total_usage = TokenUsage::default();
    let mut cache_write_coverage = scriber::types::CacheWriteCoverage::default();
    let mut project_counts: HashMap<String, usize> = HashMap::new();
    let mut tool_counts: HashMap<String, u64> = HashMap::new();
    let mut stop_reason_counts: HashMap<String, u64> = HashMap::new();
    let mut thinking_block_count = 0u64;
    let mut total_turn_duration_ms = 0u64;
    let mut total_turn_count = 0u64;
    let mut all_turn_durations: Vec<i64> = Vec::new();
    let mut pr_urls = std::collections::BTreeSet::new();
    let mut files_modified = std::collections::BTreeSet::new();
    let mut model_distribution: HashMap<String, (u64, f64)> = HashMap::new();

    struct RecentSession {
        date: DateTime<Utc>,
        project: String,
        session_id: String,
        model: Option<String>,
        message_count: usize,
    }
    let mut most_recent: Option<RecentSession> = None;

    for (project_raw, path) in &files {
        let stats = match parse_session(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !filter.matches("claude", &stats, false) {
            continue;
        }

        total_sessions += 1;
        let session_cost = stats.cost_usd();
        total_cost += session_cost;
        total_usage.add(&stats.usage);
        cache_write_coverage.add(stats.cache_write_coverage);
        thinking_block_count += stats.thinking_block_count;
        total_turn_duration_ms += stats
            .turn_durations
            .iter()
            .map(|(dur, _)| *dur)
            .sum::<u64>();
        total_turn_count += stats.turn_durations.len() as u64;
        all_turn_durations.extend(stats.turn_durations.iter().map(|(dur, _)| *dur as i64));

        if let Some(dt) = stats.first_timestamp {
            let active_dt = stats.last_timestamp.unwrap_or(dt);
            let active_ms = active_dt.timestamp_millis();
            if active_ms >= today_start_ms {
                sessions_today += 1;
            }
            if active_ms >= week_start_ms {
                sessions_this_week += 1;
                week_cost += session_cost;
            }

            let is_newer = most_recent
                .as_ref()
                .map(|r| active_dt > r.date)
                .unwrap_or(true);
            if is_newer {
                most_recent = Some(RecentSession {
                    date: active_dt,
                    project: display_project_name(&decode_project_name(project_raw)),
                    session_id: stats.session_id.unwrap_or_default(),
                    model: stats.model.clone(),
                    message_count: stats.message_count,
                });
            }
        }

        let proj = display_project_name(&decode_project_name(project_raw));
        *project_counts.entry(proj).or_insert(0) += 1;

        for name in &stats.tool_names {
            let key = if canonical {
                canonical_tool_name(name).to_string()
            } else {
                name.clone()
            };
            *tool_counts.entry(key).or_insert(0) += 1;
        }
        for (reason, count) in &stats.stop_reason_counts {
            let key = if canonical {
                canonical_stop_reason(reason).to_string()
            } else {
                reason.clone()
            };
            *stop_reason_counts.entry(key).or_insert(0) += *count;
        }
        for (_, url, _, _) in &stats.pr_links {
            if !url.is_empty() {
                pr_urls.insert(url.clone());
            }
        }
        for file in &stats.file_paths_modified {
            files_modified.insert(file.clone());
        }
        let mut session_families = std::collections::BTreeSet::new();
        for (model, usage) in &stats.model_usage {
            let family = ModelPricing::name(Some(model)).to_string();
            session_families.insert(family.clone());
            let entry = model_distribution.entry(family).or_insert((0, 0.0));
            entry.1 += usage
                .usage
                .cost_with_fast_usage(Some(model), &usage.fast_usage);
        }
        if session_families.is_empty()
            && let Some(model) = &stats.model
        {
            let family = ModelPricing::name(Some(model)).to_string();
            session_families.insert(family.clone());
            let entry = model_distribution.entry(family).or_insert((0, 0.0));
            entry.1 += session_cost;
        }
        for family in session_families {
            let entry = model_distribution.entry(family).or_insert((0, 0.0));
            entry.0 += 1;
        }
    }

    let mut top_projects: Vec<(String, usize)> = project_counts.into_iter().collect();
    top_projects.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    top_projects.truncate(5);

    let mut top_tools: Vec<(String, u64)> = tool_counts.into_iter().collect();
    top_tools.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    top_tools.truncate(5);

    let mut top_stop_reasons: Vec<(String, u64)> = stop_reason_counts.into_iter().collect();
    top_stop_reasons.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    top_stop_reasons.truncate(5);

    let mut model_distribution: Vec<(String, u64, f64)> = model_distribution
        .into_iter()
        .map(|(model, (sessions, cost))| (model, sessions, cost))
        .collect();
    model_distribution.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    model_distribution.truncate(5);
    let avg_turn_duration_ms = if total_turn_count == 0 {
        None
    } else {
        Some(total_turn_duration_ms as f64 / total_turn_count as f64)
    };
    let median_turn_duration_ms = if all_turn_durations.is_empty() {
        None
    } else {
        all_turn_durations.sort_unstable();
        let n = all_turn_durations.len();
        if n.is_multiple_of(2) {
            Some((all_turn_durations[n / 2 - 1] as f64 + all_turn_durations[n / 2] as f64) / 2.0)
        } else {
            Some(all_turn_durations[n / 2] as f64)
        }
    };

    if json {
        let mut out = serde_json::json!({
            "total_sessions": total_sessions,
            "sessions_today": sessions_today,
            "sessions_this_week": sessions_this_week,
            "total_input_tokens": total_usage.input_tokens,
            "total_output_tokens": total_usage.output_tokens,
            "total_cache_creation_tokens": total_usage.cache_creation_tokens,
            "cache_write_coverage": cache_write_coverage,
            "total_cache_read_tokens": total_usage.cache_read_tokens,
            "total_tokens": total_usage.total_tokens(),
            "thinking_block_count": thinking_block_count,
            "avg_turn_duration_ms": avg_turn_duration_ms,
            "median_turn_duration_ms": median_turn_duration_ms,
            "pr_count": pr_urls.len(),
            "files_modified_count": files_modified.len(),
            "top_projects": top_projects.iter().map(|(p, c)| serde_json::json!({"project": p, "sessions": c})).collect::<Vec<_>>(),
            "top_tools": top_tools.iter().map(|(t, c)| serde_json::json!({"tool": t, "calls": c})).collect::<Vec<_>>(),
            "top_stop_reasons": top_stop_reasons.iter().map(|(reason, count)| serde_json::json!({"stop_reason": reason, "count": count})).collect::<Vec<_>>(),
            "model_distribution": model_distribution.iter().map(|(m, s, c)| serde_json::json!({"model": m, "sessions": s, "cost_usd": c})).collect::<Vec<_>>(),
            "most_recent": most_recent.as_ref().map(|r| serde_json::json!({
                "project": r.project,
                "session_id": r.session_id,
                "date": r.date.to_rfc3339(),
                "model": r.model,
                "message_count": r.message_count,
            })),
        });
        out.as_object_mut()
            .expect("json! macro produces a JSON object")
            .extend(plan.cost_fields(total_cost, week_cost));
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let render = SummaryRenderData {
        total_sessions: total_sessions as u64,
        sessions_today: sessions_today as u64,
        sessions_this_week: sessions_this_week as u64,
        total_cost,
        week_cost,
        input_tokens: total_usage.input_tokens,
        output_tokens: total_usage.output_tokens,
        cache_write_tokens: total_usage.cache_creation_tokens,
        cache_read_tokens: total_usage.cache_read_tokens,
        top_projects: top_projects
            .into_iter()
            .map(|(p, c)| (p, c as u64))
            .collect(),
        top_tools,
        top_stop_reasons,
        model_distribution,
        thinking_block_count,
        turn_p50_ms: median_turn_duration_ms.or(avg_turn_duration_ms),
        pr_count: pr_urls.len() as u64,
        files_modified_count: files_modified.len() as u64,
        most_recent: most_recent.map(|r| MostRecentRender {
            project: r.project,
            timestamp_ms: Some(r.date.timestamp_millis()),
            session_id: ui::fmt_short_id(Some(&r.session_id)),
            model: r.model,
            message_count: r.message_count as u64,
        }),
    };
    render_summary(&render, plan, canonical, filter);
    Ok(())
}
