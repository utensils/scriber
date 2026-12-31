use anyhow::{Result, bail};
use chrono::DateTime;
use clap::ValueEnum;

use crate::cli::ResolvedFilter;
use crate::commands::{budget, models, open_fresh_index, projects, timeline};
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::plan::Plan;
use scriber::providers::enabled_default;

mod fallback;

use fallback::{run_from_files, single_model, unique_model_families};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CostGroupBy {
    #[default]
    Project,
    Model,
    Provider,
    Host,
    Session,
    Day,
    Week,
}

pub struct CostOptions<'a> {
    pub project: Option<&'a str>,
    pub by: CostGroupBy,
    pub budget: Option<Option<f64>>,
    pub plan: Plan,
    pub limit: usize,
    pub json: bool,
    pub no_index: bool,
    pub filter: &'a ResolvedFilter,
}

pub fn run_grouped(opts: CostOptions<'_>) -> Result<()> {
    if let Some(budget_arg) = opts.budget {
        if opts.no_index {
            bail!("--budget requires the index; remove --no-index");
        }
        if opts.by != CostGroupBy::Project {
            bail!("--budget cannot be combined with --by");
        }
        let monthly = match budget_arg {
            Some(v) => v,
            None => scriber::config::source_config()?
                .monthly_budget_usd
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "--budget requires a USD amount (e.g. --budget 250) or monthly_budget_usd in config.json"
                    )
                })?,
        };
        return budget::run(monthly, opts.project, opts.json, opts.filter);
    }

    match opts.by {
        CostGroupBy::Model => {
            if opts.no_index {
                bail!("--by model requires the index; remove --no-index");
            }
            return models::run(opts.project, opts.limit, opts.json, opts.filter);
        }
        CostGroupBy::Provider => {
            if opts.no_index {
                bail!("--by provider requires the index; remove --no-index");
            }
            return run_by_provider(opts.project, opts.limit, opts.json, opts.filter);
        }
        CostGroupBy::Host => {
            if opts.no_index {
                bail!("--by host requires the index; remove --no-index");
            }
            return run_by_host(opts.project, opts.limit, opts.json, opts.filter);
        }
        CostGroupBy::Day => {
            if opts.no_index {
                bail!("--by day requires the index; remove --no-index");
            }
            if opts.project.is_some() {
                bail!("--project is not supported with --by day");
            }
            return timeline::run(false, opts.limit, opts.json, opts.filter);
        }
        CostGroupBy::Week => {
            if opts.no_index {
                bail!("--by week requires the index; remove --no-index");
            }
            if opts.project.is_some() {
                bail!("--project is not supported with --by week");
            }
            return timeline::run(true, opts.limit, opts.json, opts.filter);
        }
        CostGroupBy::Project | CostGroupBy::Session => {}
    }

    let per_session = opts.by == CostGroupBy::Session;
    run_with_plan(
        opts.project,
        per_session,
        opts.limit,
        opts.json,
        opts.no_index,
        opts.plan,
        opts.filter,
    )
}

fn run_with_plan(
    project: Option<&str>,
    per_session: bool,
    limit: usize,
    json: bool,
    no_index: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    if no_index {
        return run_from_files(project, per_session, limit, json, filter);
    }
    run_indexed(project, per_session, limit, json, plan, filter)
}

fn run_by_provider(
    project: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    let all_rows = idx.query_cost_by_provider(project, filter)?;
    let total_row_count = all_rows.len();
    let total_sessions: i64 = all_rows.iter().map(|r| r.session_count).sum();
    let total_in: i64 = all_rows.iter().map(|r| r.input_tokens).sum();
    let total_out: i64 = all_rows.iter().map(|r| r.output_tokens).sum();
    let total_cw: i64 = all_rows.iter().map(|r| r.cache_creation_tokens).sum();
    let total_cr: i64 = all_rows.iter().map(|r| r.cache_read_tokens).sum();
    let total_cost: f64 = all_rows.iter().map(|r| r.cost_usd).sum();
    let mut rows = all_rows;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "provider": r.provider,
                    "session_count": r.session_count,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "models": r.models,
                    "cost_usd": r.cost_usd,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("provider cost data", project, None, filter);
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::fixed("Provider"),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Input"),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read").priority(1),
        Col::flex_list("Models", 14).max_width(28).priority(2),
        Col::fixed_right("Cost"),
    ]);

    for r in &rows {
        table.add_row(vec![
            SmartCell::provider(&r.provider),
            SmartCell::count(r.session_count as u64),
            SmartCell::tokens(r.input_tokens as u64),
            SmartCell::tokens(r.output_tokens as u64),
            SmartCell::tokens(r.cache_creation_tokens as u64),
            SmartCell::tokens(r.cache_read_tokens as u64),
            SmartCell::model_list(r.models.clone()),
            SmartCell::cost(r.cost_usd),
        ]);
    }
    if total_row_count > 1 {
        table.set_total_row(vec![
            SmartCell::bold("TOTAL"),
            SmartCell::bold(ui::fmt_count(total_sessions as u64)),
            SmartCell::bold(ui::fmt_tokens(total_in as u64)),
            SmartCell::bold(ui::fmt_tokens(total_out as u64)),
            SmartCell::bold(ui::fmt_tokens(total_cw as u64)),
            SmartCell::bold(ui::fmt_tokens(total_cr as u64)),
            SmartCell::plain(""),
            SmartCell::cost_bold(total_cost),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_truncation_note(rows.len(), total_row_count, "providers");
    Ok(())
}

fn run_by_host(
    project: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    let all_rows = idx.query_cost_by_host(project, filter)?;
    let total_row_count = all_rows.len();
    let total_sessions: i64 = all_rows.iter().map(|r| r.session_count).sum();
    let total_in: i64 = all_rows.iter().map(|r| r.input_tokens).sum();
    let total_out: i64 = all_rows.iter().map(|r| r.output_tokens).sum();
    let total_cw: i64 = all_rows.iter().map(|r| r.cache_creation_tokens).sum();
    let total_cr: i64 = all_rows.iter().map(|r| r.cache_read_tokens).sum();
    let total_cost: f64 = all_rows.iter().map(|r| r.cost_usd).sum();
    let mut rows = all_rows;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "host": r.host,
                    "is_local": r.is_local,
                    "session_count": r.session_count,
                    "providers": r.providers,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "models": r.models,
                    "cost_usd": r.cost_usd,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("host cost data", project, None, filter);
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::fixed("Host"),
        Col::fixed_right("Sessions"),
        Col::flex_list("Providers", 15).max_width(34).priority(1),
        Col::fixed_right("Input").priority(1),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(3),
        Col::fixed_right("C.Read").priority(2),
        Col::fixed_right("Cost"),
    ]);

    for r in &rows {
        let label = if r.is_local {
            format!("{} (local)", r.host)
        } else {
            r.host.clone()
        };
        table.add_row(vec![
            SmartCell::host(label),
            SmartCell::count(r.session_count as u64),
            SmartCell::provider_list(r.providers.clone()),
            SmartCell::tokens(r.input_tokens as u64),
            SmartCell::tokens(r.output_tokens as u64),
            SmartCell::tokens(r.cache_creation_tokens as u64),
            SmartCell::tokens(r.cache_read_tokens as u64),
            SmartCell::cost(r.cost_usd),
        ]);
    }
    if total_row_count > 1 {
        table.set_total_row(vec![
            SmartCell::bold("TOTAL"),
            SmartCell::bold(ui::fmt_count(total_sessions as u64)),
            SmartCell::plain(""),
            SmartCell::bold(ui::fmt_tokens(total_in as u64)),
            SmartCell::bold(ui::fmt_tokens(total_out as u64)),
            SmartCell::bold(ui::fmt_tokens(total_cw as u64)),
            SmartCell::bold(ui::fmt_tokens(total_cr as u64)),
            SmartCell::cost_bold(total_cost),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_truncation_note(rows.len(), total_row_count, "hosts");
    Ok(())
}

fn run_indexed(
    project: Option<&str>,
    per_session: bool,
    limit: usize,
    json: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;

    if per_session {
        return run_indexed_per_session(&idx, project, limit, json, filter);
    }
    run_indexed_by_project(&idx, project, limit, json, plan, filter)
}

fn run_indexed_per_session(
    idx: &scriber::index::IndexStore,
    project: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let rows = idx.query_cost_per_session(project, filter, limit)?;

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                let date = r
                    .first_timestamp_ms
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| d.to_rfc3339());
                let model = single_model(&r.models);
                serde_json::json!({
                    "host": r.host,
                    "provider": r.provider,
                    "project": r.project,
                    "session_id": r.session_id,
                    "date": date,
                    "model": model,
                    "models": r.models,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "cost_usd": r.cost_usd,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("session cost data", project, None, filter);
        return Ok(());
    }

    let show_host = ui::spans_hosts(rows.iter().map(|r| r.host.as_str()));
    let show_provider = ui::spans_providers(rows.iter().map(|r| r.provider.as_str()));

    let mut cols = Vec::new();
    if show_host {
        cols.push(Col::fixed("Host").priority(2));
    }
    if show_provider {
        cols.push(Col::fixed("Provider").priority(1));
    }
    cols.push(Col::flex_project("Project", 14));
    cols.push(Col::fixed("Session"));
    cols.push(Col::fixed("Started").priority(1));
    cols.push(Col::flex_list("Model", 8).max_width(18).priority(2));
    cols.push(Col::fixed_right("Input").priority(1));
    cols.push(Col::fixed_right("Output"));
    cols.push(Col::fixed_right("C.Write").priority(3));
    cols.push(Col::fixed_right("C.Read").priority(2));
    cols.push(Col::fixed_right("Cost"));

    let mut table = SmartTable::new(cols);
    for r in &rows {
        let sid = idx.unique_short_session_id(r.session_id.as_deref());
        let date = r
            .first_timestamp_ms
            .map(ui::fmt_date_local)
            .unwrap_or_else(|| "-".to_string());
        let model_families = unique_model_families(&r.models);
        let mut cells = Vec::new();
        if show_host {
            cells.push(SmartCell::host(&r.host));
        }
        if show_provider {
            cells.push(SmartCell::provider(&r.provider));
        }
        cells.push(SmartCell::project(ui::display_project(&r.project)));
        cells.push(SmartCell::session_id(sid));
        cells.push(SmartCell::dim(date));
        cells.push(SmartCell::model_list(model_families));
        cells.push(SmartCell::tokens(r.input_tokens as u64));
        cells.push(SmartCell::tokens(r.output_tokens as u64));
        cells.push(SmartCell::tokens(r.cache_creation_tokens as u64));
        cells.push(SmartCell::tokens(r.cache_read_tokens as u64));
        cells.push(SmartCell::cost(r.cost_usd));
        table.add_row(cells);
    }
    let summary = idx.query_cost_summary(project, filter)?;
    let mut total_cells = Vec::new();
    if show_host {
        total_cells.push(SmartCell::plain(""));
    }
    if show_provider {
        total_cells.push(SmartCell::plain(""));
    }
    total_cells.push(SmartCell::bold("TOTAL"));
    total_cells.push(SmartCell::plain(""));
    total_cells.push(SmartCell::plain(""));
    total_cells.push(SmartCell::plain(""));
    total_cells.push(SmartCell::bold(ui::fmt_tokens(summary.input_tokens as u64)));
    total_cells.push(SmartCell::bold(ui::fmt_tokens(
        summary.output_tokens as u64,
    )));
    total_cells.push(SmartCell::bold(ui::fmt_tokens(
        summary.cache_creation_tokens as u64,
    )));
    total_cells.push(SmartCell::bold(ui::fmt_tokens(
        summary.cache_read_tokens as u64,
    )));
    total_cells.push(SmartCell::cost_bold(summary.cost_usd));
    table.set_total_row(total_cells);
    println!("{table}");
    table.print_hidden_hint();
    ui::print_truncation_note(
        rows.len(),
        summary.usage_session_count as usize,
        "priced sessions",
    );
    Ok(())
}

fn run_indexed_by_project(
    idx: &scriber::index::IndexStore,
    project: Option<&str>,
    limit: usize,
    json: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    if json {
        let rows = idx.query_cost_by_project(project, filter, limit)?;
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "project": r.project,
                    "sessions": r.session_count,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "avg_cost_per_session_usd": if r.session_count == 0 {
                        0.0
                    } else {
                        r.cost_usd / r.session_count as f64
                    },
                    "cost_usd": r.cost_usd,
                    "models": r.models,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    // Use the exact same canonical cross-host/worktree project rollup as
    // `scriber projects` so project names, session counts, model ordering, and
    // spend totals agree 100% across commands.
    let all_rolled = projects::rollup_projects(idx.query_projects(project, filter, usize::MAX)?);
    let total_project_count = all_rolled.len();
    let mut rows = all_rolled;
    rows.truncate(limit);

    if rows.is_empty() {
        ui::print_empty_filtered("project cost data", project, None, filter);
        return Ok(());
    }

    let summary = idx.query_cost_summary(project, filter)?;

    let mut table = SmartTable::new(vec![
        Col::flex_project("Project", 16),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Input").priority(2),
        Col::fixed_right("Output").priority(1),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read"),
        Col::flex_list("Models", 14).max_width(26).priority(3),
        Col::fixed_right("Cost"),
    ]);

    for r in &rows {
        table.add_row(vec![
            SmartCell::project(&r.display_name),
            SmartCell::count(r.session_count as u64),
            SmartCell::tokens(r.input_tokens as u64),
            SmartCell::tokens(r.output_tokens as u64),
            SmartCell::tokens(r.cache_creation_tokens as u64),
            SmartCell::tokens(r.cache_read_tokens as u64),
            SmartCell::model_list(r.models.clone()),
            SmartCell::cost(r.cost_usd),
        ]);
    }
    table.set_total_row(vec![
        SmartCell::bold("TOTAL"),
        SmartCell::bold(ui::fmt_count(summary.session_count as u64)),
        SmartCell::bold(ui::fmt_tokens(summary.input_tokens as u64)),
        SmartCell::bold(ui::fmt_tokens(summary.output_tokens as u64)),
        SmartCell::bold(ui::fmt_tokens(summary.cache_creation_tokens as u64)),
        SmartCell::bold(ui::fmt_tokens(summary.cache_read_tokens as u64)),
        SmartCell::plain(""),
        SmartCell::cost_bold(summary.cost_usd),
    ]);
    println!("{table}");
    table.print_hidden_hint();
    ui::print_truncation_note(rows.len(), total_project_count, "projects");
    print_flat_monthly_note(plan, filter, summary.cost_usd);
    Ok(())
}

fn print_flat_monthly_note(plan: Plan, filter: &ResolvedFilter, total_cost: f64) {
    let Plan::FlatMonthly { usd_per_month } = plan else {
        return;
    };
    if let Some(since_ms) = filter.since_ms {
        let until_ms = filter
            .until_ms
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        let span_days = ((until_ms - since_ms).max(86_400_000) as f64) / 86_400_000.0;
        let months = (span_days / 30.0).max(1.0);
        let period_fee = usd_per_month * months;
        let leverage = if period_fee > 0.0 {
            total_cost / period_fee
        } else {
            0.0
        };
        ui::print_advisory_note(&format!(
            "Plan: flat-monthly ({}/mo) · API-equivalent {} ({leverage:.1}× over {:.1} mo)",
            ui::fmt_cost(usd_per_month),
            ui::fmt_cost(total_cost),
            months,
        ));
    } else {
        ui::print_advisory_note(&format!(
            "Plan: flat-monthly ({}/mo) · all-time API-equivalent {} · pass --since mtd or --since 30d for monthly leverage.",
            ui::fmt_cost(usd_per_month),
            ui::fmt_cost(total_cost),
        ));
    }
}
