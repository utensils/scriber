#![allow(unused_imports)]
//! Integration tests for `IndexStore` query methods.
//!
//! Each test builds a tiny project tree in a TempDir, syncs the index, then
//! asserts against one or more query methods. Uses `SessionStore::at` and
//! `IndexStore::open_at` so tests don't race on `$HOME`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, Local};
use rusqlite::{Connection, params};
use scriber::filter::ResolvedFilter;
use scriber::index::{IndexStore, SearchFtsOptions};
use scriber::providers::{
    ClaudeProvider, CodexProvider, CopilotProvider, CopilotVscodeProvider, OpenClawProvider,
    PiProvider, Provider,
};
use scriber::store::SessionStore;
use tempfile::TempDir;

/// The unfiltered (all-providers, no date/model) filter used by query tests.
use super::common::*;

#[test]
fn sync_now_indexes_every_session() {
    let (_tmp, _store, idx) = build_fixture();
    // 2 sessions in alpha + 1 in beta + 1 in gamma = 4
    let rows = idx.query_sessions(None, None, &all(), 100).unwrap();
    assert_eq!(rows.len(), 4);
}

#[test]
fn sync_indexes_subagent_transcripts_and_rolls_up_parent_reports() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let encoded = "-Users-test-Projects-agents";

    let parent_path = write_session(
        &projects,
        encoded,
        "parent-1",
        &[
            r#"{"type":"user","sessionId":"parent-1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"delegate work"}}"#,
            r#"{"type":"assistant","sessionId":"parent-1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"tool_use","name":"Task","id":"t1","input":{}},{"type":"text","text":"started subagent"}]}}"#,
        ],
    );
    write_jsonl(
        &projects
            .join(encoded)
            .join("parent-1/subagents/workflows/run-1/agent-child.jsonl"),
        &[
            r#"{"type":"user","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:02:00Z","message":{"content":"subagent prompt"}}"#,
            r#"{"type":"assistant","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:03:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":900,"output_tokens":80,"cache_creation_input_tokens":10,"cache_read_input_tokens":50},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"text","text":"Authenticated the dev app from a subagent"}]}}"#,
            r#"{"type":"file-history-snapshot","isSidechain":true,"snapshot":{"trackedFileBackups":{"src/subagent.rs":{"backupFileName":"x"}}},"timestamp":"2026-04-10T10:03:10Z"}"#,
        ],
    );
    write_jsonl(
        &projects
            .join(encoded)
            .join("parent-1/subagents/workflows/run-1/journal.jsonl"),
        &[r#"{"type":"started","agentId":"agent-child"}"#],
    );

    let store = SessionStore::at(projects);
    let files = store.all_session_files(None).unwrap();
    assert_eq!(files.len(), 2, "journal.jsonl must not be discovered");

    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(store))];
    idx.sync_now(&providers).unwrap();

    let indexed_sessions = idx.query_sessions(None, None, &all(), 10).unwrap();
    assert_eq!(indexed_sessions.len(), 2);

    let filter = all();
    let hits = idx
        .search_fts(SearchFtsOptions {
            query: "Authenticated the dev app",
            project_filter: None,
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id.as_deref(), Some("child-1"));

    let cost_rows = idx.query_cost_per_session(None, &all(), 10).unwrap();
    assert_eq!(cost_rows.len(), 1);
    assert_eq!(cost_rows[0].session_id.as_deref(), Some("parent-1"));
    assert_eq!(cost_rows[0].input_tokens, 1000);
    assert_eq!(cost_rows[0].output_tokens, 100);

    let tools = idx.query_tools_per_session(None, &all(), 10).unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].session_id.as_deref(), Some("parent-1"));
    assert_eq!(tools[0].tools.get("Task"), Some(&1));
    assert_eq!(tools[0].tools.get("Edit"), Some(&1));

    let detail = idx
        .query_session_detail(&parent_path.to_string_lossy())
        .unwrap()
        .expect("parent detail");
    assert_eq!(detail.message_count, 4);
    assert_eq!(detail.input_tokens, 1000);
    assert_eq!(detail.output_tokens, 100);
    assert!(
        detail
            .files_modified
            .contains(&"src/subagent.rs".to_string())
    );
    assert_eq!(detail.subagent_files.len(), 1);
    assert!(detail.subagent_files[0].ends_with("agent-child.jsonl"));
}

#[test]
fn query_sessions_filters_by_project() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx
        .query_sessions(Some("alpha"), None, &all(), 100)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.project_name.contains("alpha")));
}

#[test]
fn query_sessions_respects_limit() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_sessions(None, None, &all(), 2).unwrap();
    assert_eq!(rows.len(), 2);
}

#[test]
fn query_cost_by_project_aggregates_token_usage() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_cost_by_project(None, &all(), 100).unwrap();
    assert_eq!(rows.len(), 3); // alpha, beta, gamma

    let alpha = rows.iter().find(|r| r.project.contains("alpha")).unwrap();
    // alpha: sess-a1 (1000+100) + sess-a2 (50) = 1150 input
    assert_eq!(alpha.input_tokens, 1150);
    assert_eq!(alpha.output_tokens, 570); // 500 + 50 + 20
    assert_eq!(alpha.session_count, 2);
    assert!(alpha.models.iter().any(|m| m == "Opus"));
    assert!(alpha.cost_usd > 0.0);
}

#[test]
fn query_cost_per_session_returns_rows_for_sessions_with_usage() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_cost_per_session(None, &all(), 100).unwrap();
    // gamma has no assistant message (no token usage) so it's filtered out;
    // the three sessions with tokens should all show up.
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.session_id.is_some()));
    // Sorted by cost descending.
    for w in rows.windows(2) {
        assert!(w[0].cost_usd >= w[1].cost_usd);
    }
}

#[test]
fn query_cost_summary_matches_model_totals_regardless_of_limit() {
    let (_tmp, _store, idx) = build_fixture();

    // The grand total is the single source of truth for `cost`'s TOTAL row.
    // It must equal what `models` sums (raw SUM(token_usage.cost_usd)) and be
    // independent of any per-project display limit.
    let summary = idx.query_cost_summary(None, &all()).unwrap();
    let model_total: f64 = idx
        .query_model_usage(None, &all())
        .unwrap()
        .iter()
        .map(|r| r.cost_usd)
        .sum();
    assert!((summary.cost_usd - model_total).abs() < 1e-9);

    // Population alignment (the zero-usage gamma project is the trap): the
    // by-project caption/TOTAL counts must match the rows actually displayed by
    // `query_cost_by_project` (LEFT JOIN — gamma's $0 row is shown), while
    // `usage_session_count` matches the token-bearing rows of
    // `query_cost_per_session` (gamma excluded).
    let rows = idx.query_cost_by_project(None, &all(), 100).unwrap();
    let per_session = idx.query_cost_per_session(None, &all(), 100).unwrap();
    let row_sessions: i64 = rows.iter().map(|r| r.session_count).sum();
    assert_eq!(summary.project_count as usize, rows.len()); // 3: alpha, beta, gamma
    assert_eq!(summary.session_count, row_sessions); // 4: TOTAL Sessions == sum of rows
    assert_eq!(summary.usage_session_count as usize, per_session.len()); // 3 token-bearing
    assert_eq!(summary.session_count, 4);
    assert_eq!(summary.project_count, 3);
    assert_eq!(summary.usage_session_count, 3);

    // Token columns aggregate every session, matching the unlimited by-project
    // sums (limit=100 returns all rows here).
    let row_input: i64 = rows.iter().map(|r| r.input_tokens).sum();
    let row_cost: f64 = rows.iter().map(|r| r.cost_usd).sum();
    assert_eq!(summary.input_tokens, row_input);
    assert!((summary.cost_usd - row_cost).abs() < 1e-9);

    // Limit-invariance: a limit of 1 truncates the displayed rows but the
    // summary is unchanged.
    let limited = idx.query_cost_by_project(None, &all(), 1).unwrap();
    assert_eq!(limited.len(), 1);
    assert!(
        (idx.query_cost_summary(None, &all()).unwrap().cost_usd - summary.cost_usd).abs() < 1e-9
    );
}

#[test]
fn query_tools_aggregate_counts_tool_invocations() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_tools_aggregate(None, &all(), 100).unwrap();
    let counts: std::collections::HashMap<_, _> = rows
        .iter()
        .map(|r| (r.tool_name.clone(), r.count))
        .collect();
    assert_eq!(counts.get("Bash"), Some(&1));
    assert_eq!(counts.get("Edit"), Some(&2)); // alpha + beta
    assert_eq!(counts.get("Grep"), Some(&1));
    assert_eq!(counts.get("Read"), Some(&1));
}

#[test]
fn query_tools_per_session_breaks_down_by_session() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_tools_per_session(None, &all(), 100).unwrap();
    // Only sessions with tools — gamma has none.
    assert_eq!(rows.len(), 3);
    let sess_a1 = rows
        .iter()
        .find(|r| r.session_id.as_deref() == Some("sess-a1"))
        .unwrap();
    assert_eq!(sess_a1.tools.get("Bash"), Some(&1));
    assert_eq!(sess_a1.tools.get("Edit"), Some(&1));
}

#[test]
fn search_fts_finds_terms_in_user_messages() {
    let (_tmp, _store, idx) = build_fixture();
    let filter = all();
    let hits = idx
        .search_fts(SearchFtsOptions {
            query: "foo",
            project_filter: None,
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert!(!hits.is_empty());
    assert!(
        hits.iter().any(|h| h.snippet.contains("foo")),
        "got: {hits:?}",
        hits = hits.iter().map(|h| h.snippet.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn search_fts_filters_by_project() {
    let (_tmp, _store, idx) = build_fixture();
    let filter = all();
    let hits = idx
        .search_fts(SearchFtsOptions {
            query: "foo",
            project_filter: Some("alpha"),
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert!(!hits.is_empty(), "expected hits for 'foo' in alpha");
    assert!(hits.iter().all(|h| h.project_name.contains("alpha")));

    let empty = idx
        .search_fts(SearchFtsOptions {
            query: "foo",
            project_filter: Some("beta"),
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert!(empty.is_empty(), "beta has no 'foo' messages");
}

#[test]
fn search_fts_respects_limit() {
    let (_tmp, _store, idx) = build_fixture();
    let filter = all();
    // sess-a2 has TWO messages containing "foo" ("search for foo" and "foo result")
    let all_hits = idx
        .search_fts(SearchFtsOptions {
            query: "foo",
            project_filter: None,
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert_eq!(all_hits.len(), 2, "fixture should produce 2 'foo' hits");

    let limited = idx
        .search_fts(SearchFtsOptions {
            query: "foo",
            project_filter: None,
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 1,
        })
        .unwrap();
    assert_eq!(limited.len(), 1, "limit=1 must cap 2 hits to exactly 1");
}

#[test]
fn query_turn_stats_returns_percentiles() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_turn_stats(None, &all(), 100).unwrap();
    let alpha = rows.iter().find(|r| r.project.contains("alpha")).unwrap();
    // alpha has turn_durations [5000, 10000]
    assert_eq!(alpha.turn_count, 2);
    assert!(alpha.max_duration_ms >= 10000);
    assert!(alpha.avg_duration_ms > 0.0);
    assert!(alpha.p50_duration_ms > 0.0);
}

#[test]
fn query_timeline_turn_average_is_weighted_by_turn_count() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-weighted",
        "sess-one-turn",
        &[
            r#"{"type":"user","sessionId":"sess-one-turn","timestamp":"2026-05-01T10:00:00Z","message":{"content":"one"}}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":1000,"timestamp":"2026-05-01T10:01:00Z","sessionId":"sess-one-turn"}"#,
        ],
    );
    write_session(
        &projects,
        "-Users-test-Projects-weighted",
        "sess-three-turns",
        &[
            r#"{"type":"user","sessionId":"sess-three-turns","timestamp":"2026-05-01T11:00:00Z","message":{"content":"three"}}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":9000,"timestamp":"2026-05-01T11:01:00Z","sessionId":"sess-three-turns"}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":9000,"timestamp":"2026-05-01T11:02:00Z","sessionId":"sess-three-turns"}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":9000,"timestamp":"2026-05-01T11:03:00Z","sessionId":"sess-three-turns"}"#,
        ],
    );
    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();

    let rows = idx.query_timeline(&all(), false, 10).unwrap();
    let row = rows.iter().find(|r| r.bucket == "2026-05-01").unwrap();
    let avg = row.avg_turn_duration_ms.unwrap();
    assert!(
        (avg - 7000.0).abs() < 0.001,
        "expected weighted turn average, got {avg}"
    );
}

#[test]
fn query_pr_links_returns_unique_links() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_pr_links(None, &all(), 100).unwrap();
    // Only alpha has a pr-link.
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pr_number, 7);
    assert_eq!(rows[0].pr_repository, "org/alpha");
}
