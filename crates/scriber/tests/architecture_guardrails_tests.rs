//! Architectural & performance regression guardrails (issue #123).
//!
//! 1. Hard `<= 800` LOC cap across EVERY `.rs` file in `crates/` (zero allowlist).
//! 2. Schema v14 covering indexes, redundant prefix index cleanup, rollup triggers,
//!    and ACID consistency under direct `token_usage` INSERT/UPDATE/DELETE,
//!    session reparenting, NULL model, and `ON DELETE CASCADE`.
//! 3. Production-SQL `EXPLAIN QUERY PLAN` assertions (both before AND after
//!    `ANALYZE`) using the exact SQL statements executed by `IndexStore`.
//! 4. Linear O(N) v13→v14 migration backfill verification, `is_usage_primary = 0`
//!    exclusion & post-normalization refresh, and `most_recent` parity.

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

    // Superseded single-column prefix indexes must not be created on fresh v14 DBs.
    for dropped in [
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

    // 1. Direct SQL UPDATE updates rollups cleanly.
    conn.execute(
        "UPDATE token_usage SET cost_usd = 42.5, input_tokens = 9999 WHERE session_id = ?",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // 2. Updating a non-rollup column (`speed`) keeps rollups intact.
    conn.execute(
        "UPDATE token_usage SET speed = 88.0 WHERE session_id = ?",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // 3. Reparenting a `token_usage` row (`UPDATE token_usage SET session_id = s2`)
    //    must update BOTH `OLD.session_id` (s1 drops to $0) AND `NEW.session_id` (s2 gains $42.5).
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
    assert!(
        s1_cost.abs() < 1e-9,
        "old session s1 must drop to 0, got {s1_cost}"
    );
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // 4. NULL model row inserts cleanly without breaking `models_summary` or cost sums.
    conn.execute(
        "INSERT INTO token_usage
         (session_id, model, input_tokens, output_tokens, cache_creation_tokens,
          cache_read_tokens, cost_usd, cost_source, cache_write_reported, cache_write_unreported)
         VALUES (?, NULL, 300, 50, 0, 0, 1.25, 'computed', 0, 1)",
        [s1],
    )
    .unwrap();
    let (s1_null_cost, s1_models): (f64, Option<String>) = conn
        .query_row(
            "SELECT total_cost_usd, models_summary FROM sessions WHERE id = ?",
            [s1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!((s1_null_cost - 1.25).abs() < 1e-9);
    assert!(s1_models.is_none());
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // 5. `ON DELETE CASCADE` on `sessions` removes dependent rows cleanly.
    conn.execute("DELETE FROM sessions WHERE id = ?", [s3])
        .unwrap();
    let orphan_tu: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM token_usage WHERE session_id = ?",
            [s3],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphan_tu, 0);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // 6. Synthetic drift is caught immediately by `check_rollup_drift()`.
    conn.execute(
        "UPDATE sessions SET total_cost_usd = total_cost_usd + 9.0 WHERE id = ?",
        [s1],
    )
    .unwrap();
    assert_eq!(store.check_rollup_drift().unwrap(), 1);
}

fn assert_production_query_plans(store: &IndexStore, phase: &str) {
    let plans = store
        .explain_hot_query_plans(&ResolvedFilter::default())
        .unwrap();
    let map: std::collections::HashMap<&str, String> = plans
        .into_iter()
        .map(|(name, lines)| (name, lines.join(" | ")))
        .collect();

    for rollup_q in ["dashboard_kpis", "cost_summary", "cost_by_project"] {
        let plan = &map[rollup_q];
        assert!(
            !plan.contains("token_usage"),
            "[{phase}] production `{rollup_q}` must not join/scan token_usage: {plan}"
        );
    }

    let sessions_plan = &map["sessions"];
    assert!(
        sessions_plan.contains("idx_sessions_active_ts"),
        "[{phase}] production `sessions` must use idx_sessions_active_ts: {sessions_plan}"
    );
    assert!(
        !sessions_plan.contains("TEMP B-TREE"),
        "[{phase}] production `sessions` must not temp-sort: {sessions_plan}"
    );

    let sid_plan = &map["unique_short_session_id"];
    assert!(
        sid_plan.contains("idx_sessions_active_sid"),
        "[{phase}] production `unique_short_session_id` must use idx_sessions_active_sid: {sid_plan}"
    );

    let recent_plan = &map["summary_most_recent"];
    assert!(
        recent_plan.contains("idx_sessions_active_activity"),
        "[{phase}] production `summary_most_recent` must use idx_sessions_active_activity: {recent_plan}"
    );
    assert!(
        !recent_plan.contains("TEMP B-TREE"),
        "[{phase}] production `summary_most_recent` must not temp-sort: {recent_plan}"
    );

    let backfill_plan = &map["v14_backfill"];
    assert!(
        backfill_plan.contains("SEARCH token_usage USING COVERING INDEX idx_token_usage_covering"),
        "[{phase}] v14 backfill must be O(N) covering index probe, not O(N^2) scan: {backfill_plan}"
    );
}

#[test]
fn production_hot_queries_use_optimal_plans_before_and_after_analyze() {
    let (_tmp, db_path, store) = seed_store_with_sessions(10);
    // Fresh DB with < 50 sessions has NO `sqlite_stat1` yet -> tests pre-ANALYZE plans!
    assert_production_query_plans(&store, "pre-ANALYZE");

    // Now run `ANALYZE` and verify post-ANALYZE plans remain optimal.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("ANALYZE;").unwrap();
    assert_production_query_plans(&store, "post-ANALYZE");
}

#[test]
fn is_usage_primary_zero_is_excluded_consistently_and_refreshes_on_normalize() {
    let tmp = TempDir::new().unwrap();
    let codex_dir = tmp.path().join("codex");
    let day_dir = codex_dir.join("sessions/2026/04/10");
    fs::create_dir_all(&day_dir).unwrap();

    // Two distinct Codex rollout files for the same repo with identical `source_key`
    // (simulating an imported/copied rollout where `is_usage_primary` deduplicates).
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

    // Give both Codex rows the same `source_key` and trigger `maybe_normalize_projects`
    // via re-open after resetting `project_normalization_revision`.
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

    let store = IndexStore::open_at(&db_path).unwrap();
    let conn = Connection::open(&db_path).unwrap();
    let primary_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE is_usage_primary = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let non_primary_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE is_usage_primary = 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(primary_count, 1, "expected exactly 1 primary copy");
    assert_eq!(non_primary_count, 1, "expected exactly 1 non-primary copy");

    // Verify ALL reporting queries agree on the primary-only spend (never double-counting).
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
}

#[test]
fn summary_most_recent_orders_by_last_activity_matching_no_index() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-activity-parity");
    fs::create_dir_all(&proj_dir).unwrap();

    // Session A started Dec 1, last active Dec 20 (long-running).
    let sess_a = [
        r#"{"type":"user","sessionId":"aaaa-long-running","timestamp":"2026-12-01T10:00:00Z","cwd":"/tmp/activity-parity","message":{"role":"user","content":"start"}}"#,
        r#"{"type":"assistant","sessionId":"aaaa-long-running","timestamp":"2026-12-20T18:00:00Z","cwd":"/tmp/activity-parity","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"finish"}],"usage":{"input_tokens":100,"output_tokens":20}}}"#,
    ];
    // Session B started and finished Dec 10.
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
    assert_eq!(
        recent.session_id, "aaaa-long-running",
        "most_recent must order by COALESCE(last_timestamp, first_timestamp) DESC"
    );
}
