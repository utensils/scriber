use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::providers::enabled_default;

pub fn run(weekly: bool, limit: usize, json: bool, filter: &ResolvedFilter) -> Result<()> {
    let providers = enabled_default()?;
    let mut idx = crate::commands::open_fresh_index(&providers)?;
    idx.ensure_pr_links_fresh(&providers)?;
    let mut rows = idx.query_timeline(filter, weekly, usize::MAX)?;
    let total_buckets = rows.len();
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "bucket": r.bucket,
                    "sessions": r.session_count,
                    "cost_usd": r.cost_usd,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "tool_calls": r.tool_calls,
                    "pr_count": r.pr_count,
                    "avg_turn_duration_ms": r.avg_turn_duration_ms,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("timeline data", None, None, filter);
        return Ok(());
    }

    let max_cost = rows.iter().map(|r| r.cost_usd).fold(0.0f64, f64::max);
    let show_bars = !ui::is_piped();
    let mut cols = vec![
        Col::fixed(if weekly { "Week" } else { "Day" }),
        Col::fixed_right("Sessions"),
        Col::fixed_right("Cost"),
    ];
    if show_bars {
        cols.push(Col::fixed("").priority(2));
    }
    cols.extend([
        Col::fixed_right("Tokens"),
        Col::fixed_right("Tools").priority(1),
        Col::fixed_right("PRs").priority(1),
        Col::fixed_right("Avg Turn").priority(2),
    ]);
    let mut table = SmartTable::new(cols);
    for r in &rows {
        let total_tokens =
            r.input_tokens + r.output_tokens + r.cache_creation_tokens + r.cache_read_tokens;
        let avg_turn = r
            .avg_turn_duration_ms
            .map(|ms| SmartCell::plain(ui::fmt_duration(ms.round() as u64)))
            .unwrap_or_else(|| SmartCell::dim("-"));
        let mut cells = vec![
            SmartCell::dim(&r.bucket),
            SmartCell::count(r.session_count as u64),
            SmartCell::cost(r.cost_usd),
        ];
        if show_bars {
            cells.push(SmartCell::pre_styled(
                ui::proportion_bar(r.cost_usd, max_cost, 10),
                10,
            ));
        }
        cells.extend([
            SmartCell::tokens(total_tokens as u64),
            SmartCell::count(r.tool_calls as u64),
            SmartCell::count(r.pr_count as u64),
            avg_turn,
        ]);
        table.add_row(cells);
    }
    println!("{table}");
    ui::print_recent_count_footer(
        rows.len(),
        total_buckets,
        if weekly { "weeks" } else { "days" },
    );
    Ok(())
}
