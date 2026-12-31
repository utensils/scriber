use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::providers::enabled_default;

pub fn run(
    project: Option<&str>,
    path: Option<&str>,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = crate::commands::open_fresh_index(&providers)?;

    let total_files = idx.query_file_mods_count(project, path, filter)?;
    let rows = idx.query_file_mods(project, path, filter, limit)?;

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                let last_touched_at = r
                    .last_touched_timestamp_ms
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| d.to_rfc3339());
                serde_json::json!({
                    "file_path": r.file_path,
                    "modification_count": r.modification_count,
                    "distinct_session_count": r.distinct_session_count,
                    "last_touched_at": last_touched_at,
                    "top_project": r.top_project,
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
        ui::print_empty_filtered_with_index(
            "file modification data",
            project,
            path,
            filter,
            has_any,
        );
        return Ok(());
    }

    let mut table = SmartTable::new(vec![
        Col::flex_middle("File Path", 22),
        Col::fixed_right("Modifications"),
        Col::fixed_right("Sessions").priority(2),
        Col::fixed("Last Touched").priority(1),
        Col::flex_project("Top Project", 14)
            .max_width(30)
            .priority(1),
    ]);
    for r in &rows {
        let last_touched = r
            .last_touched_timestamp_ms
            .map(ui::fmt_date_local)
            .unwrap_or_else(|| "-".to_string());
        let top_proj = r
            .top_project
            .as_deref()
            .map(ui::display_project)
            .unwrap_or_else(|| "-".to_string());
        let display_file = shorten_file_for_project(&r.file_path, r.top_project.as_deref());
        table.add_row(vec![
            SmartCell::project(display_file),
            SmartCell::count(r.modification_count as u64),
            SmartCell::count(r.distinct_session_count as u64),
            SmartCell::dim(last_touched),
            SmartCell::dim(top_proj),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_top_count_footer(rows.len(), total_files, "files");
    Ok(())
}

/// Trim a redundant leading project root from absolute file paths so sibling
/// files like `eval-w4/src/main/resources/application.yaml` vs
/// `eval/src/main/resources/application.yaml` remain immediately distinct.
pub(crate) fn shorten_file_for_project(file_path: &str, top_project: Option<&str>) -> String {
    if let Some(proj) = top_project {
        let proj_trimmed = proj.trim_end_matches('/');
        if let Some(rest) = file_path.strip_prefix(proj_trimmed)
            && let Some(rel) = rest.strip_prefix('/')
            && !rel.is_empty()
        {
            if let Some(leaf) = proj_trimmed.rsplit('/').next()
                && !leaf.is_empty()
            {
                return format!("{leaf}/{rel}");
            }
            return rel.to_string();
        }
    }
    ui::shorten_home(file_path)
}
