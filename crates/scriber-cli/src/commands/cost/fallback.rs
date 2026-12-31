use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::parser::{SessionStats, parse_session};
use scriber::store::{SessionStore, decode_project_name, display_project_name};
use scriber::types::{ModelPricing, TokenUsage};

pub(super) fn run_from_files(
    project: Option<&str>,
    per_session: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let files = store.all_session_files(project)?;
    if per_session {
        run_per_session(files, limit, json, filter)
    } else {
        run_by_project(files, limit, json, filter)
    }
}

pub(super) struct ProjectCost {
    raw_key: String,
    project: String,
    usage: TokenUsage,
    cache_write_coverage: scriber::types::CacheWriteCoverage,
    session_count: usize,
    total_cost: f64,
    models: Vec<String>,
}

pub(super) fn run_by_project(
    files: Vec<(String, PathBuf)>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let mut projects: HashMap<String, ProjectCost> = HashMap::new();

    for (project_raw, path) in &files {
        let stats = match parse_session(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        let display = display_project_name(&decode_project_name(project_raw));
        let entry = projects
            .entry(project_raw.clone())
            .or_insert_with(|| ProjectCost {
                raw_key: project_raw.clone(),
                project: display,
                usage: TokenUsage::default(),
                cache_write_coverage: Default::default(),
                session_count: 0,
                total_cost: 0.0,
                models: Vec::new(),
            });
        entry.total_cost += stats.cost_usd();
        entry.usage.add(&stats.usage);
        entry.cache_write_coverage.add(stats.cache_write_coverage);
        entry.session_count += 1;
        for family in session_model_families(&stats) {
            if !entry.models.contains(&family) {
                entry.models.push(family);
            }
        }
    }

    let mut rows: Vec<ProjectCost> = projects.into_values().collect();
    rows.sort_by(|a, b| {
        b.total_cost
            .total_cmp(&a.total_cost)
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.raw_key.cmp(&b.raw_key))
    });

    let project_count = rows.len();
    let mut grand_cost = 0.0f64;
    let mut grand_usage = TokenUsage::default();
    let mut grand_sessions = 0usize;
    for r in &rows {
        grand_cost += r.total_cost;
        grand_usage.add(&r.usage);
        grand_sessions += r.session_count;
    }

    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "project": r.project,
                    "sessions": r.session_count,
                    "input_tokens": r.usage.input_tokens,
                    "output_tokens": r.usage.output_tokens,
                    "cache_creation_tokens": r.usage.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.usage.cache_read_tokens,
                    "avg_cost_per_session_usd": if r.session_count == 0 {
                        0.0
                    } else {
                        r.total_cost / r.session_count as f64
                    },
                    "cost_usd": r.total_cost,
                    "models": r.models,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty(
            "project cost data",
            Some("Try broadening --since or removing --project filters."),
        );
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_middle("Project", 16),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Input"),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read").priority(1),
        Col::flex_list("Models", 14).max_width(26).priority(3),
        Col::fixed_right("Cost"),
    ]);

    for r in &rows {
        table.add_row(vec![
            SmartCell::project(ui::display_project(&r.project)),
            SmartCell::count(r.session_count as u64),
            SmartCell::tokens(r.usage.input_tokens),
            SmartCell::tokens(r.usage.output_tokens),
            SmartCell::tokens(r.usage.cache_creation_tokens),
            SmartCell::tokens(r.usage.cache_read_tokens),
            SmartCell::model_list(r.models.clone()),
            SmartCell::cost(r.total_cost),
        ]);
    }
    table.set_total_row(vec![
        SmartCell::bold("TOTAL"),
        SmartCell::bold(ui::fmt_count(grand_sessions as u64)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.input_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.output_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.cache_creation_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.cache_read_tokens)),
        SmartCell::plain(""),
        SmartCell::bold(ui::fmt_cost(grand_cost)),
    ]);

    println!("{table}");
    ui::print_truncation_note(rows.len(), project_count, "projects");
    Ok(())
}

pub(super) fn run_per_session(
    files: Vec<(String, PathBuf)>,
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
        if stats.usage.total_tokens() == 0 {
            continue;
        }
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        let cost = stats.cost_usd();
        rows.push((
            display_project_name(&decode_project_name(project_raw)),
            stats,
            cost,
        ));
    }
    rows.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.session_id.cmp(&b.1.session_id))
    });

    let session_count = rows.len();
    let mut grand_cost = 0.0f64;
    let mut grand_usage = TokenUsage::default();
    for (_, stats, cost) in &rows {
        grand_cost += cost;
        grand_usage.add(&stats.usage);
    }

    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|(project, stats, cost)| {
                serde_json::json!({
                    "provider": "claude",
                    "project": project,
                    "session_id": stats.session_id,
                    "date": stats.first_timestamp.map(|d| d.to_rfc3339()),
                    "model": single_model(&stats.model_names()),
                    "models": stats.model_names(),
                    "input_tokens": stats.usage.input_tokens,
                    "output_tokens": stats.usage.output_tokens,
                    "cache_creation_tokens": stats.usage.cache_creation_tokens,
                    "cache_write_coverage": stats.cache_write_coverage,
                    "cache_read_tokens": stats.usage.cache_read_tokens,
                    "cost_usd": cost,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty(
            "session cost data",
            Some("Try broadening --since or removing --project filters."),
        );
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_middle("Project", 14),
        Col::fixed("Session"),
        Col::fixed("Date").priority(1),
        Col::flex_end("Model", 6).max_width(14).priority(2),
        Col::fixed_right("Input").priority(2),
        Col::fixed_right("Output").priority(2),
        Col::fixed_right("C.Write").priority(3),
        Col::fixed_right("C.Read").priority(1),
        Col::fixed_right("Cost"),
    ]);

    for (project, stats, cost) in &rows {
        let sid = ui::fmt_short_id(stats.session_id.as_deref());
        let date = stats
            .first_timestamp
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "-".to_string());
        let model = display_models(&stats.model_names());
        table.add_row(vec![
            SmartCell::project(ui::display_project(project)),
            SmartCell::dim(sid),
            SmartCell::dim(date),
            SmartCell::model(model),
            SmartCell::tokens(stats.usage.input_tokens),
            SmartCell::tokens(stats.usage.output_tokens),
            SmartCell::tokens(stats.usage.cache_creation_tokens),
            SmartCell::tokens(stats.usage.cache_read_tokens),
            SmartCell::cost(*cost),
        ]);
    }
    table.set_total_row(vec![
        SmartCell::bold("TOTAL"),
        SmartCell::plain(""),
        SmartCell::plain(""),
        SmartCell::plain(""),
        SmartCell::bold(ui::fmt_tokens(grand_usage.input_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.output_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.cache_creation_tokens)),
        SmartCell::bold(ui::fmt_tokens(grand_usage.cache_read_tokens)),
        SmartCell::bold(ui::fmt_cost(grand_cost)),
    ]);
    println!("{table}");
    ui::print_truncation_note(rows.len(), session_count, "sessions");
    Ok(())
}

pub(super) fn session_model_families(stats: &SessionStats) -> Vec<String> {
    let mut families = Vec::new();
    for model in stats.model_names() {
        let family = ModelPricing::name(Some(&model)).to_string();
        if !families.contains(&family) {
            families.push(family);
        }
    }
    if families.is_empty()
        && let Some(model) = &stats.model
    {
        families.push(ModelPricing::name(Some(model)).to_string());
    }
    families
}

pub(super) fn unique_model_families(models: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for m in models {
        let fam = ModelPricing::name(Some(m)).to_string();
        if !out.contains(&fam) {
            out.push(fam);
        }
    }
    out
}

pub(super) fn display_models(models: &[String]) -> String {
    match models {
        [] => "-".to_string(),
        [single] => ModelPricing::name(Some(single)).to_string(),
        _ => "Mixed".to_string(),
    }
}

pub(super) fn single_model(models: &[String]) -> Option<String> {
    match models {
        [single] => Some(single.clone()),
        _ => None,
    }
}
