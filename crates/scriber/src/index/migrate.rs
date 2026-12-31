use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::params;

use super::IndexStore;
use super::helpers::{
    CLAUDEX_TWIN_DEDUP_REVISION, PROJECT_NORMALIZATION_REVISION, compress_message, encode_msg_type,
    reconcile_codex_copies, refresh_usage_primary,
};
use crate::project::ProjectResolver;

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
    /// `true` when the heavy v8 → v9 FTS compression migration ran (signaling
    /// `ensure_wal_and_schema` to reclaim freed pages once via `VACUUM`).
    pub(super) fn migrate_schema(&self, from: Option<i64>) -> Result<bool> {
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
            self.add_column_if_missing(
                "sessions",
                "is_usage_primary",
                "INTEGER NOT NULL DEFAULT 1",
            )?;
            self.add_column_if_missing("sessions", "total_cost_usd", "REAL NOT NULL DEFAULT 0.0")?;
            self.add_column_if_missing(
                "sessions",
                "total_input_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            self.add_column_if_missing(
                "sessions",
                "total_output_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            self.add_column_if_missing(
                "sessions",
                "total_cache_creation_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            self.add_column_if_missing(
                "sessions",
                "total_cache_read_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            self.add_column_if_missing("sessions", "cw_reported", "INTEGER NOT NULL DEFAULT 0")?;
            self.add_column_if_missing("sessions", "cw_unreported", "INTEGER NOT NULL DEFAULT 0")?;
            self.add_column_if_missing("sessions", "cw_unknown", "INTEGER NOT NULL DEFAULT 0")?;
            self.add_column_if_missing("sessions", "models_summary", "TEXT")?;
            self.add_column_if_missing(
                "sessions",
                "logical_session_key",
                "TEXT NOT NULL DEFAULT ''",
            )?;
            self.conn.execute_batch(
                "DROP INDEX IF EXISTS idx_token_usage_session;
                 DROP INDEX IF EXISTS idx_token_usage_session_model;
                 DROP INDEX IF EXISTS idx_tool_calls_session;
                 DROP INDEX IF EXISTS idx_tool_calls_session_name;
                 DROP INDEX IF EXISTS idx_stop_reasons_session;
                 DROP INDEX IF EXISTS idx_file_mods_session;
                 DROP INDEX IF EXISTS idx_pr_links_session;
                 DROP INDEX IF EXISTS idx_thinking_session;
                 DROP INDEX IF EXISTS idx_turn_durations_session;
                 DROP INDEX IF EXISTS idx_token_usage_covering;
                 DROP INDEX IF EXISTS idx_pr_links_session_covering;
                 CREATE INDEX IF NOT EXISTS idx_sessions_active_primary
                     ON sessions(superseded_by, is_usage_primary, provider, host);
                 CREATE INDEX IF NOT EXISTS idx_sessions_active_ts
                     ON sessions(superseded_by, first_timestamp DESC);
                 CREATE INDEX IF NOT EXISTS idx_sessions_active_sid
                     ON sessions(superseded_by, session_id);
                 CREATE INDEX IF NOT EXISTS idx_token_usage_covering
                     ON token_usage(session_id, model, cost_usd, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cache_write_reported, cache_write_unreported, service_tier, inference_geo, speed, iterations);
                 CREATE INDEX IF NOT EXISTS idx_tool_calls_session_covering
                     ON tool_calls(session_id, tool_name, count);
                 CREATE INDEX IF NOT EXISTS idx_stop_reasons_session_covering
                     ON stop_reasons(session_rowid, stop_reason, count);
                 CREATE INDEX IF NOT EXISTS idx_file_mods_session_covering
                     ON file_modifications(session_rowid, file_path);
                 CREATE INDEX IF NOT EXISTS idx_pr_links_session_covering
                     ON pr_links(session_rowid, pr_number, pr_url, pr_repository, timestamp);
                 CREATE INDEX IF NOT EXISTS idx_thinking_session_covering
                     ON thinking_usage(session_rowid, thinking_blocks);
                 CREATE INDEX IF NOT EXISTS idx_turn_durations_session_covering
                     ON turn_durations(session_rowid, duration_ms);
                 UPDATE sessions
                 SET logical_session_key = provider || char(31)
                     || COALESCE(CASE WHEN provider <> 'codex' THEN parent_session_id END,
                                 session_id, file_path),
                     (total_cost_usd, total_input_tokens, total_output_tokens,
                      total_cache_creation_tokens, total_cache_read_tokens,
                      cw_reported, cw_unreported, cw_unknown, models_summary) = (
                     SELECT COALESCE(SUM(cost_usd), 0.0),
                            COALESCE(SUM(input_tokens), 0),
                            COALESCE(SUM(output_tokens), 0),
                            COALESCE(SUM(cache_creation_tokens), 0),
                            COALESCE(SUM(cache_read_tokens), 0),
                            COALESCE(SUM(cache_write_reported), 0),
                            COALESCE(SUM(cache_write_unreported), 0),
                            COUNT(*) - COUNT(cache_write_reported),
                            GROUP_CONCAT(CASE WHEN model IS NOT NULL THEN model || char(30) || COALESCE(cost_usd, 0) END, char(31))
                     FROM token_usage
                     WHERE session_id = sessions.id
                 );",
            )?;
            refresh_usage_primary(&self.conn)?;
            let _ = self.conn.execute_batch("ANALYZE;");
        }
        Ok(migrated_fts)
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
    pub(super) fn maybe_normalize_projects(&self) -> Result<()> {
        let stored: i64 = self
            .meta_get("project_normalization_revision")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if stored >= PROJECT_NORMALIZATION_REVISION {
            return Ok(());
        }

        let overrides = crate::config::source_config()
            .map(|c| c.projects)
            .unwrap_or_default();
        let mut local_resolver = ProjectResolver::new(&overrides);
        let mut remote_resolver = ProjectResolver::new_remote(&overrides);

        type ProjectNormRow = (
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<ProjectNormRow> = {
            let mut stmt = self.conn.prepare(
                "SELECT s.id,
                        s.host,
                        COALESCE(s.raw_cwd, s.project_name),
                        s.project_name,
                        s.repo_remote,
                        (SELECT p.pr_repository FROM pr_links p
                         WHERE p.session_rowid = s.id AND p.pr_repository != ''
                         LIMIT 1)
                 FROM sessions s",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        // Pass 1: seed known canonical roots deterministically (prefer primary
        // roots with highest session count and shortest paths so secondary
        // clones or subdirectories never hijack `known_by_remote`).
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for (_, _, raw_cwd, _, _, _) in &rows {
            *counts.entry(raw_cwd.as_str()).or_insert(0) += 1;
        }
        let mut seed_order: Vec<usize> = (0..rows.len()).collect();
        seed_order.sort_by(|&a, &b| {
            let ca = counts.get(rows[a].2.as_str()).copied().unwrap_or(0);
            let cb = counts.get(rows[b].2.as_str()).copied().unwrap_or(0);
            cb.cmp(&ca)
                .then_with(|| rows[a].2.len().cmp(&rows[b].2.len()))
                .then_with(|| rows[a].2.cmp(&rows[b].2))
        });
        for idx in seed_order {
            let (_, host, raw_cwd, _, repo_remote, pr_repo) = &rows[idx];
            let hint = repo_remote.as_deref().or(pr_repo.as_deref());
            if host.is_empty() {
                local_resolver.register_known_root(raw_cwd, hint);
            }
            remote_resolver.register_known_root(raw_cwd, hint);
        }

        // Pass 2: resolve every row and update in one transaction.
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut upd = tx.prepare_cached(
                "UPDATE sessions
                 SET raw_cwd = ?, project_name = ?, worktree_name = ?, repo_remote = ?
                 WHERE id = ?",
            )?;
            for (id, host, raw_cwd, current_project, repo_remote, pr_repo) in rows {
                let hint = repo_remote.as_deref().or(pr_repo.as_deref());
                let resolved = if host.is_empty() {
                    local_resolver.resolve(&raw_cwd, hint)
                } else {
                    remote_resolver.resolve(&raw_cwd, hint)
                };
                let new_project = if resolved.project_root.is_empty() {
                    current_project.unwrap_or_default()
                } else {
                    resolved.project_root
                };
                upd.execute(params![
                    resolved.raw_cwd,
                    new_project,
                    resolved.worktree_name,
                    resolved.repo_remote,
                    id,
                ])?;
            }
        }
        refresh_usage_primary(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('project_normalization_revision', ?)",
            params![PROJECT_NORMALIZATION_REVISION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
}
