use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::dedup::{SESSION_DEDUP_REVISION, reconcile_duplicate_sessions};
use super::helpers::{
    CLAUDEX_TWIN_DEDUP_REVISION, CODEX_FORK_MODEL_REVISION, CORRUPT_EPOCH_DURATION_THRESHOLD_MS,
    CURSOR_CORRUPT_TURN_CLEANUP_REVISION, PRICING_REVISION, PROJECT_NORMALIZATION_REVISION,
    RETAINED_PROVIDER_COST_REVISION, SCHEMA_VERSION, TRIGGER_REVISION, V14_COVERING_INDEXES_SQL,
    all_v14_covering_indexes_present, logical_key_expr_sql, refresh_usage_primary,
    session_rollup_update_sql,
};
use super::migrate::v14_backfill_sql;
use super::sync_write::repair_retained_opencode_zero_costs_all_hosts;
use super::{IndexLockGuard, IndexStore};

const EXPECTED_TRIGGERS: &[&str] = &[
    "trg_messages_ad",
    "trg_tu_ai",
    "trg_tu_au",
    "trg_tu_ad",
    "trg_sessions_lsk_ai",
    "trg_sessions_lsk_au",
];

fn count_expected_triggers(conn: &Connection) -> i64 {
    let placeholders = vec!["?"; EXPECTED_TRIGGERS.len()].join(", ");
    let sql = format!(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name IN ({placeholders})"
    );
    conn.query_row(
        &sql,
        rusqlite::params_from_iter(EXPECTED_TRIGGERS.iter().copied()),
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// Single source of truth for whether a SQLite index is fully up-to-date
/// (schema version, columns, covering indexes, triggers, pricing, and one-off
/// revisions). Shared by `IndexStore::schema_is_current` and `needs_upgrade_at`.
fn is_schema_current_on(conn: &Connection) -> bool {
    let get = |k: &str| -> Option<String> {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", params![k], |r| {
            r.get(0)
        })
        .ok()
    };
    let get_i64 = |k: &str| get(k).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let (has_logical_key, has_base_project_name) = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut s| {
            let mut lsk = false;
            let mut base_proj = false;
            for name in s
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|r| r.ok())
            {
                if name == "logical_session_key" {
                    lsk = true;
                } else if name == "base_project_name" {
                    base_proj = true;
                }
            }
            Ok((lsk, base_proj))
        })
        .unwrap_or((false, false));

    get_i64("schema_version") == SCHEMA_VERSION
        && has_logical_key
        && has_base_project_name
        && all_v14_covering_indexes_present(conn)
        && count_expected_triggers(conn) == EXPECTED_TRIGGERS.len() as i64
        && get_i64("trigger_revision") >= TRIGGER_REVISION
        && get_i64("pricing_revision") >= PRICING_REVISION
        && get("pricing_overrides_fp").unwrap_or_default()
            == crate::types::active_pricing_overrides_fingerprint()
        && get("codex_identity_revision").as_deref() == Some("1")
        && get_i64("codex_fork_model_revision") >= CODEX_FORK_MODEL_REVISION
        && get_i64("project_normalization_revision") >= PROJECT_NORMALIZATION_REVISION
        && get("v15_base_backfill_pending").as_deref() != Some("1")
        && get("project_overrides_fp").unwrap_or_default()
            == crate::config::active_project_overrides_fingerprint()
        && get("claudex_path_migration").as_deref() == Some("1")
        && get_i64("claudex_twin_dedup_revision") >= CLAUDEX_TWIN_DEDUP_REVISION
        && get_i64("session_dedup_revision") >= SESSION_DEDUP_REVISION
        && get_i64("cursor_corrupt_turn_cleanup_revision") >= CURSOR_CORRUPT_TURN_CLEANUP_REVISION
        && get_i64("retained_provider_cost_revision") >= RETAINED_PROVIDER_COST_REVISION
}

impl IndexStore {
    pub(super) fn is_wal_mode(&self) -> bool {
        self.conn
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .map(|mode| mode.eq_ignore_ascii_case("wal"))
            .unwrap_or(false)
    }

    pub(super) fn schema_is_current(&self) -> bool {
        is_schema_current_on(&self.conn)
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
        self.conn.execute_batch(BASE_SCHEMA_SQL)?;

        // Apply forward-only migrations for DBs created before the current schema.
        let (migrated_v9, backfilled_v14) =
            if stored_version.is_some() || has_existing_sessions_table {
                self.migrate_schema(stored_version)?
            } else {
                // Brand-new DB: create the contentless FTS5 table + covering indexes directly.
                self.conn.execute_batch(FRESH_DB_BASE_INDEXES_SQL)?;
                self.conn.execute_batch(V14_COVERING_INDEXES_SQL)?;
                (false, false)
            };

        // Heal any dropped covering indexes on existing v14 databases.
        if !all_v14_covering_indexes_present(&self.conn) {
            self.conn.execute_batch(V14_COVERING_INDEXES_SQL)?;
        }

        // Ensure FTS, per-session token rollups, and logical_session_key stay
        // transactionally in sync. If triggers were missing or upgraded on an
        // existing DB that didn't just run v14 backfill, recompute rollups in
        // the same atomic transaction so stale trigger output never lingers.
        let stored_trigger_rev = self
            .meta_get("trigger_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let trigger_count = count_expected_triggers(&self.conn);
        let triggers_need_backfill = has_existing_sessions_table
            && !backfilled_v14
            && (stored_trigger_rev < TRIGGER_REVISION
                || trigger_count < EXPECTED_TRIGGERS.len() as i64);
        self.install_rollup_triggers(triggers_need_backfill)?;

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
        self.maybe_reconcile_duplicate_sessions()?;
        self.maybe_cleanup_corrupt_cursor_turns()?;
        self.maybe_repair_retained_provider_costs()?;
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

    pub(super) fn maybe_reconcile_duplicate_sessions(&self) -> Result<()> {
        let stored = self
            .meta_get("session_dedup_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if stored >= SESSION_DEDUP_REVISION {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let _ = reconcile_duplicate_sessions(&tx, None)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('session_dedup_revision', ?)",
            params![SESSION_DEDUP_REVISION.to_string()],
        )?;
        tx.commit()?;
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

    pub(super) fn maybe_repair_retained_provider_costs(&self) -> Result<()> {
        let stored = self
            .meta_get("retained_provider_cost_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if stored >= RETAINED_PROVIDER_COST_REVISION {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let _ = repair_retained_opencode_zero_costs_all_hosts(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('retained_provider_cost_revision', ?)",
            params![RETAINED_PROVIDER_COST_REVISION.to_string()],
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
        !is_schema_current_on(&conn)
    }

    pub(super) fn install_rollup_triggers(&self, backfill_existing: bool) -> Result<()> {
        let upd_new = session_rollup_update_sql("NEW.session_id", "");
        let upd_old_moved =
            session_rollup_update_sql("OLD.session_id", " AND OLD.session_id <> NEW.session_id");
        let upd_old = session_rollup_update_sql("OLD.session_id", "");
        let lsk_new = logical_key_expr_sql("NEW.");

        // Always drop and recreate all triggers when installing/upgrading so
        // trigger body fixes (tracked by `TRIGGER_REVISION`) reach existing DBs.
        // `trg_tu_ai` uses O(1) incremental arithmetic (zero `token_usage`
        // re-scan per insert) so bulk ingest stays fast even on multi-model
        // sessions; `trg_tu_au` / `trg_tu_ad` recompute via the covering index.
        let ddl = format!(
            "DROP TRIGGER IF EXISTS trg_messages_ad;
             CREATE TRIGGER trg_messages_ad AFTER DELETE ON messages BEGIN
                 DELETE FROM messages_fts WHERE rowid = old.id;
             END;
             DROP TRIGGER IF EXISTS trg_tu_ai;
             CREATE TRIGGER trg_tu_ai AFTER INSERT ON token_usage BEGIN
                 UPDATE sessions
                 SET total_cost_usd = total_cost_usd + COALESCE(NEW.cost_usd, 0.0),
                     total_input_tokens = total_input_tokens + NEW.input_tokens,
                     total_output_tokens = total_output_tokens + NEW.output_tokens,
                     total_cache_creation_tokens = total_cache_creation_tokens + NEW.cache_creation_tokens,
                     total_cache_read_tokens = total_cache_read_tokens + NEW.cache_read_tokens,
                     cw_reported = cw_reported + COALESCE(NEW.cache_write_reported, 0),
                     cw_unreported = cw_unreported + COALESCE(NEW.cache_write_unreported, 0),
                     cw_unknown = cw_unknown + CASE WHEN NEW.cache_write_reported IS NULL THEN 1 ELSE 0 END,
                     models_summary = CASE
                         WHEN NEW.model IS NULL THEN models_summary
                         WHEN models_summary IS NULL OR models_summary = ''
                             THEN NEW.model || char(30) || COALESCE(NEW.cost_usd, 0)
                         ELSE models_summary || char(31) || NEW.model || char(30) || COALESCE(NEW.cost_usd, 0)
                     END
                 WHERE id = NEW.session_id;
             END;
             DROP TRIGGER IF EXISTS trg_tu_au;
             CREATE TRIGGER trg_tu_au AFTER UPDATE OF session_id, model, input_tokens,
                 output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd,
                 cache_write_reported, cache_write_unreported ON token_usage BEGIN
                 {upd_new}
                 {upd_old_moved}
             END;
             DROP TRIGGER IF EXISTS trg_tu_ad;
             CREATE TRIGGER trg_tu_ad AFTER DELETE ON token_usage BEGIN
                 {upd_old}
             END;
             DROP TRIGGER IF EXISTS trg_sessions_lsk_ai;
             CREATE TRIGGER trg_sessions_lsk_ai AFTER INSERT ON sessions
             WHEN NEW.logical_session_key = '' BEGIN
                 UPDATE sessions SET logical_session_key = {lsk_new} WHERE id = NEW.id;
             END;
             DROP TRIGGER IF EXISTS trg_sessions_lsk_au;
             CREATE TRIGGER trg_sessions_lsk_au
             AFTER UPDATE OF provider, parent_session_id, session_id, file_path ON sessions BEGIN
                 UPDATE sessions SET logical_session_key = {lsk_new} WHERE id = NEW.id;
             END;"
        );
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(&ddl)?;
        if backfill_existing {
            tx.execute_batch(&v14_backfill_sql())?;
            refresh_usage_primary(&tx)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('trigger_revision', ?)",
            params![TRIGGER_REVISION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
}

const BASE_SCHEMA_SQL: &str = r#"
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
    logical_session_key TEXT NOT NULL DEFAULT '',
    base_project_name TEXT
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
"#;

const FRESH_DB_BASE_INDEXES_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content,
    content = '',
    contentless_delete = 1,
    tokenize = 'porter unicode61'
);
CREATE INDEX IF NOT EXISTS idx_sessions_present  ON sessions(present_on_disk);
CREATE INDEX IF NOT EXISTS idx_sessions_source   ON sessions(provider, source_key);
CREATE INDEX IF NOT EXISTS idx_sessions_host_provider ON sessions(host, provider);
CREATE INDEX IF NOT EXISTS idx_sessions_activity_ts
    ON sessions(COALESCE(last_timestamp, first_timestamp));
CREATE INDEX IF NOT EXISTS idx_token_usage_cost_source ON token_usage(cost_source);
"#;
