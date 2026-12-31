use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::providers::enabled_default;
use scriber::types::ModelPricing;

pub fn run(project: Option<&str>, limit: usize, json: bool, filter: &ResolvedFilter) -> Result<()> {
    let providers = enabled_default()?;
    let idx = crate::commands::open_fresh_index(&providers)?;

    let all_rows = idx.query_model_usage(project, filter)?;
    let total_model_count = all_rows.len();

    let mut rows = all_rows;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "model": r.model,
                    "model_family": ModelPricing::name(Some(&r.model)),
                    "session_count": r.session_count,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "avg_cost_per_session_usd": r.avg_cost_per_session_usd,
                    "avg_tokens_per_session": r.avg_tokens_per_session,
                    "service_tiers": r.service_tiers,
                    "inference_geos": r.inference_geos,
                    "avg_speed": r.avg_speed,
                    "total_iterations": r.total_iterations,
                    "cost_usd": r.cost_usd,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("model usage data", project, None, filter);
        return Ok(());
    }

    // Use the exact canonical cost summary for TOTAL so distinct sessions and
    // spend agree identically with `cost`, `cost --by provider`, and `cost --by host`.
    let summary = idx.query_cost_summary(project, filter)?;

    let mut table = SmartTable::new(vec![
        Col::flex_end("Model", 16).max_width(24),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Input"),
        Col::fixed_right("Output"),
        Col::fixed_right("C.Write").priority(1),
        Col::fixed_right("C.Read").priority(1),
        Col::fixed_right("Avg/Sess").priority(2),
        Col::fixed_right("Avg Tok").priority(3),
        Col::fixed_right("Cost"),
    ]);

    for r in &rows {
        let family = ModelPricing::name(Some(&r.model));
        let display = ui::fmt_model_with_family(family, &r.model);
        table.add_row(vec![
            SmartCell::model(display),
            SmartCell::count(r.session_count as u64),
            SmartCell::tokens(r.input_tokens as u64),
            SmartCell::tokens(r.output_tokens as u64),
            SmartCell::tokens(r.cache_creation_tokens as u64),
            SmartCell::tokens(r.cache_read_tokens as u64),
            SmartCell::plain(ui::fmt_cost(r.avg_cost_per_session_usd)),
            SmartCell::tokens(r.avg_tokens_per_session.round() as u64),
            SmartCell::cost(r.cost_usd),
        ]);
    }
    if total_model_count > 1 {
        table.set_total_row(vec![
            SmartCell::bold("TOTAL"),
            SmartCell::bold(ui::fmt_count(summary.session_count as u64)),
            SmartCell::bold(ui::fmt_tokens(summary.input_tokens as u64)),
            SmartCell::bold(ui::fmt_tokens(summary.output_tokens as u64)),
            SmartCell::bold(ui::fmt_tokens(summary.cache_creation_tokens as u64)),
            SmartCell::bold(ui::fmt_tokens(summary.cache_read_tokens as u64)),
            SmartCell::plain(""),
            SmartCell::plain(""),
            SmartCell::cost_bold(summary.cost_usd),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_truncation_note(rows.len(), total_model_count, "models");
    Ok(())
}
