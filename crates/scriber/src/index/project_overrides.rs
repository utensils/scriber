//! Reversible application of `config.json` `projects` overrides and shared
//! canonical root seeding SQL.
//!
//! Each overridden row stores its true pre-override canonical root directly in
//! `sessions.base_project_name` (Schema v15, nullable). Because the original
//! root lives on the row itself:
//! - Deleted/rebuilt rows never leave stale IDs behind.
//! - Seeding (`SEED_CANONICAL_ROOTS_SQL`) always reads
//!   `COALESCE(base_project_name, project_name)` in a single O(N) pass so
//!   override targets never hijack `known_by_remote` or `known_by_basename`.
//! - Adding, retargeting, or removing overrides cleanly updates or restores
//!   every affected row without touching unrelated rows, worktree labels, or
//!   stored git remotes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::IndexStore;
use super::helpers::refresh_usage_primary;
use crate::project::{ProjectResolver, clean_path_str, extract_worktree_label, matches_override};

/// Single source of truth for seeding `ProjectResolver` from stored
/// non-worktree canonical roots. Reads `COALESCE(base_project_name, project_name)`
/// so override targets never pollute root seeding, aggregates in a single O(N)
/// pass via materialized CTEs (zero correlated subqueries), and requires a
/// strict majority (counting NULLs) before assigning a `repo_remote`.
pub(super) const SEED_CANONICAL_ROOTS_SQL: &str = r#"
WITH b AS MATERIALIZED (
    SELECT COALESCE(base_project_name, project_name) AS root,
           NULLIF(repo_remote, '') AS rem
    FROM sessions
    WHERE worktree_name IS NULL
      AND COALESCE(base_project_name, project_name) != ''
),
t AS MATERIALIZED (
    SELECT root, COUNT(*) AS n
    FROM b
    GROUP BY root
),
m AS MATERIALIZED (
    SELECT b.root, b.rem
    FROM b
    JOIN t ON t.root = b.root
    WHERE b.rem IS NOT NULL
    GROUP BY b.root, b.rem
    HAVING COUNT(*) * 2 > MAX(t.n)
)
SELECT t.root, m.rem
FROM t
LEFT JOIN m ON m.root = t.root
ORDER BY t.n DESC, LENGTH(t.root) ASC, t.root ASC
"#;

struct OverrideRow {
    id: i64,
    raw_cwd: String,
    cur_proj: String,
    cur_base: Option<String>,
    cur_wt: Option<String>,
}

struct V15BackfillRow {
    id: i64,
    host: String,
    raw_cwd: String,
    cur_proj: String,
    cur_wt: Option<String>,
    repo_remote: Option<String>,
    pr_repo: Option<String>,
}

/// Classification of active override targets for v14→v15 backfill and full
/// re-normalization seeding.
pub(super) struct OverrideTargetSeedInfo {
    /// Targets that are NOT genuine roots (excluded from seeding completely).
    pub(super) synthetic_targets: HashSet<String>,
    /// Genuine repo targets mapped to `(is_live_git, untainted_remote)`.
    /// Live `.git` targets are seeded before inferred off-disk targets.
    pub(super) real_target_remotes: HashMap<String, (bool, Option<String>)>,
}

pub(super) fn sorted_overrides(overrides: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut active_sorted: Vec<(String, String)> = overrides
        .iter()
        .map(|(k, v)| (clean_path_str(k), clean_path_str(v)))
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect();
    active_sorted.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    active_sorted
}

fn is_path_at_or_under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Clear a worktree label that was only synthesized from `extract_worktree_label(raw_cwd)`
/// while a project override was active, when restoring a row back to `project_name == raw_cwd`
/// (e.g. a real repo clone under `/worktrees/<repo>` or `/work/<id>/wt`).
pub(super) fn restore_worktree_name(
    cur_wt: &Option<String>,
    was_overridden: bool,
    clean_raw: &str,
    clean_base: &str,
) -> Option<String> {
    if was_overridden
        && clean_raw == clean_base
        && cur_wt.is_some()
        && *cur_wt == extract_worktree_label(clean_raw)
    {
        None
    } else {
        cur_wt.clone()
    }
}

/// Guard against overwriting an existing canonical `project_name` with a bare
/// raw-path fallback when no git root, remote match, worktree rule, or override
/// matched during backfill or re-normalization.
pub(super) fn is_raw_fallback_overwriting_stored(
    pre_override_root: &Option<String>,
    resolved_root: &str,
    clean_raw: &str,
    clean_proj: &str,
) -> bool {
    pre_override_root.is_none()
        && clean_path_str(resolved_root) == clean_raw
        && clean_proj != clean_raw
}

/// Classify override targets into purely synthetic targets vs genuine repo
/// targets, computing untainted remotes for genuine targets by ignoring any
/// row whose `raw_cwd` matches an active override pattern.
pub(super) fn analyze_override_targets(
    conn: &Connection,
    overrides: &BTreeMap<String, String>,
) -> Result<OverrideTargetSeedInfo> {
    let active_sorted = sorted_overrides(overrides);
    let all_targets: HashSet<String> = active_sorted.iter().map(|(_, v)| v.clone()).collect();
    if all_targets.is_empty() {
        return Ok(OverrideTargetSeedInfo {
            synthetic_targets: HashSet::new(),
            real_target_remotes: HashMap::new(),
        });
    }

    let mut live_git_remotes: HashMap<String, Option<String>> = HashMap::new();
    for target in &all_targets {
        if Path::new(target).join(".git").exists() {
            let mut git_probe = ProjectResolver::new(&BTreeMap::new());
            let res = git_probe.resolve(target, None);
            if res.worktree_name.is_none() && clean_path_str(&res.project_root) == *target {
                live_git_remotes.insert(target.clone(), res.repo_remote);
            }
        }
    }

    // Count only non-worktree rows belonging to `target` (`COALESCE(base_project_name, project_name) == target`)
    // whose `raw_cwd` is at/under `target` and is not redirected elsewhere by an active override
    // (treating `raw_cwd == target` as genuine even under self-covering globs like `/srv/app* -> /srv/app`).
    let mut total_counts: HashMap<String, usize> = HashMap::new();
    let mut remote_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    if live_git_remotes.len() < all_targets.len() {
        let mut stmt = conn.prepare(
            "SELECT raw_cwd, COALESCE(base_project_name, project_name), NULLIF(repo_remote, '')
             FROM sessions
             WHERE worktree_name IS NULL AND raw_cwd IS NOT NULL AND raw_cwd != ''",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (raw, proj, rem) in rows {
            let cleaned = clean_path_str(&raw);
            let clean_proj = clean_path_str(&proj);
            if live_git_remotes.contains_key(&clean_proj)
                || !all_targets.contains(&clean_proj)
                || !is_path_at_or_under(&cleaned, &clean_proj)
            {
                continue;
            }
            let redirected_by_override = cleaned != clean_proj
                && active_sorted
                    .iter()
                    .any(|(pat, _)| matches_override(&cleaned, pat));
            if redirected_by_override {
                continue;
            }
            *total_counts.entry(clean_proj.clone()).or_insert(0) += 1;
            if let Some(ref r) = rem {
                *remote_counts
                    .entry(clean_proj)
                    .or_default()
                    .entry(r.clone())
                    .or_insert(0) += 1;
            }
        }
    }

    let mut synthetic_targets = HashSet::new();
    let mut real_target_remotes = HashMap::new();
    for target in all_targets {
        if let Some(live_rem) = live_git_remotes.get(&target) {
            real_target_remotes.insert(target, (true, live_rem.clone()));
        } else if let Some(&n) = total_counts.get(&target)
            && n > 0
        {
            let maj = remote_counts
                .get(&target)
                .and_then(|m| m.iter().find(|(_, c)| **c * 2 > n).map(|(r, _)| r.clone()));
            real_target_remotes.insert(target, (false, maj));
        } else {
            synthetic_targets.insert(target);
        }
    }

    Ok(OverrideTargetSeedInfo {
        synthetic_targets,
        real_target_remotes,
    })
}

/// Seed both resolvers with untainted override-target info (live `.git` targets
/// first, then inferred off-disk targets) followed by `SEED_CANONICAL_ROOTS_SQL`
/// (skipping synthetic targets and never overwriting real targets' untainted
/// remotes with SQL rows polluted by v14 overrides).
pub(super) fn seed_resolvers_with_target_info(
    conn: &Connection,
    local_resolver: &mut ProjectResolver,
    remote_resolver: &mut ProjectResolver,
    info: &OverrideTargetSeedInfo,
) -> Result<()> {
    let mut real_sorted: Vec<(&String, bool, &Option<String>)> = info
        .real_target_remotes
        .iter()
        .map(|(k, (is_live, rem))| (k, *is_live, rem))
        .collect();
    real_sorted.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.len().cmp(&b.0.len()))
            .then_with(|| a.0.cmp(b.0))
    });
    for (target, _is_live, rem) in real_sorted {
        local_resolver.register_known_root(target, rem.as_deref());
        remote_resolver.register_known_root(target, rem.as_deref());
    }

    let mut stmt = conn.prepare(SEED_CANONICAL_ROOTS_SQL)?;
    let seeds = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (root, remote) in seeds {
        let clean_root = clean_path_str(&root);
        if info.synthetic_targets.contains(&clean_root)
            || info.real_target_remotes.contains_key(&clean_root)
        {
            continue;
        }
        local_resolver.register_known_root(&root, remote.as_deref());
        remote_resolver.register_known_root(&root, remote.as_deref());
    }
    Ok(())
}

impl IndexStore {
    /// One-time v14→v15 backfill for databases that already had `config.json`
    /// `projects` overrides applied before `sessions.base_project_name` existed.
    ///
    /// Re-resolves affected rows from `raw_cwd` while keeping genuine repo
    /// targets seeded with untainted remotes and never replacing stored
    /// canonical roots with a raw-path fallback. Leaves `project_overrides_fp`
    /// unstamped so `maybe_normalize_projects` immediately runs
    /// `reapply_project_overrides` on the same open for any remaining rows
    /// (such as deleted sibling worktrees with no remote).
    pub(super) fn backfill_v15_base_projects(&self) -> Result<()> {
        let overrides = match crate::config::source_config() {
            Ok(c) => c.projects,
            Err(_) => {
                self.conn.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('v15_base_backfill_pending', '1')",
                    [],
                )?;
                return Ok(());
            }
        };
        if overrides.is_empty() {
            self.conn.execute(
                "DELETE FROM meta WHERE key = 'v15_base_backfill_pending'",
                [],
            )?;
            return Ok(());
        }

        let active_sorted = sorted_overrides(&overrides);
        let all_targets: HashSet<String> = active_sorted.iter().map(|(_, v)| v.clone()).collect();
        let target_info = analyze_override_targets(&self.conn, &overrides)?;

        let mut local_resolver = ProjectResolver::new(&overrides);
        let mut remote_resolver = ProjectResolver::new_remote(&overrides);
        seed_resolvers_with_target_info(
            &self.conn,
            &mut local_resolver,
            &mut remote_resolver,
            &target_info,
        )?;

        let rows = self.load_v15_backfill_rows(&active_sorted)?;
        let tx = self.conn.unchecked_transaction()?;
        let mut upd = tx.prepare_cached(
            "UPDATE sessions
             SET project_name = ?1, base_project_name = ?2, worktree_name = ?3, repo_remote = ?4
             WHERE id = ?5",
        )?;
        let mut discovered_remotes: HashSet<String> = HashSet::new();
        let mut changed_any = false;

        for row in rows {
            let clean_raw = clean_path_str(&row.raw_cwd);
            let clean_proj = clean_path_str(&row.cur_proj);
            let matches_override_rule = active_sorted.iter().any(|(pat, _)| {
                matches_override(&clean_raw, pat) || matches_override(&clean_proj, pat)
            });
            let matches_remote = row
                .repo_remote
                .as_deref()
                .is_some_and(|rem| discovered_remotes.contains(rem));
            if !all_targets.contains(&clean_proj) && !matches_override_rule && !matches_remote {
                continue;
            }

            let hint = row.repo_remote.as_deref().or(row.pr_repo.as_deref());
            let resolved = if row.host.is_empty() {
                local_resolver.resolve(&row.raw_cwd, hint)
            } else {
                remote_resolver.resolve(&row.raw_cwd, hint)
            };
            if is_raw_fallback_overwriting_stored(
                &resolved.pre_override_root,
                &resolved.project_root,
                &clean_raw,
                &clean_proj,
            ) {
                continue;
            }

            let true_base = resolved
                .pre_override_root
                .as_deref()
                .unwrap_or(&resolved.project_root);
            if resolved.worktree_name.is_none() && !true_base.is_empty() {
                remote_resolver.register_known_root(true_base, resolved.repo_remote.as_deref());
            }
            if resolved.pre_override_root.is_some()
                && let Some(ref rem) = resolved.repo_remote
            {
                discovered_remotes.insert(rem.clone());
            }

            let next_proj = if resolved.project_root.is_empty() {
                row.cur_proj.clone()
            } else {
                resolved.project_root
            };
            let next_remote = row.repo_remote.clone().or(resolved.repo_remote);
            let next_wt = resolved.worktree_name.or_else(|| row.cur_wt.clone());
            if next_proj != row.cur_proj
                || resolved.pre_override_root.is_some()
                || next_wt != row.cur_wt
                || next_remote != row.repo_remote
            {
                upd.execute(params![
                    next_proj,
                    resolved.pre_override_root,
                    next_wt,
                    next_remote,
                    row.id,
                ])?;
                changed_any = true;
            }
        }
        drop(upd);

        if changed_any {
            refresh_usage_primary(&tx)?;
        }
        tx.execute(
            "DELETE FROM meta WHERE key = 'v15_base_backfill_pending'",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn load_v15_backfill_rows(
        &self,
        active_sorted: &[(String, String)],
    ) -> Result<Vec<V15BackfillRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.host, COALESCE(s.raw_cwd, s.project_name), s.project_name,
                    s.worktree_name, s.repo_remote,
                    (SELECT p.pr_repository FROM pr_links p
                     WHERE p.session_rowid = s.id AND p.pr_repository != '' LIMIT 1)
             FROM sessions s
             WHERE s.base_project_name IS NULL
             ORDER BY s.id ASC",
        )?;
        let mut rows = stmt
            .query_map([], |r| {
                Ok(V15BackfillRow {
                    id: r.get(0)?,
                    host: r.get(1)?,
                    raw_cwd: r.get(2)?,
                    cur_proj: r.get(3)?,
                    cur_wt: r.get(4)?,
                    repo_remote: r.get(5)?,
                    pr_repo: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // Order genuine non-worktree rows (at/under `project_name` AND either
        // `raw_cwd == project_name` or matching NO active override pattern)
        // first, then other non-worktree rows, then worktrees, so real repo
        // roots always claim their remote first.
        rows.sort_by_key(|row| {
            let clean_raw = clean_path_str(&row.raw_cwd);
            let clean_proj = clean_path_str(&row.cur_proj);
            let raw_matches_override = clean_raw != clean_proj
                && active_sorted
                    .iter()
                    .any(|(pat, _)| matches_override(&clean_raw, pat));
            let is_genuine_non_override =
                is_path_at_or_under(&clean_raw, &clean_proj) && !raw_matches_override;
            (row.cur_wt.is_some(), !is_genuine_non_override, row.id)
        });
        Ok(rows)
    }

    /// Reversibly update `sessions.project_name` and `sessions.base_project_name`
    /// whenever `config.json` `projects` overrides change:
    /// - Evaluates active overrides (longest prefix first) against each row's
    ///   `raw_cwd` and its true pre-override `base_project`
    ///   (`COALESCE(base_project_name, project_name)`).
    /// - Rows matching an active override store `(project_name = target,
    ///   base_project_name = base_project)`.
    /// - Rows no longer matching any override restore `(project_name = base_project,
    ///   base_project_name = NULL)` and clear any worktree label that was only
    ///   synthesized while the override was active.
    /// - Unchanged rows are never written, and `repo_remote` is never altered.
    pub(super) fn reapply_project_overrides(
        &self,
        overrides: &BTreeMap<String, String>,
        current_fp: &str,
    ) -> Result<()> {
        let active_sorted = sorted_overrides(overrides);

        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<OverrideRow> = {
            let mut stmt = tx.prepare(
                "SELECT id, COALESCE(raw_cwd, project_name), project_name, base_project_name, worktree_name
                 FROM sessions",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok(OverrideRow {
                    id: r.get(0)?,
                    raw_cwd: r.get(1)?,
                    cur_proj: r.get(2)?,
                    cur_base: r.get(3)?,
                    cur_wt: r.get(4)?,
                })
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut upd = tx.prepare_cached(
            "UPDATE sessions
             SET project_name = ?1, base_project_name = ?2, worktree_name = ?3
             WHERE id = ?4",
        )?;
        let mut changed_any = false;

        for OverrideRow {
            id,
            raw_cwd,
            cur_proj,
            cur_base,
            cur_wt,
        } in rows
        {
            let base_proj = cur_base.as_deref().unwrap_or(&cur_proj);
            let clean_raw = clean_path_str(&raw_cwd);
            let clean_base = clean_path_str(base_proj);
            let matched_target = active_sorted
                .iter()
                .find(|(pat, _)| {
                    matches_override(&clean_raw, pat) || matches_override(&clean_base, pat)
                })
                .map(|(_, target)| target.as_str());

            let (next_proj, next_base, next_wt) = match matched_target {
                Some(target) if target != base_proj => {
                    let wt = cur_wt
                        .clone()
                        .or_else(|| extract_worktree_label(&clean_raw));
                    (target.to_string(), Some(base_proj.to_string()), wt)
                }
                _ => (
                    base_proj.to_string(),
                    None,
                    restore_worktree_name(&cur_wt, cur_base.is_some(), &clean_raw, &clean_base),
                ),
            };

            if next_proj != cur_proj || next_base != cur_base || next_wt != cur_wt {
                upd.execute(params![next_proj, next_base, next_wt, id])?;
                changed_any = true;
            }
        }
        drop(upd);

        if changed_any {
            refresh_usage_primary(&tx)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('project_overrides_fp', ?1)",
            params![current_fp],
        )?;
        tx.commit()?;
        Ok(())
    }
}
