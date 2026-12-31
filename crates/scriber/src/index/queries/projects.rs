use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use rusqlite::params_from_iter;

use super::super::IndexStore;
use super::super::helpers::{opt_like, read_coverage};
use super::super::types::{ProjectSummaryRow, WorktreeSummaryRow};
use crate::filter::ResolvedFilter;
use crate::project::short_project_label;
use crate::types::{CacheWriteCoverage, ModelPricing};

impl IndexStore {
    /// Fast per-project session counts without joining `token_usage` or
    /// loading worktree detail (used by `stats` Top Projects rollup).
    pub fn query_project_session_counts(
        &self,
        filter: &ResolvedFilter,
    ) -> Result<Vec<(String, Option<String>, i64)>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.project_name,
                      MAX(s.repo_remote),
                      COUNT(DISTINCT s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)) AS cnt
               FROM sessions s
               WHERE s.superseded_by IS NULL{pred}
               GROUP BY s.project_name
               ORDER BY cnt DESC"#
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(pred_params), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Canonical projects overview rolling up all worktrees, subdirectories,
    /// and providers belonging to each base repository.
    pub fn query_projects(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<ProjectSummaryRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        // Single-table scan over `sessions` (zero `token_usage` join or CTE)
        // using trigger-maintained per-session token/cost rollup columns.
        let sql = format!(
            r#"SELECT s.project_name,
                      COALESCE(NULLIF(s.raw_cwd, ''), s.project_name) AS raw_cwd,
                      s.worktree_name,
                      s.repo_remote,
                      s.provider,
                      s.host,
                      s.provider || char(31) || s.project_name || char(31)
                      || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path) AS logical_key,
                      COALESCE(s.last_timestamp, s.first_timestamp) AS activity_ts,
                      CASE WHEN s.is_usage_primary = 1 THEN s.total_input_tokens ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.total_output_tokens ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_creation_tokens ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_read_tokens ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.total_cost_usd ELSE 0.0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.models_summary ELSE NULL END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.cw_reported ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.cw_unreported ELSE 0 END,
                      CASE WHEN s.is_usage_primary = 1 THEN s.cw_unknown ELSE 0 END
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND (? IS NULL OR s.project_name LIKE ? OR COALESCE(s.raw_cwd, '') LIKE ? OR COALESCE(s.repo_remote, '') LIKE ?){pred}"#
        );
        let mut binds = vec![fp.clone(), fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);

        struct WtAcc {
            raw_cwd: String,
            keys: HashSet<String>,
            cost_usd: f64,
            last_ts: Option<i64>,
        }
        struct ProjAcc {
            repo_remote: Option<String>,
            keys: HashSet<String>,
            provider_costs: HashMap<String, (f64, usize)>,
            hosts: BTreeSet<String>,
            model_costs: HashMap<String, f64>,
            worktrees: BTreeMap<String, WtAcc>,
            input_tokens: i64,
            output_tokens: i64,
            cache_creation_tokens: i64,
            cache_write_coverage: CacheWriteCoverage,
            cache_read_tokens: i64,
            cost_usd: f64,
            last_ts: Option<i64>,
        }

        let mut by_project: HashMap<String, ProjAcc> = HashMap::new();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |r| {
            let raw_host: String = r.get(5)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                self.resolve_display_host(raw_host),
                r.get::<_, String>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, f64>(12)?,
                r.get::<_, Option<String>>(13)?,
                read_coverage(r, 14)?,
            ))
        })?;
        for row in rows {
            let (
                project,
                raw_cwd,
                wt_name,
                repo_remote,
                provider,
                host,
                logical_key,
                activity_ts,
                inp,
                out,
                cw,
                cr,
                cost,
                models_raw,
                coverage,
            ) = row?;
            let acc = by_project.entry(project).or_insert_with(|| ProjAcc {
                repo_remote: None,
                keys: HashSet::new(),
                provider_costs: HashMap::new(),
                hosts: BTreeSet::new(),
                model_costs: HashMap::new(),
                worktrees: BTreeMap::new(),
                input_tokens: 0,
                output_tokens: 0,
                cache_creation_tokens: 0,
                cache_write_coverage: CacheWriteCoverage::default(),
                cache_read_tokens: 0,
                cost_usd: 0.0,
                last_ts: None,
            });
            if acc.repo_remote.is_none() && repo_remote.is_some() {
                acc.repo_remote = repo_remote;
            }
            acc.keys.insert(logical_key.clone());
            let p_slot = acc.provider_costs.entry(provider).or_insert((0.0, 0));
            p_slot.0 += cost;
            p_slot.1 += 1;
            acc.hosts.insert(host);
            if let Some(raw_models) = models_raw.as_deref() {
                for entry in raw_models.split('\x1f') {
                    if let Some((m, c_str)) = entry.split_once('\x1e') {
                        let fam = ModelPricing::name(Some(m)).to_string();
                        let c: f64 = c_str.parse().unwrap_or(0.0);
                        *acc.model_costs.entry(fam).or_insert(0.0) += c;
                    }
                }
            }
            acc.input_tokens += inp;
            acc.output_tokens += out;
            acc.cache_creation_tokens += cw;
            acc.cache_write_coverage.add(coverage);
            acc.cache_read_tokens += cr;
            acc.cost_usd += cost;
            if let Some(ts) = activity_ts {
                acc.last_ts = Some(acc.last_ts.map_or(ts, |prev| prev.max(ts)));
            }
            if let Some(wt) = wt_name.filter(|s| !s.is_empty()) {
                let w = acc.worktrees.entry(wt).or_insert_with(|| WtAcc {
                    raw_cwd: raw_cwd.clone(),
                    keys: HashSet::new(),
                    cost_usd: 0.0,
                    last_ts: None,
                });
                w.keys.insert(logical_key);
                w.cost_usd += cost;
                if let Some(ts) = activity_ts {
                    w.last_ts = Some(w.last_ts.map_or(ts, |prev| prev.max(ts)));
                }
            }
        }

        let mut results: Vec<ProjectSummaryRow> = by_project
            .into_iter()
            .map(|(project, acc)| {
                let label = short_project_label(&project, acc.repo_remote.as_deref());
                let mut worktrees: Vec<WorktreeSummaryRow> = acc
                    .worktrees
                    .into_iter()
                    .map(|(wt, w)| WorktreeSummaryRow {
                        worktree: wt,
                        raw_cwd: w.raw_cwd,
                        session_count: w.keys.len() as i64,
                        cost_usd: w.cost_usd,
                        last_timestamp_ms: w.last_ts,
                    })
                    .collect();
                worktrees.sort_by(|a, b| {
                    b.cost_usd
                        .partial_cmp(&a.cost_usd)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.session_count.cmp(&a.session_count))
                });
                let worktree_count = worktrees.len();
                let mut model_pairs: Vec<(String, f64)> = acc.model_costs.into_iter().collect();
                model_pairs.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.0.cmp(&b.0))
                });
                let models: Vec<String> = model_pairs.into_iter().map(|(m, _)| m).collect();
                let mut prov_pairs: Vec<(String, (f64, usize))> =
                    acc.provider_costs.into_iter().collect();
                prov_pairs.sort_by(|a, b| {
                    b.1.0
                        .partial_cmp(&a.1.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.1.1.cmp(&a.1.1))
                        .then_with(|| a.0.cmp(&b.0))
                });
                let providers: Vec<String> = prov_pairs.into_iter().map(|(p, _)| p).collect();
                ProjectSummaryRow {
                    project,
                    label,
                    repo_remote: acc.repo_remote,
                    session_count: acc.keys.len() as i64,
                    worktree_count,
                    worktrees,
                    providers,
                    hosts: acc.hosts.into_iter().collect(),
                    models,
                    input_tokens: acc.input_tokens,
                    output_tokens: acc.output_tokens,
                    cache_creation_tokens: acc.cache_creation_tokens,
                    cache_write_coverage: acc.cache_write_coverage,
                    cache_read_tokens: acc.cache_read_tokens,
                    cost_usd: acc.cost_usd,
                    last_timestamp_ms: acc.last_ts,
                }
            })
            .collect();

        results.sort_by(|a, b| {
            b.cost_usd
                .partial_cmp(&a.cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.session_count.cmp(&a.session_count))
                .then_with(|| a.project.cmp(&b.project))
        });
        if limit > 0 {
            results.truncate(limit);
        }
        Ok(results)
    }
}
