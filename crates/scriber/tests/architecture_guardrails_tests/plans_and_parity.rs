use std::collections::HashMap;
use std::fs;

use rusqlite::{Connection, params};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, Provider};
use scriber::store::SessionStore;
use tempfile::TempDir;

use crate::seed_store_with_sessions;

fn assert_plans_for_filter(store: &IndexStore, filter: &ResolvedFilter, label: &str) {
    let plans = store.explain_hot_query_plans(filter).unwrap();
    let map: HashMap<&str, (String, String)> = plans
        .into_iter()
        .map(|(name, sql, lines)| (name, (sql, lines.join(" | "))))
        .collect();

    // Alias-proof check: rollup-backed queries must NEVER touch `token_usage`
    // unless `--model` explicitly filters by `EXISTS (... FROM token_usage ...)`.
    let has_model_filter = filter.model.is_some();
    for rollup_q in [
        "dashboard_kpis",
        "projects",
        "cost_summary",
        "cost_by_project",
        "cost_by_provider",
        "cost_by_host",
        "cost_by_session",
        "summary_totals",
        "timeline",
        "host_status",
    ] {
        let (sql, plan) = &map[rollup_q];
        if !has_model_filter || rollup_q == "dashboard_kpis" {
            assert!(
                !sql.to_ascii_lowercase().contains("token_usage"),
                "[{label}] `{rollup_q}` SQL must not reference token_usage: {sql}"
            );
            assert!(
                !plan.contains("token_usage") && !plan.contains("SCAN t"),
                "[{label}] `{rollup_q}` plan must not scan token_usage: {plan}"
            );
        } else {
            assert!(
                plan.contains("idx_token_usage_covering")
                    || plan.contains("idx_token_usage_model_session"),
                "[{label}] `--model`-filtered `{rollup_q}` must use a covering token_usage index: {plan}"
            );
        }
    }

    // `cost_by_model` reads `token_usage` via the covering index (zero table lookup).
    let (_, model_plan) = &map["cost_by_model"];
    assert!(
        model_plan.contains("COVERING INDEX idx_token_usage_covering"),
        "[{label}] `cost_by_model` must use covering token_usage index: {model_plan}"
    );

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

    let (_, seed_plan) = &map["seed_canonical_roots"];
    assert!(
        !seed_plan.contains("CORRELATED"),
        "[{label}] `seed_canonical_roots` must aggregate in O(N) without correlated subqueries: {seed_plan}"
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
            recent_plan.contains("idx_sessions_active_activity"),
            "[{label}] unfiltered `summary_most_recent` must seek via idx_sessions_active_activity: {recent_plan}"
        );
        for q in [
            "summary_median_turn",
            "summary_pr_count",
            "summary_files_count",
            "tools_aggregate",
            "file_mods",
        ] {
            let (sql, plan) = &map[q];
            assert!(
                !sql.contains("JOIN sessions") && sql.contains("superseded_by IS NOT NULL"),
                "[{label}] unfiltered `{q}` must use NOT IN superseded fast path, got: {sql}"
            );
            assert!(
                !plan.contains("SCAN sessions") && plan.contains("COVERING INDEX"),
                "[{label}] unfiltered `{q}` must resolve superseded IDs via covering index without scanning sessions: {plan}"
            );
        }
    } else {
        // Filtered paths must join sessions and use covering child indexes.
        for (q, expected_idx) in [
            ("summary_median_turn", "idx_turn_durations_"),
            ("summary_pr_count", "idx_pr_links_session_covering"),
            ("summary_files_count", "idx_file_mods_session_covering"),
            ("tools_aggregate", "idx_tool_calls_session_covering"),
            ("file_mods", "idx_file_mods_"),
        ] {
            let (sql, plan) = &map[q];
            assert!(
                sql.contains("JOIN sessions"),
                "[{label}] filtered `{q}` must join sessions: {sql}"
            );
            assert!(
                plan.contains(expected_idx),
                "[{label}] filtered `{q}` must use `{expected_idx}`: {plan}"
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
    let model_filter = ResolvedFilter {
        model: Some("sonnet".to_string()),
        ..ResolvedFilter::default()
    };

    for (filter, tag) in [
        (&default_filter, "default"),
        (&scoped_filter, "provider+since"),
        (&model_filter, "model"),
    ] {
        assert_plans_for_filter(&store, filter, &format!("pre-ANALYZE/{tag}"));
    }

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("ANALYZE;").unwrap();

    for (filter, tag) in [
        (&default_filter, "default"),
        (&scoped_filter, "provider+since"),
        (&model_filter, "model"),
    ] {
        assert_plans_for_filter(&store, filter, &format!("post-ANALYZE/{tag}"));
    }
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
fn summary_most_recent_and_model_distribution_are_deterministic_on_ties() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-activity-parity");
    fs::create_dir_all(&proj_dir).unwrap();

    // Two sessions with identical last_timestamp: deterministic tie-break must
    // always pick the lexicographically smallest `session_id` (`aaaa-tied`).
    for sid in ["zzzz-tied", "aaaa-tied", "mmmm-older"] {
        let end_ts = if sid == "mmmm-older" {
            "2026-12-10T10:05:00Z"
        } else {
            "2026-12-20T18:00:00Z"
        };
        let lines = [
            format!(
                r#"{{"type":"user","sessionId":"{sid}","timestamp":"2026-12-01T10:00:00Z","cwd":"/tmp/activity-parity","message":{{"role":"user","content":"start"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"{end_ts}","cwd":"/tmp/activity-parity","message":{{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"finish"}}],"usage":{{"input_tokens":0,"output_tokens":0}}}}}}"#
            ),
        ];
        fs::write(proj_dir.join(format!("{sid}.jsonl")), lines.join("\n")).unwrap();
    }

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    store.sync_now(&providers).unwrap();

    // Attach 8 zero-cost distinct model families to verify deterministic sorting.
    let conn = Connection::open(&db_path).unwrap();
    let sid_id: i64 = conn
        .query_row(
            "SELECT id FROM sessions WHERE session_id = 'aaaa-tied'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for m in [
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "gpt-5.2",
        "gpt-4o",
        "gemini-2.5-pro",
        "grok-4",
        "deepseek-r1",
        "mistral-large",
    ] {
        conn.execute(
            "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd, cost_source)
             VALUES (?, ?, 0, 0, 0, 0, 0.0, 'provider')",
            params![sid_id, m],
        )
        .unwrap();
    }

    let first = store.query_summary(&ResolvedFilter::default()).unwrap();
    assert_eq!(first.most_recent.as_ref().unwrap().session_id, "aaaa-tied");
    for _ in 0..8 {
        let next = store.query_summary(&ResolvedFilter::default()).unwrap();
        assert_eq!(next.most_recent.as_ref().unwrap().session_id, "aaaa-tied");
        assert_eq!(next.model_distribution, first.model_distribution);
    }
}
