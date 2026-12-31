use std::collections::HashMap;

use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::{IndexStore, TurnStatsRow};
use scriber::providers::enabled_default;
use scriber::stats::percentile_sorted;

/// Compute canonical per-project turn duration statistics from raw turn rows
/// so cross-host checkouts merge BEFORE percentile computation (exact P50/P95,
/// never weighted averages of quantiles) and `stats --turns` agrees 100% with
/// `stats --activity` regardless of `-l`.
pub fn canonical_turn_stats(
    idx: &IndexStore,
    project: Option<&str>,
    filter: &ResolvedFilter,
) -> Result<Vec<TurnStatsRow>> {
    let raw = idx.query_turn_durations(project, filter)?;
    let mut by_name: HashMap<String, Vec<i64>> = HashMap::new();
    for (proj, dur) in raw {
        let name = ui::display_project(&proj);
        by_name.entry(name).or_default().push(dur);
    }
    let mut merged: Vec<TurnStatsRow> = by_name
        .into_iter()
        .map(|(project, mut durations)| {
            durations.sort_unstable();
            let n = durations.len() as i64;
            let avg = durations.iter().sum::<i64>() as f64 / n as f64;
            let p50 = percentile_sorted(&durations, 50);
            let p95 = percentile_sorted(&durations, 95);
            let max = *durations.last().unwrap_or(&0);
            TurnStatsRow {
                project,
                turn_count: n,
                avg_duration_ms: avg,
                p50_duration_ms: p50,
                p95_duration_ms: p95,
                max_duration_ms: max,
            }
        })
        .collect();
    merged.sort_by(|a, b| {
        b.p95_duration_ms
            .partial_cmp(&a.p95_duration_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.p50_duration_ms
                    .partial_cmp(&a.p50_duration_ms)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.avg_duration_ms
                    .partial_cmp(&a.avg_duration_ms)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.turn_count.cmp(&a.turn_count))
            .then_with(|| a.project.cmp(&b.project))
    });
    Ok(merged)
}

pub fn run(project: Option<&str>, limit: usize, json: bool, filter: &ResolvedFilter) -> Result<()> {
    let providers = enabled_default()?;
    let idx = crate::commands::open_fresh_index(&providers)?;

    let all_rows = canonical_turn_stats(&idx, project, filter)?;
    let total_projects = all_rows.len();
    let mut rows = all_rows;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "project": r.project,
                    "turn_count": r.turn_count,
                    "avg_duration_ms": r.avg_duration_ms,
                    "p50_duration_ms": r.p50_duration_ms,
                    "p95_duration_ms": r.p95_duration_ms,
                    "max_duration_ms": r.max_duration_ms,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        let has_any = idx
            .query_sessions_count(None, None, &ResolvedFilter::default())
            .unwrap_or(0)
            > 0;
        ui::print_empty_filtered_with_index("turn timing data", project, None, filter, has_any);
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_project("Project", 16),
        Col::fixed_right("Turns"),
        Col::fixed_right("Avg"),
        Col::fixed_right("P50").priority(1),
        Col::fixed_right("P95"),
        Col::fixed_right("Max").priority(1),
    ]);
    for r in &rows {
        table.add_row(vec![
            SmartCell::project(&r.project),
            SmartCell::count(r.turn_count as u64),
            SmartCell::plain(ui::fmt_duration(r.avg_duration_ms.round() as u64)),
            SmartCell::dim(ui::fmt_duration(r.p50_duration_ms.round() as u64)),
            SmartCell::plain(ui::fmt_duration(r.p95_duration_ms.round() as u64)),
            SmartCell::dim(ui::fmt_duration(r.max_duration_ms as u64)),
        ]);
    }
    println!("{table}");
    if total_projects > rows.len() {
        ui::print_advisory_note(&format!(
            "Showing top {} of {} projects (by P95) · pass -l {} for more.",
            ui::fmt_count(rows.len() as u64),
            ui::fmt_count(total_projects as u64),
            rows.len().saturating_mul(2).max(20),
        ));
    }
    Ok(())
}
