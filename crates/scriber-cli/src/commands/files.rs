use std::collections::HashMap;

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
    let prepared = prepare_display_rows(&rows);

    for row in prepared {
        table.add_row(vec![
            SmartCell::project(row.display_file),
            SmartCell::count(row.mod_count as u64),
            SmartCell::count(row.sess_count as u64),
            SmartCell::dim(row.last_touched),
            SmartCell::dim(row.top_proj),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    ui::print_top_count_footer(rows.len(), total_files, "files");
    Ok(())
}

pub(crate) struct PreparedFileRow<'a> {
    pub(crate) display_file: String,
    pub(crate) top_proj: String,
    pub(crate) raw_proj: Option<&'a str>,
    pub(crate) mod_count: i64,
    pub(crate) sess_count: i64,
    pub(crate) last_touched: String,
}

pub(crate) fn prepare_display_rows(
    rows: &[scriber::index::FileModRow],
) -> Vec<PreparedFileRow<'_>> {
    let mut prepared: Vec<PreparedFileRow<'_>> = rows
        .iter()
        .map(|r| {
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
            PreparedFileRow {
                display_file,
                top_proj,
                raw_proj: r.top_project.as_deref(),
                mod_count: r.modification_count,
                sess_count: r.distinct_session_count,
                last_touched,
            }
        })
        .collect();
    disambiguate_colliding_files(&mut prepared);
    prepared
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

/// When two or more rows render to the exact same `(display_file, top_proj)`
/// pair (e.g., repo-relative `src/main/resources/application.yaml` across
/// distinct sibling checkouts `.../template/eval`, `.../template/eval-w2`, or
/// nested `.../svc-a/eval` vs `.../svc-b/eval`), prefix `display_file` with as
/// many trailing segments from `raw_proj` as needed (up to 4) until the rows
/// become distinguishable.
fn disambiguate_colliding_files(rows: &mut [PreparedFileRow<'_>]) {
    let base_display: Vec<String> = rows.iter().map(|r| r.display_file.clone()).collect();
    for depth in 1..=4 {
        let mut counts: HashMap<(String, String), usize> = HashMap::new();
        for row in rows.iter() {
            *counts
                .entry((row.display_file.clone(), row.top_proj.clone()))
                .or_insert(0) += 1;
        }
        let mut any_collision = false;
        for (idx, row) in rows.iter_mut().enumerate() {
            if counts
                .get(&(row.display_file.clone(), row.top_proj.clone()))
                .copied()
                .unwrap_or(0)
                <= 1
            {
                continue;
            }
            any_collision = true;
            let base = &base_display[idx];
            // Never prepend a project folder onto absolute or home-rooted paths
            // (`/etc/hosts`, `~/.zshrc`) that live outside the repository.
            if base.starts_with('/') || base.starts_with("~/") {
                continue;
            }
            let Some(raw) = row.raw_proj.map(|p| p.trim_end_matches('/')) else {
                continue;
            };
            let segs: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
            if segs.len() < depth {
                continue;
            }
            let prefix = segs[segs.len() - depth..].join("/");
            let leaf = segs[segs.len() - 1];
            let candidate = if base.starts_with(&format!("{prefix}/")) {
                base.clone()
            } else if let Some(rest) = base.strip_prefix(&format!("{leaf}/")) {
                format!("{prefix}/{rest}")
            } else {
                format!("{prefix}/{base}")
            };
            row.display_file = candidate;
        }
        if !any_collision {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disambiguate_colliding_files_prefixes_leaf_only_on_collisions() {
        let mut rows = vec![
            PreparedFileRow {
                display_file: "src/main/resources/application.yaml".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval-w4"),
                mod_count: 97,
                sess_count: 97,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "src/main/resources/application.yaml".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval"),
                mod_count: 89,
                sess_count: 89,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "CHANGELOG.md".to_string(),
                top_proj: "quantierra/nyc-real-estate".to_string(),
                raw_proj: Some("/Users/dev/Projects/quantierra/nyc-real-estate"),
                mod_count: 100,
                sess_count: 100,
                last_touched: "2026-09-22".to_string(),
            },
        ];
        disambiguate_colliding_files(&mut rows);
        assert_eq!(
            rows[0].display_file,
            "eval-w4/src/main/resources/application.yaml"
        );
        assert_eq!(
            rows[1].display_file,
            "eval/src/main/resources/application.yaml"
        );
        assert_eq!(rows[2].display_file, "CHANGELOG.md");
    }

    #[test]
    fn disambiguate_colliding_files_walks_up_when_leaf_folders_also_collide() {
        let mut rows = vec![
            PreparedFileRow {
                display_file: "src/main/resources/application.yaml".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/svc-a/eval"),
                mod_count: 20,
                sess_count: 10,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "src/main/resources/application.yaml".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/svc-b/eval"),
                mod_count: 15,
                sess_count: 8,
                last_touched: "2026-06-25".to_string(),
            },
        ];
        disambiguate_colliding_files(&mut rows);
        assert_eq!(
            rows[0].display_file,
            "svc-a/eval/src/main/resources/application.yaml"
        );
        assert_eq!(
            rows[1].display_file,
            "svc-b/eval/src/main/resources/application.yaml"
        );
    }

    #[test]
    fn disambiguate_colliding_files_handles_path_already_prefixed_with_leaf() {
        let mut rows = vec![
            PreparedFileRow {
                display_file: "myapp/settings.py".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/svc-a/myapp"),
                mod_count: 10,
                sess_count: 5,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "myapp/settings.py".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/svc-b/myapp"),
                mod_count: 8,
                sess_count: 4,
                last_touched: "2026-06-25".to_string(),
            },
        ];
        disambiguate_colliding_files(&mut rows);
        assert_eq!(rows[0].display_file, "svc-a/myapp/settings.py");
        assert_eq!(rows[1].display_file, "svc-b/myapp/settings.py");
    }

    #[test]
    fn disambiguate_colliding_files_does_not_prefix_absolute_or_home_paths() {
        let mut rows = vec![
            PreparedFileRow {
                display_file: "/etc/hosts".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval-a"),
                mod_count: 5,
                sess_count: 2,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "/etc/hosts".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval-b"),
                mod_count: 3,
                sess_count: 1,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "~/.zshrc".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval-a"),
                mod_count: 4,
                sess_count: 2,
                last_touched: "2026-06-25".to_string(),
            },
            PreparedFileRow {
                display_file: "~/.zshrc".to_string(),
                top_proj: "AA/template".to_string(),
                raw_proj: Some("/Users/dev/Projects/AA/template/eval-b"),
                mod_count: 2,
                sess_count: 1,
                last_touched: "2026-06-25".to_string(),
            },
        ];
        disambiguate_colliding_files(&mut rows);
        assert_eq!(rows[0].display_file, "/etc/hosts");
        assert_eq!(rows[1].display_file, "/etc/hosts");
        assert_eq!(rows[2].display_file, "~/.zshrc");
        assert_eq!(rows[3].display_file, "~/.zshrc");
    }
}
