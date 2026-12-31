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
fn codex_exec_wrapper_inherits_model_from_single_forked_child() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_jsonl(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-parent.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"parent","cwd":"/repo","originator":"codex_exec","source":"exec","model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-05-30T00:00:05Z","type":"event_msg","payload":{"type":"entered_review_mode"}}"#,
            r#"{"timestamp":"2026-05-30T00:00:10Z","type":"event_msg","payload":{"type":"task_started"}}"#,
        ],
    );
    write_jsonl(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-01-00-child.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:01:00Z","type":"session_meta","payload":{"id":"child","forked_from_id":"parent","cwd":"/repo","originator":"codex_exec","source":{"subagent":"review"},"model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-05-30T00:01:30Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
            r#"{"timestamp":"2026-05-30T00:02:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":5}}}}"#,
        ],
    );

    let providers = codex_providers(codex);
    let db_path = tmp.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&providers).unwrap();

    let rows = idx.query_sessions(None, None, &all(), 10).unwrap();
    let parent = rows
        .iter()
        .find(|row| row.session_id.as_deref() == Some("parent"))
        .unwrap();
    assert_eq!(parent.model.as_deref(), Some("gpt-5.5"));
    let child = rows
        .iter()
        .find(|row| row.session_id.as_deref() == Some("child"))
        .unwrap();
    assert_eq!(child.model.as_deref(), Some("gpt-5.5"));
    drop(idx);

    // Simulate an older index that had already seen both files but had not
    // persisted `forked_from_id`; opening the DB repairs it without a rebuild.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE sessions SET model = NULL WHERE provider = 'codex' AND session_id = 'parent'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE sessions SET parent_session_id = NULL WHERE provider = 'codex' AND session_id = 'child'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('codex_fork_model_revision', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let idx = IndexStore::open_at(&db_path).unwrap();
    let rows = idx.query_sessions(None, None, &all(), 10).unwrap();
    let parent = rows
        .iter()
        .find(|row| row.session_id.as_deref() == Some("parent"))
        .unwrap();
    assert_eq!(parent.model.as_deref(), Some("gpt-5.5"));
}

#[test]
fn codex_token_revision_reindexes_unchanged_cumulative_transcripts() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_jsonl(
        &codex.join("sessions/2026/08/11/rollout-2026-08-11T00-00-00-resumed.jsonl"),
        &[
            r#"{"timestamp":"2026-08-11T00:00:00Z","type":"session_meta","payload":{"id":"resumed","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-08-11T00:00:01Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            r#"{"timestamp":"2026-08-11T00:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"cached_input_tokens":900000,"output_tokens":50000},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":50}}}}"#,
            r#"{"timestamp":"2026-08-11T00:02:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1002000,"cached_input_tokens":901500,"output_tokens":50100},"last_token_usage":{"input_tokens":2000,"cached_input_tokens":1500,"output_tokens":100}}}}"#,
        ],
    );

    let db_path = tmp.path().join("index.db");
    let providers = codex_providers(codex.clone());
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(idx.sync_now(&providers).unwrap(), 1);
    let row = idx
        .query_cost_by_project(None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(row.input_tokens, 700);
    assert_eq!(row.output_tokens, 150);
    assert_eq!(row.cache_read_tokens, 2300);
    drop(idx);

    // Simulate an index produced by the old cumulative-total derivation. The
    // revision bump must repair it even though the transcript file is unchanged.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE token_usage SET input_tokens = 100500, output_tokens = 50100, cache_read_tokens = 901500",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('codex_token_usage_revision', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(idx.sync_now(&codex_providers(codex)).unwrap(), 1);
    let row = idx
        .query_cost_by_project(None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(row.input_tokens, 700);
    assert_eq!(row.output_tokens, 150);
    assert_eq!(row.cache_read_tokens, 2300);
}

#[test]
fn codex_cost_queries_sum_independent_forks() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    for (name, id, parent, input, cached, output) in [
        ("root", "root", None, 1_000, 800, 50),
        ("resume", "resume", Some("root"), 2_000, 1_500, 100),
    ] {
        let parent_field = parent
            .map(|p| format!(r#", "forked_from_id":"{p}""#))
            .unwrap_or_default();
        let meta = format!(
            r#"{{"timestamp":"2026-08-11T00:00:00Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/repo"{parent_field}}}}}"#
        );
        let usage = format!(
            r#"{{"timestamp":"2026-08-11T00:01:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output}}},"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output}}}}}}}}}"#
        );
        write_jsonl(
            &codex.join(format!(
                "sessions/2026/08/11/rollout-2026-08-11T00-00-00-{name}.jsonl"
            )),
            &[
                &meta,
                r#"{"timestamp":"2026-08-11T00:00:01Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
                &usage,
            ],
        );
    }

    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&codex_providers(codex)).unwrap();

    let project = idx
        .query_cost_by_project(None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(project.session_count, 2);
    assert_eq!(project.input_tokens, 700);
    assert_eq!(project.output_tokens, 150);
    assert_eq!(project.cache_read_tokens, 2300);

    let summary = idx.query_cost_summary(None, &all()).unwrap();
    assert_eq!(summary.input_tokens, 700);
    assert_eq!(summary.output_tokens, 150);
    assert_eq!(summary.cache_read_tokens, 2300);
    let model_cost: f64 = idx
        .query_model_usage(None, &all())
        .unwrap()
        .iter()
        .map(|row| row.cost_usd)
        .sum();
    assert!((summary.cost_usd - model_cost).abs() < 1e-9);
}

#[test]
fn claude_project_revision_repairs_lossy_encoded_paths() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-nyc-real-estate",
        "session-1",
        &[
            r#"{"type":"user","sessionId":"session-1","cwd":"/Users/test/Projects/nyc-real-estate","timestamp":"2026-08-11T00:00:00Z","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","sessionId":"session-1","cwd":"/Users/test/Projects/nyc-real-estate","timestamp":"2026-08-11T00:00:01Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":10,"output_tokens":5},"content":[]}}"#,
        ],
    );

    let db_path = tmp.path().join("index.db");
    let providers = claude_providers(projects.clone());
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(idx.sync_now(&providers).unwrap(), 1);
    drop(idx);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE sessions SET project_name = '/Users/test/Projects/nyc/real/estate'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('claude_project_path_revision', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(idx.sync_now(&claude_providers(projects)).unwrap(), 1);
    let row = idx
        .query_cost_by_project(None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(row.project, "/Users/test/Projects/nyc-real-estate");
}

#[test]
fn claude_sync_prefers_resolved_existing_repo_over_stale_cwd() {
    let tmp = TempDir::new().unwrap();
    let real_project = tmp.path().join("nyc-real-estate");
    fs::create_dir(&real_project).unwrap();
    let encoded = real_project
        .to_string_lossy()
        .replace("/.", "--")
        .replace('/', "-");
    let projects = tmp.path().join("claude-projects");
    let stale_cwd = real_project.to_string_lossy().replace('-', "/");
    let user = format!(
        r#"{{"type":"user","sessionId":"session-1","cwd":"{stale_cwd}","timestamp":"2026-08-11T00:00:00Z","message":{{"content":"hi"}}}}"#
    );
    let assistant = format!(
        r#"{{"type":"assistant","sessionId":"session-1","cwd":"{stale_cwd}","timestamp":"2026-08-11T00:00:01Z","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":10,"output_tokens":5}},"content":[]}}}}"#
    );
    write_session(&projects, &encoded, "session-1", &[&user, &assistant]);

    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&claude_providers(projects)).unwrap();
    let row = idx
        .query_cost_by_project(None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(row.project, real_project.to_string_lossy());
}

#[test]
fn claude_project_revision_repairs_retained_off_disk_rows() {
    let tmp = TempDir::new().unwrap();
    let real_project = tmp.path().join("nyc-real-estate");
    fs::create_dir(&real_project).unwrap();
    let encoded = real_project
        .to_string_lossy()
        .replace("/.", "--")
        .replace('/', "-");
    let projects = tmp.path().join("claude-projects");
    let transcript = write_session(
        &projects,
        &encoded,
        "session-1",
        &[
            r#"{"type":"user","sessionId":"session-1","timestamp":"2026-08-11T00:00:00Z","message":{"content":"hi"}}"#,
        ],
    );
    let db_path = tmp.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&claude_providers(projects.clone())).unwrap();
    fs::remove_file(transcript).unwrap();
    idx.sync_now(&claude_providers(projects.clone())).unwrap();
    drop(idx);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute("UPDATE sessions SET project_name = '/wrong/path'", [])
        .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('claude_project_path_revision', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&claude_providers(projects)).unwrap();
    let row = idx
        .query_sessions(None, None, &all(), 10)
        .unwrap()
        .remove(0);
    assert_eq!(row.project_name, real_project.to_string_lossy());
    assert!(!row.present_on_disk);
}

#[test]
fn pr_link_backfill_repairs_provider_rows_without_full_rebuild() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_jsonl(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-codex-pr.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"codex-pr","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-05-30T00:01:00Z","type":"event_msg","payload":{"type":"exec_command_end","command":"gh pr create --fill","stdout":"https://github.com/utensils/scriber/pull/38\n"}}"#,
            r#"{"timestamp":"2026-05-30T00:02:00Z","type":"event_msg","payload":{"type":"exec_command_end","command":["sed","-n","1,20p","SKILL.md"],"stdout":"example: gh pr view https://github.com/org/repo/pull/123\n"}}"#,
            r#"{"timestamp":"2026-05-30T00:03:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"search","output":"src/providers/pr.rs: text contains ::git-create-pr https://github.com/utensils/scriber/pull/1"}}"#,
            r#"{"timestamp":"2026-05-30T00:04:00Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c1","arguments":"{\"cmd\":\"gh pr view\"}"}}"#,
            r#"{"timestamp":"2026-05-30T00:05:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"https://github.com/utensils/aethon/pull/167"}}"#,
            r#"{"timestamp":"2026-05-30T00:06:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Opened https://github.com/utensils/ptywright/pull/14"}]}}"#,
        ],
    );
    let providers = codex_providers(codex);
    let db_path = tmp.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&providers).unwrap();
    assert_eq!(idx.query_pr_links(None, &all(), 100).unwrap().len(), 3);
    drop(idx);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute("DELETE FROM pr_links", []).unwrap();
    conn.execute(
        "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp)
         SELECT id, 123, 'https://github.com/org/repo/pull/123', 'org/repo', 'bad'
         FROM sessions WHERE provider = 'codex'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('pr_link_derivation_revision:codex', ?)",
        params!["0"],
    )
    .unwrap();
    drop(conn);

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.ensure_pr_links_fresh(&providers).unwrap();
    let rows = idx.query_pr_links(None, &all(), 100).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter().find(|row| row.pr_number == 38).unwrap().pr_url,
        "https://github.com/utensils/scriber/pull/38"
    );
    assert!(
        rows.iter()
            .any(|row| row.pr_url == "https://github.com/utensils/aethon/pull/167")
    );
    assert!(
        rows.iter()
            .any(|row| row.pr_url == "https://github.com/utensils/ptywright/pull/14")
    );
}

#[test]
fn pi_pr_link_backfill_ignores_bash_execution_output_without_command() {
    let tmp = TempDir::new().unwrap();
    let agent = tmp.path().join(".pi/agent");
    write_jsonl(
        &agent.join("sessions/--repo--/2026-05-30T00-00-00Z_sess-pi-pr.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-pi-pr","timestamp":"2026-05-30T00:00:00Z","cwd":"/repo"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-05-30T00:01:00Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"gh pr create --fill"}}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"toolUse"}}"#,
            r#"{"type":"message","id":"t1","timestamp":"2026-05-30T00:02:00Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"https://github.com/utensils/scriber/pull/39"}],"isError":false}}"#,
            r#"{"type":"message","id":"b1","timestamp":"2026-05-30T00:03:00Z","message":{"role":"bashExecution","output":"docs mention gh pr view https://github.com/utensils/scriber/pull/1"}}"#,
            r#"{"type":"message","id":"b2","timestamp":"2026-05-30T00:04:00Z","message":{"role":"bashExecution","command":"gh pr view","output":"https://github.com/utensils/ptywright/pull/14"}}"#,
            r#"{"type":"message","id":"a2","timestamp":"2026-05-30T00:05:00Z","message":{"role":"assistant","content":[{"type":"text","text":"Opened https://github.com/utensils/aethon/pull/168"}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"stop"}}"#,
        ],
    );
    let providers = pi_providers(agent);
    let db_path = tmp.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&providers).unwrap();
    drop(idx);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute("DELETE FROM pr_links", []).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('pr_link_derivation_revision:pi', ?)",
        params!["0"],
    )
    .unwrap();
    drop(conn);

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.ensure_pr_links_fresh(&providers).unwrap();
    let rows = idx.query_pr_links(None, &all(), 100).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter().find(|row| row.pr_number == 39).unwrap().pr_url,
        "https://github.com/utensils/scriber/pull/39"
    );
    assert!(
        rows.iter()
            .any(|row| row.pr_url == "https://github.com/utensils/ptywright/pull/14")
    );
    assert!(
        rows.iter()
            .any(|row| row.pr_url == "https://github.com/utensils/aethon/pull/168")
    );
}

#[test]
fn query_file_mods_returns_file_counts() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_file_mods(None, None, &all(), 100).unwrap();
    assert!(rows.iter().any(|r| r.file_path == "src/a.rs"));
    let src_a = rows.iter().find(|r| r.file_path == "src/a.rs").unwrap();
    assert_eq!(src_a.distinct_session_count, 1);
    assert!(src_a.top_project.as_deref().unwrap_or("").contains("alpha"));
}

#[test]
fn query_model_usage_groups_by_model_family() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx.query_model_usage(None, &all()).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| !r.model.is_empty()));
    let models: Vec<_> = rows.iter().map(|r| r.model.as_str()).collect();
    assert!(models.iter().any(|m| m.contains("opus")));
    assert!(models.iter().any(|m| m.contains("sonnet")));
}

#[test]
fn query_summary_reports_totals() {
    let (_tmp, _store, idx) = build_fixture();
    let data = idx.query_summary(&all()).unwrap();
    assert_eq!(data.total_sessions, 4);
    assert!(data.total_cost > 0.0);
    assert_eq!(data.pr_count, 1);
    // file-modified-count is distinct files
    assert!(data.files_modified_count >= 1);
    // top projects should include alpha
    assert!(data.top_projects.iter().any(|(p, _)| p.contains("alpha")));
    // top tools should include Edit (count 2)
    assert!(data.top_tools.iter().any(|(t, _)| t == "Edit"));
}

#[test]
fn query_summary_counts_sessions_active_today_by_last_timestamp() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let now = Local::now();
    let yesterday = now - Duration::days(1);
    write_session(
        &projects,
        "-Users-test-Projects-active",
        "sess-active-today",
        &[
            &format!(
                r#"{{"type":"user","sessionId":"sess-active-today","timestamp":"{}","message":{{"content":"started yesterday"}}}}"#,
                yesterday.to_rfc3339()
            ),
            &format!(
                r#"{{"type":"assistant","sessionId":"sess-active-today","timestamp":"{}","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"content":[{{"type":"text","text":"active today"}}]}}}}"#,
                now.to_rfc3339()
            ),
        ],
    );

    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();
    let data = idx.query_summary(&all()).unwrap();
    assert_eq!(data.total_sessions, 1);
    assert_eq!(data.sessions_today, 1);
}

#[test]
fn query_summary_counts_sessions_active_this_week_by_last_timestamp() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let now = Local::now();
    let days_since_monday = now.weekday().num_days_from_monday() as i64;
    let before_week = now - Duration::days(days_since_monday + 1);
    write_session(
        &projects,
        "-Users-test-Projects-active-week",
        "sess-active-week",
        &[
            &format!(
                r#"{{"type":"user","sessionId":"sess-active-week","timestamp":"{}","message":{{"content":"started before week"}}}}"#,
                before_week.to_rfc3339()
            ),
            &format!(
                r#"{{"type":"assistant","sessionId":"sess-active-week","timestamp":"{}","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"content":[{{"type":"text","text":"active this week"}}]}}}}"#,
                now.to_rfc3339()
            ),
        ],
    );

    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();
    let data = idx.query_summary(&all()).unwrap();
    assert_eq!(data.total_sessions, 1);
    assert_eq!(data.sessions_this_week, 1);
    assert!(data.week_cost > 0.0);
}

#[test]
fn ensure_fresh_is_noop_within_staleness_window() {
    let (tmp, providers, mut idx) = build_fixture();
    let before = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    // Write a brand-new session on disk after the fresh sync.
    write_session(
        &tmp.path().join("projects"),
        "-Users-test-Projects-alpha",
        "sess-after-sync",
        &[
            r#"{"type":"user","sessionId":"sess-after-sync","timestamp":"2026-04-15T00:00:00Z","message":{"content":"unindexed yet"}}"#,
        ],
    );
    // Because the index synced < 300s ago, ensure_fresh must be a genuine no-op.
    idx.ensure_fresh(&providers).unwrap();
    let after = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    assert_eq!(
        before, after,
        "ensure_fresh must skip disk scan within staleness window"
    );
    // Explicit sync_now picks up the new session immediately.
    idx.sync_now(&providers).unwrap();
    assert_eq!(
        idx.query_sessions(None, None, &all(), 100).unwrap().len(),
        before + 1
    );
}

#[test]
fn force_rebuild_wipes_and_reindexes() {
    let (tmp, providers, mut idx) = build_fixture();
    let before = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    // Delete one session file and sync so it becomes a retained off-disk row.
    fs::remove_file(
        tmp.path()
            .join("projects/-Users-test-Projects-gamma/sess-c1.jsonl"),
    )
    .unwrap();
    idx.sync_now(&providers).unwrap();
    assert_eq!(
        idx.query_sessions(None, None, &all(), 100).unwrap().len(),
        before,
        "sync_now must retain deleted session"
    );

    // force_rebuild is the only destructive path and must drop the retained row.
    let indexed = idx.force_rebuild(&providers).unwrap();
    let after = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    assert_eq!(after, before - 1);
    assert_eq!(indexed, after);
}
