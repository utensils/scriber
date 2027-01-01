use std::fs;
use std::io::Write;
use std::path::PathBuf;

use tempfile::TempDir;

// We test the index through a standalone integration approach:
// create temp dirs mimicking ~/.claude/projects/<encoded-project>/*.jsonl,
// then use the index module's public API.

/// Helper: write JSONL lines to a file inside a temp project dir.
fn setup_project(
    base: &std::path::Path,
    project_encoded: &str,
    session_name: &str,
    lines: &[&str],
) -> PathBuf {
    let proj_dir = base.join(project_encoded);
    fs::create_dir_all(&proj_dir).expect("create project dir");
    let file_path = proj_dir.join(format!("{session_name}.jsonl"));
    let mut f = fs::File::create(&file_path).expect("create jsonl");
    for line in lines {
        writeln!(f, "{line}").expect("write line");
    }
    f.flush().expect("flush");
    file_path
}

/// Realistic session with user + assistant + system + pr-link + file-history-snapshot
fn realistic_session_lines() -> Vec<&'static str> {
    vec![
        r#"{"type":"user","sessionId":"sess-001","timestamp":"2026-04-18T10:00:00Z","message":{"content":"fix the bug"}}"#,
        r#"{"type":"assistant","sessionId":"sess-001","timestamp":"2026-04-18T10:01:00Z","message":{"model":"claude-opus-4-6","stop_reason":"tool_use","usage":{"input_tokens":500,"output_tokens":200,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"inference_geo":"us-east-1","speed":35.2,"service_tier":"default","iterations":1},"content":[{"type":"thinking","text":"let me think"},{"type":"tool_use","name":"Bash","id":"t1","input":{"command":"ls"}},{"type":"text","text":"I found the issue"}]}}"#,
        r#"{"type":"assistant","sessionId":"sess-001","timestamp":"2026-04-18T10:02:00Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":300,"output_tokens":150,"cache_creation_input_tokens":50,"cache_read_input_tokens":800},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"text","text":"Fixed it"}]}}"#,
        r#"{"type":"system","subtype":"turn_duration","durationMs":45000,"timestamp":"2026-04-18T10:01:30Z","sessionId":"sess-001"}"#,
        r#"{"type":"system","subtype":"turn_duration","durationMs":30000,"timestamp":"2026-04-18T10:02:30Z","sessionId":"sess-001"}"#,
        r#"{"type":"pr-link","prNumber":42,"prUrl":"https://github.com/org/repo/pull/42","prRepository":"org/repo","timestamp":"2026-04-18T10:03:00Z","sessionId":"sess-001"}"#,
        r#"{"type":"file-history-snapshot","snapshot":{"messageId":"m1","trackedFileBackups":{"src/main.rs":{"backupFileName":"x","version":1},"src/lib.rs":{"backupFileName":"y","version":1}},"timestamp":"2026-04-18T10:02:00Z"}}"#,
        r#"{"type":"permission-mode","mode":"bypassPermissions","timestamp":"2026-04-18T10:00:00Z","sessionId":"sess-001"}"#,
    ]
}

#[test]
fn session_stats_merge_rolls_up_child() {
    let dir = TempDir::new().unwrap();
    let parent_file = setup_project(
        dir.path(),
        "-Users-test-Projects-x",
        "parent-1",
        &[
            r#"{"type":"user","sessionId":"parent-1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"go"}}"#,
            r#"{"type":"assistant","sessionId":"parent-1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":10},"content":[{"type":"text","text":"ok"}]}}"#,
        ],
    );
    let child_file = setup_project(
        dir.path(),
        "-Users-test-Projects-x",
        "agent-child",
        &[
            r#"{"type":"assistant","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:03:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":900,"output_tokens":90},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"text","text":"done"}]}}"#,
        ],
    );

    let mut parent = scriber::parser::parse_session(&parent_file).unwrap();
    let child = scriber::parser::parse_session(&child_file).unwrap();
    parent.merge(child);

    // Token usage and counts sum across parent + child.
    assert_eq!(parent.usage.input_tokens, 1000);
    assert_eq!(parent.usage.output_tokens, 100);
    // Per-model breakdown spans both models; identity stays the parent's.
    assert_eq!(parent.model_usage.len(), 2);
    assert_eq!(parent.session_id.as_deref(), Some("parent-1"));
    // Timestamp envelope covers both.
    assert_eq!(
        parent.last_timestamp.map(|t| t.to_rfc3339()),
        Some("2026-04-10T10:03:00+00:00".to_string())
    );
}

#[test]
fn test_parser_realistic_session() {
    let dir = TempDir::new().unwrap();
    let lines = realistic_session_lines();
    let file = setup_project(dir.path(), "-Users-test-Projects-myapp", "sess-001", &lines);

    let stats = scriber::parser::parse_session(&file).unwrap();

    assert_eq!(stats.session_id.as_deref(), Some("sess-001"));
    assert_eq!(stats.message_count, 3); // 1 user + 2 assistant
    assert_eq!(stats.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(stats.usage.input_tokens, 800);
    assert_eq!(stats.usage.output_tokens, 350);
    assert_eq!(stats.usage.cache_creation_tokens, 150);
    assert_eq!(stats.usage.cache_read_tokens, 1800);
    assert_eq!(stats.tool_names, vec!["Bash", "Edit"]);
    assert_eq!(stats.model_usage.len(), 1);
    assert_eq!(
        stats
            .model_usage
            .get("claude-opus-4-6")
            .map(|m| m.assistant_message_count),
        Some(2)
    );
    assert_eq!(stats.thinking_block_count, 1);
    assert_eq!(stats.turn_durations.len(), 2);
    assert_eq!(stats.turn_durations[0].0, 45000);
    assert_eq!(stats.pr_links.len(), 1);
    assert_eq!(stats.pr_links[0].0, 42);
    assert_eq!(stats.pr_links[0].2, "org/repo");
    assert_eq!(stats.file_paths_modified.len(), 2);
    assert!(
        stats
            .file_paths_modified
            .contains(&"src/main.rs".to_string())
    );
    assert_eq!(stats.permission_modes.len(), 1);
    assert_eq!(stats.inference_geo.as_deref(), Some("us-east-1"));
    assert_eq!(stats.speed, Some(35.2));
    assert_eq!(stats.iterations, 1);
    assert_eq!(*stats.stop_reason_counts.get("tool_use").unwrap(), 1);
    assert_eq!(*stats.stop_reason_counts.get("end_turn").unwrap(), 1);
}

#[test]
fn test_parser_tracks_mixed_model_usage() {
    let dir = TempDir::new().unwrap();
    let file = setup_project(
        dir.path(),
        "-Users-test-Projects-myapp",
        "sess-mixed",
        &[
            r#"{"type":"user","sessionId":"sess-mixed","timestamp":"2026-04-18T10:00:00Z","message":{"content":"fix it"}}"#,
            r#"{"type":"assistant","sessionId":"sess-mixed","timestamp":"2026-04-18T10:01:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":20,"cache_creation_input_tokens":10,"cache_read_input_tokens":50},"content":[{"type":"text","text":"first pass"}]}}"#,
            r#"{"type":"assistant","sessionId":"sess-mixed","timestamp":"2026-04-18T10:02:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":200,"output_tokens":40,"cache_creation_input_tokens":0,"cache_read_input_tokens":25},"content":[{"type":"text","text":"second pass"}]}}"#,
        ],
    );

    let stats = scriber::parser::parse_session(&file).unwrap();

    assert_eq!(stats.model_usage.len(), 2);
    assert_eq!(
        stats
            .model_usage
            .get("claude-opus-4-6")
            .map(|m| m.usage.input_tokens),
        Some(100)
    );
    assert_eq!(
        stats
            .model_usage
            .get("claude-sonnet-4-6")
            .map(|m| m.usage.input_tokens),
        Some(200)
    );
    let expected = scriber::types::TokenUsage {
        input_tokens: 100,
        output_tokens: 20,
        cache_creation_tokens: 10,
        cache_read_tokens: 50,
    }
    .cost_for_model(Some("claude-opus-4-6"))
        + scriber::types::TokenUsage {
            input_tokens: 200,
            output_tokens: 40,
            cache_creation_tokens: 0,
            cache_read_tokens: 25,
        }
        .cost_for_model(Some("claude-sonnet-4-6"));
    assert!((stats.cost_usd() - expected).abs() < 0.0001);
}

#[test]
fn test_store_canonical_project_path() {
    // Normal path
    assert_eq!(
        scriber::store::canonical_project_path("/Users/test/Projects/myapp"),
        "/Users/test/Projects/myapp"
    );

    // Worktree path should strip to parent
    assert_eq!(
        scriber::store::canonical_project_path(
            "/Users/test/Projects/myapp/.claude/worktrees/branch-hash"
        ),
        "/Users/test/Projects/myapp"
    );

    // Nested worktree
    assert_eq!(
        scriber::store::canonical_project_path(
            "/Users/test/Projects/deep/nested/.claude/worktrees/abc"
        ),
        "/Users/test/Projects/deep/nested"
    );
}

#[test]
fn test_store_decode_and_canonical() {
    let encoded = "-Users-test-Projects-myapp--claude-worktrees-branch-hash";
    let decoded = scriber::store::decode_project_name(encoded);
    assert_eq!(
        decoded,
        "/Users/test/Projects/myapp/.claude/worktrees/branch/hash"
    );
    let canonical = scriber::store::canonical_project_path(&decoded);
    assert_eq!(canonical, "/Users/test/Projects/myapp");
}

#[test]
fn test_cost_for_different_models() {
    use scriber::types::TokenUsage;

    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
    };

    let opus_cost = usage.cost_for_model(Some("claude-opus-4-6"));
    let sonnet_cost = usage.cost_for_model(Some("claude-sonnet-4-6"));
    let haiku_cost = usage.cost_for_model(Some("claude-haiku-4-5-20251001"));

    // Opus 4.6: $5 input + $25 output = $30
    assert!((opus_cost - 30.0).abs() < 0.01);
    // Sonnet: $3 input + $15 output = $18
    assert!((sonnet_cost - 18.0).abs() < 0.01);
    // Haiku 4.5: $1 input + $5 output = $6
    assert!((haiku_cost - 6.0).abs() < 0.01);

    // Verify ordering
    assert!(opus_cost > sonnet_cost);
    assert!(sonnet_cost > haiku_cost);
}

#[test]
fn test_cache_read_cost_dominates() {
    use scriber::types::TokenUsage;

    // Realistic scenario: lots of cache reads
    let usage = TokenUsage {
        input_tokens: 1_000,
        output_tokens: 100_000,
        cache_creation_tokens: 10_000,
        cache_read_tokens: 1_000_000_000, // 1B cache reads
    };

    let cost = usage.cost_for_model(Some("claude-opus-4-6"));
    let cache_read_portion = 1_000_000_000.0 * 1.50 / 1_000_000.0;

    // Cache read should be the dominant cost
    assert!(cache_read_portion / cost > 0.95);
}

#[test]
fn test_format_duration_edge_cases() {
    use scriber::stats::format_duration;

    assert_eq!(format_duration(0), "-");
    assert_eq!(format_duration(999), "0s"); // sub-second rounds to 0
    assert_eq!(format_duration(1000), "1s");
    assert_eq!(format_duration(59_999), "59s");
    assert_eq!(format_duration(60_000), "1m0s");
    assert_eq!(format_duration(3_599_999), "59m59s");
    assert_eq!(format_duration(3_600_000), "1h0m");
    assert_eq!(format_duration(86_400_000), "24h0m");
}

#[test]
fn test_model_pricing_name_detection() {
    use scriber::types::ModelPricing;

    assert_eq!(ModelPricing::name(Some("claude-opus-4-6")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-opus-4-7")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-opus-5")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-sonnet-4-6")), "Sonnet");
    assert_eq!(ModelPricing::name(Some("claude-sonnet-5")), "Sonnet");
    assert_eq!(
        ModelPricing::name(Some("claude-haiku-4-5-20251001")),
        "Haiku"
    );
    assert_eq!(ModelPricing::name(Some("qwen3.6-35b-a3b-ud-mlx")), "Qwen");
    assert_eq!(ModelPricing::name(Some("ollama/qwen3.6:latest")), "Qwen");
    assert_eq!(ModelPricing::name(Some("ollama/gemma4:31b")), "Gemma");
    assert_eq!(ModelPricing::name(Some("<synthetic>")), "Other");
    assert_eq!(ModelPricing::name(None), "Sonnet"); // legacy fallback
    assert_eq!(ModelPricing::name(Some("")), "Sonnet"); // empty legacy fallback
}

#[test]
fn test_short_name_truncation() {
    use scriber::store::short_name;

    // Short paths pass through unchanged
    let short = "/Users/test/foo";
    assert_eq!(short_name(short), short);

    // Long paths get truncated with ellipsis at a path boundary
    let long = "/Users/jamesbrink/Projects/utensils/scriber/.claude/worktrees/something-very-long";
    let result = short_name(long);
    assert!(result.starts_with('…'));
    assert!(result.len() <= 55);
    // Should cut at a '/' boundary
    assert!(result[3..].starts_with('/') || result.len() == long.len());
}

#[test]
fn open_and_merge_repair_retained_opencode_zero_costs_without_provider_dir() {
    use rusqlite::{Connection, params};
    use scriber::index::IndexStore;

    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let _init = IndexStore::open_at(&db_path).unwrap();
    drop(_init);

    // Seed:
    // 1. Retained off-disk OpenCode `zai-coding-plan/glm-5` ($0 provider -> promoted)
    // 2. Local `present_on_disk = 1` OpenCode `anthropic/claude-sonnet-4-6` ($0 provider ->
    //    promoted even when `~/.local/share/opencode` was removed so provider never syncs)
    // 3. Retained `github-copilot/claude-sonnet-4-6` ($3.00 computed -> reverted to $0 provider)
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "DELETE FROM meta WHERE key = 'retained_provider_cost_revision'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
         VALUES (1, '/tmp/proj', '/gone/opencode.db/s1', 10, 1000, 's1', 1760000000000, 1760000001000, 1000, 'opencode', '', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
         VALUES (1, 'zai-coding-plan/glm-5', 1000000, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
         VALUES (2, '/tmp/proj', '/gone/opencode.db/s2', 10, 1000, 's2', 1760000000000, 1760000001000, 1000, 'opencode', '', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
         VALUES (2, 'github-copilot/claude-sonnet-4-6', 1000000, 0, 3.0, 'computed')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
         VALUES (4, '/tmp/proj', '/gone/opencode.db/s4', 10, 1000, 's4', 1760000000000, 1760000001000, 1000, 'opencode', '', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
         VALUES (4, 'anthropic/claude-sonnet-4-6', 1000000, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
    drop(conn);

    // Opening the DB repairs ALL three rows without running opencode sync.
    let mut dst = IndexStore::open_at(&db_path).unwrap();
    let check = Connection::open(&db_path).unwrap();
    let (cost1, src1): (f64, String) = check
        .query_row(
            "SELECT cost_usd, cost_source FROM token_usage WHERE session_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        cost1 > 0.0,
        "retained zai-coding-plan/glm-5 must be priced on open"
    );
    assert_eq!(src1, "computed");
    let (cost2, src2): (f64, String) = check
        .query_row(
            "SELECT cost_usd, cost_source FROM token_usage WHERE session_id = 2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        cost2, 0.0,
        "legacy computed github-copilot row must revert to $0"
    );
    assert_eq!(src2, "provider");
    let (cost4, src4): (f64, String) = check
        .query_row(
            "SELECT cost_usd, cost_source FROM token_usage WHERE session_id = 4",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        cost4 > 0.0,
        "present_on_disk=1 local opencode cloud row must also repair on open when provider dir is gone"
    );
    assert_eq!(src4, "computed");

    // Also verify `merge_from` repairs legacy $0 OpenCode rows imported from another DB.
    let src_db = tmp.path().join("remote.db");
    let _src_init = IndexStore::open_at(&src_db).unwrap();
    drop(_src_init);
    let sconn = Connection::open(&src_db).unwrap();
    sconn
        .execute(
            "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
             VALUES (1, '/tmp/proj', '/remote/opencode.db/s3', 10, 1000, 's3', 1760000000000, 1760000001000, 1000, 'opencode', '', 1)",
            [],
        )
        .unwrap();
    sconn
        .execute(
            "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
             VALUES (1, 'moonshotai-cn/kimi-k2.5', 1000000, 0, 0.0, 'provider')",
            [],
        )
        .unwrap();
    drop(sconn);

    let report = dst.merge_from_host(&src_db, Some("hal9000")).unwrap();
    assert_eq!(report.inserted, 1);
    let (cost3, src3): (f64, String) = check
        .query_row(
            "SELECT tu.cost_usd, tu.cost_source
             FROM token_usage tu JOIN sessions s ON s.id = tu.session_id
             WHERE s.session_id = ?1",
            params!["s3"],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        cost3 > 0.0,
        "merged remote moonshotai-cn/kimi-k2.5 must be priced"
    );
    assert_eq!(src3, "computed");
}

#[test]
fn revision_bumps_reprice_existing_live_opencode_and_retained_computed_zai_rows() {
    use rusqlite::Connection;
    use scriber::index::IndexStore;
    use scriber::providers::{Provider, opencode::OpenCodeProvider};

    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let oc_dir = tmp.path().join("opencode");
    let sess_dir = oc_dir.join("storage/session/p1");
    let msg_dir = oc_dir.join("storage/message/ses_zai");
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::create_dir_all(&msg_dir).unwrap();
    let sess_file = sess_dir.join("ses_zai.json");
    std::fs::write(
        &sess_file,
        r#"{"id":"ses_zai","directory":"/tmp/zai-app","time":{"created":1760000000000,"updated":1760000005000}}"#,
    )
    .unwrap();
    std::fs::write(
        msg_dir.join("msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_zai","role":"assistant","providerID":"zai","modelID":"glm-5","cost":0,"tokens":{"input":1000000,"output":0,"cache":{"read":0,"write":0}},"time":{"created":1760000001000,"completed":1760000003000}}"#,
    )
    .unwrap();

    let providers = vec![Provider::OpenCode(OpenCodeProvider::at(oc_dir.clone()))];
    let mut store = IndexStore::open_at(&db_path).unwrap();
    store.sync_now(&providers).unwrap();
    drop(store);

    // Simulate a v0.23.0 DB where both `pricing_revision` (15) and
    // `provider_cost_revision:opencode` (2) were already stamped and `zai/glm-5`
    // was stored as `$0.00` (live provider row + retained computed row).
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE meta SET value = '15' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE meta SET value = '2' WHERE key = 'provider_cost_revision:opencode'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 0.0, cost_source = 'provider'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
         VALUES (99, '/tmp/zai-app', '/gone/computed.jsonl', 10, 1000, 's99', 1760000000000, 1760000001000, 1000, 'claude', '', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
         VALUES (99, 'zai/glm-5', 1000000, 0, 0.0, 'computed')",
        [],
    )
    .unwrap();
    drop(conn);

    // Re-opening + incremental `ensure_fresh` must upgrade BOTH rows to > $0.
    let mut upgraded = IndexStore::open_at(&db_path).unwrap();
    upgraded.ensure_fresh(&providers).unwrap();
    let check = Connection::open(&db_path).unwrap();
    let live_cost: f64 = check
        .query_row(
            "SELECT tu.cost_usd FROM token_usage tu JOIN sessions s ON s.id = tu.session_id WHERE s.session_id = 'ses_zai'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let computed_cost: f64 = check
        .query_row(
            "SELECT cost_usd FROM token_usage WHERE session_id = 99",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(live_cost > 0.0, "live zai/glm-5 row must reprice on sync");
    assert!(
        (live_cost - computed_cost).abs() < 1e-9,
        "live ({live_cost}) and retained computed ({computed_cost}) zai/glm-5 costs must match"
    );
}

#[test]
fn merge_reverts_override_promoted_opencode_rows_on_no_override_destination() {
    use rusqlite::Connection;
    use scriber::index::IndexStore;

    let tmp = tempfile::TempDir::new().unwrap();
    let src_db = tmp.path().join("src_with_overrides.db");
    let dst_db = tmp.path().join("dst_no_overrides.db");
    let _init_src = IndexStore::open_at(&src_db).unwrap();
    drop(_init_src);

    // Source DB has OpenCode rows that were promoted to `computed` because
    // the source machine had custom `pricing_overrides` for `github-copilot/*`
    // and `homelab/*`.
    let sconn = Connection::open(&src_db).unwrap();
    for (id, sid, model, cost) in [
        (1, "s_copilot", "github-copilot/claude-sonnet-4-6", 0.50),
        (2, "s_homelab", "homelab/claude-sonnet-4-6", 0.25),
    ] {
        sconn
            .execute(
                "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk)
                 VALUES (?1, '/tmp/proj', ?2, 10, 1000, ?3, 1760000000000, 1760000001000, 1000, 'opencode', '', 1)",
                rusqlite::params![id, format!("/remote/opencode.db/{sid}"), sid],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd, cost_source)
                 VALUES (?1, ?2, 1000000, 0, ?3, 'computed')",
                rusqlite::params![id, model, cost],
            )
            .unwrap();
    }
    drop(sconn);

    // Destination DB has NO overrides; merging must revert both rows back to
    // `$0.00 provider` instead of charging built-in Sonnet `$3.00`!
    let mut dst = IndexStore::open_at(&dst_db).unwrap();
    let report = dst.merge_from_host(&src_db, Some("machine-a")).unwrap();
    assert_eq!(report.inserted, 2);
    drop(dst);

    let dconn = Connection::open(&dst_db).unwrap();
    for sid in ["s_copilot", "s_homelab"] {
        let (cost, src): (f64, String) = dconn
            .query_row(
                "SELECT tu.cost_usd, tu.cost_source
                 FROM token_usage tu JOIN sessions s ON s.id = tu.session_id
                 WHERE s.session_id = ?1",
                rusqlite::params![sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            cost.abs() < 1e-9,
            "merged {sid} must revert to $0.00 on no-override destination, got {cost}"
        );
        assert_eq!(src, "provider", "{sid} must restore cost_source='provider'");
    }
}

#[test]
fn opencode_unpriced_known_cloud_model_stores_computed_while_free_stores_provider() {
    use rusqlite::Connection;
    use scriber::index::IndexStore;
    use scriber::providers::{Provider, opencode::OpenCodeProvider};

    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let oc_dir = tmp.path().join("opencode");
    let sess_dir = oc_dir.join("storage/session/p1");
    std::fs::create_dir_all(&sess_dir).unwrap();
    for (sid, provider, model) in [
        ("ses_future", "openai", "brand-new-unpriced-model-x"),
        ("ses_free", "openrouter", "qwen/qwen3-32b:free"),
    ] {
        let msg_dir = oc_dir.join("storage/message").join(sid);
        std::fs::create_dir_all(&msg_dir).unwrap();
        std::fs::write(
            sess_dir.join(format!("{sid}.json")),
            format!(
                r#"{{"id":"{sid}","directory":"/tmp/app","time":{{"created":1760000000000,"updated":1760000005000}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            msg_dir.join("m1.json"),
            format!(
                r#"{{"id":"m1","sessionID":"{sid}","role":"assistant","providerID":"{provider}","modelID":"{model}","cost":0,"tokens":{{"input":1000000,"output":0,"cache":{{"read":0,"write":0}}}},"time":{{"created":1760000001000,"completed":1760000002000}}}}"#
            ),
        )
        .unwrap();
    }

    let providers = vec![Provider::OpenCode(OpenCodeProvider::at(oc_dir))];
    let mut store = IndexStore::open_at(&db_path).unwrap();
    store.sync_now(&providers).unwrap();
    drop(store);

    let conn = Connection::open(&db_path).unwrap();
    let (future_cost, future_src): (f64, String) = conn
        .query_row(
            "SELECT tu.cost_usd, tu.cost_source FROM token_usage tu JOIN sessions s ON s.id = tu.session_id WHERE s.session_id = 'ses_future'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(future_cost, 0.0);
    assert_eq!(
        future_src, "computed",
        "unpriced known cloud model must stay 'computed' so future PRICING_REVISION bumps price it"
    );

    let (free_cost, free_src): (f64, String) = conn
        .query_row(
            "SELECT tu.cost_usd, tu.cost_source FROM token_usage tu JOIN sessions s ON s.id = tu.session_id WHERE s.session_id = 'ses_free'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(free_cost, 0.0);
    assert_eq!(free_src, "provider", ":free model must remain 'provider'");
}
