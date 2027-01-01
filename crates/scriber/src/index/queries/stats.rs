use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use super::super::IndexStore;
use super::super::helpers::{opt_like, read_coverage, split_joined_values};
use super::super::types::{
    FileModRow, ModelUsageAccumulator, ModelUsageRow, PrLinkRow, SessionToolRow, ToolRow,
    TurnStatsRow,
};
use crate::filter::ResolvedFilter;
use crate::stats::percentile_sorted;

impl IndexStore {
    pub(super) fn sql_tools_aggregate(unfiltered: bool, pred: &str, with_limit: bool) -> String {
        let lim = if with_limit { " LIMIT ?" } else { "" };
        if unfiltered {
            format!(
                "SELECT tool_name, SUM(count) AS total
                 FROM tool_calls
                 WHERE session_id NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
                 GROUP BY tool_name
                 ORDER BY total DESC, tool_name ASC{lim}"
            )
        } else {
            format!(
                r#"SELECT tc.tool_name, SUM(tc.count) AS total
                   FROM tool_calls tc
                   JOIN sessions s ON s.id = tc.session_id
                   WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
                   GROUP BY tc.tool_name
                   ORDER BY total DESC, tc.tool_name ASC{lim}"#
            )
        }
    }

    pub fn query_tools_aggregate(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<ToolRow>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let unfiltered = project_filter.is_none() && filter.is_unfiltered();
        let sql = Self::sql_tools_aggregate(unfiltered, &pred, true);
        let binds = if unfiltered {
            vec![SqlValue::Integer(limit as i64)]
        } else {
            let fp = opt_like(project_filter);
            let mut b: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
            b.extend(pred_params);
            b.push(SqlValue::Integer(limit as i64));
            b
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok(ToolRow {
                tool_name: row.get(0)?,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Return all aggregated tool counts without a SQL LIMIT (used for exact
    /// cross-harness `--canonical` grouping before applying the caller's limit).
    pub fn query_all_tools_aggregate(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<ToolRow>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let unfiltered = project_filter.is_none() && filter.is_unfiltered();
        let sql = Self::sql_tools_aggregate(unfiltered, &pred, false);
        let binds = if unfiltered {
            Vec::new()
        } else {
            let fp = opt_like(project_filter);
            let mut b: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
            b.extend(pred_params);
            b
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok(ToolRow {
                tool_name: row.get(0)?,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Return all aggregated stop-reason counts without a SQL LIMIT (used for
    /// exact cross-harness `--canonical` grouping before taking top rows).
    pub fn query_stop_reasons_aggregate(
        &self,
        filter: &ResolvedFilter,
    ) -> Result<Vec<(String, i64)>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = if filter.is_unfiltered() {
            "SELECT stop_reason, SUM(count) AS total
             FROM stop_reasons
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
             GROUP BY stop_reason
             ORDER BY total DESC, stop_reason ASC"
                .to_string()
        } else {
            format!(
                r#"SELECT sr.stop_reason, SUM(sr.count) AS total
                   FROM stop_reasons sr
                   JOIN sessions s ON s.id = sr.session_rowid
                   WHERE 1 = 1 {pred}
                   GROUP BY sr.stop_reason
                   ORDER BY total DESC, sr.stop_reason ASC"#
            )
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(pred_params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn query_tools_per_session(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<SessionToolRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.project_name || char(31) || s.logical_session_key AS group_key,
                      s.project_name,
                      COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path) AS display_session_id,
                      MIN(s.first_timestamp),
                      tc.tool_name,
                      SUM(tc.count)
               FROM sessions s
               JOIN tool_calls tc ON tc.session_id = s.id
               WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY group_key, s.project_name, display_session_id, tc.tool_name
               ORDER BY MIN(s.first_timestamp) DESC, group_key ASC"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;

        let mut order: Vec<String> = Vec::new();
        let mut map: HashMap<String, SessionToolRow> = HashMap::new();

        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        for row in rows {
            let (group_key, project, session_id, first_ts, tool_name, count) = row?;
            let slot = map.entry(group_key.clone()).or_insert_with(|| {
                order.push(group_key);
                SessionToolRow {
                    project,
                    session_id,
                    first_timestamp_ms: first_ts,
                    tools: HashMap::new(),
                }
            });
            *slot.tools.entry(tool_name).or_insert(0) += count;
        }

        let mut result: Vec<SessionToolRow> = order
            .into_iter()
            .filter_map(|id| map.remove(&id))
            .filter(|r| !r.tools.is_empty())
            .collect();
        result.truncate(limit);
        Ok(result)
    }

    /// Fetch raw `(project_name, duration_ms)` pairs so callers that roll up
    /// cross-host / canonical project names can compute exact percentiles from
    /// the combined raw durations rather than averaging pre-aggregated quantiles.
    pub fn query_turn_durations(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<(String, i64)>> {
        Ok(self
            .query_turn_durations_with_remote(project_filter, filter)?
            .into_iter()
            .map(|(project, _, duration_ms)| (project, duration_ms))
            .collect())
    }

    /// Fetch raw `(project_name, repo_remote, duration_ms)` tuples so callers
    /// can roll up cross-host checkouts and worktrees via canonical `owner/repo`
    /// identity BEFORE computing exact P50/P95 percentiles.
    pub fn query_turn_durations_with_remote(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<(String, Option<String>, i64)>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.project_name, s.repo_remote, td.duration_ms
               FROM turn_durations td
               JOIN sessions s ON s.id = td.session_rowid
               WHERE s.superseded_by IS NULL
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn query_turn_stats(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<TurnStatsRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);

        // Fetch all (project, duration_ms) pairs already sorted by duration for percentile math
        let sql = format!(
            r#"SELECT s.project_name, td.duration_ms
               FROM turn_durations td
               JOIN sessions s ON s.id = td.session_rowid
               WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               ORDER BY s.project_name, td.duration_ms"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;

        let mut by_project: HashMap<String, Vec<i64>> = HashMap::new();

        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;

        for row in rows {
            let (project, dur) = row?;
            by_project.entry(project).or_default().push(dur);
        }

        let mut result: Vec<TurnStatsRow> = by_project
            .into_iter()
            .map(|(project, durations)| {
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

        result.sort_by(|a, b| {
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
                .then_with(|| a.project.cmp(&b.project))
        });
        result.truncate(limit);
        Ok(result)
    }

    pub fn query_pr_links(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<PrLinkRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        // One row per unique PR URL. A single PR is often referenced from many
        // sessions, which would otherwise produce a wall of duplicates. We
        // surface the most recent mention (MAX(timestamp)) and the session
        // that produced it — SQLite's bare-columns rule pairs the bare
        // columns with the MAX() row.
        let sql = format!(
            r#"SELECT s.host, s.provider, s.project_name, s.session_id,
                      p.pr_number, p.pr_url, p.pr_repository,
                      MAX(p.timestamp) AS latest_ts
               FROM pr_links p
               JOIN sessions s ON s.id = p.session_rowid
               WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY p.pr_url
               ORDER BY latest_ts DESC, p.pr_url ASC
               LIMIT ?"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        binds.push(SqlValue::Integer(limit as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(0)?;
            Ok(PrLinkRow {
                host: self.resolve_display_host(raw_host),
                provider: row.get(1)?,
                project: row.get(2)?,
                session_id: row.get(3)?,
                pr_number: row.get(4)?,
                pr_url: row.get(5)?,
                pr_repository: row.get(6)?,
                timestamp: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn query_pr_links_count(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<usize> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let count: i64 = if project_filter.is_none() && filter.is_unfiltered() {
            self.conn.query_row(
                "SELECT COUNT(DISTINCT pr_url) FROM pr_links
                 WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)",
                [],
                |r| r.get(0),
            )?
        } else {
            let fp = opt_like(project_filter);
            let sql = format!(
                r#"SELECT COUNT(DISTINCT p.pr_url)
                   FROM pr_links p
                   JOIN sessions s ON s.id = p.session_rowid
                   WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}"#
            );
            let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
            binds.extend(pred_params);
            self.conn
                .query_row(&sql, params_from_iter(binds), |r| r.get(0))?
        };
        Ok(count.max(0) as usize)
    }

    pub(super) fn sql_file_mods_top(unfiltered: bool, pred: &str) -> String {
        if unfiltered {
            "SELECT fm.file_path, COUNT(*) AS cnt, COUNT(DISTINCT fm.session_rowid) AS ds
             FROM file_modifications fm
             WHERE fm.session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
               AND (? IS NULL OR fm.file_path LIKE ?)
             GROUP BY fm.file_path
             ORDER BY cnt DESC, fm.file_path ASC
             LIMIT ?"
                .to_string()
        } else {
            format!(
                r#"SELECT fm.file_path, COUNT(*) AS cnt, COUNT(DISTINCT fm.session_rowid) AS ds
                   FROM file_modifications fm
                   JOIN sessions s ON s.id = fm.session_rowid
                   WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?)
                     AND (? IS NULL OR fm.file_path LIKE ?){pred}
                   GROUP BY fm.file_path
                   ORDER BY cnt DESC, fm.file_path ASC
                   LIMIT ?"#
            )
        }
    }

    pub fn query_file_mods(
        &self,
        project_filter: Option<&str>,
        path_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<FileModRow>> {
        let path_pat = opt_like(path_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let unfiltered = project_filter.is_none() && filter.is_unfiltered();
        let top_sql = Self::sql_file_mods_top(unfiltered, &pred);
        // Pass 1 fetches candidate file paths using the covering-index fast
        // path (`sql_file_mods_top`), then Pass 2 splits each candidate by
        // `s.project_name` so repo-relative paths (`Cargo.toml`, `src/lib.rs`)
        // in different repositories never merge. Widen the candidate window if
        // needed until no unseen file path can outrank the `limit`-th result.
        let fp = opt_like(project_filter);
        let detail_sql = format!(
            r#"SELECT s.project_name, COUNT(*) AS proj_cnt,
                      COUNT(DISTINCT fm.session_rowid) AS proj_ds,
                      MAX(s.last_timestamp) AS last_ts
               FROM file_modifications fm
               JOIN sessions s ON s.id = fm.session_rowid
               WHERE fm.file_path = ?
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY s.project_name
               ORDER BY proj_cnt DESC, s.project_name ASC"#
        );
        let mut top_stmt = self.conn.prepare(&top_sql)?;
        let mut detail_stmt = self.conn.prepare(&detail_sql)?;

        let mut candidate_limit = limit.saturating_mul(4).max(32);
        let mut out = Vec::new();
        loop {
            let top_binds = if unfiltered {
                vec![
                    path_pat.clone(),
                    path_pat.clone(),
                    SqlValue::Integer(candidate_limit as i64),
                ]
            } else {
                let mut b: Vec<SqlValue> = vec![
                    fp.clone(),
                    fp.clone(),
                    fp.clone(),
                    path_pat.clone(),
                    path_pat.clone(),
                ];
                b.extend(pred_params.clone());
                b.push(SqlValue::Integer(candidate_limit as i64));
                b
            };
            let top_files: Vec<(String, i64, i64)> = top_stmt
                .query_map(params_from_iter(top_binds), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            out.clear();
            for (file_path, _, _) in &top_files {
                let mut b: Vec<SqlValue> = vec![
                    SqlValue::Text(file_path.clone()),
                    fp.clone(),
                    fp.clone(),
                    fp.clone(),
                ];
                b.extend(pred_params.clone());
                let mut rows = detail_stmt.query(params_from_iter(b))?;
                while let Some(r) = rows.next()? {
                    let proj: String = r.get(0)?;
                    let proj_cnt: i64 = r.get(1)?;
                    let proj_ds: i64 = r.get(2)?;
                    let last_touched: Option<i64> = r.get(3)?;
                    out.push(FileModRow {
                        file_path: file_path.clone(),
                        modification_count: proj_cnt,
                        distinct_session_count: proj_ds,
                        last_touched_timestamp_ms: last_touched,
                        top_project: (!proj.is_empty()).then_some(proj),
                    });
                }
            }
            out.sort_by(|a, b| {
                b.modification_count
                    .cmp(&a.modification_count)
                    .then_with(|| a.file_path.cmp(&b.file_path))
                    .then_with(|| a.top_project.cmp(&b.top_project))
            });

            let exhausted = top_files.len() < candidate_limit;
            let min_unseen_upper_bound = top_files.last().map(|(_, cnt, _)| *cnt).unwrap_or(0);
            let kth_count = if limit > 0 {
                out.get(limit - 1).map(|r| r.modification_count)
            } else {
                Some(i64::MAX)
            };
            if exhausted
                || candidate_limit >= 16_384
                || kth_count.is_some_and(|k| k > min_unseen_upper_bound)
            {
                break;
            }
            candidate_limit = candidate_limit.saturating_mul(4).min(16_384);
        }
        out.truncate(limit);
        Ok(out)
    }

    pub fn query_file_mods_count(
        &self,
        project_filter: Option<&str>,
        path_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<usize> {
        let path_pat = opt_like(path_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let count: i64 = if project_filter.is_none() && filter.is_unfiltered() {
            self.conn.query_row(
                "SELECT COUNT(DISTINCT file_path) FROM file_modifications
                 WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
                   AND (? IS NULL OR file_path LIKE ?)",
                params_from_iter(vec![path_pat.clone(), path_pat]),
                |r| r.get(0),
            )?
        } else {
            let fp = opt_like(project_filter);
            let sql = format!(
                r#"SELECT COUNT(DISTINCT fm.file_path)
                   FROM file_modifications fm
                   JOIN sessions s ON s.id = fm.session_rowid
                   WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?)
                     AND (? IS NULL OR fm.file_path LIKE ?){pred}"#
            );
            let mut binds: Vec<SqlValue> =
                vec![fp.clone(), fp.clone(), fp, path_pat.clone(), path_pat];
            binds.extend(pred_params);
            self.conn
                .query_row(&sql, params_from_iter(binds), |r| r.get(0))?
        };
        Ok(count.max(0) as usize)
    }

    pub(super) fn sql_model_usage(pred: &str) -> String {
        format!(
            r#"SELECT t.model,
                      s.project_name || char(31) || s.logical_session_key,
                      COALESCE(t.input_tokens, 0),
                      COALESCE(t.output_tokens, 0),
                      COALESCE(t.cache_creation_tokens, 0),
                      COALESCE(t.cache_read_tokens, 0),
                      COALESCE(t.cost_usd, 0),
                      t.service_tier,
                      t.inference_geo,
                      t.speed,
                      COALESCE(t.iterations, 0),
                      t.cache_write_reported, t.cache_write_unreported, t.cache_write_reported IS NULL
               FROM token_usage t
               JOIN sessions s ON s.id = t.session_id
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}"#
        )
    }

    pub fn query_model_usage(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<ModelUsageRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = Self::sql_model_usage(&pred);
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<f64>>(9)?,
                row.get::<_, i64>(10)?,
                read_coverage(row, 11)?,
            ))
        })?;

        let mut aggregated: BTreeMap<String, ModelUsageAccumulator> = BTreeMap::new();
        for row in rows {
            let (
                model,
                session_id,
                input_tokens,
                output_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                cost_usd,
                service_tiers,
                inference_geos,
                speed,
                iterations,
                coverage,
            ) = row?;
            let entry = aggregated.entry(model).or_default();
            entry.session_ids.insert(session_id);
            entry.input_tokens += input_tokens;
            entry.output_tokens += output_tokens;
            entry.cache_creation_tokens += cache_creation_tokens;
            entry.cache_write_coverage.add(coverage);
            entry.cache_read_tokens += cache_read_tokens;
            entry.cost_usd += cost_usd;
            entry.total_iterations += iterations;
            for tier in split_joined_values(service_tiers.as_deref()) {
                entry.service_tiers.insert(tier);
            }
            for geo in split_joined_values(inference_geos.as_deref()) {
                entry.inference_geos.insert(geo);
            }
            if let Some(speed) = speed {
                entry.speed_sum += speed;
                entry.speed_samples += 1;
            }
        }

        let mut result = aggregated
            .into_iter()
            .map(|(model, acc)| {
                let session_count = acc.session_ids.len() as i64;
                let total_tokens = acc.input_tokens
                    + acc.output_tokens
                    + acc.cache_creation_tokens
                    + acc.cache_read_tokens;
                ModelUsageRow {
                    model,
                    session_count,
                    input_tokens: acc.input_tokens,
                    output_tokens: acc.output_tokens,
                    cache_creation_tokens: acc.cache_creation_tokens,
                    cache_write_coverage: acc.cache_write_coverage,
                    cache_read_tokens: acc.cache_read_tokens,
                    cost_usd: acc.cost_usd,
                    avg_cost_per_session_usd: if session_count == 0 {
                        0.0
                    } else {
                        acc.cost_usd / session_count as f64
                    },
                    avg_tokens_per_session: if session_count == 0 {
                        0.0
                    } else {
                        total_tokens as f64 / session_count as f64
                    },
                    service_tiers: acc.service_tiers.into_iter().collect(),
                    inference_geos: acc.inference_geos.into_iter().collect(),
                    avg_speed: if acc.speed_samples == 0 {
                        None
                    } else {
                        Some(acc.speed_sum / acc.speed_samples as f64)
                    },
                    total_iterations: acc.total_iterations,
                }
            })
            .collect::<Vec<_>>();

        result.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| a.model.cmp(&b.model))
        });
        Ok(result)
    }
}
