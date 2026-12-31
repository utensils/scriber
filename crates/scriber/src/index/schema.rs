use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::helpers::{
    CLAUDEX_TWIN_DEDUP_REVISION, CODEX_FORK_MODEL_REVISION, CORRUPT_EPOCH_DURATION_THRESHOLD_MS,
    CURSOR_CORRUPT_TURN_CLEANUP_REVISION, PRICING_REVISION, PROJECT_NORMALIZATION_REVISION,
    SCHEMA_VERSION,
};
use super::{IndexLockGuard, IndexStore};

impl IndexStore {
    pub(super) fn is_wal_mode(&self) -> bool {
        self.conn
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .map(|mode| mode.eq_ignore_ascii_case("wal"))
            .unwrap_or(false)
    }

    pub(super) fn schema_is_current(&self) -> bool {
        let stored_version: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse().ok());

        let triggers_present: bool = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger'
                   AND name IN ('trg_messages_ad', 'trg_tu_ai', 'trg_tu_au', 'trg_tu_ad',
                                'trg_sessions_lsk_ai', 'trg_sessions_lsk_au')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            == 6;
        let has_logical_key = self
            .column_exists("sessions", "logical_session_key")
            .unwrap_or(false);

        stored_version == Some(SCHEMA_VERSION)
            && triggers_present
            && has_logical_key
            && self
                .meta_get("pricing_revision")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                >= PRICING_REVISION
            && self.meta_get("pricing_overrides_fp").unwrap_or_default()
                == crate::types::active_pricing_overrides_fingerprint()
            && self.meta_get("codex_identity_revision").as_deref() == Some("1")
            && !self.codex_fork_model_revision_is_stale()
            && self
                .meta_get("project_normalization_revision")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                >= PROJECT_NORMALIZATION_REVISION
            && self.meta_get("claudex_path_migration").as_deref() == Some("1")
            && self
                .meta_get("claudex_twin_dedup_revision")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                >= CLAUDEX_TWIN_DEDUP_REVISION
            && self
                .meta_get("cursor_corrupt_turn_cleanup_revision")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                >= CURSOR_CORRUPT_TURN_CLEANUP_REVISION
    }

    pub(super) fn ensure_wal_and_schema(&self, held_lock: Option<IndexLockGuard>) -> Result<()> {
        // Forward-version guard (H4): refuse to open a database created by a
        // newer scriber schema so an older binary can never downgrade
        // `schema_version` or corrupt remote-host rows.
        if let Some(stored_version) = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            && stored_version > SCHEMA_VERSION
        {
            anyhow::bail!(
                "index database schema v{stored_version} is newer than this scriber binary (v{SCHEMA_VERSION}); upgrade scriber before reading or writing this index"
            );
        }

        // Fast read-only check: if the DB is already in WAL mode and at the
        // latest schema, pricing, codex identity/fork, and project normalization
        // revisions, return immediately with ZERO write locks and ZERO DDL.
        if self.is_wal_mode() && self.schema_is_current() {
            return Ok(());
        }

        // Serialize WAL transition, schema creation, and one-time migrations
        // across concurrent processes, reusing `held_lock` if cold-start open
        // already acquired it.
        let _lock = match held_lock {
            Some(guard) => Some(guard),
            None => self.acquire_write_lock()?,
        };
        // Detect pre-existing databases even if `meta('schema_version')` was deleted.
        let has_existing_sessions_table: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        // Fresh DB: enable incremental auto-vacuum before switching journal_mode
        // or creating tables (SQLite only applies auto_vacuum before page 1 is written).
        if !has_existing_sessions_table {
            let _ = self.conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;");
        }
        if !self.is_wal_mode() {
            self.conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        }
        if self.schema_is_current() {
            return Ok(());
        }

        let stored_version: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse().ok());

        // The index is retentive: archived or deleted sessions cannot be
        // rebuilt from source, so schema bumps always migrate non-destructively.
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id              INTEGER PRIMARY KEY,
                project_name    TEXT    NOT NULL,
                file_path       TEXT    NOT NULL UNIQUE,
                file_size       INTEGER NOT NULL,
                file_mtime      INTEGER NOT NULL,
                session_id      TEXT,
                parent_session_id TEXT,
                first_timestamp INTEGER,
                last_timestamp  INTEGER,
                duration_ms     INTEGER NOT NULL DEFAULT 0,
                message_count   INTEGER NOT NULL DEFAULT 0,
                model           TEXT,
                indexed_at      INTEGER NOT NULL,
                provider        TEXT    NOT NULL DEFAULT 'claude',
                present_on_disk INTEGER NOT NULL DEFAULT 1,
                archived_at     INTEGER,
                last_seen       INTEGER,
                extras          TEXT,
                superseded_by   INTEGER,
                source_key      TEXT,
                raw_cwd         TEXT,
                worktree_name   TEXT,
                repo_remote     TEXT,
                cache_write_backfill_fp TEXT,
                host            TEXT    NOT NULL DEFAULT '',
                is_usage_primary INTEGER NOT NULL DEFAULT 1,
                total_cost_usd  REAL    NOT NULL DEFAULT 0.0,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0,
                total_cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                total_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cw_reported     INTEGER NOT NULL DEFAULT 0,
                cw_unreported   INTEGER NOT NULL DEFAULT 0,
                cw_unknown      INTEGER NOT NULL DEFAULT 0,
                models_summary  TEXT,
                logical_session_key TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_project   ON sessions(project_name);
            CREATE INDEX IF NOT EXISTS idx_sessions_timestamp ON sessions(first_timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_sessions_parent    ON sessions(parent_session_id);
            CREATE INDEX IF NOT EXISTS idx_sessions_session_id ON sessions(session_id);
            CREATE TABLE IF NOT EXISTS token_usage (
                session_id            INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                model                 TEXT,
                assistant_message_count INTEGER NOT NULL DEFAULT 0,
                input_tokens          INTEGER NOT NULL DEFAULT 0,
                output_tokens         INTEGER NOT NULL DEFAULT 0,
                cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
                cost_usd              REAL    NOT NULL DEFAULT 0.0,
                inference_geo         TEXT,
                speed                 REAL,
                service_tier          TEXT,
                iterations            INTEGER NOT NULL DEFAULT 0,
                cost_source           TEXT    NOT NULL DEFAULT 'computed',
                fast_usage            TEXT,
                cache_write_reported  INTEGER,
                cache_write_unreported INTEGER
            );
            CREATE TABLE IF NOT EXISTS tool_calls (
                session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                tool_name  TEXT    NOT NULL,
                count      INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS turn_durations (
                session_rowid INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                turn_number   INTEGER NOT NULL,
                duration_ms   INTEGER NOT NULL,
                timestamp     TEXT
            );
            CREATE TABLE IF NOT EXISTS pr_links (
                session_rowid  INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                pr_number      INTEGER NOT NULL DEFAULT 0,
                pr_url         TEXT    NOT NULL DEFAULT '',
                pr_repository  TEXT    NOT NULL DEFAULT '',
                timestamp      TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_pr_links_url     ON pr_links(pr_url);
            CREATE TABLE IF NOT EXISTS file_modifications (
                session_rowid      INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                file_path          TEXT    NOT NULL,
                is_snapshot_update INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_file_mods_path    ON file_modifications(file_path);
            CREATE TABLE IF NOT EXISTS thinking_usage (
                session_rowid   INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                thinking_blocks INTEGER NOT NULL DEFAULT 0,
                thinking_tokens INTEGER
            );
            CREATE TABLE IF NOT EXISTS stop_reasons (
                session_rowid INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                stop_reason   TEXT    NOT NULL,
                count         INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS attachments (
                session_rowid INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                filename      TEXT    NOT NULL,
                mime_type     TEXT    NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_attachments_session ON attachments(session_rowid);
            CREATE TABLE IF NOT EXISTS permission_changes (
                session_rowid INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                mode          TEXT    NOT NULL,
                timestamp     TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_permission_session ON permission_changes(session_rowid);
            CREATE TABLE IF NOT EXISTS messages (
                id           INTEGER PRIMARY KEY,
                session_id   INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                message_type INTEGER NOT NULL,
                timestamp    INTEGER,
                content_zstd BLOB    NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, id);
            "#,
        )?;

        // Apply forward-only migrations for DBs created before the current schema.
        let migrated_v9 = if stored_version.is_some() || has_existing_sessions_table {
            self.migrate_schema(stored_version)?
        } else {
            // Brand-new DB: create the contentless FTS5 table + covering indexes directly.
            self.conn.execute_batch(
                r#"
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    content,
                    content = '',
                    contentless_delete = 1,
                    tokenize = 'porter unicode61'
                );
                CREATE INDEX IF NOT EXISTS idx_sessions_provider ON sessions(provider);
                CREATE INDEX IF NOT EXISTS idx_sessions_present  ON sessions(present_on_disk);
                CREATE INDEX IF NOT EXISTS idx_sessions_source   ON sessions(provider, source_key);
                CREATE INDEX IF NOT EXISTS idx_sessions_host     ON sessions(host);
                CREATE INDEX IF NOT EXISTS idx_sessions_host_provider ON sessions(host, provider);
                CREATE INDEX IF NOT EXISTS idx_sessions_active_primary
                    ON sessions(superseded_by, is_usage_primary, provider, host);
                CREATE INDEX IF NOT EXISTS idx_sessions_active_ts
                    ON sessions(superseded_by, first_timestamp DESC);
                CREATE INDEX IF NOT EXISTS idx_sessions_active_sid
                    ON sessions(superseded_by, session_id);
                CREATE INDEX IF NOT EXISTS idx_sessions_active_provider_ts
                    ON sessions(superseded_by, provider, first_timestamp DESC);
                CREATE INDEX IF NOT EXISTS idx_sessions_activity_ts
                    ON sessions(COALESCE(last_timestamp, first_timestamp));
                CREATE INDEX IF NOT EXISTS idx_sessions_active_activity
                    ON sessions(superseded_by, COALESCE(last_timestamp, first_timestamp));
                CREATE INDEX IF NOT EXISTS idx_token_usage_cost_source ON token_usage(cost_source);
                CREATE INDEX IF NOT EXISTS idx_token_usage_model_session
                    ON token_usage(model, session_id);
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
                CREATE INDEX IF NOT EXISTS idx_turn_durations_duration
                    ON turn_durations(duration_ms, session_rowid);
                "#,
            )?;
            false
        };

        // Ensure FTS, per-session token rollups, and logical_session_key stay
        // transactionally in sync even across ON DELETE CASCADE or direct SQL updates.
        self.install_rollup_triggers()?;

        if stored_version != Some(SCHEMA_VERSION) {
            self.conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?)",
                params![SCHEMA_VERSION.to_string()],
            )?;
        }

        // Reprice retained rows in place if the pricing table advanced.
        self.maybe_reprice()?;
        self.reconcile_codex_identities()?;
        self.ensure_codex_fork_models_fresh()?;
        self.maybe_normalize_projects()?;
        self.migrate_legacy_claudex_paths()?;
        self.dedup_legacy_claudex_twins()?;
        self.maybe_cleanup_corrupt_cursor_turns()?;
        if self.meta_get("local_host").is_none() {
            self.conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('local_host', ?)",
                params![self.local_host],
            )?;
        }

        // After migrating legacy v8 FTS content into compressed `messages`,
        // reclaim the ~1 GB of freed pages once so the DB shrinks immediately.
        if migrated_v9 {
            let _ = self
                .conn
                .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;");
        }

        Ok(())
    }

    pub(super) fn maybe_cleanup_corrupt_cursor_turns(&self) -> Result<()> {
        let stored = self
            .meta_get("cursor_corrupt_turn_cleanup_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if stored >= CURSOR_CORRUPT_TURN_CLEANUP_REVISION {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM turn_durations
             WHERE (duration_ms >= ? OR duration_ms < 0)
               AND session_rowid IN (SELECT id FROM sessions WHERE provider = 'cursor')",
            params![CORRUPT_EPOCH_DURATION_THRESHOLD_MS],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('cursor_corrupt_turn_cleanup_revision', ?)",
            params![CURSOR_CORRUPT_TURN_CLEANUP_REVISION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Lightweight read-only check for whether opening `db_path` will run a
    /// one-time schema/compression/normalization upgrade (used by the CLI to
    /// display a progress spinner before `IndexStore::open()` blocks).
    pub fn needs_upgrade_at(db_path: &Path) -> bool {
        if !std::fs::metadata(db_path)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
        {
            return false;
        }
        let Ok(conn) = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return false;
        };
        let get = |k: &str| -> Option<String> {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", params![k], |r| {
                r.get(0)
            })
            .ok()
        };
        let schema_ok =
            get("schema_version").and_then(|s| s.parse::<i64>().ok()) == Some(SCHEMA_VERSION);
        let triggers_ok = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger'
                   AND name IN ('trg_messages_ad', 'trg_tu_ai', 'trg_tu_au', 'trg_tu_ad',
                                'trg_sessions_lsk_ai', 'trg_sessions_lsk_au')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            == 6;
        let pricing_ok = get("pricing_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            >= PRICING_REVISION
            && get("pricing_overrides_fp").unwrap_or_default()
                == crate::types::active_pricing_overrides_fingerprint();
        let codex_id_ok = get("codex_identity_revision").as_deref() == Some("1");
        let codex_fork_ok = get("codex_fork_model_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            >= CODEX_FORK_MODEL_REVISION;
        let norm_ok = get("project_normalization_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            >= PROJECT_NORMALIZATION_REVISION;
        let path_ok = get("claudex_path_migration").as_deref() == Some("1");
        let twin_ok = get("claudex_twin_dedup_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            >= CLAUDEX_TWIN_DEDUP_REVISION;
        let cursor_turn_ok = get("cursor_corrupt_turn_cleanup_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            >= CURSOR_CORRUPT_TURN_CLEANUP_REVISION;
        !(schema_ok
            && triggers_ok
            && pricing_ok
            && codex_id_ok
            && codex_fork_ok
            && norm_ok
            && path_ok
            && twin_ok
            && cursor_turn_ok)
    }

    pub(super) fn install_rollup_triggers(&self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS trg_messages_ad AFTER DELETE ON messages BEGIN
                 DELETE FROM messages_fts WHERE rowid = old.id;
             END;
             CREATE TRIGGER IF NOT EXISTS trg_tu_ai AFTER INSERT ON token_usage BEGIN
                 UPDATE sessions SET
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
                         FROM token_usage WHERE session_id = NEW.session_id
                     )
                 WHERE id = NEW.session_id;
             END;
             DROP TRIGGER IF EXISTS trg_tu_au;
             CREATE TRIGGER trg_tu_au AFTER UPDATE OF session_id, model, input_tokens,
                 output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd,
                 cache_write_reported, cache_write_unreported ON token_usage BEGIN
                 UPDATE sessions SET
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
                         FROM token_usage WHERE session_id = NEW.session_id
                     )
                 WHERE id = NEW.session_id;
                 UPDATE sessions SET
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
                         FROM token_usage WHERE session_id = OLD.session_id
                     )
                 WHERE id = OLD.session_id AND OLD.session_id <> NEW.session_id;
             END;
             CREATE TRIGGER IF NOT EXISTS trg_tu_ad AFTER DELETE ON token_usage BEGIN
                 UPDATE sessions SET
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
                         FROM token_usage WHERE session_id = OLD.session_id
                     )
                 WHERE id = OLD.session_id;
             END;
             CREATE TRIGGER IF NOT EXISTS trg_sessions_lsk_ai AFTER INSERT ON sessions
             WHEN NEW.logical_session_key = '' BEGIN
                 UPDATE sessions
                 SET logical_session_key = NEW.provider || char(31)
                     || COALESCE(CASE WHEN NEW.provider <> 'codex' THEN NEW.parent_session_id END,
                                 NEW.session_id, NEW.file_path)
                 WHERE id = NEW.id;
             END;
             CREATE TRIGGER IF NOT EXISTS trg_sessions_lsk_au
             AFTER UPDATE OF provider, parent_session_id, session_id, file_path ON sessions BEGIN
                 UPDATE sessions
                 SET logical_session_key = NEW.provider || char(31)
                     || COALESCE(CASE WHEN NEW.provider <> 'codex' THEN NEW.parent_session_id END,
                                 NEW.session_id, NEW.file_path)
                 WHERE id = NEW.id;
             END;",
        )?;
        Ok(())
    }
}
