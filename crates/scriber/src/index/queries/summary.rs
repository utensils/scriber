use std::collections::HashMap;

use anyhow::Result;
use chrono::{Datelike, Duration, Local};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use super::super::IndexStore;
use super::super::helpers::read_coverage;
use super::super::types::{ActivityData, MostRecentSession, SummaryData, TimelineRow};
use crate::filter::ResolvedFilter;
use crate::time_utils::local_day_start_ms;
use crate::types::{CacheWriteCoverage, ModelPricing};

impl IndexStore {
    pub fn query_summary(&self, filter: &ResolvedFilter) -> Result<SummaryData> {
        self.query_summary_with_options(filter, false, true)
    }

    /// Summary query with optional canonical tool/stop-reason folding and
    /// skippable raw `top_projects` (avoids scanning `tool_calls`, `stop_reasons`,
    /// and `sessions` twice in `scriber stats`).
    pub fn query_summary_with_options(
        &self,
        filter: &ResolvedFilter,
        canonical_tools_and_stops: bool,
        include_raw_top_projects: bool,
    ) -> Result<SummaryData> {
        let today = Local::now().date_naive();
        let days_since_monday = today.weekday().num_days_from_monday() as i64;
        let week_start = today - Duration::days(days_since_monday);

        let today_start_ms = local_day_start_ms(today);
        let week_start_ms = local_day_start_ms(week_start);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let unfiltered = filter.is_unfiltered();

        let totals =
            self.query_summary_session_totals(today_start_ms, week_start_ms, &pred, &pred_params)?;
        let top_projects = if include_raw_top_projects {
            self.query_summary_top_projects(&pred, &pred_params)?
        } else {
            Vec::new()
        };
        let top_tools = self.query_summary_top_tools(
            unfiltered,
            &pred,
            &pred_params,
            canonical_tools_and_stops,
        )?;
        let top_stop_reasons = self.query_summary_top_stop_reasons(
            unfiltered,
            &pred,
            &pred_params,
            canonical_tools_and_stops,
        )?;
        let most_recent = self.query_summary_most_recent(filter, &pred, &pred_params);
        let ext = self.query_summary_extended_metrics(unfiltered, &pred, &pred_params)?;
        let model_distribution = self.query_summary_model_distribution(&pred, pred_params)?;

        Ok(SummaryData {
            total_sessions: totals.total_sessions,
            sessions_today: totals.sessions_today,
            sessions_this_week: totals.sessions_this_week,
            total_cost: totals.total_cost,
            week_cost: totals.week_cost,
            total_input_tokens: totals.total_in,
            total_output_tokens: totals.total_out,
            total_cache_creation: totals.total_cc,
            cache_write_coverage: totals.cache_write_coverage,
            total_cache_read: totals.total_cr,
            top_projects,
            top_tools,
            top_stop_reasons,
            most_recent,
            thinking_block_count: ext.thinking_block_count,
            avg_turn_duration_ms: ext.avg_turn_duration_ms,
            median_turn_duration_ms: ext.median_turn_duration_ms,
            pr_count: ext.pr_count,
            files_modified_count: ext.files_modified_count,
            model_distribution,
        })
    }

    pub(super) fn sql_summary_session_totals(pred: &str) -> String {
        format!(
            r#"SELECT
                   COUNT(DISTINCT s.logical_session_key),
                   COUNT(DISTINCT CASE WHEN COALESCE(s.last_timestamp, s.first_timestamp) >= ?1 THEN s.logical_session_key END),
                   COUNT(DISTINCT CASE WHEN COALESCE(s.last_timestamp, s.first_timestamp) >= ?2 THEN s.logical_session_key END),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_cost_usd ELSE 0.0 END), 0.0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 AND COALESCE(s.last_timestamp, s.first_timestamp) >= ?2 THEN s.total_cost_usd ELSE 0.0 END), 0.0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_input_tokens ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_output_tokens ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_creation_tokens ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_read_tokens ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.cw_reported ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.cw_unreported ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.cw_unknown ELSE 0 END), 0)
               FROM sessions s
               WHERE s.superseded_by IS NULL {pred}"#
        )
    }

    fn query_summary_session_totals(
        &self,
        today_start_ms: i64,
        week_start_ms: i64,
        pred: &str,
        pred_params: &[SqlValue],
    ) -> Result<SummarySessionTotals> {
        // Single-table scan over `sessions` for counts, spend, and tokens (zero `token_usage` join).
        let mut sess_binds = vec![
            SqlValue::Integer(today_start_ms),
            SqlValue::Integer(week_start_ms),
        ];
        sess_binds.extend(pred_params.iter().cloned());
        self.conn
            .query_row(
                &Self::sql_summary_session_totals(pred),
                params_from_iter(sess_binds),
                |row| {
                    Ok(SummarySessionTotals {
                        total_sessions: row.get(0)?,
                        sessions_today: row.get(1)?,
                        sessions_this_week: row.get(2)?,
                        total_cost: row.get(3)?,
                        week_cost: row.get(4)?,
                        total_in: row.get(5)?,
                        total_out: row.get(6)?,
                        total_cc: row.get(7)?,
                        total_cr: row.get(8)?,
                        cache_write_coverage: read_coverage(row, 9)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    fn query_summary_top_projects(
        &self,
        pred: &str,
        pred_params: &[SqlValue],
    ) -> Result<Vec<(String, i64)>> {
        let mut top_stmt = self.conn.prepare(&format!(
            r#"SELECT s.project_name, COUNT(DISTINCT s.logical_session_key) AS cnt
               FROM sessions s
               WHERE s.superseded_by IS NULL {pred}
               GROUP BY s.project_name
               ORDER BY cnt DESC, s.project_name ASC
               LIMIT 5"#
        ))?;
        top_stmt
            .query_map(params_from_iter(pred_params.iter().cloned()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn query_summary_top_tools(
        &self,
        unfiltered: bool,
        pred: &str,
        pred_params: &[SqlValue],
        canonical: bool,
    ) -> Result<Vec<(String, i64)>> {
        if canonical {
            let sql = if unfiltered {
                "SELECT tool_name, SUM(count) AS total
                 FROM tool_calls
                 WHERE session_id NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
                 GROUP BY tool_name"
                    .to_string()
            } else {
                format!(
                    r#"SELECT tc.tool_name, SUM(tc.count) AS total
                       FROM tool_calls tc
                       JOIN sessions s ON s.id = tc.session_id
                       WHERE 1 = 1 {pred}
                       GROUP BY tc.tool_name"#
                )
            };
            let mut tools_stmt = self.conn.prepare(&sql)?;
            let mut grouped: HashMap<&'static str, i64> = HashMap::new();
            for row in tools_stmt
                .query_map(params_from_iter(pred_params.iter().cloned()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
            {
                let (name, count) = row?;
                *grouped
                    .entry(crate::stats::canonical_tool_name(&name))
                    .or_insert(0) += count;
            }
            let mut out: Vec<(String, i64)> = grouped
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            out.truncate(5);
            return Ok(out);
        }

        let sql = if unfiltered {
            "SELECT tool_name, SUM(count) AS total
             FROM tool_calls
             WHERE session_id NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
             GROUP BY tool_name
             ORDER BY total DESC, tool_name ASC
             LIMIT 5"
                .to_string()
        } else {
            format!(
                r#"SELECT tc.tool_name, SUM(tc.count) AS total
                   FROM tool_calls tc
                   JOIN sessions s ON s.id = tc.session_id
                   WHERE 1 = 1 {pred}
                   GROUP BY tc.tool_name
                   ORDER BY total DESC, tc.tool_name ASC
                   LIMIT 5"#
            )
        };
        let mut tools_stmt = self.conn.prepare(&sql)?;
        tools_stmt
            .query_map(params_from_iter(pred_params.iter().cloned()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn query_summary_top_stop_reasons(
        &self,
        unfiltered: bool,
        pred: &str,
        pred_params: &[SqlValue],
        canonical: bool,
    ) -> Result<Vec<(String, i64)>> {
        if canonical {
            let sql = if unfiltered {
                "SELECT stop_reason, SUM(count) AS total
                 FROM stop_reasons
                 WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
                 GROUP BY stop_reason"
                    .to_string()
            } else {
                format!(
                    r#"SELECT sr.stop_reason, SUM(sr.count) AS total
                       FROM stop_reasons sr
                       JOIN sessions s ON s.id = sr.session_rowid
                       WHERE 1 = 1 {pred}
                       GROUP BY sr.stop_reason"#
                )
            };
            let mut stop_stmt = self.conn.prepare(&sql)?;
            let mut grouped: HashMap<&'static str, i64> = HashMap::new();
            for row in stop_stmt
                .query_map(params_from_iter(pred_params.iter().cloned()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
            {
                let (reason, count) = row?;
                *grouped
                    .entry(crate::stats::canonical_stop_reason(&reason))
                    .or_insert(0) += count;
            }
            let mut out: Vec<(String, i64)> = grouped
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            out.truncate(5);
            return Ok(out);
        }

        let sql = if unfiltered {
            "SELECT stop_reason, SUM(count) AS total
             FROM stop_reasons
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
             GROUP BY stop_reason
             ORDER BY total DESC, stop_reason ASC
             LIMIT 5"
                .to_string()
        } else {
            format!(
                r#"SELECT sr.stop_reason, SUM(sr.count) AS total
                   FROM stop_reasons sr
                   JOIN sessions s ON s.id = sr.session_rowid
                   WHERE 1 = 1 {pred}
                   GROUP BY sr.stop_reason
                   ORDER BY total DESC, sr.stop_reason ASC
                   LIMIT 5"#
            )
        };
        let mut stop_stmt = self.conn.prepare(&sql)?;
        stop_stmt
            .query_map(params_from_iter(pred_params.iter().cloned()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(super) fn sql_summary_most_recent(pred: &str, pred2: &str) -> String {
        format!(
            r#"SELECT s.project_name, s.session_id,
                      COALESCE(s.last_timestamp, s.first_timestamp) AS activity_ts,
                      s.model, s.message_count
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND COALESCE(s.last_timestamp, s.first_timestamp) = (
                     SELECT MAX(COALESCE(s2.last_timestamp, s2.first_timestamp))
                     FROM sessions s2
                     WHERE s2.superseded_by IS NULL{pred2}
                 ){pred}
               ORDER BY COALESCE(s.session_id, s.file_path) ASC
               LIMIT 1"#
        )
    }

    fn query_summary_most_recent(
        &self,
        filter: &ResolvedFilter,
        pred: &str,
        pred_params: &[SqlValue],
    ) -> Option<MostRecentSession> {
        let (pred2, pred2_params) = filter.sql_predicates_for_local_host("s2", &self.local_host);
        let sql = Self::sql_summary_most_recent(pred, &pred2);
        let mut binds = pred2_params;
        binds.extend(pred_params.iter().cloned());
        self.conn
            .query_row(&sql, params_from_iter(binds), |row| {
                Ok(MostRecentSession {
                    project: row.get(0)?,
                    session_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    first_timestamp_ms: row.get(2)?,
                    model: row.get(3)?,
                    message_count: row.get(4)?,
                })
            })
            .ok()
    }

    pub(super) fn sql_summary_median_turn(unfiltered: bool, pred: &str) -> String {
        if unfiltered {
            "SELECT CAST(duration_ms AS REAL) FROM turn_durations
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)
             ORDER BY duration_ms ASC LIMIT ? OFFSET ?"
                .to_string()
        } else {
            format!(
                "SELECT CAST(td.duration_ms AS REAL)
                 FROM turn_durations td
                 JOIN sessions s ON s.id = td.session_rowid
                 WHERE 1 = 1 {pred}
                 ORDER BY td.duration_ms ASC
                 LIMIT ? OFFSET ?"
            )
        }
    }

    pub(super) fn sql_summary_pr_count(unfiltered: bool, pred: &str) -> String {
        if unfiltered {
            "SELECT COUNT(DISTINCT pr_url) FROM pr_links
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)"
                .to_string()
        } else {
            format!(
                "SELECT COUNT(DISTINCT pl.pr_url) FROM pr_links pl JOIN sessions s ON s.id = pl.session_rowid WHERE 1 = 1 {pred}"
            )
        }
    }

    pub(super) fn sql_summary_files_count(unfiltered: bool, pred: &str) -> String {
        if unfiltered {
            "SELECT COUNT(DISTINCT file_path) FROM file_modifications
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)"
                .to_string()
        } else {
            format!(
                "SELECT COUNT(DISTINCT fm.file_path) FROM file_modifications fm JOIN sessions s ON s.id = fm.session_rowid WHERE 1 = 1 {pred}"
            )
        }
    }

    fn query_summary_extended_metrics(
        &self,
        unfiltered: bool,
        pred: &str,
        pred_params: &[SqlValue],
    ) -> Result<SummaryExtendedMetrics> {
        let thinking_sql = if unfiltered {
            "SELECT COALESCE(SUM(thinking_blocks), 0) FROM thinking_usage
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)"
                .to_string()
        } else {
            format!(
                "SELECT COALESCE(SUM(tu.thinking_blocks), 0) FROM thinking_usage tu JOIN sessions s ON s.id = tu.session_rowid WHERE 1 = 1 {pred}"
            )
        };
        let thinking_block_count: i64 = self
            .conn
            .query_row(
                &thinking_sql,
                params_from_iter(pred_params.iter().cloned()),
                |row| row.get(0),
            )
            .unwrap_or(0);

        let turn_sql = if unfiltered {
            "SELECT COUNT(*), AVG(CAST(duration_ms AS REAL)) FROM turn_durations
             WHERE session_rowid NOT IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)"
                .to_string()
        } else {
            format!(
                "SELECT COUNT(*), AVG(CAST(td.duration_ms AS REAL)) FROM turn_durations td JOIN sessions s ON s.id = td.session_rowid WHERE 1 = 1 {pred}"
            )
        };
        let (turn_count, avg_turn_duration_ms): (i64, Option<f64>) = self
            .conn
            .query_row(
                &turn_sql,
                params_from_iter(pred_params.iter().cloned()),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((0, None));

        let median_turn_duration_ms: Option<f64> = if turn_count > 0 {
            let offset = (turn_count - 1) / 2;
            let take = if turn_count % 2 == 0 { 2 } else { 1 };
            let mut med_binds = pred_params.to_vec();
            med_binds.push(SqlValue::Integer(take));
            med_binds.push(SqlValue::Integer(offset));
            let med_sql = Self::sql_summary_median_turn(unfiltered, pred);
            let mut stmt = self.conn.prepare(&med_sql)?;
            let vals: Vec<f64> = stmt
                .query_map(params_from_iter(med_binds), |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum::<f64>() / vals.len() as f64)
            }
        } else {
            None
        };

        let pr_sql = Self::sql_summary_pr_count(unfiltered, pred);
        let pr_count: i64 = self
            .conn
            .query_row(
                &pr_sql,
                params_from_iter(pred_params.iter().cloned()),
                |row| row.get(0),
            )
            .unwrap_or(0);

        let files_sql = Self::sql_summary_files_count(unfiltered, pred);
        let files_modified_count: i64 = self
            .conn
            .query_row(
                &files_sql,
                params_from_iter(pred_params.iter().cloned()),
                |row| row.get(0),
            )
            .unwrap_or(0);

        Ok(SummaryExtendedMetrics {
            thinking_block_count,
            avg_turn_duration_ms,
            median_turn_duration_ms,
            pr_count,
            files_modified_count,
        })
    }

    fn query_summary_model_distribution(
        &self,
        pred: &str,
        pred_params: Vec<SqlValue>,
    ) -> Result<Vec<(String, i64, f64)>> {
        // Compute model distribution from materialized `sessions.models_summary`
        // (zero `token_usage` scan, consistent with `is_usage_primary = 1`).
        let mut mdist_stmt = self.conn.prepare(&format!(
            r#"SELECT s.logical_session_key,
                      s.models_summary,
                      s.total_cost_usd
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (s.models_summary IS NOT NULL OR s.total_cost_usd > 0.0){pred}"#
        ))?;
        let raw_model_rows = mdist_stmt
            .query_map(params_from_iter(pred_params), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut family_map: HashMap<String, (std::collections::HashSet<String>, f64)> =
            HashMap::new();
        for (session_id, models_raw, fallback_cost) in raw_model_rows {
            if let Some(raw) = models_raw.as_deref().filter(|s| !s.is_empty()) {
                for item in raw.split('\x1f') {
                    if let Some((m, c_str)) = item.split_once('\x1e') {
                        let family = ModelPricing::name(Some(m)).to_string();
                        let cost: f64 = c_str.parse().unwrap_or(0.0);
                        let entry = family_map
                            .entry(family)
                            .or_insert_with(|| (std::collections::HashSet::new(), 0.0));
                        entry.0.insert(session_id.clone());
                        entry.1 += cost;
                    }
                }
            } else {
                let entry = family_map
                    .entry("Unknown".to_string())
                    .or_insert_with(|| (std::collections::HashSet::new(), 0.0));
                entry.0.insert(session_id);
                entry.1 += fallback_cost;
            }
        }
        let mut model_distribution: Vec<(String, i64, f64)> = family_map
            .into_iter()
            .map(|(family, (sessions, cost))| (family, sessions.len() as i64, cost))
            .collect();
        model_distribution.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        model_distribution.truncate(5);
        Ok(model_distribution)
    }

    pub(super) fn sql_timeline_buckets(bucket_expr: &str, pred: &str) -> String {
        format!(
            r#"SELECT {bucket_expr} AS bucket,
                      MIN(COALESCE(s.last_timestamp, s.first_timestamp)) AS min_ts
               FROM sessions s
               WHERE COALESCE(s.last_timestamp, s.first_timestamp) IS NOT NULL{pred}
               GROUP BY bucket
               ORDER BY bucket DESC"#
        )
    }

    pub fn query_timeline(
        &self,
        filter: &ResolvedFilter,
        weekly: bool,
        limit: usize,
    ) -> Result<Vec<TimelineRow>> {
        Ok(self.query_timeline_with_total(filter, weekly, limit)?.0)
    }

    /// Bucket-first timeline query returning `(rows, total_bucket_count)`.
    /// Resolves the target `limit` buckets and their minimum timestamp first so
    /// `tool_calls`, `pr_links`, and `turn_durations` are only scanned for the
    /// displayed days/weeks instead of the entire multi-year index.
    pub fn query_timeline_with_total(
        &self,
        filter: &ResolvedFilter,
        weekly: bool,
        limit: usize,
    ) -> Result<(Vec<TimelineRow>, usize)> {
        let bucket_expr = if weekly {
            "strftime('%Y-W%W', datetime(COALESCE(s.last_timestamp, s.first_timestamp) / 1000, 'unixepoch', 'localtime'))"
        } else {
            "date(COALESCE(s.last_timestamp, s.first_timestamp) / 1000, 'unixepoch', 'localtime')"
        };
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);

        let bucket_sql = Self::sql_timeline_buckets(bucket_expr, &pred);
        let mut bstmt = self.conn.prepare(&bucket_sql)?;
        let all_buckets: Vec<(String, i64)> = bstmt
            .query_map(params_from_iter(pred_params.clone()), |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?
                        .unwrap_or_else(|| "-".to_string()),
                    r.get::<_, i64>(1)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let total_buckets = all_buckets.len();
        if total_buckets == 0 || limit == 0 {
            return Ok((Vec::new(), total_buckets));
        }

        let take = limit.min(total_buckets);
        let min_ts_bound = if take < total_buckets {
            all_buckets[..take].iter().map(|(_, ts)| *ts).min()
        } else {
            None
        };
        let ts_clause = if min_ts_bound.is_some() {
            " AND COALESCE(s.last_timestamp, s.first_timestamp) >= ?"
        } else {
            ""
        };

        let sql = format!(
            r#"WITH filtered_sessions AS (
                   SELECT s.id,
                          {bucket_expr} AS bucket,
                          s.logical_session_key AS logical_key,
                          CASE WHEN s.is_usage_primary = 1 THEN s.total_cost_usd ELSE 0.0 END AS total_cost_usd,
                          CASE WHEN s.is_usage_primary = 1 THEN s.total_input_tokens ELSE 0 END AS total_input_tokens,
                          CASE WHEN s.is_usage_primary = 1 THEN s.total_output_tokens ELSE 0 END AS total_output_tokens,
                          CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_creation_tokens ELSE 0 END AS total_cache_creation_tokens,
                          CASE WHEN s.is_usage_primary = 1 THEN s.total_cache_read_tokens ELSE 0 END AS total_cache_read_tokens,
                          CASE WHEN s.is_usage_primary = 1 THEN s.cw_reported ELSE 0 END AS cw_reported,
                          CASE WHEN s.is_usage_primary = 1 THEN s.cw_unreported ELSE 0 END AS cw_unreported,
                          CASE WHEN s.is_usage_primary = 1 THEN s.cw_unknown ELSE 0 END AS cw_unknown
                   FROM sessions s
                   WHERE s.superseded_by IS NULL
                     AND COALESCE(s.last_timestamp, s.first_timestamp) IS NOT NULL{pred}{ts_clause}
               ),
               tools_by_session AS (
                   SELECT session_id, SUM(count) AS tool_calls
                   FROM tool_calls
                   WHERE session_id IN (SELECT id FROM filtered_sessions)
                   GROUP BY session_id
               ),
               prs_by_session AS (
                   SELECT session_rowid, COUNT(DISTINCT pr_url) AS pr_count
                   FROM pr_links
                   WHERE session_rowid IN (SELECT id FROM filtered_sessions)
                   GROUP BY session_rowid
               ),
               turns_by_session AS (
                   SELECT session_rowid,
                          SUM(CAST(duration_ms AS REAL)) AS total_turn_duration_ms,
                          COUNT(*) AS turn_count
                   FROM turn_durations
                   WHERE session_rowid IN (SELECT id FROM filtered_sessions)
                   GROUP BY session_rowid
               )
               SELECT s.bucket,
                      COUNT(DISTINCT s.logical_key) AS sessions,
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(tb.tool_calls), 0),
                      COALESCE(SUM(pb.pr_count), 0),
                      CASE WHEN COALESCE(SUM(ts.turn_count), 0) > 0
                           THEN SUM(ts.total_turn_duration_ms) / SUM(ts.turn_count)
                           ELSE NULL
                      END,
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM filtered_sessions s
               LEFT JOIN tools_by_session tb ON tb.session_id = s.id
               LEFT JOIN prs_by_session pb ON pb.session_rowid = s.id
               LEFT JOIN turns_by_session ts ON ts.session_rowid = s.id
               GROUP BY s.bucket
               ORDER BY s.bucket DESC
               LIMIT ?"#
        );
        let mut binds = pred_params;
        if let Some(ts) = min_ts_bound {
            binds.push(SqlValue::Integer(ts));
        }
        binds.push(SqlValue::Integer(take as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(binds), |row| {
                Ok(TimelineRow {
                    bucket: row
                        .get::<_, Option<String>>(0)?
                        .unwrap_or_else(|| "-".to_string()),
                    session_count: row.get(1)?,
                    cost_usd: row.get(2)?,
                    input_tokens: row.get(3)?,
                    output_tokens: row.get(4)?,
                    cache_creation_tokens: row.get(5)?,
                    cache_read_tokens: row.get(6)?,
                    tool_calls: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    pr_count: row.get(8)?,
                    avg_turn_duration_ms: row.get(9)?,
                    cache_write_coverage: read_coverage(row, 10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((rows, total_buckets))
    }

    pub fn query_activity(&self, filter: &ResolvedFilter, limit: usize) -> Result<ActivityData> {
        Ok(ActivityData {
            summary: self.query_summary(filter)?,
            recent_sessions: self.query_sessions(None, None, filter, limit)?,
            recent_prs: self.query_pr_links(None, filter, limit)?,
            hot_files: self.query_file_mods(None, None, filter, limit)?,
            slow_projects: self.query_turn_stats(None, filter, limit)?,
        })
    }
}

struct SummarySessionTotals {
    total_sessions: i64,
    sessions_today: i64,
    sessions_this_week: i64,
    total_cost: f64,
    week_cost: f64,
    total_in: i64,
    total_out: i64,
    total_cc: i64,
    total_cr: i64,
    cache_write_coverage: CacheWriteCoverage,
}

struct SummaryExtendedMetrics {
    thinking_block_count: i64,
    avg_turn_duration_ms: Option<f64>,
    median_turn_duration_ms: Option<f64>,
    pr_count: i64,
    files_modified_count: i64,
}
