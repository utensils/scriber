use anyhow::Result;
use chrono::Local;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};

use super::super::IndexStore;
use super::super::helpers::{items_by_cost, model_families_by_cost, opt_like, read_coverage};
use super::super::types::{
    CostSummary, DashboardKpis, HostCostRow, ProjectCostRow, ProviderCostRow, SessionCostRow,
    SpendTotals,
};
use crate::filter::ResolvedFilter;
use crate::time_utils::local_day_start_ms;

impl IndexStore {
    pub fn query_cost_by_project(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<ProjectCostRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.project_name,
                      COUNT(DISTINCT s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)),
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      GROUP_CONCAT(s.models_summary, char(31)),
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY s.project_name
               ORDER BY COALESCE(SUM(s.total_cost_usd), 0.0) DESC
               LIMIT ?"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        binds.push(SqlValue::Integer(limit as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let models_raw: Option<String> = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, f64>(6)?,
                models_raw,
                read_coverage(row, 8)?,
            ))
        })?;

        let mut result = Vec::new();
        for row in rows {
            let (
                project,
                session_count,
                inp,
                out,
                cache_c,
                cache_r,
                cost,
                models_raw,
                cache_write_coverage,
            ) = row?;
            let models = model_families_by_cost(models_raw.as_deref());
            result.push(ProjectCostRow {
                project,
                session_count,
                input_tokens: inp,
                output_tokens: out,
                cache_creation_tokens: cache_c,
                cache_write_coverage,
                cache_read_tokens: cache_r,
                cost_usd: cost,
                models,
            });
        }
        Ok(result)
    }

    pub fn query_cost_by_provider(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<ProviderCostRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.provider,
                      COUNT(DISTINCT COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)) AS session_count,
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      GROUP_CONCAT(s.models_summary, char(31)),
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY s.provider
               ORDER BY COALESCE(SUM(s.total_cost_usd), 0.0) DESC, session_count DESC, s.provider ASC"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let models_raw: Option<String> = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, f64>(6)?,
                models_raw,
                read_coverage(row, 8)?,
            ))
        })?;

        let mut result = Vec::new();
        for row in rows {
            let (
                provider,
                session_count,
                inp,
                out,
                cache_c,
                cache_r,
                cost,
                models_raw,
                cache_write_coverage,
            ) = row?;
            result.push(ProviderCostRow {
                provider,
                session_count,
                input_tokens: inp,
                output_tokens: out,
                cache_creation_tokens: cache_c,
                cache_write_coverage,
                cache_read_tokens: cache_r,
                cost_usd: cost,
                models: model_families_by_cost(models_raw.as_deref()),
            });
        }
        Ok(result)
    }

    /// Cost and token breakdown grouped by host (`scriber cost --by host`).
    pub fn query_cost_by_host(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<Vec<HostCostRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.host,
                      COUNT(DISTINCT s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)) AS session_count,
                      GROUP_CONCAT(s.provider || char(30) || s.total_cost_usd, char(31)),
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      GROUP_CONCAT(s.models_summary, char(31)),
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY s.host
               ORDER BY COALESCE(SUM(s.total_cost_usd), 0.0) DESC, session_count DESC, s.host ASC"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, f64>(7)?,
                row.get::<_, Option<String>>(8)?,
                read_coverage(row, 9)?,
            ))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (
                raw_host,
                session_count,
                provs_raw,
                inp,
                out,
                cache_c,
                cache_r,
                cost,
                models_raw,
                cache_write_coverage,
            ) = row?;
            let is_local = raw_host.is_empty();
            let providers = items_by_cost(provs_raw.as_deref());
            result.push(HostCostRow {
                host: self.resolve_display_host(raw_host),
                is_local,
                session_count,
                providers,
                input_tokens: inp,
                output_tokens: out,
                cache_creation_tokens: cache_c,
                cache_write_coverage,
                cache_read_tokens: cache_r,
                cost_usd: cost,
                models: model_families_by_cost(models_raw.as_deref()),
            });
        }
        Ok(result)
    }

    pub fn query_cost_per_session(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<SessionCostRow>> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.host, s.provider, s.project_name,
                      COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path) AS display_session_id,
                      MIN(s.first_timestamp),
                      GROUP_CONCAT(s.models_summary, char(31)),
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM sessions s
               WHERE (s.total_input_tokens + s.total_output_tokens + s.total_cache_creation_tokens + s.total_cache_read_tokens) > 0
                 AND s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}
               GROUP BY s.host, s.project_name, s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)
               ORDER BY SUM(s.total_cost_usd) DESC
               LIMIT ?"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        binds.push(SqlValue::Integer(limit as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(0)?;
            Ok(SessionCostRow {
                host: self.resolve_display_host(raw_host),
                provider: row.get(1)?,
                project: row.get(2)?,
                session_id: row.get(3)?,
                first_timestamp_ms: row.get(4)?,
                models: items_by_cost(row.get::<_, Option<String>>(5)?.as_deref()),
                input_tokens: row.get(6)?,
                output_tokens: row.get(7)?,
                cache_creation_tokens: row.get(8)?,
                cache_write_coverage: read_coverage(row, 11)?,
                cache_read_tokens: row.get(9)?,
                cost_usd: row.get(10)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Unlimited grand totals for the `cost` views. Uses the same `LEFT JOIN`
    /// population as [`Self::query_cost_by_project`] (no `GROUP BY`/`LIMIT`) so
    /// the by-project `TOTAL`/caption counts line up with the displayed rows,
    /// even for zero-usage projects. `usage_session_count` re-counts only
    /// token-bearing sessions to match [`Self::query_cost_per_session`]. The
    /// summed cost is population-independent (zero rows contribute nothing), so
    /// it still equals what `models` reports.
    pub fn query_cost_summary(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<CostSummary> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let session_key = "s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)";
        let sql = format!(
            r#"SELECT COUNT(DISTINCT {session_key}),
                      COUNT(DISTINCT CASE WHEN (s.total_input_tokens + s.total_output_tokens + s.total_cache_creation_tokens + s.total_cache_read_tokens) > 0 THEN {session_key} END),
                      COUNT(DISTINCT s.project_name),
                      COALESCE(SUM(s.total_input_tokens), 0),
                      COALESCE(SUM(s.total_output_tokens), 0),
                      COALESCE(SUM(s.total_cache_creation_tokens), 0),
                      COALESCE(SUM(s.total_cache_read_tokens), 0),
                      COALESCE(SUM(s.total_cost_usd), 0.0),
                      COALESCE(SUM(s.cw_reported), 0),
                      COALESCE(SUM(s.cw_unreported), 0),
                      COALESCE(SUM(s.cw_unknown), 0)
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND s.is_usage_primary = 1
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}"#
        );
        let mut binds: Vec<SqlValue> = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        let mut stmt = self.conn.prepare(&sql)?;
        let summary = stmt.query_row(params_from_iter(binds), |row| {
            Ok(CostSummary {
                session_count: row.get(0)?,
                usage_session_count: row.get(1)?,
                project_count: row.get(2)?,
                input_tokens: row.get(3)?,
                output_tokens: row.get(4)?,
                cache_creation_tokens: row.get(5)?,
                cache_write_coverage: read_coverage(row, 8)?,
                cache_read_tokens: row.get(6)?,
                cost_usd: row.get(7)?,
            })
        })?;
        Ok(summary)
    }

    /// Single-pass KPI query for bare `scriber` dashboard (zero `token_usage`
    /// join — reads directly from trigger-maintained `sessions` rollup columns).
    pub fn query_dashboard_kpis(&self, week_since_ms: i64) -> Result<DashboardKpis> {
        let today = Local::now().date_naive();
        let today_start_ms = local_day_start_ms(today);
        let session_key = "s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)";
        self.conn
            .query_row(
                &format!(
                    r#"SELECT
                           COUNT(DISTINCT {session_key}),
                           COUNT(DISTINCT CASE WHEN COALESCE(s.last_timestamp, s.first_timestamp) >= ?1 THEN {session_key} END),
                           COUNT(DISTINCT CASE WHEN COALESCE(s.last_timestamp, s.first_timestamp) >= ?2 THEN {session_key} END),
                           COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_cost_usd ELSE 0.0 END), 0.0),
                           COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 AND COALESCE(s.last_timestamp, s.first_timestamp) >= ?2 THEN s.total_cost_usd ELSE 0.0 END), 0.0)
                       FROM sessions s
                       WHERE s.superseded_by IS NULL"#
                ),
                params![today_start_ms, week_since_ms],
                |r| {
                    Ok(DashboardKpis {
                        total_sessions: r.get(0)?,
                        sessions_today: r.get(1)?,
                        sessions_7d: r.get(2)?,
                        total_cost: r.get(3)?,
                        cost_7d: r.get(4)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    /// Fast single-table spend & session-count aggregate (zero `token_usage`
    /// join — reads trigger-maintained `sessions.total_cost_usd`).
    pub fn query_spend_totals(
        &self,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<SpendTotals> {
        let fp = opt_like(project_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT COUNT(DISTINCT s.provider || char(31) || COALESCE(CASE WHEN s.provider <> 'codex' THEN s.parent_session_id END, s.session_id, s.file_path)),
                      COALESCE(SUM(CASE WHEN s.is_usage_primary = 1 THEN s.total_cost_usd ELSE 0.0 END), 0.0)
               FROM sessions s
               WHERE s.superseded_by IS NULL
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?){pred}"#
        );
        let mut binds = vec![fp.clone(), fp.clone(), fp];
        binds.extend(pred_params);
        self.conn
            .query_row(&sql, params_from_iter(binds), |r| {
                Ok(SpendTotals {
                    total_sessions: r.get(0)?,
                    total_cost: r.get(1)?,
                })
            })
            .map_err(Into::into)
    }
}
