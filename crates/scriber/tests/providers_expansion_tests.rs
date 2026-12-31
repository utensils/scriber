//! Integration tests for expanded pricing (Gemini Helium, 2026→2027 promo
//! transitions, cloud-namespaced 2026 commercial models, Claude 1h + fast
//! cache writes, override safety), enhanced provider telemetry (Codex
//! apply_patch JSON unescaping & cwd path dedup, Pi/OMP files & whole turns,
//! Claude Edit/Write dedup & 1h upgrade reparse, Antigravity Helium &
//! stop_reason, Cursor CLI & empty-draft skip, Kiro/Amazon Q fallback), the 3
//! new harnesses (Qwen Code, Continue, Aider) in their real upstream formats,
//! and public `scriber::api::Scriber` coverage.

use std::collections::BTreeMap;
use std::fs;

use scriber::api::{Filter, Provider as ApiProvider, Scriber, ScriberConfig};
use scriber::config::SourceConfig;
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{
    AiderProvider, AntigravityProvider, ClaudeProvider, CodexProvider, ContinueProvider,
    CursorProvider, KiroProvider, PiProvider, Provider, QwenProvider, SessionProvider,
};
use scriber::store::SessionStore;
use scriber::types::{ModelPricing, TokenUsage};
use tempfile::TempDir;

#[test]
fn pricing_covers_gemini_helium_date_cutoffs_cloud_vendors_and_local_free_guards() {
    // Gemini Helium (bare, v4, and Antigravity tiered-effort suffix).
    for id in [
        "gemini-helium",
        "gemini-4-helium",
        "gemini-helium-tiered-xhigh",
        "google/gemini-4-helium-high",
    ] {
        let p = ModelPricing::for_model(Some(id));
        assert_eq!(p.input_per_mtok, 1.50, "{id}");
        assert_eq!(p.output_per_mtok, 7.50, "{id}");
        assert_eq!(p.cache_read_per_mtok, 0.075, "{id}");
        assert_eq!(ModelPricing::name(Some(id)), "Gemini", "{id}");
    }

    // Effective-date pricing: Gemini 4 Carbon/Argon (2026-12-01) and Flash (2027-01-01).
    let ts_nov_2026 = 1_796_083_199_000_i64; // 2026-11-30T23:59:59Z
    let ts_dec_2026 = 1_796_083_200_000_i64; // 2026-12-01T00:00:00Z
    assert_eq!(
        ModelPricing::for_model_at(Some("gemini-4-carbon"), Some(ts_nov_2026)).input_per_mtok,
        2.0
    );
    assert_eq!(
        ModelPricing::for_model_at(Some("gemini-4-carbon"), Some(ts_dec_2026)).input_per_mtok,
        4.0
    );

    let ts_2026 = 1_798_761_599_000_i64; // 2026-12-31T23:59:59Z
    let ts_2027 = 1_798_761_600_000_i64; // 2027-01-01T00:00:00Z
    let p_2026 = ModelPricing::for_model_at(Some("gemini-3.8-flash"), Some(ts_2026));
    let p_2027 = ModelPricing::for_model_at(Some("gemini-3.8-flash"), Some(ts_2027));
    assert_eq!(p_2026.input_per_mtok, 0.75);
    assert_eq!(p_2026.output_per_mtok, 3.75);
    assert_eq!(p_2027.input_per_mtok, 1.50);
    assert_eq!(p_2027.output_per_mtok, 7.50);

    // Cloud-namespaced 2026 commercial vendors.
    for (id, exp_in, exp_out) in [
        ("deepseek/deepseek-v4.1-flash", 0.30, 1.20),
        ("openrouter/deepseek/deepseek-v4-pro", 1.32, 3.96),
        ("moonshotai/kimi-k2", 0.50, 2.50),
        ("openrouter/moonshotai/kimi-k2.5", 0.60, 3.00),
        ("openrouter/z-ai/glm-5.3-flash", 0.20, 0.80),
        ("openrouter-flash/z-ai/glm-5.3-flash", 0.20, 0.80),
        ("z-ai/glm-5.2", 1.40, 4.40),
        ("minimax/minimax-m2.5", 0.30, 1.20),
        ("mistral/devstral-2", 0.40, 2.00),
        ("dashscope/qwen3-coder", 0.22, 1.80),
        ("openrouter/qwen/qwen3-coder", 0.22, 1.80),
    ] {
        let p = ModelPricing::for_model(Some(id));
        assert_eq!(p.input_per_mtok, exp_in, "{id}");
        assert_eq!(p.output_per_mtok, exp_out, "{id}");
    }

    // Bare open-weight & self-hosted namespaces stay strictly $0.
    for free_id in [
        "ollama-localhost/qwen3.6:35b",
        "ollama_chat/deepseek-r1",
        "ollama-plato/deepseek-v4.1-flash",
        "lmstudio-localhost/glm-5.2",
        "mlx-community/glm-5",
        "llama.cpp/kimi-k2",
        "bonsai2-local/bonsai-2-27b",
        "plato/qwen3.8-flash-next",
        "hal9000/qwen3-coder",
        "qwen3-coder",
        "kimi-k2.5-thinking",
        "minimax-m2.5",
        "glm-4.7",
        "devstral-small",
        "codex-auto-review",
    ] {
        let p = ModelPricing::for_model(Some(free_id));
        assert_eq!(p.input_per_mtok, 0.0, "{free_id} must be free");
        assert_eq!(p.output_per_mtok, 0.0, "{free_id} must be free");
    }
    assert_eq!(ModelPricing::name(Some("codex-auto-review")), "Codex");
}

#[test]
fn claude_1h_fast_cache_writes_path_dedup_and_upgrade_reparse_work() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj = projects.join("-tmp-claude-1h");
    fs::create_dir_all(&proj).unwrap();

    // Sonnet 5.6 ($2 in, 5m cw $2.50, 1h cw $4.00) + snapshot relative path + Edit absolute path
    // must deduplicate into one `"src/lib.rs"` entry.
    let lines = [
        r#"{"type":"user","sessionId":"cl-1h-001","timestamp":"2026-12-30T10:00:00Z","cwd":"/tmp/claude-1h","message":{"role":"user","content":"update lib.rs"}}"#,
        r#"{"type":"assistant","sessionId":"cl-1h-001","timestamp":"2026-12-30T10:00:08Z","cwd":"/tmp/claude-1h","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-5-6","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000,"ephemeral_5m_input_tokens":0}},"content":[{"type":"tool_use","name":"Edit","id":"t1","input":{"file_path":"/tmp/claude-1h/src/lib.rs"}},{"type":"text","text":"Done"}]}}"#,
        r#"{"type":"file-history-snapshot","snapshot":{"messageId":"msg_1","trackedFileBackups":{"src/lib.rs":{"backupFileName":"b1","version":1}},"timestamp":"2026-12-30T10:00:08Z"}}"#,
    ];
    fs::write(proj.join("cl-1h-001.jsonl"), lines.join("\n")).unwrap();

    // Check `--no-index` direct parser parity (M2).
    let direct = scriber::parser::parse_session(&proj.join("cl-1h-001.jsonl")).unwrap();
    assert!((direct.cost_usd() - 4.0).abs() < 1e-6);
    assert_eq!(direct.file_paths_modified, vec!["src/lib.rs".to_string()]);
    assert!(
        direct.turn_durations.is_empty(),
        "Claude must not mix derived turns with native turn_durations"
    );

    // Opus 5.6 fast mode + 1h cache writes = 2.0x fast input ($8.00 * 2.0 = $16.00/MTok).
    let fast_u = TokenUsage {
        cache_creation_tokens: 1_000_000,
        ..Default::default()
    };
    let fast_1h_cost = fast_u.cost_with_usage_details(
        Some("claude-opus-5-6"),
        &fast_u,
        1_000_000,
        1_000_000,
        None,
    );
    assert!(
        (fast_1h_cost - 16.0).abs() < 1e-6,
        "expected $16.00 for Opus 5.6 fast 1h cache write, got {fast_1h_cost}"
    );

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    assert_eq!(store.sync_now(&providers).unwrap(), 1);

    let sum = store
        .query_cost_summary(None, &ResolvedFilter::default())
        .unwrap();
    assert!((sum.cost_usd - 4.0).abs() < 1e-6);

    let files = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(files.len(), 1, "snapshot + Edit absolute path must dedup");
    assert_eq!(files[0].file_path, "src/lib.rs");

    // Simulate legacy pre-upgrade DB: clear claude_usage_revision + downgrade cost_usd to 5m ($2.50).
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'claude_usage_revision'", [])
        .unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 2.50, fast_usage = NULL",
        [],
    )
    .unwrap();
    drop(conn);

    // Next ensure_fresh must detect stale claude_usage_revision and reparse on-disk file!
    let mut reopened = IndexStore::open_at(&db_path).unwrap();
    reopened.ensure_fresh(&providers).unwrap();
    let after = reopened
        .query_cost_summary(None, &ResolvedFilter::default())
        .unwrap();
    assert!(
        (after.cost_usd - 4.0).abs() < 1e-6,
        "claude_usage_revision upgrade must reparse on-disk 1h writes, got {}",
        after.cost_usd
    );
    assert_eq!(reopened.check_rollup_drift().unwrap(), 0);
}

#[test]
fn codex_apply_patch_json_escaping_pi_whole_turns_and_str_replace_view_skip() {
    let tmp = TempDir::new().unwrap();

    // Codex session with BOTH custom_tool_call apply_patch, function_call JSON-escaped
    // apply_patch, and a read-only str_replace_editor view (must be ignored).
    let codex_root = tmp.path().join("codex");
    let codex_sess_dir = codex_root.join("sessions/2026/12/30");
    fs::create_dir_all(&codex_sess_dir).unwrap();
    let codex_lines = [
        r#"{"timestamp":"2026-12-30T10:00:00Z","type":"session_meta","payload":{"id":"cdx-1","cwd":"/tmp/demo-repo"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"patch files"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: /tmp/demo-repo/src/main.rs\n*** Add File: src/new_mod.rs\n*** End Patch"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:04Z","type":"response_item","payload":{"type":"function_call","name":"apply_patch","arguments":"{\"input\":\"*** Begin Patch\\n*** Update File: src/main.rs\\n*** Update File: src/fn_patch.rs\\n*** End Patch\"}"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:04Z","type":"response_item","payload":{"type":"function_call","name":"str_replace_editor","arguments":"{\"command\":\"view\",\"path\":\"src/read_only.rs\"}"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:05Z","type":"event_msg","payload":{"type":"agent_message","message":"Working on it..."}}"#,
        r#"{"timestamp":"2026-12-30T10:00:11Z","type":"event_msg","payload":{"type":"agent_message","message":"All done! Note we previously merged https://github.com/other/repo/pull/42"}}"#,
    ];
    let mut codex_lines_1_with_cargo = codex_lines.to_vec();
    codex_lines_1_with_cargo.push(
        r#"{"timestamp":"2026-12-30T10:00:06Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: /tmp/demo-repo/Cargo.toml\n*** End Patch"}}"#,
    );
    fs::write(
        codex_sess_dir.join("rollout-2026-12-30-cdx-1.jsonl"),
        codex_lines_1_with_cargo.join("\n"),
    )
    .unwrap();
    // Second Codex repo also editing `Cargo.toml` (#8) with a 45-minute turn (#10).
    let codex_lines_2 = [
        r#"{"timestamp":"2026-12-30T10:00:00Z","type":"session_meta","payload":{"id":"cdx-2","cwd":"/tmp/other-repo"}}"#,
        r#"{"timestamp":"2026-12-30T10:00:00Z","type":"event_msg","payload":{"type":"user_message","message":"long refactor"}}"#,
        r#"{"timestamp":"2026-12-30T10:05:00Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: /tmp/other-repo/Cargo.toml\n*** End Patch"}}"#,
        r#"{"timestamp":"2026-12-30T10:45:00Z","type":"event_msg","payload":{"type":"agent_message","message":"Completed 45-minute refactor"}}"#,
    ];
    fs::write(
        codex_sess_dir.join("rollout-2026-12-30-cdx-2.jsonl"),
        codex_lines_2.join("\n"),
    )
    .unwrap();

    // Pi session with write/edit tool calls and multi-step assistant reply (whole turn = 7s).
    let pi_root = tmp.path().join("pi");
    let pi_sess_dir = pi_root.join("sessions/-tmp-pi-repo");
    fs::create_dir_all(&pi_sess_dir).unwrap();
    let pi_lines = [
        r#"{"type":"session","id":"pi-1","cwd":"/tmp/pi-repo","timestamp":"2026-12-30T11:00:00Z"}"#,
        r#"{"type":"message","timestamp":"2026-12-30T11:00:01Z","message":{"role":"user","content":"edit config"}}"#,
        r#"{"type":"message","timestamp":"2026-12-30T11:00:03Z","message":{"role":"assistant","provider":"anthropic","model":"claude-sonnet-5-6","content":[{"type":"toolCall","id":"c1","name":"edit","arguments":{"path":"/tmp/pi-repo/src/cfg.rs"}},{"type":"text","text":"Editing..."}],"usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.001}}}}"#,
        r#"{"type":"message","timestamp":"2026-12-30T11:00:08Z","message":{"role":"assistant","provider":"anthropic","model":"claude-sonnet-5-6","content":[{"type":"text","text":"Updated!"}],"usage":{"input":50,"output":25,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.001}}}}"#,
    ];
    fs::write(pi_sess_dir.join("pi-1.jsonl"), pi_lines.join("\n")).unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![
        Provider::Codex(CodexProvider::at(codex_root)),
        Provider::Pi(PiProvider::at(pi_root)),
    ];
    assert_eq!(store.sync_now(&providers).unwrap(), 3);

    let file_rows = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 20)
        .unwrap();
    let files: Vec<String> = file_rows.iter().map(|f| f.file_path.clone()).collect();
    assert!(files.contains(&"src/main.rs".to_string()));
    assert!(files.contains(&"src/new_mod.rs".to_string()));
    assert!(files.contains(&"src/fn_patch.rs".to_string()));
    assert!(files.contains(&"src/cfg.rs".to_string()));
    assert!(
        !files.contains(&"src/read_only.rs".to_string()),
        "str_replace_editor view must not count as file modification"
    );
    assert_eq!(
        files.iter().filter(|p| p.as_str() == "src/main.rs").count(),
        1,
        "absolute + relative src/main.rs must dedup"
    );
    let cargo_rows: Vec<_> = file_rows
        .iter()
        .filter(|f| f.file_path == "Cargo.toml")
        .collect();
    assert_eq!(
        cargo_rows.len(),
        2,
        "Cargo.toml across 2 repos must not merge"
    );

    // Mentioning "merged https://github.com/other/repo/pull/42" must NOT create a PR link (M5).
    let prs = store
        .query_pr_links(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(
        prs.is_empty(),
        "mentioned/merged PR URL must not be recorded as created: {prs:?}"
    );

    // Whole-turn duration: Codex demo-repo 10s, Codex other-repo 45m, Pi 7s.
    let turns = store
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    let codex_turn = turns
        .iter()
        .find(|t| t.project.contains("demo-repo"))
        .unwrap();
    assert_eq!(codex_turn.max_duration_ms, 10_000);
    let long_turn = turns
        .iter()
        .find(|t| t.project.contains("other-repo"))
        .unwrap();
    assert_eq!(long_turn.max_duration_ms, 45 * 60 * 1000);
    let pi_turn = turns
        .iter()
        .find(|t| t.project.contains("pi-repo"))
        .unwrap();
    assert_eq!(pi_turn.max_duration_ms, 7_000);
}

#[test]
fn antigravity_helium_cursor_cli_and_amazonq_kiro_fallback_work() {
    let tmp = TempDir::new().unwrap();

    let agy_root = tmp.path().join("agy");
    let agy_log = agy_root.join("brain/conv-helium-1/.system_generated/logs");
    fs::create_dir_all(&agy_log).unwrap();
    let agy_lines = [
        r#"{"source":"USER_EXPLICIT","created_at":"2026-12-30T12:00:00Z","content":"hello"}"#,
        r#"{"source":"MODEL","created_at":"2026-12-30T12:00:06Z","model":"gemini-helium-tiered-xhigh","stop_reason":"STOP","input_tokens":1000000,"output_tokens":100000,"cache_read_tokens":0,"content":"Done!"}"#,
    ];
    fs::write(agy_log.join("transcript.jsonl"), agy_lines.join("\n")).unwrap();

    // Direct `--session-dir cursor=<projects-dir>` without `timestamp` field:
    // inline `<timestamp>` tag and file mtime fallback (#7).
    let cursor_projects = tmp.path().join("cursor-projects");
    let cursor_tr = cursor_projects.join("Users-dev-Projects-demo/agent-transcripts");
    fs::create_dir_all(&cursor_tr).unwrap();
    let cursor_lines = [
        r#"{"role":"user","content":"<timestamp>2026-12-30T12:00:00Z</timestamp> fix bug"}"#,
        r#"{"role":"assistant","model":"claude-sonnet-5-6","content":[{"type":"tool_use","name":"write_file","input":{"path":"src/fix.rs"}},{"type":"text","text":"Opened https://github.com/utensils/scriber/pull/999"}]}"#,
    ];
    fs::write(cursor_tr.join("cli-sess-1.jsonl"), cursor_lines.join("\n")).unwrap();

    // Legacy Amazon Q Developer CLI SQLite (`conversations` table, #6) with a
    // malformed JSON row BEFORE the valid row (must not abort the scan!) + JSONL.
    let q_root = tmp.path().join("amazonq");
    fs::create_dir_all(&q_root).unwrap();
    fs::write(
        q_root.join("q-sess-1.jsonl"),
        r#"{"role":"user","timestamp":"2026-12-30T12:00:00Z","content":"deploy"}
{"role":"assistant","timestamp":"2026-12-30T12:00:02Z","content":"Opened https://github.com/utensils/scriber/pull/888"}"#,
    )
    .unwrap();
    let q_db = rusqlite::Connection::open(q_root.join("data.sqlite3")).unwrap();
    q_db.execute_batch(
        "CREATE TABLE conversations (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO conversations (key, value) VALUES ('/tmp/broken', '{not valid json');
         INSERT INTO conversations (key, value) VALUES (
           '/tmp/amazonq-repo',
           '{\"conversation_id\":\"q-sql-1\",\"history\":[{\"user\":{\"content\":{\"Prompt\":{\"prompt\":\"hello q\"}},\"timestamp\":\"2026-12-30T12:10:00Z\"},\"assistant\":{\"Response\":{\"content\":\"hi from amazon q\"}}}]}'
         );",
    )
    .unwrap();
    drop(q_db);

    // Second Kiro root with the SAME migrated `conversation_id` (`q-sql-1`) in
    // `conversations_v2` wired via `with_session_dirs` — must dedup across roots!
    let kiro_v2_root = tmp.path().join("kiro-cli");
    fs::create_dir_all(&kiro_v2_root).unwrap();
    let k_db = rusqlite::Connection::open(kiro_v2_root.join("data.sqlite3")).unwrap();
    k_db.execute_batch(
        "CREATE TABLE conversations_v2 (key TEXT, conversation_id TEXT, value TEXT NOT NULL, created_at INTEGER, updated_at INTEGER);
         INSERT INTO conversations_v2 (key, conversation_id, value, created_at, updated_at) VALUES (
           '/tmp/amazonq-repo',
           'q-sql-1',
           '{\"conversation_id\":\"q-sql-1\",\"history\":[{\"user\":{\"content\":{\"Prompt\":{\"prompt\":\"hello q\"}},\"timestamp\":\"2026-12-30T12:10:00Z\"},\"assistant\":{\"Response\":{\"content\":\"hi from kiro\"}}}]}',
           1798632600000,
           1798632605000
         );",
    )
    .unwrap();
    drop(k_db);

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![
        Provider::Antigravity(AntigravityProvider::at(agy_root)),
        Provider::Cursor(CursorProvider::at(cursor_projects)),
        Provider::Kiro(KiroProvider::at(kiro_v2_root)).with_session_dirs(vec![q_root]),
    ];
    assert_eq!(store.sync_now(&providers).unwrap(), 4);

    let cursor_sessions = store
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                providers: vec!["cursor".to_string()],
                since_ms: Some(1_796_083_200_000),
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(cursor_sessions.len(), 1);
    assert!(cursor_sessions[0].first_timestamp_ms.is_some());

    // Amazon Q SQLite `conversations` row must have a valid timestamp so `--since` finds it (M3).
    let kiro_sessions = store
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                providers: vec!["kiro".to_string()],
                since_ms: Some(1_796_083_200_000),
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(kiro_sessions.len(), 2);
    assert!(kiro_sessions.iter().all(|s| s.first_timestamp_ms.is_some()));

    let agy_filter = ResolvedFilter {
        providers: vec!["antigravity".to_string()],
        ..Default::default()
    };
    let agy_cost = store.query_cost_summary(None, &agy_filter).unwrap();
    assert!((agy_cost.cost_usd - 2.25).abs() < 1e-6);
    let agy_sum = store.query_summary(&agy_filter).unwrap();
    assert_eq!(agy_sum.median_turn_duration_ms, Some(6000.0));
    assert_eq!(agy_sum.top_stop_reasons, vec![("STOP".to_string(), 1)]);

    let prs = store
        .query_pr_links(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(prs.iter().any(|p| p.pr_number == 999));
    assert!(prs.iter().any(|p| p.pr_number == 888));
}

fn seed_qwen_continue_aider_fixtures(
    tmp: &TempDir,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    // 1. Qwen Code real current layout (`~/.qwen/projects/<encoded>/chats/<id>.jsonl`),
    // plus ignored `logs.json` and `checkpoints/cp.json`.
    let qwen_root = tmp.path().join("qwen");
    let qwen_proj = qwen_root.join("projects/-tmp-qwen-repo");
    fs::create_dir_all(qwen_proj.join("chats")).unwrap();
    fs::create_dir_all(qwen_proj.join("checkpoints")).unwrap();
    fs::write(
        qwen_proj.join("logs.json"),
        r#"[{"type":"user","content":"dup"}]"#,
    )
    .unwrap();
    fs::write(qwen_proj.join("checkpoints/cp.json"), r#"{"messages":[]}"#).unwrap();
    let qwen_jsonl = [
        r#"{"type":"user","sessionId":"qwen-s1","cwd":"/tmp/qwen-repo","timestamp":"2026-12-30T10:00:00Z","message":{"role":"user","parts":[{"text":"add qwen test"}]}}"#,
        r#"{"type":"assistant","sessionId":"qwen-s1","cwd":"/tmp/qwen-repo","timestamp":"2026-12-30T10:00:05Z","model":"dashscope/qwen3-coder","message":{"role":"model","parts":[{"thought":true,"text":"thinking..."},{"functionCall":{"name":"write_file","args":{"path":"/tmp/qwen-repo/src/qwen_demo.rs"}}},{"text":"Created https://github.com/utensils/scriber/pull/777"}]},"usageMetadata":{"promptTokenCount":2000,"cachedContentTokenCount":500,"candidatesTokenCount":400,"thoughtsTokenCount":100}}"#,
    ];
    fs::write(qwen_proj.join("chats/qwen-s1.jsonl"), qwen_jsonl.join("\n")).unwrap();

    // 2. Continue real IDE (Anthropic `promptTokens` already uncached, M1) +
    // Continue CLI snake_case (`prompt_tokens_details`, `usage.model`, `cost_cents`, M2) +
    // cost-only `usage.totalCost: 0.42` (#5).
    let cont_root = tmp.path().join("continue-sessions");
    fs::create_dir_all(&cont_root).unwrap();
    fs::write(
        cont_root.join("sessions.json"),
        r#"[{"sessionId":"cont-s1","dateCreated":"1798624800000","workspaceDirectory":"/tmp/continue-repo"},{"sessionId":"cont-s2","dateCreated":"1798624900000","workspaceDirectory":"/tmp/continue-repo"},{"sessionId":"cont-s3","dateCreated":"1798625000000","workspaceDirectory":"/tmp/continue-repo"}]"#,
    )
    .unwrap();
    fs::write(
        cont_root.join("cont-s1.json"),
        r#"{"sessionId":"cont-s1","chatModelTitle":"Claude 4.5 Opus","history":[{"message":{"role":"user","content":"refactor module"}},{"message":{"role":"assistant","content":"Done!","usage":{"promptTokens":3000,"completionTokens":200,"promptTokensDetails":{"cachedTokens":50000,"cacheWriteTokens":2000}},"toolCalls":[{"function":{"name":"edit_file","arguments":"{\"path\":\"src/cont.rs\"}"}}]}}]}"#,
    )
    .unwrap();
    fs::write(
        cont_root.join("cont-s2.json"),
        r#"{"sessionId":"cont-s2","chatModelTitle":"Claude Opus 4.5","usage":{"totalCost":0.42},"history":[{"message":{"role":"user","content":"check"}},{"message":{"role":"assistant","content":"ok"}}]}"#,
    )
    .unwrap();
    // Continue CLI realistic fixture: Continue's flat $1/$2 fallback estimator
    // writes `totalCost: 0.12` for `claude-opus-5-6` (ignoring cache), while
    // scriber's rate card accurately computes $1.30 (100k*$4 + 10k*$20 + 1M*$0.20 + 100k*$5 = $1.30).
    // Also includes an OpenRouter `anthropic/claude-sonnet-5-6` turn (cache-inclusive
    // `prompt_tokens: 5500`, `cache_read: 4000`, `cache_write: 500` => 1000 uncached,
    // cost = (1000*$2 + 100*$10 + 4000*$0.10 + 500*$2.50)/1e6 = $0.00465).
    fs::write(
        cont_root.join("cont-s3.json"),
        r#"{"sessionId":"cont-s3","usage":{"totalCost":0.12},"history":[{"message":{"role":"user","content":"cli opus"}},{"message":{"role":"assistant","content":"done opus","usage":{"model":"claude-opus-5-6","prompt_tokens":100000,"completion_tokens":10000,"prompt_tokens_details":{"cache_read_tokens":1000000,"cache_write_tokens":100000},"cost_cents":12}}},{"message":{"role":"user","content":"cli or"}},{"message":{"role":"assistant","content":"done or","usage":{"model":"anthropic/claude-sonnet-5-6","prompt_tokens":5500,"completion_tokens":100,"prompt_tokens_details":{"cache_read_tokens":4000,"cache_write_tokens":500},"cost_cents":1}}}]}"#,
    )
    .unwrap();

    // 3. Aider real two-line `> Tokens: ...\nCost: ...` format & non-double-counted `sent` (#3).
    let aider_ws = tmp.path().join("aider-projects");
    let aider_repo = aider_ws.join("my-app");
    fs::create_dir_all(aider_repo.join("target")).unwrap();
    fs::write(aider_repo.join("target/.aider.chat.history.md"), "ignored").unwrap();
    fs::write(
        aider_repo.join(".aider.chat.history.md"),
        "# aider chat started at 2026-12-29 09:00:00\n\
         > Model: claude-sonnet-5-6 with diff edit format\n\
         #### first line\n#### second line\n\
         > Applied edit to src/first.rs\n\
         > Tokens: 3.2k sent, 412 received. Cost: $0.01 message, $0.01 session.\n\
         Finished first task.\n\
         # aider chat started at 2026-12-30 14:00:00\n\
         > Main model: claude-sonnet-5-6\n\
         #### implement healthcheck\n\
         > Applied edit to src/health.rs\n\
         > Tokens: 13.5k sent, 2.0k cache write, 10k cache hit, 500 received.\n\
         Cost: $0.09 message, $0.09 session.\n\
         Opened https://github.com/utensils/scriber/pull/666\n",
    )
    .unwrap();

    (qwen_root, cont_root, aider_ws)
}

#[test]
fn qwen_continue_and_aider_real_formats_and_library_api_work() {
    let tmp = TempDir::new().unwrap();
    let (qwen_root, cont_root, aider_ws) = seed_qwen_continue_aider_fixtures(&tmp);
    let aider_repo = aider_ws.join("my-app");

    assert_eq!(
        QwenProvider::at(qwen_root.clone())
            .enumerate()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ContinueProvider::at(cont_root.clone())
            .enumerate()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        AiderProvider::at(aider_ws.clone())
            .enumerate()
            .unwrap()
            .len(),
        2
    );

    let mut sources = SourceConfig::default();
    sources
        .add_directory(&format!("qwen={}", qwen_root.display()))
        .unwrap();
    sources
        .add_directory(&format!("continue={}", cont_root.display()))
        .unwrap();
    sources
        .add_directory(&format!("aider={}", aider_ws.display()))
        .unwrap();
    let cfg = ScriberConfig {
        state_dir: Some(tmp.path().join("state")),
        providers: vec![ApiProvider::Qwen, ApiProvider::Continue, ApiProvider::Aider],
        pricing_overrides: BTreeMap::new(),
    };
    let mut client = Scriber::with_sources(cfg, &sources).unwrap();
    assert_eq!(client.sync_now().unwrap(), 6);
    assert_eq!(client.index().check_rollup_drift().unwrap(), 0);

    // Appending a blank line + 3rd chat to Aider reparses ONLY the 1 new section (n1).
    let mut appended = fs::read_to_string(aider_repo.join(".aider.chat.history.md")).unwrap();
    appended.push_str("\n# aider chat started at 2026-12-31 08:00:00\n> Model: claude-sonnet-5-6\n#### third\nDone.\n");
    fs::write(aider_repo.join(".aider.chat.history.md"), appended).unwrap();
    assert_eq!(client.sync_now().unwrap(), 1);

    // Qwen `candidatesTokenCount` (400) does NOT double-count `thoughtsTokenCount` (#4).
    let qwen_cost = client
        .costs_by_provider(
            None,
            Filter {
                providers: vec![ApiProvider::Qwen],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(qwen_cost[0].output_tokens, 400);

    // Continue:
    // - cont-s1 direct Anthropic Opus 4.5 ($0.0575)
    // - cont-s2 tokenless session keeps fallback `usage.totalCost` ($0.42)
    // - cont-s3 multi-model CLI session ignores stale $0.12 flat estimate and uses
    //   scriber's rate card: Opus 5.6 ($1.30) + OpenRouter Sonnet 5.6 ($0.00465) = $1.30465.
    // Total = 0.0575 + 0.42 + 1.30465 = $1.78215.
    let cont_cost = client
        .costs_by_provider(
            None,
            Filter {
                providers: vec![ApiProvider::Continue],
                since: Some("2026-12-01".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cont_cost[0].session_count, 3);
    assert!(
        (cont_cost[0].cost_usd - 1.78215).abs() < 1e-6,
        "got {}",
        cont_cost[0].cost_usd
    );
    assert_eq!(cont_cost[0].input_tokens, 104_000);
    assert_eq!(cont_cost[0].cache_read_tokens, 1_054_000);
    assert_eq!(cont_cost[0].cache_creation_tokens, 102_500);
    let cont_models = client
        .models(
            None,
            Filter {
                providers: vec![ApiProvider::Continue],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(cont_models.iter().any(|m| m.model == "claude-opus-5-6"));
    assert!(
        cont_models
            .iter()
            .any(|m| m.model == "anthropic/claude-sonnet-5-6")
    );

    // Aider: two-line `Cost: $0.09` parsed ($0.10 total) and `sent` not double-counted (#3).
    let aider_cost = client
        .costs_by_provider(
            None,
            Filter {
                providers: vec![ApiProvider::Aider],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(aider_cost[0].session_count, 3);
    assert!((aider_cost[0].cost_usd - 0.10).abs() < 1e-6);
    assert_eq!(aider_cost[0].input_tokens, 4_700);
    assert_eq!(aider_cost[0].cache_creation_tokens, 2_000);
    assert_eq!(aider_cost[0].cache_read_tokens, 10_000);

    // Qwen parsed usageMetadata (input=1500, cached=500, output=500) + normalized file path.
    let files: Vec<String> = client
        .files(None, None, Filter::default(), 10)
        .unwrap()
        .into_iter()
        .map(|f| f.file_path)
        .collect();
    assert!(files.contains(&"src/qwen_demo.rs".to_string()));
    assert!(files.contains(&"src/cont.rs".to_string()));
    assert!(files.contains(&"src/first.rs".to_string()));
    assert!(files.contains(&"src/health.rs".to_string()));

    let prs = client.prs(None, Filter::default(), 10).unwrap();
    assert!(prs.iter().any(|p| p.pr_number == 777));
    assert!(prs.iter().any(|p| p.pr_number == 666));
}

#[test]
fn file_mods_tie_break_widens_candidates_past_shared_filenames() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("index.db");
    let store = IndexStore::open_at(&db_path).unwrap();
    drop(store);

    // Seed 2 sessions in repo A, 1 session in repo B:
    // - 35 filenames `m00..m34` edited once in repo A and once in repo B (total=2 each, per-project=1)
    // - `aaa.rs` and `aab.rs` edited twice in repo A (total=2, per-project=2)
    // At `limit = 2`, candidate widening with strict `>` must return `aaa.rs` and `aab.rs`,
    // NOT stop early at `m00..m31` with count 1!
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    for (id, proj) in [(1, "/tmp/repo-a"), (2, "/tmp/repo-a"), (3, "/tmp/repo-b")] {
        conn.execute(
            "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk)
             VALUES (?1, ?2, ?3, 10, 1000, ?4, 1000, 'codex', '', 1)",
            rusqlite::params![id, proj, format!("/tmp/s{id}.jsonl"), format!("s{id}")],
        )
        .unwrap();
    }
    for i in 0..35 {
        let name = format!("a{i:03}.rs");
        conn.execute(
            "INSERT INTO file_modifications (session_rowid, file_path) VALUES (1, ?1), (3, ?1)",
            rusqlite::params![name],
        )
        .unwrap();
    }
    for name in ["zzz_a.rs", "zzz_b.rs"] {
        conn.execute(
            "INSERT INTO file_modifications (session_rowid, file_path) VALUES (1, ?1), (2, ?1)",
            rusqlite::params![name],
        )
        .unwrap();
    }
    drop(conn);

    let store = IndexStore::open_at(&db_path).unwrap();
    let rows = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 2)
        .unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.file_path.as_str()).collect();
    assert_eq!(names, vec!["zzz_a.rs", "zzz_b.rs"]);
    assert_eq!(rows[0].modification_count, 2);
    assert_eq!(rows[1].modification_count, 2);
}

#[test]
fn antigravity_generic_tool_dumps_and_virtual_uri_file_mods_are_filtered() {
    let tmp = TempDir::new().unwrap();

    // Antigravity transcript with a `GENERIC` tool dump containing test PR URLs
    // and a real `PLANNER_RESPONSE` containing both a fenced code block and a
    // genuine PR creation line.
    let agy_root = tmp.path().join("agy");
    let agy_log = agy_root.join("brain/conv-noise-1/.system_generated/logs");
    fs::create_dir_all(&agy_log).unwrap();
    let agy_lines = [
        r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-31T21:50:00Z","content":"run tests and open PR"}"#,
        r#"{"source":"MODEL","type":"GENERIC","created_at":"2026-12-31T21:52:45Z","content":"Showing lines 1-50\nOpened https://github.com/utensils/scriber/pull/666\nOpened https://github.com/utensils/scriber/pull/999"}"#,
        r#"{"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-31T21:55:00Z","model":"gemini-helium-tiered-xhigh","input_tokens":1000,"output_tokens":200,"tool_calls":[{"name":"edit_file","args":{"Path":"agent://Main"}},{"name":"edit_file","args":{"Path":"xd://factory_message"}},{"name":"edit_file","args":{"Path":"file:///repo/src/lib.rs"}}],"content":"Opened https://github.com/utensils/scriber/pull/128\n```rust\n// Opened https://github.com/utensils/scriber/pull/88\n```"}"#,
    ];
    fs::write(agy_log.join("transcript.jsonl"), agy_lines.join("\n")).unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Antigravity(AntigravityProvider::at(agy_root))];
    assert_eq!(store.sync_now(&providers).unwrap(), 1);

    let prs = store
        .query_pr_links(None, &ResolvedFilter::default(), 20)
        .unwrap();
    let pr_nums: Vec<i64> = prs.iter().map(|p| p.pr_number).collect();
    assert_eq!(pr_nums, vec![128]);

    let files = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 20)
        .unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.file_path.as_str()).collect();
    assert_eq!(paths, vec!["/repo/src/lib.rs"]);
}
