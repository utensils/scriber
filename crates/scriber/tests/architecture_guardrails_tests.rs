//! Architectural & performance regression guardrails (issue #123).
//!
//! 1. Hard `<= 800` LOC cap across EVERY `.rs` file in `crates/` (zero allowlist).
//! 2. Schema v14 covering indexes, redundant prefix index cleanup, versioned
//!    triggers, comprehensive 11-column rollup drift detection, and
//!    non-destructive `repair_rollups()` preserving retained history.
//! 3. Alias-proof production-SQL `EXPLAIN QUERY PLAN` assertions (both before
//!    AND after `ANALYZE`, unfiltered AND filtered) across all hot report queries.
//! 4. True v13→v14 fixture migration verification, unfiltered superseded
//!    exclusion parity, `is_usage_primary = 0` consistency, and `most_recent`
//!    parity.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, CodexProvider, Provider};
use scriber::store::SessionStore;
use tempfile::TempDir;

const MAX_RUST_FILE_LINES: usize = 800;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("scriber crate lives under <workspace>/crates/scriber")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_rust_file_exceeds_800_lines() {
    let root = workspace_root();
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust source files under {}",
        crates_dir.display()
    );

    let mut offenders: Vec<(usize, String)> = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
        let line_count = content.lines().count();
        if line_count > MAX_RUST_FILE_LINES {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .display()
                .to_string();
            offenders.push((line_count, rel));
        }
    }

    offenders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    assert!(
        offenders.is_empty(),
        "Found {} Rust file(s) exceeding the hard {MAX_RUST_FILE_LINES}-LOC guardrail \
         (zero allowlist — split large modules by responsibility):\n{}",
        offenders.len(),
        offenders
            .iter()
            .map(|(n, p)| format!("  {n:5} LOC  {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn seed_store_with_sessions(count: usize) -> (TempDir, PathBuf, IndexStore) {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-demo-repo");
    fs::create_dir_all(&proj_dir).unwrap();

    for i in 0..count {
        let sid = format!("11111111-2222-3333-4444-{i:012}");
        let day = (i % 28) + 1;
        let ts = format!("2026-04-{day:02}T12:00:00Z");
        let lines = [
            format!(
                r#"{{"type":"user","sessionId":"{sid}","timestamp":"{ts}","cwd":"/tmp/demo-repo","message":{{"role":"user","content":"hello {i}"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"{ts}","cwd":"/tmp/demo-repo","message":{{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"reply {i}"}}],"usage":{{"input_tokens":1000,"output_tokens":200,"cache_creation_input_tokens":50,"cache_read_input_tokens":100}}}}}}"#
            ),
        ];
        fs::write(proj_dir.join(format!("{sid}.jsonl")), lines.join("\n")).unwrap();
    }

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    let indexed = store.sync_now(&providers).unwrap();
    assert_eq!(indexed, count);
    (tmp, db_path, store)
}

#[test]
fn schema_v14_covering_indexes_triggers_and_cleanup_exist() {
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
    assert_eq!(version, "14");
    let trig_rev: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'trigger_revision'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trig_rev, "1");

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
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing Schema v14 index `{idx}`");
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
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
                [dropped],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            exists, 0,
            "redundant prefix index `{dropped}` should not exist"
        );
    }

    for trg in [
        "trg_messages_ad",
        "trg_tu_ai",
        "trg_tu_au",
        "trg_tu_ad",
        "trg_sessions_lsk_ai",
        "trg_sessions_lsk_au",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?",
                [trg],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing Schema v14 trigger `{trg}`");
    }
}

#[test]
fn rollup_triggers_handle_updates_reparenting_null_models_and_cascade() {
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

    // Corrupt every materialized column one by one and confirm `check_rollup_drift()` detects it,
    // then `repair_rollups()` restores 0 drift while keeping retained session `s2`.
    let corruptions = [
        "UPDATE sessions SET total_cost_usd = total_cost_usd + 1.0 WHERE id = ?",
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

    // Retained off-disk session must remain completely intact after repair.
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

fn assert_plans_for_filter(store: &IndexStore, filter: &ResolvedFilter, label: &str) {
    let plans = store.explain_hot_query_plans(filter).unwrap();
    let map: HashMap<&str, (String, String)> = plans
        .into_iter()
        .map(|(name, sql, lines)| (name, (sql, lines.join(" | "))))
        .collect();

    // Alias-proof check: neither the SQL nor its query plan may touch `token_usage`.
    for rollup_q in ["dashboard_kpis", "cost_summary", "cost_by_project"] {
        let (sql, plan) = &map[rollup_q];
        assert!(
            !sql.to_ascii_lowercase().contains("token_usage"),
            "[{label}] `{rollup_q}` SQL must not reference token_usage: {sql}"
        );
        assert!(
            !plan.contains("token_usage") && !plan.contains("SCAN t"),
            "[{label}] `{rollup_q}` plan must not scan token_usage: {plan}"
        );
    }

    let (_, sid_plan) = &map["unique_short_session_id"];
    assert!(
        sid_plan.contains("idx_sessions_active_sid"),
        "[{label}] `unique_short_session_id` must use idx_sessions_active_sid: {sid_plan}"
    );

    let (_, backfill_plan) = &map["v14_backfill"];
    assert!(
        backfill_plan.contains("SEARCH token_usage USING COVERING INDEX idx_token_usage_covering"),
        "[{label}] `v14_backfill` must be O(N) covering probe: {backfill_plan}"
    );

    let (_, host_plan) = &map["host_status"];
    assert!(
        !host_plan.contains("token_usage"),
        "[{label}] `host_status` must not touch token_usage: {host_plan}"
    );

    if filter.is_unfiltered() {
        let (_, sessions_plan) = &map["sessions"];
        assert!(
            sessions_plan.contains("idx_sessions_active_ts")
                && !sessions_plan.contains("TEMP B-TREE"),
            "[{label}] unfiltered `sessions` must use idx_sessions_active_ts without temp sort: {sessions_plan}"
        );
        let (_, recent_plan) = &map["summary_most_recent"];
        assert!(
            recent_plan.contains("idx_sessions_active_activity")
                && !recent_plan.contains("TEMP B-TREE"),
            "[{label}] unfiltered `summary_most_recent` must use idx_sessions_active_activity: {recent_plan}"
        );
        // Verify the unfiltered fast paths actually execute (NOT IN superseded, zero JOIN sessions).
        for q in [
            "summary_median_turn",
            "summary_pr_count",
            "summary_files_count",
            "tools_aggregate",
            "file_mods",
        ] {
            let (sql, _) = &map[q];
            assert!(
                !sql.contains("JOIN sessions") && sql.contains("superseded_by IS NOT NULL"),
                "[{label}] unfiltered `{q}` must use NOT IN superseded fast path, got: {sql}"
            );
        }
    }
}

#[test]
fn production_hot_queries_use_optimal_plans_before_and_after_analyze() {
    let (_tmp, db_path, store) = seed_store_with_sessions(10);
    let default_filter = ResolvedFilter::default();
    let scoped_filter = ResolvedFilter {
        providers: vec!["claude".to_string()],
        since_ms: Some(1_700_000_000_000),
        ..ResolvedFilter::default()
    };

    assert_plans_for_filter(&store, &default_filter, "pre-ANALYZE/default");
    assert_plans_for_filter(&store, &scoped_filter, "pre-ANALYZE/filtered");

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("ANALYZE;").unwrap();

    assert_plans_for_filter(&store, &default_filter, "post-ANALYZE/default");
    assert_plans_for_filter(&store, &scoped_filter, "post-ANALYZE/filtered");
}

#[test]
fn unfiltered_fast_paths_exclude_superseded_sessions_identically() {
    let (_tmp, db_path, store) = seed_store_with_sessions(2);
    let conn = Connection::open(&db_path).unwrap();
    let sids: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let (active_id, sup_id) = (sids[0], sids[1]);
    // Mark s2 as superseded by s1 and attach derived rows to both.
    conn.execute(
        "UPDATE sessions SET superseded_by = ?, is_usage_primary = 0 WHERE id = ?",
        params![active_id, sup_id],
    )
    .unwrap();
    for (sid, tool, file, pr, dur) in [
        (
            active_id,
            "Bash",
            "src/live.rs",
            "https://github.com/o/r/pull/1",
            1000,
        ),
        (
            sup_id,
            "Bash",
            "src/superseded.rs",
            "https://github.com/o/r/pull/2",
            9000,
        ),
    ] {
        conn.execute(
            "INSERT INTO tool_calls (session_id, tool_name, count) VALUES (?, ?, 5)",
            params![sid, tool],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stop_reasons (session_rowid, stop_reason, count) VALUES (?, 'end_turn', 3)",
            [sid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_modifications (session_rowid, file_path, is_snapshot_update) VALUES (?, ?, 1)",
            params![sid, file],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp) VALUES (?, 1, ?, 'o/r', '2026-04-01T00:00:00Z')",
            params![sid, pr],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?, 1, ?, '2026-04-01T00:00:00Z')",
            params![sid, dur],
        )
        .unwrap();
    }

    let unfiltered = ResolvedFilter::default();
    let claude_only = ResolvedFilter {
        providers: vec!["claude".to_string()],
        ..ResolvedFilter::default()
    };

    assert_eq!(
        store.query_tools_aggregate(None, &unfiltered, 10).unwrap()[0].count,
        5
    );
    assert_eq!(
        store.query_tools_aggregate(None, &unfiltered, 10).unwrap()[0].count,
        store.query_tools_aggregate(None, &claude_only, 10).unwrap()[0].count
    );
    assert_eq!(store.query_pr_links_count(None, &unfiltered).unwrap(), 1);
    assert_eq!(
        store
            .query_file_mods_count(None, None, &unfiltered)
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .query_file_mods(None, None, &unfiltered, 10)
            .unwrap()
            .len(),
        1
    );
    let sum_u = store.query_summary(&unfiltered).unwrap();
    let sum_f = store.query_summary(&claude_only).unwrap();
    assert_eq!(sum_u.pr_count, sum_f.pr_count);
    assert_eq!(sum_u.files_modified_count, sum_f.files_modified_count);
    assert_eq!(sum_u.median_turn_duration_ms, sum_f.median_turn_duration_ms);
    assert_eq!(sum_u.top_tools, sum_f.top_tools);
    assert_eq!(sum_u.top_stop_reasons, sum_f.top_stop_reasons);
}

#[test]
fn true_v13_database_migrates_linearly_to_v14_preserving_retained_rows() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("v13.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '13');
             INSERT INTO meta VALUES ('pricing_revision', '14');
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
             CREATE INDEX idx_sessions_host ON sessions(host);
             CREATE INDEX idx_sessions_provider ON sessions(provider);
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
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 message_type INTEGER NOT NULL, timestamp INTEGER, content_zstd BLOB NOT NULL
             );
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

    let store = IndexStore::open_at(&db_path).unwrap();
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

    let conn = Connection::open(&db_path).unwrap();
    let old_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_token_usage_session', 'idx_sessions_host', 'idx_sessions_provider')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_idx, 0, "redundant v13 prefix indexes must be dropped");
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
fn summary_most_recent_orders_by_last_activity_matching_no_index() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-activity-parity");
    fs::create_dir_all(&proj_dir).unwrap();

    let sess_a = [
        r#"{"type":"user","sessionId":"aaaa-long-running","timestamp":"2026-12-01T10:00:00Z","cwd":"/tmp/activity-parity","message":{"role":"user","content":"start"}}"#,
        r#"{"type":"assistant","sessionId":"aaaa-long-running","timestamp":"2026-12-20T18:00:00Z","cwd":"/tmp/activity-parity","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"finish"}],"usage":{"input_tokens":100,"output_tokens":20}}}"#,
    ];
    let sess_b = [
        r#"{"type":"user","sessionId":"bbbb-mid-december","timestamp":"2026-12-10T10:00:00Z","cwd":"/tmp/activity-parity","message":{"role":"user","content":"mid"}}"#,
        r#"{"type":"assistant","sessionId":"bbbb-mid-december","timestamp":"2026-12-10T10:05:00Z","cwd":"/tmp/activity-parity","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":100,"output_tokens":20}}}"#,
    ];
    fs::write(proj_dir.join("aaaa-long-running.jsonl"), sess_a.join("\n")).unwrap();
    fs::write(proj_dir.join("bbbb-mid-december.jsonl"), sess_b.join("\n")).unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    store.sync_now(&providers).unwrap();

    let summary = store.query_summary(&ResolvedFilter::default()).unwrap();
    let recent = summary.most_recent.expect("most_recent session");
    assert_eq!(recent.session_id, "aaaa-long-running");
}
