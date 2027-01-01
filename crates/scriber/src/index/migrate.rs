use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::params;

use super::IndexStore;
use super::helpers::{
    CLAUDEX_TWIN_DEDUP_REVISION, PROJECT_NORMALIZATION_REVISION, SESSION_ROLLUP_COLS_SQL,
    SESSION_ROLLUP_SELECT_SQL, V14_COVERING_INDEXES_SQL, compress_message, encode_msg_type,
    logical_key_expr_sql, reconcile_codex_copies, refresh_usage_primary,
};
use crate::project::ProjectResolver;

/// Linear O(N) single-pass SQL statement that backfills `logical_session_key`
/// and all materialized `sessions` token/cost/coverage/model rollups from
/// `token_usage` via `idx_token_usage_covering`. Shared by v14 migration,
/// non-destructive `repair_rollups`, and query-plan guardrails.
pub(super) fn v14_backfill_sql() -> String {
    let lsk = logical_key_expr_sql("");
    format!(
        "UPDATE sessions
         SET logical_session_key = {lsk},
             {SESSION_ROLLUP_COLS_SQL} = (
                 {SESSION_ROLLUP_SELECT_SQL}
                 WHERE session_id = sessions.id
             )"
    )
}

impl IndexStore {
    /// Rewrite stored `<home>/.claudex/...` paths in `sessions.file_path` and
    /// `meta` (`sessions_root:*`) to `<home>/.scriber/...` so users upgrading
    /// from legacy `claudex` with extra `sources/` directories inside
    /// `~/.claudex` never trigger a needless full re-parse of tens of thousands
    /// of already-indexed files.
    pub(super) fn migrate_legacy_claudex_paths(&self) -> Result<()> {
        if self.meta_get("claudex_path_migration").as_deref() == Some("1") {
            return Ok(());
        }
        if let Some(home) = dirs::home_dir() {
            let legacy_prefix = format!("{}/.claudex/", home.display());
            let new_prefix = format!("{}/.scriber/", home.display());
            let legacy_like = format!("{legacy_prefix}%");
            let tx = self.conn.unchecked_transaction()?;
            // Update sessions.file_path only when the rewritten target does not
            // already exist in `sessions` (avoids UNIQUE constraint conflicts).
            tx.execute(
                "UPDATE sessions
                 SET file_path = ?2 || substr(file_path, length(?1) + 1)
                 WHERE file_path LIKE ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM sessions s2
                       WHERE s2.file_path = ?2 || substr(sessions.file_path, length(?1) + 1)
                   )",
                params![legacy_prefix, new_prefix, legacy_like],
            )?;
            // If a `.scriber/` copy was previously superseded by its `.claudex/`
            // twin, promote the `.scriber/` copy first so superseding the
            // `.claudex/` twin never creates a mutual cycle (H9).
            tx.execute(
                "UPDATE sessions
                 SET superseded_by = NULL
                 WHERE substr(file_path, 1, length(?2)) = ?2
                   AND superseded_by IN (
                       SELECT id FROM sessions WHERE substr(file_path, 1, length(?1)) = ?1
                   )",
                params![legacy_prefix, new_prefix],
            )?;
            // For any remaining `.claudex/` twin whose active rewritten `.scriber/`
            // copy already exists, supersede (never delete) the legacy copy so
            // it is never double-counted in reports.
            tx.execute(
                "UPDATE sessions
                 SET superseded_by = (
                     SELECT s2.id FROM sessions s2
                     WHERE s2.file_path = ?2 || substr(sessions.file_path, length(?1) + 1)
                       AND s2.superseded_by IS NULL
                     LIMIT 1
                 )
                 WHERE substr(file_path, 1, length(?1)) = ?1
                   AND superseded_by IS NULL
                   AND EXISTS (
                       SELECT 1 FROM sessions s2
                       WHERE s2.file_path = ?2 || substr(sessions.file_path, length(?1) + 1)
                         AND s2.superseded_by IS NULL
                   )",
                params![legacy_prefix, new_prefix],
            )?;
            reconcile_codex_copies(&tx)?;
            // Rewrite sessions_root:* stamps so extra dirs under ~/.claudex/
            // immediately match the canonicalized ~/.scriber/ stamp.
            tx.execute(
                "UPDATE meta
                 SET value = replace(value, ?1, ?2)
                 WHERE key LIKE 'sessions_root:%' AND instr(value, ?1) > 0",
                params![legacy_prefix, new_prefix],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('claudex_path_migration', '1')",
                [],
            )?;
            tx.commit()?;
        } else {
            self.conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('claudex_path_migration', '1')",
                [],
            )?;
        }
        Ok(())
    }

    /// One-time non-destructive deduplication for databases upgraded before
    /// `migrate_legacy_claudex_paths` superseded colliding `.claudex/` twins.
    /// Marks every remaining active `<home>/.claudex/...` row whose exact
    /// active `<home>/.scriber/...` twin exists with `superseded_by = twin.id`.
    pub(super) fn dedup_legacy_claudex_twins(&self) -> Result<()> {
        let stored: i64 = self
            .meta_get("claudex_twin_dedup_revision")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if stored >= CLAUDEX_TWIN_DEDUP_REVISION {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        if let Some(home) = dirs::home_dir() {
            let legacy_prefix = format!("{}/.claudex/", home.display());
            let new_prefix = format!("{}/.scriber/", home.display());
            // Promote any `.scriber/` copy previously superseded by its `.claudex/`
            // twin before superseding the `.claudex/` copy (prevents H9 cycles).
            tx.execute(
                "UPDATE sessions
                 SET superseded_by = NULL
                 WHERE substr(file_path, 1, length(?2)) = ?2
                   AND superseded_by IN (
                       SELECT id FROM sessions WHERE substr(file_path, 1, length(?1)) = ?1
                   )",
                params![legacy_prefix, new_prefix],
            )?;
            tx.execute(
                "UPDATE sessions
                 SET superseded_by = (
                     SELECT s2.id FROM sessions s2
                     WHERE s2.file_path = ?2 || substr(sessions.file_path, length(?1) + 1)
                       AND s2.superseded_by IS NULL
                     LIMIT 1
                 )
                 WHERE substr(file_path, 1, length(?1)) = ?1
                   AND superseded_by IS NULL
                   AND EXISTS (
                       SELECT 1 FROM sessions s2
                       WHERE s2.file_path = ?2 || substr(sessions.file_path, length(?1) + 1)
                         AND s2.superseded_by IS NULL
                   )",
                params![legacy_prefix, new_prefix],
            )?;
            reconcile_codex_copies(&tx)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('claudex_twin_dedup_revision', ?)",
            params![CLAUDEX_TWIN_DEDUP_REVISION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn reconcile_codex_identities(&self) -> Result<()> {
        if self.meta_get("codex_identity_revision").as_deref() == Some("1") {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(i64, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT id, file_path, session_id FROM sessions WHERE provider = 'codex'",
            )?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (id, path, session_id) in rows {
            let identity = crate::providers::codex::rollout_uuid(Path::new(&path)).or(session_id);
            tx.execute(
                "UPDATE sessions SET session_id = ?, source_key = ? WHERE id = ?",
                params![identity, identity, id],
            )?;
        }
        reconcile_codex_copies(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('codex_identity_revision', '1')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns true if `table` has a column named `col`. Table/column names are
    /// hardcoded literals at every call site, so the formatted PRAGMA is safe.
    pub(super) fn column_exists(&self, table: &str, col: &str) -> Result<bool> {
        let mut stmt = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let found = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == col);
        Ok(found)
    }

    /// `ALTER TABLE ADD COLUMN` is not idempotent in SQLite (there is no
    /// `IF NOT EXISTS`), so guard it with a `PRAGMA table_info` check.
    pub(super) fn add_column_if_missing(&self, table: &str, col: &str, decl: &str) -> Result<()> {
        if !self.column_exists(table, col)? {
            self.conn
                .execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl};"))?;
        }
        Ok(())
    }

    /// Forward-only migration ladder keyed on the stored `schema_version`. Each
    /// step is additive and idempotent so retained data is never lost. Returns
    /// `(migrated_fts_v9, backfilled_v14)` so `ensure_wal_and_schema` knows
    /// whether to reclaim freed v8 pages via `VACUUM` and whether v14 rollups
    /// were already computed on this open.
    pub(super) fn migrate_schema(&self, from: Option<i64>) -> Result<(bool, bool)> {
        let from_ver = from.unwrap_or(0);
        // v4 → v5: provider awareness + additive retention metadata.
        if from_ver < 5 {
            self.add_column_if_missing("sessions", "provider", "TEXT NOT NULL DEFAULT 'claude'")?;
            self.add_column_if_missing(
                "sessions",
                "present_on_disk",
                "INTEGER NOT NULL DEFAULT 1",
            )?;
            self.add_column_if_missing("sessions", "archived_at", "INTEGER")?;
            self.add_column_if_missing("sessions", "last_seen", "INTEGER")?;
            self.add_column_if_missing("sessions", "extras", "TEXT")?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_sessions_provider ON sessions(provider);
                 CREATE INDEX IF NOT EXISTS idx_sessions_present  ON sessions(present_on_disk);",
            )?;
        }
        // v5 → v6: record where each cost came from so automatic repricing never
        // overwrites provider-supplied costs.
        if from_ver < 6 {
            self.add_column_if_missing(
                "token_usage",
                "cost_source",
                "TEXT NOT NULL DEFAULT 'computed'",
            )?;
            self.conn.execute(
                "UPDATE token_usage SET cost_source = 'provider'
                 WHERE session_id IN (SELECT id FROM sessions WHERE provider = 'pi')",
                [],
            )?;
        }
        // v6 → v7: provider-scoped logical source keys.
        if from_ver < 7 {
            self.add_column_if_missing("sessions", "source_key", "TEXT")?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_sessions_source ON sessions(provider, source_key);",
            )?;
        }
        if from_ver < 8 {
            self.add_column_if_missing("token_usage", "fast_usage", "TEXT")?;
            self.add_column_if_missing("sessions", "superseded_by", "INTEGER")?;
        }
        // v8 → v9: canonical project/worktree columns, missing indexes, and
        // zstd-compressed `messages` table + contentless `messages_fts`.
        let mut migrated_fts = false;
        if from_ver < 9 {
            self.add_column_if_missing("sessions", "raw_cwd", "TEXT")?;
            self.add_column_if_missing("sessions", "worktree_name", "TEXT")?;
            self.add_column_if_missing("sessions", "repo_remote", "TEXT")?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_sessions_provider ON sessions(provider);
                 CREATE INDEX IF NOT EXISTS idx_sessions_present  ON sessions(present_on_disk);
                 CREATE INDEX IF NOT EXISTS idx_sessions_source   ON sessions(provider, source_key);
                 CREATE INDEX IF NOT EXISTS idx_sessions_active_provider_ts
                     ON sessions(superseded_by, provider, first_timestamp DESC);
                 CREATE INDEX IF NOT EXISTS idx_sessions_activity_ts
                     ON sessions(COALESCE(last_timestamp, first_timestamp));
                 CREATE INDEX IF NOT EXISTS idx_token_usage_cost_source
                     ON token_usage(cost_source);",
            )?;
            migrated_fts = self.migrate_messages_fts_v9()?;
        }
        // v9 → v10: targeted covering indexes for fast summary, model, and
        // median turn-duration queries.
        if from_ver < 10 {
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_sessions_active_activity
                     ON sessions(superseded_by, COALESCE(last_timestamp, first_timestamp));
                 CREATE INDEX IF NOT EXISTS idx_token_usage_model_session
                     ON token_usage(model, session_id);
                 CREATE INDEX IF NOT EXISTS idx_turn_durations_duration
                     ON turn_durations(duration_ms, session_rowid);",
            )?;
        }
        // v10 → v11: NULL preserves unknown coverage for retained usage.
        if from_ver < 11 {
            self.add_column_if_missing("token_usage", "cache_write_reported", "INTEGER")?;
            self.add_column_if_missing("token_usage", "cache_write_unreported", "INTEGER")?;
        }
        // v11 → v12: remember the (size, mtime) of the last cache-write backfill
        // attempt so legacy rows that can never match are not re-parsed forever.
        if from_ver < 12 {
            self.add_column_if_missing("sessions", "cache_write_backfill_fp", "TEXT")?;
        }
        // v12 → v13: first-class multi-host support. Local rows store the empty
        // sentinel `host = ''` (resolved to `local_host` at query time); remote
        // rows store their canonical remote host label (e.g. `hal9000`, `plato`).
        if from_ver < 13 {
            self.add_column_if_missing("sessions", "host", "TEXT NOT NULL DEFAULT ''")?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_sessions_host ON sessions(host);
                 CREATE INDEX IF NOT EXISTS idx_sessions_host_provider ON sessions(host, provider);",
            )?;
        }
        // v13 → v14: materialize `sessions.is_usage_primary`, `logical_session_key`,
        // and per-session token/cost rollups (kept ACID-consistent by triggers) +
        // covering indexes, dropping superseded single-column prefix indexes.
        // Also upgrades pre-release v14 DBs that lack `logical_session_key`.
        let needs_v14_upgrade =
            from_ver < 14 || !self.column_exists("sessions", "logical_session_key")?;
        if needs_v14_upgrade {
            self.migrate_to_v14()?;
        }
        // v14 → v15: store each overridden row's true pre-override canonical
        // project root in `sessions.base_project_name` so adding, retargeting,
        // or removing `config.json` `projects` overrides is reversible and
        // never pollutes root seeding.
        if from_ver < 15 {
            self.add_column_if_missing("sessions", "base_project_name", "TEXT")?;
            self.backfill_v15_base_projects()?;
        }
        Ok((migrated_fts, needs_v14_upgrade))
    }

    fn migrate_to_v14(&self) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (col, decl) in [
            ("is_usage_primary", "INTEGER NOT NULL DEFAULT 1"),
            ("total_cost_usd", "REAL NOT NULL DEFAULT 0.0"),
            ("total_input_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("total_output_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("total_cache_creation_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("total_cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("cw_reported", "INTEGER NOT NULL DEFAULT 0"),
            ("cw_unreported", "INTEGER NOT NULL DEFAULT 0"),
            ("cw_unknown", "INTEGER NOT NULL DEFAULT 0"),
            ("models_summary", "TEXT"),
            ("logical_session_key", "TEXT NOT NULL DEFAULT ''"),
        ] {
            if !self.column_exists("sessions", col)? {
                tx.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {col} {decl};"))?;
            }
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_sessions_host;
             DROP INDEX IF EXISTS idx_sessions_provider;
             DROP INDEX IF EXISTS idx_token_usage_session;
             DROP INDEX IF EXISTS idx_token_usage_session_model;
             DROP INDEX IF EXISTS idx_tool_calls_session;
             DROP INDEX IF EXISTS idx_tool_calls_session_name;
             DROP INDEX IF EXISTS idx_stop_reasons_session;
             DROP INDEX IF EXISTS idx_file_mods_session;
             DROP INDEX IF EXISTS idx_pr_links_session;
             DROP INDEX IF EXISTS idx_thinking_session;
             DROP INDEX IF EXISTS idx_turn_durations_session;
             DROP INDEX IF EXISTS idx_token_usage_covering;
             DROP INDEX IF EXISTS idx_pr_links_session_covering;",
        )?;
        tx.execute_batch(V14_COVERING_INDEXES_SQL)?;
        tx.execute_batch(&v14_backfill_sql())?;
        refresh_usage_primary(&tx)?;
        tx.commit()?;
        let _ = self.conn.execute_batch("ANALYZE;");
        Ok(())
    }

    /// Non-destructively recompute all materialized `sessions` rollup columns,
    /// `logical_session_key`, and `is_usage_primary` from `token_usage` in a
    /// single `IMMEDIATE` transaction. Never deletes retained off-disk history.
    /// Returns the number of drifted sessions repaired.
    pub fn repair_rollups(&mut self) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        let drifted = self.check_rollup_drift()?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(V14_COVERING_INDEXES_SQL)?;
        tx.execute_batch(&v14_backfill_sql())?;
        refresh_usage_primary(&tx)?;
        tx.commit()?;
        self.install_rollup_triggers(false)?;
        Ok(drifted)
    }

    /// Migrate legacy v1–v8 `messages_fts(session_id, message_type, content, timestamp)`
    /// into zstd-compressed `messages` + contentless `messages_fts(content)` in
    /// bounded chunks so even multi-GB databases migrate cleanly with low RAM.
    pub(super) fn migrate_messages_fts_v9(&self) -> Result<bool> {
        let fts_sql: Option<String> = self
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
                [],
                |r| r.get(0),
            )
            .ok();

        match fts_sql.as_deref() {
            None => {
                self.conn.execute_batch(
                    "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                         content,
                         content = '',
                         contentless_delete = 1,
                         tokenize = 'porter unicode61'
                     );",
                )?;
                return Ok(false);
            }
            Some(sql) if !sql.contains("session_id") => {
                // Already migrated to v9 contentless FTS5.
                return Ok(false);
            }
            Some(_) => {}
        }

        // Migrate legacy rows in chunks inside a single transaction.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS trg_messages_ad;
             DELETE FROM messages;
             DROP TABLE IF EXISTS messages_fts_v9;
             CREATE VIRTUAL TABLE messages_fts_v9 USING fts5(
                 content,
                 content = '',
                 contentless_delete = 1,
                 tokenize = 'porter unicode61'
             );",
        )?;

        const CHUNK: i64 = 25_000;
        let mut last_rowid: i64 = 0;
        loop {
            let batch: Vec<(i64, i64, String, String, Option<i64>)> = {
                let mut sel = tx.prepare_cached(
                    "SELECT f.rowid, CAST(f.session_id AS INTEGER),
                            COALESCE(f.message_type, 'assistant'),
                            COALESCE(f.content, ''),
                            CASE WHEN typeof(f.timestamp) = 'integer' THEN f.timestamp
                                 WHEN typeof(f.timestamp) = 'text' AND f.timestamp GLOB '[0-9]*'
                                      THEN CAST(f.timestamp AS INTEGER)
                                 ELSE NULL END
                     FROM messages_fts f
                     WHERE f.rowid > ?
                       AND EXISTS (SELECT 1 FROM sessions s WHERE s.id = CAST(f.session_id AS INTEGER))
                     ORDER BY f.rowid ASC
                     LIMIT ?",
                )?;
                sel.query_map(params![last_rowid, CHUNK], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if batch.is_empty() {
                break;
            }
            last_rowid = batch.last().map(|r| r.0).unwrap_or(last_rowid);

            let mut ins_msg = tx.prepare_cached(
                "INSERT INTO messages (session_id, message_type, timestamp, content_zstd)
                 VALUES (?, ?, ?, ?)",
            )?;
            let mut ins_fts =
                tx.prepare_cached("INSERT INTO messages_fts_v9 (rowid, content) VALUES (?, ?)")?;
            for (_, sid, msg_type, content, ts) in batch {
                let blob = compress_message(&content)?;
                ins_msg.execute(params![sid, encode_msg_type(&msg_type), ts, blob])?;
                let new_id = tx.last_insert_rowid();
                ins_fts.execute(params![new_id, content])?;
            }
        }

        tx.execute_batch(
            "DROP TABLE messages_fts;
             ALTER TABLE messages_fts_v9 RENAME TO messages_fts;
             INSERT INTO messages_fts(messages_fts) VALUES('optimize');",
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Normalize existing `sessions` rows through the 4-layer Git-first project
    /// & worktree resolver in place, preserving `raw_cwd` and rolling worktrees
    /// into their canonical repository root.
    ///
    /// - Full pass runs only when `PROJECT_NORMALIZATION_REVISION` advances.
    /// - When only `config.json` `projects` overrides changed (`project_overrides_fp`),
    ///   reapplies overrides reversibly via `sessions.base_project_name` without
    ///   disturbing unrelated rows, worktree labels, or stored git remotes.
    pub(super) fn maybe_normalize_projects(&self) -> Result<()> {
        if self.meta_get("v15_base_backfill_pending").as_deref() == Some("1") {
            self.backfill_v15_base_projects()?;
        }
        let stored: i64 = self
            .meta_get("project_normalization_revision")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let current_fp = crate::config::active_project_overrides_fingerprint();
        let stored_fp = self.meta_get("project_overrides_fp").unwrap_or_default();
        let full_pass = stored < PROJECT_NORMALIZATION_REVISION;
        if !full_pass && stored_fp == current_fp {
            return Ok(());
        }

        let overrides = match crate::config::source_config() {
            Ok(c) => c.projects,
            Err(_) => {
                // Never treat an unreadable/malformed config as "all overrides
                // removed" during an open-time pass (library callers may not
                // have validated config up front).
                if !full_pass {
                    return Ok(());
                }
                BTreeMap::new()
            }
        };

        if !full_pass {
            return self.reapply_project_overrides(&overrides, &current_fp);
        }

        let mut local_resolver = ProjectResolver::new(&overrides);
        let mut remote_resolver = ProjectResolver::new_remote(&overrides);
        let target_info =
            super::project_overrides::analyze_override_targets(&self.conn, &overrides)?;
        super::project_overrides::seed_resolvers_with_target_info(
            &self.conn,
            &mut local_resolver,
            &mut remote_resolver,
            &target_info,
        )?;

        let rows = self.load_project_norm_rows()?;
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut upd = tx.prepare_cached(
                "UPDATE sessions
                 SET raw_cwd = ?, project_name = ?, base_project_name = ?, worktree_name = ?, repo_remote = ?
                 WHERE id = ?",
            )?;
            for (id, host, raw_cwd, current_project, current_worktree, repo_remote, pr_repo) in rows
            {
                let hint = repo_remote.as_deref().or(pr_repo.as_deref());
                let resolved = if host.is_empty() {
                    local_resolver.resolve(&raw_cwd, hint)
                } else {
                    remote_resolver.resolve(&raw_cwd, hint)
                };
                let clean_raw = crate::project::clean_path_str(&raw_cwd);
                let cur_proj_str = current_project.as_deref().unwrap_or("");
                let clean_proj = crate::project::clean_path_str(cur_proj_str);
                if !cur_proj_str.is_empty()
                    && super::project_overrides::is_raw_fallback_overwriting_stored(
                        &resolved.pre_override_root,
                        &resolved.project_root,
                        &clean_raw,
                        &clean_proj,
                    )
                {
                    continue;
                }
                let true_base = resolved
                    .pre_override_root
                    .as_deref()
                    .unwrap_or(&resolved.project_root);
                if resolved.worktree_name.is_none() && !true_base.is_empty() {
                    remote_resolver.register_known_root(true_base, resolved.repo_remote.as_deref());
                }
                let new_project = if resolved.project_root.is_empty() {
                    cur_proj_str.to_string()
                } else {
                    resolved.project_root
                };
                let new_remote = repo_remote.or(resolved.repo_remote);
                let new_worktree = resolved.worktree_name.or(current_worktree);
                upd.execute(params![
                    resolved.raw_cwd,
                    new_project,
                    resolved.pre_override_root,
                    new_worktree,
                    new_remote,
                    id,
                ])?;
            }
        }
        refresh_usage_primary(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('project_normalization_revision', ?)",
            params![PROJECT_NORMALIZATION_REVISION.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('project_overrides_fp', ?)",
            params![current_fp],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn load_project_norm_rows(&self) -> Result<Vec<ProjectNormRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id,
                    s.host,
                    COALESCE(s.raw_cwd, s.project_name),
                    s.project_name,
                    s.worktree_name,
                    s.repo_remote,
                    (SELECT p.pr_repository FROM pr_links p
                     WHERE p.session_rowid = s.id AND p.pr_repository != ''
                     LIMIT 1)
             FROM sessions s",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

type ProjectNormRow = (
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);
