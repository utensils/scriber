use std::collections::BTreeSet;
use std::fs;

use rusqlite::{Connection, params};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{CodexProvider, Provider};
use tempfile::TempDir;

use crate::seed_store_with_sessions;

fn normalize_ddl(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sqlite_objects(conn: &Connection, kind: &str) -> BTreeSet<(String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT name, COALESCE(sql, '') FROM sqlite_master
             WHERE type = ? AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'messages_fts_%'
             ORDER BY name",
        )
        .unwrap();
    stmt.query_map([kind], |r| {
        Ok((
            r.get::<_, String>(0)?,
            normalize_ddl(&r.get::<_, String>(1)?),
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<BTreeSet<_>>>()
    .unwrap()
}

#[test]
fn schema_v15_covering_indexes_triggers_and_cleanup_exist() {
    let (_tmp, db_path, store) = seed_store_with_sessions(5);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
    let conn = Connection::open(&db_path).unwrap();

    let version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "15");
    let trig_rev: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'trigger_revision'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trig_rev, "2");

    let indexes: BTreeSet<String> = sqlite_objects(&conn, "index")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for idx in [
        "idx_sessions_active_primary",
        "idx_sessions_active_ts",
        "idx_sessions_active_sid",
        "idx_token_usage_covering",
        "idx_tool_calls_session_covering",
        "idx_stop_reasons_session_covering",
        "idx_file_mods_session_covering",
        "idx_pr_links_session_covering",
        "idx_thinking_session_covering",
        "idx_turn_durations_session_covering",
    ] {
        assert!(indexes.contains(idx), "missing Schema v15 index `{idx}`");
    }

    for dropped in [
        "idx_sessions_host",
        "idx_sessions_provider",
        "idx_token_usage_session",
        "idx_token_usage_session_model",
        "idx_tool_calls_session",
        "idx_tool_calls_session_name",
        "idx_stop_reasons_session",
        "idx_file_mods_session",
        "idx_pr_links_session",
        "idx_thinking_session",
        "idx_turn_durations_session",
    ] {
        assert!(
            !indexes.contains(dropped),
            "redundant prefix index `{dropped}` should not exist"
        );
    }

    let triggers_map: std::collections::BTreeMap<String, String> =
        sqlite_objects(&conn, "trigger").into_iter().collect();
    for trg in [
        "trg_messages_ad",
        "trg_tu_ai",
        "trg_tu_au",
        "trg_tu_ad",
        "trg_sessions_lsk_ai",
        "trg_sessions_lsk_au",
    ] {
        assert!(
            triggers_map.contains_key(trg),
            "missing Schema v15 trigger `{trg}`"
        );
    }
    // Fingerprint ALL 6 trigger bodies with FNV-1a and pin against TRIGGER_REVISION=2
    // so editing ANY trigger without bumping `TRIGGER_REVISION` and updating this
    // pin fails CI loudly.
    let mut hash: u64 = 0xcbf29ce484222325;
    for (name, body) in &triggers_map {
        for b in name
            .bytes()
            .chain([0u8])
            .chain(body.bytes())
            .chain([0xffu8])
        {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    const EXPECTED_TRIGGER_REV_2_FNV1A: u64 = 0xb56c_d8a8_d064_e824;
    assert_eq!(
        (trig_rev.as_str(), hash),
        ("2", EXPECTED_TRIGGER_REV_2_FNV1A),
        "Trigger DDL changed without bumping TRIGGER_REVISION or updating fingerprint (got {hash:#018x})"
    );

    let ai_sql = &triggers_map["trg_tu_ai"];
    assert!(
        ai_sql.contains("total_cost_usd = total_cost_usd + COALESCE(NEW.cost_usd, 0.0)")
            && !ai_sql.contains("FROM token_usage"),
        "trg_tu_ai must stay O(1) incremental without re-scanning token_usage: {ai_sql}"
    );
}

#[test]
fn rollup_triggers_handle_updates_reparenting_null_models_out_of_order_and_cascade() {
    let (_tmp, db_path, store) = seed_store_with_sessions(3);
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

    let sids: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let (s1, s2, s3) = (sids[0], sids[1], sids[2]);

    conn.execute(
        "UPDATE token_usage SET cost_usd = 42.5, input_tokens = 9999 WHERE session_id = ?",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // Updating a non-rollup column (`speed`) keeps rollups intact.
    conn.execute(
        "UPDATE token_usage SET speed = 88.0 WHERE session_id = ?",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // Out-of-alphabetical raw SQL inserts stay O(1) incremental and 0 drift.
    conn.execute(
        "INSERT INTO token_usage
         (session_id, model, input_tokens, output_tokens, cache_creation_tokens,
          cache_read_tokens, cost_usd, cost_source, cache_write_reported, cache_write_unreported)
         VALUES (?, 'aaa-first-model', 100, 10, 0, 0, 0.25, 'computed', 1, 0)",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // Reparenting `token_usage.session_id` updates BOTH `OLD.session_id` and `NEW.session_id`.
    conn.execute(
        "UPDATE token_usage SET session_id = ? WHERE session_id = ?",
        params![s2, s1],
    )
    .unwrap();
    let s1_cost: f64 = conn
        .query_row(
            "SELECT total_cost_usd FROM sessions WHERE id = ?",
            [s1],
            |r| r.get(0),
        )
        .unwrap();
    assert!(s1_cost.abs() < 1e-9);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // NULL model row inserts cleanly without breaking `models_summary` or cost sums.
    conn.execute(
        "INSERT INTO token_usage
         (session_id, model, input_tokens, output_tokens, cache_creation_tokens,
          cache_read_tokens, cost_usd, cost_source, cache_write_reported, cache_write_unreported)
         VALUES (?, NULL, 300, 50, 0, 0, 1.25, 'computed', 0, 1)",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // `ON DELETE CASCADE` removes dependent rows cleanly.
    conn.execute("DELETE FROM sessions WHERE id = ?", [s3])
        .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
}

#[test]
fn trigger_upgrade_or_missing_trigger_automatically_backfills_stale_rollups() {
    let (_tmp, db_path, store) = seed_store_with_sessions(2);
    drop(store);

    // Simulate a faulty prior trigger writing wrong rolled-up cost, then reset
    // `trigger_revision` (mimicking a binary bump of `TRIGGER_REVISION`).
    let conn = Connection::open(&db_path).unwrap();
    conn.execute("UPDATE sessions SET total_cost_usd = 0.009", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '0' WHERE key = 'trigger_revision'",
        [],
    )
    .unwrap();
    drop(conn);

    // Opening the store must detect the trigger revision mismatch, reinstall
    // triggers, and atomically recompute rollups so stale costs never linger.
    assert!(IndexStore::needs_upgrade_at(&db_path));
    let reopened = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(reopened.check_rollup_drift().unwrap(), 0);
    assert!(!IndexStore::needs_upgrade_at(&db_path));
    let sum = reopened
        .query_cost_summary(None, &ResolvedFilter::default())
        .unwrap();
    assert!(
        sum.cost_usd > 0.01,
        "trigger upgrade must repair stale costs, got {}",
        sum.cost_usd
    );
}

#[test]
fn drift_check_catches_every_materialized_column_and_repair_preserves_retained() {
    let (_tmp, db_path, mut store) = seed_store_with_sessions(2);
    let conn = Connection::open(&db_path).unwrap();
    let sids: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let (s1, s2) = (sids[0], sids[1]);

    // Mark s2 as retained off-disk (`present_on_disk = 0`) to prove repair is non-destructive.
    conn.execute(
        "UPDATE sessions SET present_on_disk = 0, archived_at = 1700000000 WHERE id = ?",
        [s2],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // Corrupt ALL 11 materialized columns one by one and confirm
    // `check_rollup_drift()` catches every single one, then `repair_rollups()`
    // restores 0 drift without deleting retained session `s2`.
    let corruptions = [
        "UPDATE sessions SET total_cost_usd = total_cost_usd + 1.0 WHERE id = ?",
        "UPDATE sessions SET total_input_tokens = 99999 WHERE id = ?",
        "UPDATE sessions SET total_output_tokens = 99999 WHERE id = ?",
        "UPDATE sessions SET total_cache_creation_tokens = 99999 WHERE id = ?",
        "UPDATE sessions SET total_cache_read_tokens = 99999 WHERE id = ?",
        "UPDATE sessions SET cw_reported = 99 WHERE id = ?",
        "UPDATE sessions SET cw_unreported = 99 WHERE id = ?",
        "UPDATE sessions SET cw_unknown = 99 WHERE id = ?",
        "UPDATE sessions SET models_summary = 'corrupt-model' WHERE id = ?",
        "UPDATE sessions SET logical_session_key = 'corrupt-key' WHERE id = ?",
        "UPDATE sessions SET is_usage_primary = 0 WHERE id = ?",
    ];
    for sql in corruptions {
        conn.execute(sql, [s1]).unwrap();
        assert_eq!(
            store.check_rollup_drift().unwrap(),
            1,
            "check_rollup_drift missed corruption: {sql}"
        );
        let repaired = store.repair_rollups().unwrap();
        assert_eq!(repaired, 1, "repair_rollups count mismatch for: {sql}");
        assert_eq!(store.check_rollup_drift().unwrap(), 0);
    }

    let retained: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = ? AND present_on_disk = 0",
            [s2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        retained, 1,
        "repair_rollups must never delete retained rows"
    );
}

#[test]
fn v13_migration_preserves_retained_rows_and_matches_fresh_v15_schema() {
    let tmp = TempDir::new().unwrap();
    let v13_path = tmp.path().join("v13.db");
    {
        let conn = Connection::open(&v13_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '13');
             INSERT INTO meta VALUES ('pricing_revision', '15');
             INSERT INTO meta VALUES ('codex_identity_revision', '1');
             INSERT INTO meta VALUES ('codex_fork_model_revision', '1');
             INSERT INTO meta VALUES ('project_normalization_revision', '1');
             INSERT INTO meta VALUES ('claudex_path_migration', '1');
             INSERT INTO meta VALUES ('claudex_twin_dedup_revision', '1');
             INSERT INTO meta VALUES ('cursor_corrupt_turn_cleanup_revision', '1');
             CREATE TABLE sessions (
                 id INTEGER PRIMARY KEY, project_name TEXT NOT NULL, file_path TEXT NOT NULL UNIQUE,
                 file_size INTEGER NOT NULL, file_mtime INTEGER NOT NULL, session_id TEXT,
                 parent_session_id TEXT, first_timestamp INTEGER, last_timestamp INTEGER,
                 duration_ms INTEGER NOT NULL DEFAULT 0, message_count INTEGER NOT NULL DEFAULT 0,
                 model TEXT, indexed_at INTEGER NOT NULL, provider TEXT NOT NULL DEFAULT 'claude',
                 present_on_disk INTEGER NOT NULL DEFAULT 1, archived_at INTEGER, last_seen INTEGER,
                 extras TEXT, superseded_by INTEGER, source_key TEXT, raw_cwd TEXT,
                 worktree_name TEXT, repo_remote TEXT, cache_write_backfill_fp TEXT,
                 host TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX idx_sessions_project ON sessions(project_name);
             CREATE INDEX idx_sessions_timestamp ON sessions(first_timestamp DESC);
             CREATE INDEX idx_sessions_parent ON sessions(parent_session_id);
             CREATE INDEX idx_sessions_provider ON sessions(provider);
             CREATE INDEX idx_sessions_present ON sessions(present_on_disk);
             CREATE INDEX idx_sessions_source ON sessions(provider, source_key);
             CREATE INDEX idx_sessions_host ON sessions(host);
             CREATE INDEX idx_sessions_host_provider ON sessions(host, provider);
             CREATE INDEX idx_sessions_active_provider_ts ON sessions(superseded_by, provider, first_timestamp DESC);
             CREATE INDEX idx_sessions_activity_ts ON sessions(COALESCE(last_timestamp, first_timestamp));
             CREATE INDEX idx_sessions_active_activity ON sessions(superseded_by, COALESCE(last_timestamp, first_timestamp));
             CREATE TABLE token_usage (
                 session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 model TEXT, assistant_message_count INTEGER NOT NULL DEFAULT 0,
                 input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                 cache_creation_tokens INTEGER NOT NULL DEFAULT 0, cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                 cost_usd REAL NOT NULL DEFAULT 0.0, inference_geo TEXT, speed REAL,
                 service_tier TEXT, iterations INTEGER NOT NULL DEFAULT 0,
                 cost_source TEXT NOT NULL DEFAULT 'computed', fast_usage TEXT,
                 cache_write_reported INTEGER, cache_write_unreported INTEGER
             );
             CREATE INDEX idx_token_usage_session ON token_usage(session_id);
             CREATE INDEX idx_token_usage_cost_source ON token_usage(cost_source);
             CREATE INDEX idx_token_usage_model_session ON token_usage(model, session_id);
             CREATE TABLE tool_calls (session_id INTEGER NOT NULL, tool_name TEXT NOT NULL, count INTEGER NOT NULL);
             CREATE INDEX idx_tool_calls_session ON tool_calls(session_id);
             CREATE TABLE turn_durations (session_rowid INTEGER NOT NULL, turn_number INTEGER NOT NULL, duration_ms INTEGER NOT NULL, timestamp TEXT);
             CREATE INDEX idx_turn_durations_session ON turn_durations(session_rowid);
             CREATE INDEX idx_turn_durations_duration ON turn_durations(duration_ms, session_rowid);
             CREATE TABLE pr_links (session_rowid INTEGER NOT NULL, pr_number INTEGER NOT NULL, pr_url TEXT NOT NULL, pr_repository TEXT NOT NULL, timestamp TEXT);
             CREATE INDEX idx_pr_links_session ON pr_links(session_rowid);
             CREATE TABLE file_modifications (session_rowid INTEGER NOT NULL, file_path TEXT NOT NULL, is_snapshot_update INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX idx_file_mods_session ON file_modifications(session_rowid);
             CREATE INDEX idx_file_mods_path ON file_modifications(file_path);
             CREATE TABLE thinking_usage (session_rowid INTEGER NOT NULL, thinking_blocks INTEGER NOT NULL DEFAULT 0, thinking_tokens INTEGER);
             CREATE INDEX idx_thinking_session ON thinking_usage(session_rowid);
             CREATE TABLE stop_reasons (session_rowid INTEGER NOT NULL, stop_reason TEXT NOT NULL, count INTEGER NOT NULL);
             CREATE INDEX idx_stop_reasons_session ON stop_reasons(session_rowid);
             CREATE TABLE attachments (session_rowid INTEGER NOT NULL, filename TEXT NOT NULL, mime_type TEXT NOT NULL);
             CREATE INDEX idx_attachments_session ON attachments(session_rowid);
             CREATE TABLE permission_changes (session_rowid INTEGER NOT NULL, mode TEXT NOT NULL);
             CREATE INDEX idx_permission_session ON permission_changes(session_rowid);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 message_type INTEGER NOT NULL, timestamp INTEGER, content_zstd BLOB NOT NULL
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE VIRTUAL TABLE messages_fts USING fts5(content, content='', contentless_delete=1);
             INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id,
                 first_timestamp, last_timestamp, message_count, model, indexed_at, provider,
                 present_on_disk, archived_at, host)
             VALUES (1, '/tmp/retained-repo', '/gone/retained.jsonl', 120, 1700000000, 'ret-001',
                     1700000000000, 1700000060000, 4, 'claude-sonnet-4-5', 1700000000, 'claude',
                     0, 1700000100, '');
             INSERT INTO token_usage (session_id, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens, cost_usd, cost_source,
                 cache_write_reported, cache_write_unreported)
             VALUES (1, 'claude-sonnet-4-5', 2000, 500, 100, 300, 1.75, 'provider', 1, 0);",
        )
        .unwrap();
    }

    let store = IndexStore::open_at(&v13_path).unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
    let sum = store
        .query_cost_summary(None, &ResolvedFilter::default())
        .unwrap();
    assert_eq!(sum.session_count, 1);
    assert_eq!(sum.input_tokens, 2000);
    assert_eq!(sum.output_tokens, 500);
    assert_eq!(sum.cache_creation_tokens, 100);
    assert_eq!(sum.cache_read_tokens, 300);
    assert!((sum.cost_usd - 1.75).abs() < 1e-9);

    // Migrated v13->v15 database must have the EXACT same indexes, triggers, and
    // sessions columns as a freshly initialized v15 database (catches schema.rs vs migrate.rs drift).
    let fresh_path = tmp.path().join("fresh.db");
    let _fresh = IndexStore::open_at(&fresh_path).unwrap();
    let v13_conn = Connection::open(&v13_path).unwrap();
    let fresh_conn = Connection::open(&fresh_path).unwrap();
    assert_eq!(
        sqlite_objects(&v13_conn, "index"),
        sqlite_objects(&fresh_conn, "index"),
        "migrated v13->v15 indexes diverged from fresh v15 schema"
    );
    assert_eq!(
        sqlite_objects(&v13_conn, "trigger"),
        sqlite_objects(&fresh_conn, "trigger"),
        "migrated v13->v15 triggers diverged from fresh v15 schema"
    );
    let cols = |c: &Connection| -> BTreeSet<String> {
        let mut st = c.prepare("PRAGMA table_info(sessions)").unwrap();
        st.query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<BTreeSet<_>>>()
            .unwrap()
    };
    assert_eq!(
        cols(&v13_conn),
        cols(&fresh_conn),
        "migrated v13->v15 sessions columns diverged from fresh v15 schema"
    );
}

#[test]
fn is_usage_primary_zero_is_excluded_consistently_and_refreshes_on_normalize() {
    let tmp = TempDir::new().unwrap();
    let codex_dir = tmp.path().join("codex");
    let day_dir = codex_dir.join("sessions/2026/04/10");
    fs::create_dir_all(&day_dir).unwrap();

    for (name, sid, tokens) in [
        (
            "rollout-2026-04-10T10-00-00-aaaa0001.jsonl",
            "aaaa0001-0000-0000-0000-000000000001",
            2000,
        ),
        (
            "rollout-2026-04-10T10-05-00-aaaa0002.jsonl",
            "aaaa0002-0000-0000-0000-000000000002",
            500,
        ),
    ] {
        let content = [
            format!(
                r#"{{"type":"session_meta","timestamp":"2026-04-10T10:00:00Z","payload":{{"id":"{sid}","cwd":"/tmp/shared-codex-repo","originator":"codex_cli_rs"}}}}"#
            ),
            r#"{"type":"turn_context","timestamp":"2026-04-10T10:00:01Z","payload":{"model":"gpt-5.2"}}"#.to_string(),
            format!(
                r#"{{"type":"event_msg","timestamp":"2026-04-10T10:00:02Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{tokens},"output_tokens":100,"cached_input_tokens":0}}}}}}}}"#
            ),
        ]
        .join("\n");
        fs::write(day_dir.join(name), content).unwrap();
    }

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Codex(CodexProvider::at(codex_dir))];
    store.sync_now(&providers).unwrap();

    let conn = Connection::open(&db_path).unwrap();
    conn.execute("UPDATE sessions SET source_key = 'shared-rollout-key'", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '0' WHERE key = 'project_normalization_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(store);

    let mut store = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
    let filter = ResolvedFilter::default();
    let cost_sum = store.query_cost_summary(None, &filter).unwrap();
    let summary = store.query_summary(&filter).unwrap();
    let timeline = store.query_timeline(&filter, false, 10).unwrap();
    let projects = store.query_projects(None, &filter, 10).unwrap();
    assert!((summary.total_cost - cost_sum.cost_usd).abs() < 1e-9);
    assert!((timeline[0].cost_usd - cost_sum.cost_usd).abs() < 1e-9);
    assert!((projects[0].cost_usd - cost_sum.cost_usd).abs() < 1e-9);
    assert_eq!(cost_sum.input_tokens, 2000);
    assert_eq!(summary.total_input_tokens, 2000);
    assert_eq!(timeline[0].input_tokens, 2000);

    // Superseding the higher-token Codex copy must exclude it from the active
    // Codex `ROW_NUMBER()` partition so `check_rollup_drift()` agrees with
    // `refresh_usage_primary` and reports 0 drift.
    let conn = Connection::open(&db_path).unwrap();
    let (hi_id, lo_id): (i64, i64) = (
        conn.query_row(
            "SELECT id FROM sessions WHERE total_input_tokens = 2000",
            [],
            |r| r.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT id FROM sessions WHERE total_input_tokens = 500",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    );
    conn.execute(
        "UPDATE sessions SET superseded_by = ? WHERE id = ?",
        params![lo_id, hi_id],
    )
    .unwrap();
    drop(conn);
    store.repair_rollups().unwrap();
    assert_eq!(
        store.check_rollup_drift().unwrap(),
        0,
        "superseded Codex rows must not poison expected_primary ranking"
    );
}

#[test]
fn missing_covering_index_heals_on_open_and_repair() {
    let (_tmp, db_path, store) = seed_store_with_sessions(2);
    drop(store);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "DROP INDEX idx_token_usage_covering;
         DROP INDEX idx_sessions_active_activity;
         DROP INDEX idx_token_usage_model_session;",
    )
    .unwrap();
    drop(conn);

    assert!(IndexStore::needs_upgrade_at(&db_path));
    let mut reopened = IndexStore::open_at(&db_path).unwrap();
    assert!(!IndexStore::needs_upgrade_at(&db_path));
    let conn = Connection::open(&db_path).unwrap();
    let healed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index'
               AND name IN ('idx_token_usage_covering', 'idx_sessions_active_activity', 'idx_token_usage_model_session')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        healed, 3,
        "open_at must heal all dropped performance indexes"
    );

    conn.execute_batch("DROP INDEX idx_file_mods_session_covering;")
        .unwrap();
    drop(conn);
    reopened.repair_rollups().unwrap();
    let conn = Connection::open(&db_path).unwrap();
    let repaired: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_file_mods_session_covering'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        repaired, 1,
        "repair_rollups must heal dropped covering index"
    );
}

#[test]
fn prune_retained_removes_superseded_aliases_without_resurrection() {
    let (_tmp, db_path, mut store) = seed_store_with_sessions(2);
    let conn = Connection::open(&db_path).unwrap();
    let sids: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let (canonical_id, alias_id) = (sids[0], sids[1]);
    // Both canonical and superseded alias are retained and older than 30d.
    conn.execute(
        "UPDATE sessions SET present_on_disk = 0, archived_at = 1000000 WHERE id = ?",
        [canonical_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE sessions SET present_on_disk = 0, archived_at = 1000000, superseded_by = ?, is_usage_primary = 0 WHERE id = ?",
        params![canonical_id, alias_id],
    )
    .unwrap();
    drop(conn);

    let pruned = store
        .prune_retained(86_400 * 30, &ResolvedFilter::default())
        .unwrap();
    assert_eq!(
        pruned, 2,
        "prune_retained must prune both canonical and superseded retained aliases"
    );
    let conn = Connection::open(&db_path).unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        remaining, 0,
        "pruning must not resurrect superseded aliases"
    );
}
