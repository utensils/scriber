use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::providers::enabled_default;

pub fn run(project: Option<&str>, limit: usize, json: bool, filter: &ResolvedFilter) -> Result<()> {
    let providers: Vec<_> = enabled_default()?
        .into_iter()
        .filter(|p| filter.includes_provider(p.id()))
        .collect();
    let mut idx = crate::commands::open_fresh_index(&providers)?;
    idx.ensure_pr_links_fresh(&providers)?;

    let total_prs = idx.query_pr_links_count(project, filter)?;
    let rows = idx.query_pr_links(project, filter, limit)?;

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "host": r.host,
                    "provider": r.provider,
                    "project": r.project,
                    "session_id": r.session_id,
                    "pr_number": r.pr_number,
                    "pr_url": r.pr_url,
                    "pr_repository": r.pr_repository,
                    "timestamp": r.timestamp,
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
        ui::print_empty_filtered_with_index("PR links", project, None, filter, has_any);
        return Ok(());
    }

    let width = ui::term_width();
    let show_provider = ui::spans_providers(rows.iter().map(|r| r.provider.as_str()));
    let mut cols = Vec::new();
    if show_provider {
        cols.push(Col::fixed("Provider").priority(1));
    }
    cols.push(Col::flex_project("Project", 14));
    cols.push(Col::fixed_right("PR"));
    cols.push(Col::flex_project("Repository", 16));
    cols.push(Col::fixed("Date").priority(1));

    let mut table = SmartTable::new(cols);
    for r in &rows {
        let sid = ui::fmt_short_id(r.session_id.as_deref());
        let repo = if r.pr_repository.is_empty() {
            sid
        } else {
            r.pr_repository.clone()
        };
        let when = ui::fmt_rfc3339_compact(&r.timestamp, width);
        let mut cells = Vec::new();
        if show_provider {
            cells.push(SmartCell::provider(&r.provider));
        }
        cells.push(SmartCell::project(ui::display_project(&r.project)));
        cells.push(SmartCell::bold(ui::fmt_pr(r.pr_number)).with_href(&r.pr_url));
        cells.push(SmartCell::dim(&repo).with_href(&r.pr_url));
        cells.push(SmartCell::dim(when));
        table.add_row(cells);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_recent_count_footer(rows.len(), total_prs, "PRs");
    Ok(())
}
