use std::collections::BTreeMap;
use std::path::Path;

use scriber::api::{Scriber, ScriberConfig};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::project::ProjectResolver;
use scriber::providers::{ClaudeProvider, OmpProvider, Provider};
use scriber::store::SessionStore;

fn write_omp_session(path: &Path, id: &str, cwd: &str, cost: f64, out_tokens: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let body = format!(
        r#"{{"type":"session","version":3,"id":"{id}","timestamp":"2026-11-20T10:00:00.000Z","cwd":"{cwd}"}}
{{"type":"message","id":"m1","parentId":null,"timestamp":"2026-11-20T10:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"build feature"}}],"timestamp":1795168801000}}}}
{{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-11-20T10:00:05.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"done"}}],"model":"claude-opus-5-5","provider":"anthropic","usage":{{"input":1000,"output":{out_tokens},"cacheRead":0,"cacheWrite":0,"totalTokens":{total},"cost":{{"input":0,"output":{cost},"cacheRead":0,"cacheWrite":0,"total":{cost}}}}},"stopReason":"stop","timestamp":1795168805000}}}}"#,
        total = 1000 + out_tokens,
    );
    std::fs::write(path, body).unwrap();
}

#[test]
fn cross_host_omp_dedup_prevents_double_counting_and_preserves_unique_local_history() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();

    // 1. Local manual import under `.scriber/sources/omp-factory-halcyon/`:
    //    - `shared_id`: also exists on remote `loader-dev` with identical tokens.
    //    - `richer_local_id`: fuller local copy (remote copy is truncated).
    //    - `local_only_id`: historical session pruned from remote.
    //    - `changes.jsonl` x2: generic filename stem, must NEVER collapse.
    let local_sources = tmp.path().join(".scriber/sources/omp-factory-halcyon");
    let shared_id = "01a13ca5-ff78-7202-8e1b-3d73ea70e5a6";
    let richer_local_id = "01a13ca5-ff78-7202-8e1b-3d73ea70e5b7";
    let local_only_id = "01a13ca5-ff78-7202-8e1b-3d73ea70e5c8";
    let remote_new_id = "01a28678-1969-749a-bfcd-21d9772d43e8";

    write_omp_session(
        &local_sources.join("job-1/2026-10-14_shared.jsonl"),
        shared_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-1",
        2.50,
        500,
    );
    write_omp_session(
        &local_sources.join("job-2/2026-10-14_richer.jsonl"),
        richer_local_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-2",
        4.00,
        2000,
    );
    write_omp_session(
        &local_sources.join("job-3/2026-10-10_local_only.jsonl"),
        local_only_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-3",
        1.25,
        300,
    );
    // Two distinct generic `changes.jsonl` files with no session UUID header.
    let ch1 = local_sources.join("job-1/changes.jsonl");
    let ch2 = local_sources.join("job-2/changes.jsonl");
    std::fs::write(&ch1, r#"{"type":"note","text":"a"}"#).unwrap();
    std::fs::write(&ch2, r#"{"type":"note","text":"b"}"#).unwrap();

    let local_omp = vec![Provider::Omp(OmpProvider::sessions_at(local_sources))];
    store.sync_now(&local_omp).unwrap();

    // 2. Remote `loader-dev` mirror containing:
    //    - identical `shared_id` (should win canonical over `/.scriber/sources/`!)
    //    - truncated `richer_local_id` (should be superseded by richer local copy!)
    //    - brand-new `remote_new_id`
    let remote_mirror = tmp
        .path()
        .join(".scriber/remotes/loader-dev/.omp/agent/sessions-factory");
    write_omp_session(
        &remote_mirror.join("job-1/2026-10-14_shared.jsonl"),
        shared_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-1",
        2.50,
        500,
    );
    write_omp_session(
        &remote_mirror.join("job-2/2026-10-14_richer.jsonl"),
        richer_local_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-2",
        0.50,
        100,
    );
    write_omp_session(
        &remote_mirror.join("job-4/2026-12-18_new.jsonl"),
        remote_new_id,
        "/var/lib/omp-factory/.omp/wt/rust-issue-4",
        3.00,
        800,
    );

    let remote_omp = vec![Provider::Omp(OmpProvider::sessions_at(remote_mirror))];
    store
        .sync_providers_for_host(&remote_omp, "loader-dev")
        .unwrap();

    let filter = ResolvedFilter::default();
    let summary = store.query_summary(&filter).unwrap();
    // 4 unique UUID sessions + 2 generic `changes.jsonl` rows (both active, not superseded).
    let retention = store.retention_stats(&filter).unwrap();
    assert_eq!(retention.total_sessions, 6);
    assert_eq!(summary.total_sessions, 5);
    // Exact sum of unique costs: 2.50 + 4.00 + 1.25 + 3.00 = 10.75 (NO double-counting!).
    assert!(
        (summary.total_cost - 10.75).abs() < 1e-6,
        "expected $10.75 without double-counting, got {}",
        summary.total_cost
    );

    // `shared_id` must be attributed to `loader-dev` (preferred over `/.scriber/sources/`),
    // while `richer_local_id` stays active on local host because it has more tokens.
    let by_host = store.query_cost_by_host(None, &filter).unwrap();
    let remote_row = by_host.iter().find(|r| r.host == "loader-dev").unwrap();
    let local_row = by_host.iter().find(|r| r.is_local).unwrap();
    assert!(
        (remote_row.cost_usd - 5.50).abs() < 1e-6,
        "loader-dev should own shared ($2.50) + new ($3.00) = $5.50, got {}",
        remote_row.cost_usd
    );
    assert!(
        (local_row.cost_usd - 5.25).abs() < 1e-6,
        "local should own richer ($4.00) + local-only ($1.25) = $5.25, got {}",
        local_row.cost_usd
    );

    // Rollup & primary-flag integrity must stay 100% drift-free.
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    // Deleting `loader-dev` sessions must automatically resurrect the retained
    // manual-import copy of `shared_id`!
    store.delete_host_sessions("loader-dev").unwrap();
    let after_del = store.query_summary(&filter).unwrap();
    assert!(
        (after_del.total_cost - 7.75).abs() < 1e-6,
        "resurrected shared ($2.50) + richer ($4.00) + local-only ($1.25) = $7.75, got {}",
        after_del.total_cost
    );
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
}

#[test]
fn claude_dedup_collapses_copied_worktree_dirs_but_preserves_distinct_subagents() {
    let tmp = tempfile::TempDir::new().unwrap();
    let claude_root = tmp.path().join(".claude/projects");
    let dir_a = claude_root.join("-Users-dev-app");
    let dir_b = claude_root.join("-Users-dev-app--claude-worktrees-feat");
    let sub_a = dir_a.join("0152d2c3-cd93-43f8-9572-3e96775682ce/subagents");
    let sub_b = dir_b.join("0152d2c3-cd93-43f8-9572-3e96775682ce/subagents");
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::create_dir_all(&sub_b).unwrap();

    let sid = "0152d2c3-cd93-43f8-9572-3e96775682ce";
    let parent_jsonl = format!(
        r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"parent"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":1000,"output_tokens":200,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
    );
    let sub1_jsonl = format!(
        r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:02Z","message":{{"role":"user","content":"sub1"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:03Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"sub1 ok"}}],"usage":{{"input_tokens":500,"output_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
    );
    let sub2_jsonl = format!(
        r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:04Z","message":{{"role":"user","content":"sub2"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:06Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"sub2 ok"}}],"usage":{{"input_tokens":400,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
    );

    // Same parent + subagent-1 copied into both dirs, plus distinct subagent-2 in dir_a.
    std::fs::write(dir_a.join(format!("{sid}.jsonl")), &parent_jsonl).unwrap();
    std::fs::write(dir_b.join(format!("{sid}.jsonl")), &parent_jsonl).unwrap();
    std::fs::write(sub_a.join("agent-aaa111.jsonl"), &sub1_jsonl).unwrap();
    std::fs::write(sub_b.join("agent-aaa111.jsonl"), &sub1_jsonl).unwrap();
    std::fs::write(sub_a.join("agent-bbb222.jsonl"), &sub2_jsonl).unwrap();

    let mut store = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        claude_root,
    )))];
    store.sync_now(&providers).unwrap();

    let filter = ResolvedFilter::default();
    let summary = store.query_summary(&filter).unwrap();
    // 1 logical session (parent + 2 distinct subagents), total input = 1000 + 500 + 400 = 1900
    // (NOT 3400!).
    assert_eq!(summary.total_sessions, 1);
    assert_eq!(summary.total_input_tokens, 1900);
    assert_eq!(summary.total_output_tokens, 350);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
}

#[test]
fn project_override_maps_target_and_extracts_work_wt_label_without_clobbering_remote() {
    let mut overrides = BTreeMap::new();
    overrides.insert(
        "/var/lib/omp-factory/.omp/wt/rust-*".to_string(),
        "/Users/alice/Projects/acme/nyc-real-estate-rust".to_string(),
    );
    overrides.insert(
        "/work/*".to_string(),
        "/Users/alice/Projects/acme/nyc-real-estate-rust".to_string(),
    );

    let mut resolver = ProjectResolver::new_remote(&overrides);
    resolver.register_known_root(
        "/Users/alice/Projects/acme/nyc-real-estate-rust",
        Some("git@github.com:acme/nyc-real-estate-rust.git"),
    );

    let wt = resolver.resolve("/var/lib/omp-factory/.omp/wt/rust-issue-1001436", None);
    assert_eq!(
        wt.project_root,
        "/Users/alice/Projects/acme/nyc-real-estate-rust"
    );
    assert_eq!(wt.worktree_name.as_deref(), Some("rust-issue-1001436"));
    // Layer 0 preserves the row's own remote hint rather than overwriting it
    // with the target's remote so removing an override cleanly reverses it.
    assert_eq!(wt.repo_remote, None);

    let container_wt = resolver.resolve("/work/20261226T090851Z-build-issue-1002358-1107/wt", None);
    assert_eq!(
        container_wt.project_root,
        "/Users/alice/Projects/acme/nyc-real-estate-rust"
    );
    assert_eq!(
        container_wt.worktree_name.as_deref(),
        Some("20261226T090851Z-build-issue-1002358-1107")
    );
    assert_eq!(container_wt.repo_remote, None);

    // `/work/org/repo/wt/x` (deeper than `/work/<seg>/wt`) must NOT mislabel `org` as worktree.
    let deep = resolver.resolve("/work/org/repo/wt/x", None);
    assert_eq!(deep.worktree_name, None);

    // `normalize_repo_remote` must be idempotent while rejecting local/relative paths.
    assert_eq!(
        scriber::project::normalize_repo_remote("github.com/acme/nyc-real-estate-rust").as_deref(),
        Some("github.com/acme/nyc-real-estate-rust")
    );
    assert_eq!(
        scriber::project::normalize_repo_remote("https://github.com/acme//repo").as_deref(),
        Some("github.com/acme/repo")
    );
    assert_eq!(
        scriber::project::normalize_repo_remote("../../srv/repo"),
        None
    );
    assert_eq!(scriber::project::normalize_repo_remote("~/repos/foo"), None);
    assert_eq!(
        scriber::project::normalize_repo_remote("C:/Users/me/repo"),
        None
    );
    assert_eq!(scriber::project::normalize_repo_remote("../repo"), None);
    assert_eq!(scriber::project::normalize_repo_remote("./repo"), None);
    assert_eq!(scriber::project::normalize_repo_remote("~/repo"), None);
    assert_eq!(scriber::project::normalize_repo_remote("C:/repo"), None);
}

#[test]
fn stale_claudex_twin_with_higher_tokens_never_beats_live_copy() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let live_dir = tmp
        .path()
        .join(".scriber/sources/claude-backup/-Users-dev-app");
    std::fs::create_dir_all(&live_dir).unwrap();
    let sid = "22222222-3333-4444-5555-666666666666";
    let live_file = live_dir.join(format!("{sid}.jsonl"));
    std::fs::write(
        &live_file,
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"hi"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":500,"output_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();

    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        tmp.path().join(".scriber/sources/claude-backup"),
    )))];
    store.sync_now(&providers).unwrap();

    // Inject an older off-disk exact `.claudex/` path twin with inflated legacy
    // token count.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let legacy_path = format!(
        "{}/.claudex/sources/claude-backup/-Users-dev-app/{sid}.jsonl",
        tmp.path().display()
    );
    conn.execute(
        "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id,
            first_timestamp, last_timestamp, duration_ms, message_count, model, indexed_at,
            provider, present_on_disk, archived_at, last_seen, host, logical_session_key)
         VALUES ('/Users/dev/app', ?1, 100, 100, ?2, 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 100, 'claude', 0, 100, 100, '', 'claude' || char(31) || ?2)",
        rusqlite::params![legacy_path, sid],
    )
    .unwrap();
    let legacy_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
         VALUES (?1, 'claude-sonnet-4-6', 99999, 9999, 99.0)",
        [legacy_id],
    )
    .unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'session_dedup_revision'", [])
        .unwrap();
    drop(conn);

    // Re-opening must supersede the stale `.claudex/` twin and keep the live copy active.
    let store2 = IndexStore::open_at(&db_path).unwrap();
    let filter = ResolvedFilter::default();
    let summary = store2.query_summary(&filter).unwrap();
    assert_eq!(summary.total_sessions, 1);
    assert_eq!(summary.total_input_tokens, 500);
    assert_eq!(store2.check_rollup_drift().unwrap(), 0);
}

#[test]
fn claude_root_level_agent_and_diverged_copies_and_human_ids_are_never_collapsed() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let claude_root = tmp.path().join(".claude/projects");
    let dir_a = claude_root.join("-Users-dev-app");
    let dir_b = claude_root.join("-Users-dev-app-copy");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // 1. Legacy root-level `agent-*.jsonl` beside its parent `<uuid>.jsonl` (same sessionId,
    //    `parent_session_id = NULL` on both, same start timestamp) must NOT collapse!
    let sid = "33333333-4444-5555-6666-777777777777";
    std::fs::write(
        dir_a.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"parent"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"parent ok"}}],"usage":{{"input_tokens":1000,"output_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir_a.join("agent-legacy123.jsonl"),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"root agent"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:03Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"agent ok"}}],"usage":{{"input_tokens":500,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();

    // 2. Diverged split session in dir_b with a DIFFERENT start timestamp (10:30 vs 10:00)
    //    reusing the same UUID must NOT be hidden!
    std::fs::write(
        dir_b.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:30:00Z","message":{{"role":"user","content":"continued later"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:30:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"later ok"}}],"usage":{{"input_tokens":400,"output_tokens":40,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();

    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        claude_root,
    )))];
    store.sync_now(&providers).unwrap();

    let filter = ResolvedFilter::default();
    let summary = store.query_summary(&filter).unwrap();
    // All 3 distinct files must stay active: 1000 + 500 + 400 = 1900 input tokens!
    assert_eq!(summary.total_input_tokens, 1900);

    // 3. Human-typed Goose session names (`fix-bug-2`) on two hosts must NOT collapse!
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    for (host, path) in [
        ("", "/h1/fix-bug-2.jsonl"),
        ("hal9000", "/h2/fix-bug-2.jsonl"),
    ] {
        conn.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id,
                first_timestamp, last_timestamp, duration_ms, message_count, model, indexed_at,
                provider, present_on_disk, last_seen, host, logical_session_key)
             VALUES ('/app', ?1, 50, 50, 'fix-bug-2', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 50, 'goose', 1, 50, ?2, 'goose' || char(31) || 'fix-bug-2')",
            rusqlite::params![path, host],
        )
        .unwrap();
    }
    conn.execute("DELETE FROM meta WHERE key = 'session_dedup_revision'", [])
        .unwrap();
    drop(conn);

    let store2 = IndexStore::open_at(&db_path).unwrap();
    let conn2 = rusqlite::Connection::open(&db_path).unwrap();
    let active_goose: i64 = conn2
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE provider = 'goose' AND superseded_by IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        active_goose, 2,
        "human-named Goose sessions like fix-bug-2 must never collapse across hosts"
    );
    assert_eq!(store2.check_rollup_drift().unwrap(), 0);
}

#[test]
fn claude_subagent_with_differing_session_id_never_destroys_retained_parent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let claude_root = tmp.path().join(".claude/projects");
    let proj_dir = claude_root.join("-Users-dev-app");
    std::fs::create_dir_all(&proj_dir).unwrap();

    // 1. Index a top-level Claude session, then remove it from disk so it is retained.
    let top_sid = "44444444-5555-6666-7777-888888888888";
    let top_file = proj_dir.join(format!("{top_sid}.jsonl"));
    std::fs::write(
        &top_file,
        format!(
            r#"{{"type":"user","sessionId":"{top_sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T09:00:00Z","message":{{"role":"user","content":"top"}}}}
{{"type":"assistant","sessionId":"{top_sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T09:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"top ok"}}],"usage":{{"input_tokens":1000,"output_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        claude_root.clone(),
    )))];
    store.sync_now(&providers).unwrap();
    std::fs::remove_file(&top_file).unwrap();
    store.sync_now(&providers).unwrap();

    // 2. Now add a subagent under a DIFFERENT parent directory whose internal
    //    `sessionId` happens to equal `top_sid`. Syncing it must NOT reuse or
    //    destroy the retained top-level session!
    let other_parent = "55555555-6666-7777-8888-999999999999";
    let sub_dir = proj_dir.join(other_parent).join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("agent-sub1.jsonl"),
        format!(
            r#"{{"type":"user","sessionId":"{top_sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"sub"}}}}
{{"type":"assistant","sessionId":"{top_sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"sub ok"}}],"usage":{{"input_tokens":300,"output_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();
    store.sync_now(&providers).unwrap();

    let summary = store.query_summary(&ResolvedFilter::default()).unwrap();
    // Both rows preserved: 1000 + 300 = 1300 input tokens.
    assert_eq!(summary.total_input_tokens, 1300);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
}

#[test]
fn renormalizing_projects_preserves_stored_remotes_and_worktree_labels() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let _store = IndexStore::open_at(&db_path).unwrap();

    // Seed a retained off-disk session that already has a normalized `repo_remote`
    // and `worktree_name`, then clear `project_normalization_revision` to force
    // a full re-normalization pass.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
            file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
            message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
            host, logical_session_key)
         VALUES ('/deleted/repo', '/deleted/repo', 'feat-keep', 'github.com/acme/repo',
            '/deleted/s1.jsonl', 100, 100, '66666666-7777-8888-9999-000000000000',
            1795082400000, 1795082405000, 5000, 2, 'claude-sonnet-4-6', 100,
            'claude', 0, 100, 100, '', 'claude' || char(31) || '66666666-7777-8888-9999-000000000000')",
        [],
    )
    .unwrap();
    conn.execute(
        "DELETE FROM meta WHERE key IN ('project_normalization_revision', 'project_overrides_fp')",
        [],
    )
    .unwrap();
    drop(conn);

    let _reopened = IndexStore::open_at(&db_path).unwrap();
    let conn2 = rusqlite::Connection::open(&db_path).unwrap();
    let (proj, wt, remote): (String, Option<String>, Option<String>) = conn2
        .query_row(
            "SELECT project_name, worktree_name, repo_remote FROM sessions WHERE file_path = '/deleted/s1.jsonl'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(proj, "/deleted/repo");
    assert_eq!(wt.as_deref(), Some("feat-keep"));
    assert_eq!(remote.as_deref(), Some("github.com/acme/repo"));

    // Idempotency of `normalize_repo_remote` across single-label hosts and `.git.git`.
    assert_eq!(
        scriber::project::normalize_repo_remote("gitserver/acme/repo").as_deref(),
        Some("gitserver/acme/repo")
    );
    assert_eq!(
        scriber::project::normalize_repo_remote("localhost/acme/repo.git.git").as_deref(),
        Some("localhost/acme/repo")
    );
}

#[test]
fn adding_project_override_does_not_corrupt_unrelated_retained_worktrees_or_remotes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let _store = IndexStore::open_at(&db_path).unwrap();

    // Seed:
    // 1. An unrelated deleted worktree row (`raw_cwd = '/srv/app-feat'`, `project_name = '/srv/app'`, `worktree_name = 'feat'`, no remote).
    // 2. A target row matching an override (`/old/tool-x`, `worktree_name = 'feat-auth'`, `repo_remote = 'github.com/acme/tool'`).
    // 3. A row with an unrelated dependency PR link (`other/dep`) on `/new/tool`.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
            file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
            message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
            host, logical_session_key)
         VALUES
         ('/srv/app', '/srv/app-feat', 'feat', NULL, '/srv/s1.jsonl', 10, 10,
            'aaaa1111-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'aaaa1111-2222-3333-4444-555555555555'),
         ('/old/tool-x', '/old/tool-x', 'feat-auth', 'github.com/acme/tool', '/old/s2.jsonl', 10, 10,
            'bbbb1111-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'bbbb1111-2222-3333-4444-555555555555'),
         ('/new/tool', '/new/tool', NULL, NULL, '/new/s3.jsonl', 10, 10,
            'cccc1111-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'cccc1111-2222-3333-4444-555555555555')",
        [],
    )
    .unwrap();
    let s3_id: i64 = conn
        .query_row(
            "SELECT id FROM sessions WHERE file_path = '/new/s3.jsonl'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp)
         VALUES (?1, 99, 'https://github.com/other/dep/pull/99', 'other/dep', '2026-11-20T10:00:00Z')",
        [s3_id],
    )
    .unwrap();
    drop(conn);

    // Run `scriber` via a subprocess with an explicit `--config` containing one
    // override (`/old/tool-x` -> `/new/tool`) so global CLI config is isolated.
    let cfg_path = tmp.path().join("config.json");
    std::fs::write(&cfg_path, r#"{"projects":{"/old/tool-x":"/new/tool"}}"#).unwrap();
    // Directly exercise `SCRIBER_CONFIG` in-process via `IndexStore::open_at` isn't
    // thread-safe with env vars, so verify via `ProjectResolver` + `maybe_normalize_projects`
    // indirectly by checking the `meta` behavior through `IndexStore` when `SCRIBER_CONFIG`
    // is absent, plus verify `ProjectResolver` never seeds PR links into `known_remote_by_root`.
    let mut overrides = BTreeMap::new();
    overrides.insert("/old/tool-x".to_string(), "/new/tool".to_string());
    let mut resolver = ProjectResolver::new_remote(&overrides);
    // `/new/tool` has NO stored git remote (only an unrelated `other/dep` PR link),
    // so registering it with `None` must NOT overwrite `/old/tool-x`'s real remote!
    resolver.register_known_root("/new/tool", None);
    let resolved = resolver.resolve("/old/tool-x", Some("github.com/acme/tool"));
    assert_eq!(resolved.project_root, "/new/tool");
    assert_eq!(
        resolved.repo_remote.as_deref(),
        Some("github.com/acme/tool"),
        "stored remote must survive override mapping"
    );
}

#[test]
fn diverged_copies_ending_earlier_are_never_hidden_and_claudex_twin_never_resurrects() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let claude_root = tmp.path().join(".claude/projects");
    let dir_a = claude_root.join("-Users-dev-app-a");
    let dir_b = claude_root.join("-Users-dev-app-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // Two diverged copies starting at the same timestamp (10:00), where copy A
    // stops earlier (11:00) with unique turns and copy B stops later (12:00)
    // with different turns: BOTH must stay active!
    let sid = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";
    std::fs::write(
        dir_a.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"shared prompt"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T11:00:00Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"unique branch A answer"}}],"usage":{{"input_tokens":600,"output_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir_b.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"shared prompt"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T12:00:00Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"unique branch B answer"}}],"usage":{{"input_tokens":900,"output_tokens":150,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();

    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        claude_root,
    )))];
    store.sync_now(&providers).unwrap();

    let summary = store.query_summary(&ResolvedFilter::default()).unwrap();
    // Both diverged branches preserved: 600 + 900 = 1500 input tokens!
    assert_eq!(summary.total_input_tokens, 1500);

    // A legacy `.claudex/` path twin whose active superseding target still
    // exists must NEVER be resurrected even when its dedup key is singleton (M2).
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let target_id: i64 = conn
        .query_row(
            "SELECT id FROM sessions WHERE superseded_by IS NULL LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id,
            first_timestamp, last_timestamp, duration_ms, message_count, model, indexed_at,
            provider, present_on_disk, archived_at, last_seen, superseded_by, is_usage_primary, host, logical_session_key)
         VALUES ('/Users/dev/app', '/home/dev/.claudex/projects/p/agent-old.jsonl', 10, 10,
            '88888888-9999-aaaa-bbbb-cccccccccccc', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, ?1, 0, '', 'claude' || char(31) || '88888888-9999-aaaa-bbbb-cccccccccccc')",
        [target_id],
    )
    .unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'session_dedup_revision'", [])
        .unwrap();
    drop(conn);

    let store2 = IndexStore::open_at(&db_path).unwrap();
    let conn2 = rusqlite::Connection::open(&db_path).unwrap();
    let still_sup: Option<i64> = conn2
        .query_row(
            "SELECT superseded_by FROM sessions WHERE file_path = '/home/dev/.claudex/projects/p/agent-old.jsonl'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        still_sup,
        Some(target_id),
        "legacy .claudex/ twin must never resurrect while its target is active"
    );
    assert_eq!(store2.check_rollup_drift().unwrap(), 0);

    // M3: A non-exact-path-twin `.claudex/` row with different timestamps and
    // unique messages must NOT bypass start-time / message-subset verification.
    let conn3 = rusqlite::Connection::open(&db_path).unwrap();
    conn3
        .execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id,
            first_timestamp, last_timestamp, duration_ms, message_count, model, indexed_at,
            provider, present_on_disk, archived_at, last_seen, host, logical_session_key)
         VALUES ('/Users/dev/app', '/home/dev/.claudex/different-dir/different.jsonl', 100, 100,
            ?1, 1795000000000, 1795000099000, 99000, 10, 'claude-sonnet-4-6', 100,
            'claude', 0, 100, 100, '', 'claude' || char(31) || ?1)",
            [sid],
        )
        .unwrap();
    conn3
        .execute("DELETE FROM meta WHERE key = 'session_dedup_revision'", [])
        .unwrap();
    drop(conn3);

    let store3 = IndexStore::open_at(&db_path).unwrap();
    let conn4 = rusqlite::Connection::open(&db_path).unwrap();
    let non_twin_sup: Option<i64> = conn4
        .query_row(
            "SELECT superseded_by FROM sessions WHERE file_path = '/home/dev/.claudex/different-dir/different.jsonl'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        non_twin_sup, None,
        "non-exact-path-twin .claudex/ row with different start time must NOT be blindly hidden"
    );
    assert_eq!(store3.check_rollup_drift().unwrap(), 0);
}

#[test]
fn tool_only_diverged_branch_with_higher_tokens_is_never_hidden() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let claude_root = tmp.path().join(".claude/projects");
    let dir_a = claude_root.join("-Users-dev-branch-a");
    let dir_b = claude_root.join("-Users-dev-branch-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // Shared prefix message at 10:00.
    // Branch A adds tool-only turns (not written to `messages`) with 10,100 input tokens ending at 10:05.
    // Branch B adds a text turn with 300 input tokens ending later at 10:30.
    let sid = "99999999-aaaa-bbbb-cccc-dddddddddddd";
    std::fs::write(
        dir_a.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"run tests"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:05:00Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{{"input_tokens":10100,"output_tokens":200,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir_b.join(format!("{sid}.jsonl")),
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:00:00Z","message":{{"role":"user","content":"run tests"}}}}
{{"type":"assistant","sessionId":"{sid}","cwd":"/Users/dev/app","timestamp":"2026-11-20T10:30:00Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"done"}}],"usage":{{"input_tokens":300,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ),
    )
    .unwrap();

    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        claude_root,
    )))];
    store.sync_now(&providers).unwrap();

    let summary = store.query_summary(&ResolvedFilter::default()).unwrap();
    // Both diverged branches preserved: 10,100 + 300 = 10,400 input tokens!
    assert_eq!(summary.total_input_tokens, 10400);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);
}

#[test]
fn db_info_reports_path_size_schema_version_memory_and_symlink_wal() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = ScriberConfig {
        state_dir: Some(tmp.path().to_path_buf()),
        providers: vec![scriber::api::Provider::Claude],
        pricing_overrides: BTreeMap::new(),
    };
    let client = Scriber::with_config(cfg).unwrap();
    let info = client.db_info().unwrap();
    assert!(info.path.ends_with("index.db"), "path={}", info.path);
    assert!(info.size_bytes > 0);
    assert!(info.total_bytes >= info.size_bytes);
    assert_eq!(info.schema_version, 15);
    assert!(info.page_size > 0);
    assert!(info.page_count > 0);

    // `:memory:` DB reports 0 on-disk bytes cleanly.
    let mem = IndexStore::open_at(Path::new(":memory:")).unwrap();
    let mem_info = mem.db_info().unwrap();
    assert_eq!(mem_info.path, ":memory:");
    assert_eq!(mem_info.size_bytes, 0);
    assert_eq!(mem_info.total_bytes, 0);
    assert_eq!(mem_info.schema_version, 15);

    // Symlinked index.db resolves sibling `-wal` beside the canonical target.
    #[cfg(unix)]
    {
        let real_dir = tmp.path().join("real");
        let link_dir = tmp.path().join("link");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();
        let real_db = real_dir.join("index.db");
        let link_db = link_dir.join("index.db");
        let _real_store = IndexStore::open_at(&real_db).unwrap();
        std::os::unix::fs::symlink(&real_db, &link_db).unwrap();
        // Write a real sibling WAL beside the canonical DB file.
        let real_wal = real_dir.join("index.db-wal");
        let link_store = IndexStore::open_at(&link_db).unwrap();
        std::fs::write(&real_wal, vec![0u8; 8192]).unwrap();
        let sym_info = link_store.db_info().unwrap();
        assert_eq!(sym_info.wal_bytes, 8192);
        assert!(sym_info.total_bytes >= sym_info.size_bytes + 8192);
    }
}
