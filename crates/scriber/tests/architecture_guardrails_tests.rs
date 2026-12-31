//! Architectural & performance regression guardrails (issue #123).
//!
//! 1. Hard `<= 800` LOC cap across EVERY `.rs` file in `crates/` (zero allowlist).
//! 2. Schema v14 covering indexes, rollup triggers, and ACID consistency under
//!    direct `token_usage` INSERT/UPDATE/DELETE mutations.
//! 3. `EXPLAIN QUERY PLAN` assertions verifying hot analytics queries use
//!    covering indexes and materialized session rollups without temp sorts or
//!    redundant `token_usage` scans.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, Provider};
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

fn seed_store_with_sessions() -> (TempDir, PathBuf, IndexStore) {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-demo-repo");
    fs::create_dir_all(&proj_dir).unwrap();

    for i in 0..5 {
        let sid = format!("11111111-2222-3333-4444-55555555550{i}");
        let ts = format!("2026-04-0{}T12:00:00Z", i + 1);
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
    assert_eq!(indexed, 5);
    (tmp, db_path, store)
}

fn explain_plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    stmt.query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn schema_v14_covering_indexes_and_rollup_triggers_exist() {
    let (_tmp, db_path, _store) = seed_store_with_sessions();
    let conn = Connection::open(&db_path).unwrap();

    let version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "14");

    let expected_indexes = [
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
    ];
    for idx in expected_indexes {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing Schema v14 index `{idx}`");
    }

    for trg in ["trg_tu_ai", "trg_tu_au", "trg_tu_ad"] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?",
                [trg],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing Schema v14 rollup trigger `{trg}`");
    }
}

#[test]
fn rollup_triggers_stay_consistent_under_direct_sql_mutations() {
    let (_tmp, db_path, _store) = seed_store_with_sessions();
    let conn = Connection::open(&db_path).unwrap();

    let (sid, initial_cost, initial_in): (i64, f64, i64) = conn
        .query_row(
            "SELECT id, total_cost_usd, total_input_tokens FROM sessions ORDER BY id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(initial_in, 1000);
    assert!(initial_cost > 0.0);

    // Direct SQL UPDATE (as legacy tests and repricing perform) must update sessions rollups.
    conn.execute(
        "UPDATE token_usage SET cost_usd = 42.5, input_tokens = 9999 WHERE session_id = ?",
        [sid],
    )
    .unwrap();
    let (after_upd_cost, after_upd_in): (f64, i64) = conn
        .query_row(
            "SELECT total_cost_usd, total_input_tokens FROM sessions WHERE id = ?",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!((after_upd_cost - 42.5).abs() < 1e-9);
    assert_eq!(after_upd_in, 9999);

    // Direct SQL INSERT of a second model row adds to rollups and updates models_summary.
    conn.execute(
        "INSERT INTO token_usage
         (session_id, model, input_tokens, output_tokens, cache_creation_tokens,
          cache_read_tokens, cost_usd, cost_source, cache_write_reported, cache_write_unreported)
         VALUES (?, 'gpt-5', 500, 100, 0, 0, 7.5, 'computed', 0, 1)",
        [sid],
    )
    .unwrap();
    let (after_ins_cost, after_ins_in, models_summary): (f64, i64, String) = conn
        .query_row(
            "SELECT total_cost_usd, total_input_tokens, COALESCE(models_summary, '')
             FROM sessions WHERE id = ?",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!((after_ins_cost - 50.0).abs() < 1e-9);
    assert_eq!(after_ins_in, 10499);
    assert!(
        models_summary.contains("gpt-5"),
        "expected gpt-5 in models_summary, got {models_summary:?}"
    );

    // Direct SQL DELETE of all token_usage rows resets rollups cleanly to zero.
    conn.execute("DELETE FROM token_usage WHERE session_id = ?", [sid])
        .unwrap();
    let (after_del_cost, after_del_in): (f64, i64) = conn
        .query_row(
            "SELECT total_cost_usd, total_input_tokens FROM sessions WHERE id = ?",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!((after_del_cost - 0.0).abs() < 1e-9);
    assert_eq!(after_del_in, 0);
}

#[test]
fn hot_queries_use_covering_indexes_without_temp_sorts() {
    let (_tmp, db_path, _store) = seed_store_with_sessions();
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("ANALYZE;").unwrap();

    // 1. Short session ID prefix uniqueness probe uses idx_sessions_active_sid (O(log N)).
    let sid_plan = explain_plan(
        &conn,
        "SELECT 1 FROM sessions
         WHERE superseded_by IS NULL AND session_id >= '11111111' AND session_id < '11111112'
         LIMIT 2",
    );
    let sid_joined = sid_plan.join(" | ");
    assert!(
        sid_joined.contains("idx_sessions_active_sid"),
        "expected idx_sessions_active_sid in plan, got: {sid_joined}"
    );
    assert!(
        !sid_joined.contains("TEMP B-TREE"),
        "unexpected TEMP B-TREE in short-id plan: {sid_joined}"
    );

    // 2. Top-N recent sessions query uses idx_sessions_active_ts without a temp B-tree sort.
    let sessions_plan = explain_plan(
        &conn,
        "SELECT id, project_name, first_timestamp FROM sessions
         WHERE superseded_by IS NULL
         ORDER BY first_timestamp DESC LIMIT 20",
    );
    let sessions_joined = sessions_plan.join(" | ");
    assert!(
        sessions_joined.contains("idx_sessions_active_ts"),
        "expected idx_sessions_active_ts in plan, got: {sessions_joined}"
    );
    assert!(
        !sessions_joined.contains("TEMP B-TREE"),
        "unexpected TEMP B-TREE in sessions plan: {sessions_joined}"
    );

    // 3. Covering host/provider count query uses idx_sessions_active_primary directly
    //    without touching the sessions table or sorting.
    let cov_plan = explain_plan(
        &conn,
        "SELECT host, provider, COUNT(*) FROM sessions
         WHERE superseded_by IS NULL AND is_usage_primary = 1
         GROUP BY host, provider",
    );
    let cov_joined = cov_plan.join(" | ");
    assert!(
        cov_joined.contains("idx_sessions_active_primary"),
        "expected idx_sessions_active_primary in covering plan, got: {cov_joined}"
    );
    assert!(
        !cov_joined.contains("TEMP B-TREE"),
        "unexpected TEMP B-TREE in host/provider covering plan: {cov_joined}"
    );

    // 4. Dashboard KPI rollup query reads sessions in a single pass with zero
    //    token_usage join and zero temp B-tree sort.
    let kpi_plan = explain_plan(
        &conn,
        "SELECT COUNT(*), SUM(total_cost_usd) FROM sessions
         WHERE superseded_by IS NULL AND is_usage_primary = 1",
    );
    let kpi_joined = kpi_plan.join(" | ");
    assert!(
        !kpi_joined.contains("token_usage") && !kpi_joined.contains("TEMP B-TREE"),
        "rollup KPI query must not scan token_usage or temp sort: {kpi_joined}"
    );
}
