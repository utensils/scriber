use std::collections::HashMap;

use anyhow::Result;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::{IndexStore, TurnStatsRow};
use scriber::providers::enabled_default;
use scriber::stats::percentile_sorted;

/// Compute canonical per-project turn duration statistics from raw turn rows
/// so cross-host checkouts and worktrees merge via canonical `owner/repo`
/// identity BEFORE percentile computation (exact P50/P95, never weighted
/// averages of quantiles) and `stats --turns` agrees with `projects` and
/// `stats --activity` regardless of `-l`.
pub fn canonical_turn_stats(
    idx: &IndexStore,
    project: Option<&str>,
    filter: &ResolvedFilter,
) -> Result<Vec<TurnStatsRow>> {
    let raw = idx.query_turn_durations_with_remote(project, filter)?;

    // Pass 1: build the basename -> canonical `owner/repo` ambiguity table
    // across ALL indexed projects (not just those with turns) so an
    // unattributed worktree for an ambiguous repo basename (`acme/app` vs
    // `other/app`) never merges into the wrong repository.
    let mut basename_to_canonical: HashMap<String, Option<String>> = HashMap::new();
    let mut observe_key = |proj: &str, remote: Option<&str>| {
        let key = ui::canonical_repo_key(proj, remote);
        if key.starts_with("basename:") {
            return;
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
    };
    if let Ok(all_projects) = idx.query_projects(None, &ResolvedFilter::default(), usize::MAX) {
        for p in &all_projects {
            observe_key(&p.project, p.repo_remote.as_deref());
        }
    }
    for (proj, remote, _) in &raw {
        observe_key(proj, remote.as_deref());
    }

    let mut by_key: HashMap<String, (String, Vec<i64>)> = HashMap::new();
    for (proj, remote, dur) in raw {
        let raw_key = ui::canonical_repo_key(&proj, remote.as_deref());
        let (group_key, is_extra_wt) = if let Some(base) = raw_key.strip_prefix("basename:") {
            if let Some(Some(canon)) = basename_to_canonical.get(base) {
                (canon.clone(), true)
            } else {
                (raw_key, true)
            }
        } else {
            (raw_key, false)
        };
        let nice_name = ui::smart_project(&proj, remote.as_deref());
        let slot = by_key
            .entry(group_key)
            .or_insert_with(|| (nice_name.clone(), Vec::new()));
        if !is_extra_wt && (slot.0.contains("(wt:") || slot.0.contains("/worktrees/")) {
            slot.0 = nice_name;
        }
        slot.1.push(dur);
    }

    let mut merged: Vec<TurnStatsRow> = by_key
        .into_values()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_turn_stats_rolls_up_worktrees_and_remotes_before_percentiles() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let _store = IndexStore::open_at(&db_path).unwrap();
        drop(_store);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for (id, proj, remote, dur) in [
            (
                1,
                "/Users/dev/Projects/jamesbrink/downrange",
                Some("github.com/jamesbrink/downrange"),
                1_000,
            ),
            (2, "/Users/dev/.codex/worktrees/ea4e/downrange", None, 3_000),
            (
                3,
                "/Users/dev/.gemini/antigravity/worktrees/downrange/west_coast",
                None,
                5_000,
            ),
        ] {
            conn.execute(
                "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk, repo_remote)
                 VALUES (?1, ?2, ?3, 10, 1000, ?4, 1000, 'codex', '', 1, ?5)",
                rusqlite::params![id, proj, format!("/tmp/t{id}.jsonl"), format!("t{id}"), remote],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp)
                 VALUES (?1, 1, ?2, '2026-12-31T00:00:00Z')",
                rusqlite::params![id, dur],
            )
            .unwrap();
        }
        drop(conn);

        let store = IndexStore::open_at(&db_path).unwrap();
        let rows = canonical_turn_stats(&store, None, &ResolvedFilter::default()).unwrap();
        assert_eq!(rows.len(), 1, "all worktrees must fold into one repo");
        assert_eq!(rows[0].project, "jamesbrink/downrange");
        assert_eq!(rows[0].turn_count, 3);
        assert_eq!(rows[0].p50_duration_ms, 3_000.0);
        assert_eq!(rows[0].max_duration_ms, 5_000);
    }

    #[test]
    fn canonical_turn_stats_does_not_merge_unrelated_repo_internal_worktrees() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let _store = IndexStore::open_at(&db_path).unwrap();
        drop(_store);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for (id, proj, dur) in [
            (
                1,
                "/Users/dev/Projects/acme/app/worktrees/feat/login",
                2_000,
            ),
            (
                2,
                "/Users/dev/Projects/other/svc/worktrees/feat/search",
                4_000,
            ),
        ] {
            conn.execute(
                "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk)
                 VALUES (?1, ?2, ?3, 10, 1000, ?4, 1000, 'codex', '', 1)",
                rusqlite::params![id, proj, format!("/tmp/u{id}.jsonl"), format!("u{id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp)
                 VALUES (?1, 1, ?2, '2026-12-31T00:00:00Z')",
                rusqlite::params![id, dur],
            )
            .unwrap();
        }
        drop(conn);

        let store = IndexStore::open_at(&db_path).unwrap();
        let rows = canonical_turn_stats(&store, None, &ResolvedFilter::default()).unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.project.as_str()).collect();
        assert_eq!(
            rows.len(),
            2,
            "unrelated repos must stay separate: {names:?}"
        );
        assert!(names.contains(&"acme/app"));
        assert!(names.contains(&"other/svc"));
    }

    #[test]
    fn canonical_turn_stats_checks_all_indexed_projects_for_basename_ambiguity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let _store = IndexStore::open_at(&db_path).unwrap();
        drop(_store);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        // `acme/app` has turns, `other/app` has 0 turns, and an unattributed
        // Codex worktree `.../worktrees/a1b2/app` has turns. Because `app` is
        // ambiguous across indexed projects, the worktree must NOT merge into
        // `acme/app`.
        for (id, proj, remote) in [
            (
                1,
                "/Users/dev/Projects/acme/app",
                Some("github.com/acme/app"),
            ),
            (
                2,
                "/Users/dev/Projects/other/app",
                Some("github.com/other/app"),
            ),
            (3, "/Users/dev/.codex/worktrees/a1b2/app", None),
        ] {
            conn.execute(
                "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk, repo_remote)
                 VALUES (?1, ?2, ?3, 10, 1000, ?4, 1000, 'codex', '', 1, ?5)",
                rusqlite::params![id, proj, format!("/tmp/amb{id}.jsonl"), format!("amb{id}"), remote],
            )
            .unwrap();
        }
        for (id, dur) in [(1, 1_000), (3, 9_000)] {
            conn.execute(
                "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp)
                 VALUES (?1, 1, ?2, '2026-12-31T00:00:00Z')",
                rusqlite::params![id, dur],
            )
            .unwrap();
        }
        drop(conn);

        let store = IndexStore::open_at(&db_path).unwrap();
        let rows = canonical_turn_stats(&store, None, &ResolvedFilter::default()).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "ambiguous worktree must not merge into acme/app"
        );
        let acme = rows.iter().find(|r| r.project == "acme/app").unwrap();
        assert_eq!(acme.turn_count, 1);
    }
}
