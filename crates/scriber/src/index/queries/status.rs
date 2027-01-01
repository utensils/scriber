use std::collections::HashMap;

use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};

use super::super::IndexStore;
use super::super::dedup::reconcile_all_session_copies;
use super::super::helpers::{delete_session_derived, logical_key_expr_sql, now_unix_secs};
use super::super::types::{DatabaseInfo, HostStatusRow, ProviderStatusRow, RetentionStats};
use crate::filter::ResolvedFilter;
use crate::providers::Provider;

impl IndexStore {
    pub fn provider_status(
        &self,
        providers: &[Provider],
        deep: bool,
        filter: &ResolvedFilter,
    ) -> Result<Vec<ProviderStatusRow>> {
        // Single `GROUP BY s.provider` query instead of N per-provider scans.
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let local_scope = if filter.hosts.is_empty() {
            " AND s.host = ''"
        } else {
            ""
        };
        let mut counts_by_provider: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(&format!(
                r#"SELECT s.provider,
                          COUNT(*),
                          SUM(CASE WHEN s.present_on_disk = 1 AND s.archived_at IS NULL THEN 1 ELSE 0 END),
                          SUM(CASE WHEN s.present_on_disk = 0 THEN 1 ELSE 0 END),
                          SUM(CASE WHEN s.archived_at IS NOT NULL THEN 1 ELSE 0 END)
                   FROM sessions s
                   WHERE 1 = 1{local_scope}{pred}
                   GROUP BY s.provider"#
            ))?;
            let rows = stmt.query_map(params_from_iter(pred_params), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                ))
            })?;
            for row in rows {
                let (prov, indexed, live, retained, archived) = row?;
                counts_by_provider.insert(prov, (indexed, live, retained, archived));
            }
        }

        let mut rows = Vec::with_capacity(providers.len());
        for provider in providers {
            let id = provider.id();
            let discovered = provider.enumerate()?;
            let parse_failures = if deep {
                let mut failures = 0usize;
                for file in &discovered {
                    if provider.parse(file).is_err() {
                        failures += 1;
                    }
                }
                Some(failures)
            } else {
                None
            };
            let (indexed, live, retained, archived) =
                counts_by_provider.get(id).copied().unwrap_or((0, 0, 0, 0));
            rows.push(ProviderStatusRow {
                provider: id.to_string(),
                root_dir: provider.root_dir().to_string_lossy().into_owned(),
                enabled: provider.enabled(),
                discovered_files: discovered.len(),
                parse_failures,
                indexed_sessions: indexed,
                live_sessions: live,
                retained_sessions: retained,
                archived_sessions: archived,
                last_sync: self
                    .meta_get(&format!("last_sync:{id}"))
                    .and_then(|s| s.parse::<i64>().ok()),
            });
        }
        Ok(rows)
    }

    /// Count sessions whose materialized state disagrees with authoritative
    /// `token_usage` / Codex primary-rank / logical-key state. Verifies ALL 11
    /// materialized columns: `total_cost_usd`, `total_input_tokens`,
    /// `total_output_tokens`, `total_cache_creation_tokens`,
    /// `total_cache_read_tokens`, `cw_reported`, `cw_unreported`, `cw_unknown`,
    /// `models_summary`, `logical_session_key`, and `is_usage_primary`.
    pub fn check_rollup_drift(&self) -> Result<usize> {
        let lsk_expr = logical_key_expr_sql("s.");
        let sql = format!(
            r#"WITH codex_ranked AS (
                   SELECT s.id,
                          CASE WHEN ROW_NUMBER() OVER (
                              PARTITION BY s.provider, s.project_name,
                                           COALESCE(s.source_key, s.session_id, s.file_path)
                              ORDER BY COALESCE((SELECT SUM(t.input_tokens + t.output_tokens + t.cache_creation_tokens + t.cache_read_tokens)
                                                 FROM token_usage t WHERE t.session_id = s.id), 0) DESC,
                                       COALESCE(s.last_timestamp, s.first_timestamp, 0) DESC,
                                       s.id DESC
                          ) = 1 THEN 1 ELSE 0 END AS exp_prim
                   FROM sessions s
                   WHERE s.superseded_by IS NULL AND s.provider = 'codex'
               )
               SELECT
                   CASE WHEN ABS(s.total_cost_usd - COALESCE((SELECT SUM(t.cost_usd) FROM token_usage t WHERE t.session_id = s.id), 0.0)) > 1e-6
                          OR s.total_input_tokens != COALESCE((SELECT SUM(t.input_tokens) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.total_output_tokens != COALESCE((SELECT SUM(t.output_tokens) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.total_cache_creation_tokens != COALESCE((SELECT SUM(t.cache_creation_tokens) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.total_cache_read_tokens != COALESCE((SELECT SUM(t.cache_read_tokens) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.cw_reported != COALESCE((SELECT SUM(t.cache_write_reported) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.cw_unreported != COALESCE((SELECT SUM(t.cache_write_unreported) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.cw_unknown != COALESCE((SELECT COUNT(*) - COUNT(t.cache_write_reported) FROM token_usage t WHERE t.session_id = s.id), 0)
                          OR s.logical_session_key != ({lsk_expr})
                          OR s.is_usage_primary != CASE
                                 WHEN s.superseded_by IS NOT NULL THEN 0
                                 WHEN s.provider <> 'codex' THEN 1
                                 ELSE COALESCE(cr.exp_prim, 0)
                             END
                        THEN 1 ELSE 0 END AS scalar_drift,
                   COALESCE(s.models_summary, '') AS stored_models,
                   COALESCE((SELECT GROUP_CONCAT(CASE WHEN t.model IS NOT NULL THEN t.model || char(30) || COALESCE(t.cost_usd, 0) END, char(31)) FROM token_usage t WHERE t.session_id = s.id), '') AS exp_models
               FROM sessions s
               LEFT JOIN codex_ranked cr ON cr.id = s.id
               WHERE scalar_drift = 1
                  OR stored_models != exp_models"#
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut drifted = 0usize;
        for row in rows {
            let (scalar_drift, stored_models, exp_models) = row?;
            if scalar_drift != 0 || !models_summary_multiset_eq(&stored_models, &exp_models) {
                drifted += 1;
            }
        }
        Ok(drifted)
    }

    pub(super) fn sql_host_status(pred: &str) -> String {
        format!(
            r#"SELECT s.host,
                      s.provider,
                      COUNT(*),
                      SUM(CASE WHEN s.present_on_disk = 1 AND s.archived_at IS NULL THEN 1 ELSE 0 END),
                      SUM(CASE WHEN s.present_on_disk = 0 THEN 1 ELSE 0 END),
                      SUM(CASE WHEN s.archived_at IS NOT NULL THEN 1 ELSE 0 END)
               FROM sessions s
               WHERE 1 = 1{pred}
               GROUP BY s.host, s.provider
               ORDER BY CASE WHEN s.host = '' THEN 0 ELSE 1 END, s.host ASC, COUNT(*) DESC, s.provider ASC"#
        )
    }

    /// Per-host session & sync health summary (`scriber sync --status`).
    /// Uses `GROUP BY s.host, s.provider` instead of `GROUP_CONCAT` across every
    /// row so multi-host status queries finish in milliseconds.
    pub fn host_status(&self, filter: &ResolvedFilter) -> Result<Vec<HostStatusRow>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = Self::sql_host_status(&pred);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(pred_params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                row.get::<_, Option<i64>>(5)?.unwrap_or(0),
            ))
        })?;

        struct HostAcc {
            providers: Vec<(String, i64)>,
            indexed: i64,
            live: i64,
            retained: i64,
            archived: i64,
        }
        let mut order: Vec<String> = Vec::new();
        let mut by_host: HashMap<String, HostAcc> = HashMap::new();
        for row in rows {
            let (raw_host, provider, indexed, live, retained, archived) = row?;
            if !by_host.contains_key(&raw_host) {
                order.push(raw_host.clone());
            }
            let acc = by_host.entry(raw_host).or_insert_with(|| HostAcc {
                providers: Vec::new(),
                indexed: 0,
                live: 0,
                retained: 0,
                archived: 0,
            });
            acc.providers.push((provider, indexed));
            acc.indexed += indexed;
            acc.live += live;
            acc.retained += retained;
            acc.archived += archived;
        }

        let mut out = Vec::with_capacity(order.len());
        for raw_host in order {
            let Some(mut acc) = by_host.remove(&raw_host) else {
                continue;
            };
            acc.providers
                .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let providers = acc.providers.into_iter().map(|(p, _)| p).collect();
            let is_local = raw_host.is_empty();
            let ssh_target = if is_local {
                None
            } else {
                self.meta_get(&format!("remote_ssh:{raw_host}"))
            };
            let last_sync = if is_local {
                self.conn
                    .query_row(
                        "SELECT MAX(CAST(value AS INTEGER)) FROM meta WHERE key LIKE 'last_sync:%'",
                        [],
                        |r| r.get::<_, Option<i64>>(0),
                    )
                    .ok()
                    .flatten()
            } else {
                self.meta_get(&format!("remote_last_sync:{raw_host}"))
                    .and_then(|s| s.parse::<i64>().ok())
            };
            out.push(HostStatusRow {
                host: self.resolve_display_host(raw_host),
                is_local,
                ssh_target,
                providers,
                indexed_sessions: acc.indexed,
                live_sessions: acc.live,
                retained_sessions: acc.retained,
                archived_sessions: acc.archived,
                last_sync,
            });
        }
        Ok(out)
    }

    pub fn retention_stats(&self, filter: &ResolvedFilter) -> Result<RetentionStats> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        self.conn
            .query_row(
                &format!(
                    r#"SELECT COUNT(*),
                              SUM(CASE WHEN s.present_on_disk = 1 AND s.archived_at IS NULL THEN 1 ELSE 0 END),
                              SUM(CASE WHEN s.present_on_disk = 0 THEN 1 ELSE 0 END),
                              SUM(CASE WHEN s.archived_at IS NOT NULL THEN 1 ELSE 0 END)
                       FROM sessions s WHERE 1 = 1 {pred}"#
                ),
                params_from_iter(pred_params),
                |row| {
                    Ok(RetentionStats {
                        total_sessions: row.get(0)?,
                        live_sessions: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        retained_sessions: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        archived_sessions: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    })
                },
            )
            .map_err(Into::into)
    }

    pub fn prune_retained(
        &mut self,
        older_than_secs: i64,
        filter: &ResolvedFilter,
    ) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        let cutoff = now_unix_secs() as i64 - older_than_secs;
        // Pruning is explicitly destructive and must include retained physical
        // aliases, otherwise pruning a canonical copy would resurrect an old one.
        let (pred, pred_params) = filter.sql_predicates_including_superseded("s", &self.local_host);
        let sql = format!(
            r#"SELECT s.id FROM sessions s
               WHERE s.present_on_disk = 0
                 AND COALESCE(s.archived_at, 0) > 0
                 AND s.archived_at < ?{pred}"#
        );
        let mut binds = vec![SqlValue::Integer(cutoff)];
        binds.extend(pred_params);
        let ids = {
            let mut stmt = self.conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(binds), |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in &ids {
            delete_session_derived(&tx, *id)?;
            tx.execute("DELETE FROM sessions WHERE id = ?", params![id])?;
        }
        tx.execute("UPDATE sessions SET superseded_by = NULL WHERE superseded_by NOT IN (SELECT id FROM sessions)", [])?;
        reconcile_all_session_copies(&tx)?;
        tx.commit()?;
        Ok(ids.len())
    }

    pub fn vacuum(&self) -> Result<()> {
        let _lock = self.acquire_write_lock()?;
        self.conn.execute_batch("VACUUM")?;
        Ok(())
    }

    /// Return the index SQLite database path, on-disk file sizes (`.db`,
    /// `-wal`, `-shm`), schema version, and reclaimable freelist bytes.
    pub fn db_info(&self) -> Result<DatabaseInfo> {
        let page_size: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_count: i64 = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let freelist_count: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let schema_version: i64 = self
            .meta_get("schema_version")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let is_memory =
            self.db_path == std::path::Path::new(":memory:") || self.db_path.as_os_str().is_empty();
        let (path, size_bytes, wal_bytes, shm_bytes) = if is_memory {
            (":memory:".to_string(), 0, 0, 0)
        } else {
            // Resolve symlinks before locating SQLite's sibling `-wal`/`-shm`
            // sidecars (SQLite opens sidecars next to the canonical target).
            let real_path =
                std::fs::canonicalize(&self.db_path).unwrap_or_else(|_| self.db_path.clone());
            let db_size = match std::fs::metadata(&real_path) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e.into()),
            };
            let sidecar_size = |suffix: &str| -> Result<u64> {
                let mut os = real_path.as_os_str().to_os_string();
                os.push(suffix);
                match std::fs::metadata(std::path::PathBuf::from(os)) {
                    Ok(m) => Ok(m.len()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
                    Err(e) => Err(e.into()),
                }
            };
            let wal_size = sidecar_size("-wal")?;
            let shm_size = sidecar_size("-shm")?;
            (
                self.db_path.to_string_lossy().into_owned(),
                db_size,
                wal_size,
                shm_size,
            )
        };
        let total_bytes = size_bytes
            .saturating_add(wal_bytes)
            .saturating_add(shm_bytes);
        let reclaimable_bytes =
            (freelist_count.max(0) as u64).saturating_mul(page_size.max(0) as u64);

        Ok(DatabaseInfo {
            path,
            size_bytes,
            wal_bytes,
            shm_bytes,
            total_bytes,
            schema_version,
            page_size,
            page_count,
            freelist_count,
            reclaimable_bytes,
        })
    }

    /// Return `(name, sql, explain_plan_lines)` for every production hot-path
    /// report query (consumed by regression guardrail tests).
    #[doc(hidden)]
    pub fn explain_hot_query_plans(
        &self,
        filter: &ResolvedFilter,
    ) -> Result<Vec<(&'static str, String, Vec<String>)>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let unfiltered = filter.is_unfiltered();
        let mut cost_sum_binds = vec![SqlValue::Null; 3];
        cost_sum_binds.extend(pred_params.clone());
        let mut cost_proj_binds = cost_sum_binds.clone();
        cost_proj_binds.push(SqlValue::Integer(10));
        let mut projects_binds = vec![SqlValue::Null; 4];
        projects_binds.extend(pred_params.clone());
        let mut summary_totals_binds = vec![SqlValue::Integer(0), SqlValue::Integer(0)];
        summary_totals_binds.extend(pred_params.clone());
        let mut sessions_binds = pred_params.clone();
        sessions_binds.push(SqlValue::Integer(20));
        let mut median_binds = pred_params.clone();
        median_binds.extend([SqlValue::Integer(1), SqlValue::Integer(0)]);
        let tools_binds = if unfiltered {
            vec![SqlValue::Integer(10)]
        } else {
            cost_proj_binds.clone()
        };
        let file_mods_binds = if unfiltered {
            vec![SqlValue::Null, SqlValue::Null, SqlValue::Integer(10)]
        } else {
            let mut b = vec![SqlValue::Null; 5];
            b.extend(pred_params.clone());
            b.push(SqlValue::Integer(10));
            b
        };
        let (pred2, pred2_params) = filter.sql_predicates_for_local_host("s2", &self.local_host);
        let mut most_recent_binds = pred2_params;
        most_recent_binds.extend(pred_params.clone());
        let daily_bucket =
            "date(COALESCE(s.last_timestamp, s.first_timestamp) / 1000, 'unixepoch', 'localtime')";

        let queries: Vec<(&'static str, String, Vec<SqlValue>)> = vec![
            (
                "dashboard_kpis",
                Self::SQL_DASHBOARD_KPIS.to_string(),
                vec![SqlValue::Integer(0), SqlValue::Integer(0)],
            ),
            ("projects", Self::sql_projects(&pred), projects_binds),
            (
                "cost_summary",
                Self::sql_cost_summary(&pred),
                cost_sum_binds.clone(),
            ),
            (
                "cost_by_project",
                Self::sql_cost_by_project(&pred),
                cost_proj_binds.clone(),
            ),
            (
                "cost_by_model",
                Self::sql_model_usage(&pred),
                cost_sum_binds.clone(),
            ),
            (
                "cost_by_provider",
                Self::sql_cost_by_provider(&pred),
                cost_sum_binds.clone(),
            ),
            (
                "cost_by_host",
                Self::sql_cost_by_host(&pred),
                cost_sum_binds,
            ),
            (
                "cost_by_session",
                Self::sql_cost_per_session(&pred),
                cost_proj_binds,
            ),
            (
                "sessions",
                Self::sql_sessions(&pred, false, false),
                sessions_binds,
            ),
            (
                "unique_short_session_id",
                Self::SQL_UNIQUE_SHORT_ID_PREV.to_string(),
                vec![SqlValue::Text("11111111".to_string())],
            ),
            (
                "summary_totals",
                Self::sql_summary_session_totals(&pred),
                summary_totals_binds,
            ),
            (
                "summary_most_recent",
                Self::sql_summary_most_recent(&pred, &pred2),
                most_recent_binds,
            ),
            (
                "summary_median_turn",
                Self::sql_summary_median_turn(unfiltered, &pred),
                median_binds,
            ),
            (
                "summary_pr_count",
                Self::sql_summary_pr_count(unfiltered, &pred),
                pred_params.clone(),
            ),
            (
                "summary_files_count",
                Self::sql_summary_files_count(unfiltered, &pred),
                pred_params.clone(),
            ),
            (
                "timeline",
                Self::sql_timeline_buckets(daily_bucket, &pred),
                pred_params.clone(),
            ),
            (
                "tools_aggregate",
                Self::sql_tools_aggregate(unfiltered, &pred, true),
                tools_binds,
            ),
            (
                "file_mods",
                Self::sql_file_mods_top(unfiltered, &pred),
                file_mods_binds,
            ),
            ("host_status", Self::sql_host_status(&pred), pred_params),
            (
                "v14_backfill",
                super::super::migrate::v14_backfill_sql(),
                Vec::new(),
            ),
            (
                "seed_canonical_roots",
                super::super::project_overrides::SEED_CANONICAL_ROOTS_SQL.to_string(),
                Vec::new(),
            ),
        ];
        let mut out = Vec::with_capacity(queries.len());
        for (name, sql, binds) in queries {
            let mut stmt = self.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let plan = stmt
                .query_map(params_from_iter(binds), |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out.push((name, sql, plan));
        }
        Ok(out)
    }
}

/// Compare two `\x1f`-delimited `models_summary` strings as multisets so
/// O(1) incremental `trg_tu_ai` appends match `GROUP_CONCAT` regardless of
/// raw-SQL insert ordering while still catching any corrupted model or cost.
fn models_summary_multiset_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let mut lhs: Vec<&str> = a.split('\x1f').filter(|s| !s.is_empty()).collect();
    let mut rhs: Vec<&str> = b.split('\x1f').filter(|s| !s.is_empty()).collect();
    lhs.sort_unstable();
    rhs.sort_unstable();
    lhs == rhs
}
