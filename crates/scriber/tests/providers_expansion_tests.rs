//! Integration tests for expanded pricing (Gemini Helium, 2026→2027 promo
//! transitions, 2026 commercial models, Claude 1h cache writes), enhanced
//! provider telemetry (Codex apply_patch files & turns, Pi/OMP files & turns,
//! Claude Edit/Write files & 1h cache writes, Antigravity Helium & stop_reason,
//! Cursor CLI & empty-draft skip, Kiro/Amazon Q fallback), and the 3 new
//! harnesses (Qwen Code, Continue, Aider).

use std::fs;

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
fn pricing_covers_gemini_helium_date_cutoffs_2026_vendors_and_local_free_prefixes() {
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

    // Effective-date pricing for Gemini 3.6-3.8 Flash promo cutoff (2027-01-01T00:00:00Z).
    let ts_2026 = 1_798_761_599_000_i64; // 2026-12-31T23:59:59Z
    let ts_2027 = 1_798_761_600_000_i64; // 2027-01-01T00:00:00Z
    let p_2026 = ModelPricing::for_model_at(Some("gemini-3.8-flash"), Some(ts_2026));
    let p_2027 = ModelPricing::for_model_at(Some("gemini-3.8-flash"), Some(ts_2027));
    assert_eq!(p_2026.input_per_mtok, 0.75);
    assert_eq!(p_2026.output_per_mtok, 3.75);
    assert_eq!(p_2027.input_per_mtok, 1.50);
    assert_eq!(p_2027.output_per_mtok, 7.50);

    // 2026 commercial vendors.
    for (id, exp_in, exp_out) in [
        ("deepseek-v4.1-flash", 0.30, 1.20),
        ("deepseek-v4-pro", 1.32, 3.96),
        ("moonshotai/kimi-k2", 0.50, 2.50),
        ("kimi-k2.5", 0.60, 3.00),
        ("openrouter/z-ai/glm-5.3-flash", 0.20, 0.80),
        ("glm-5.2", 1.40, 4.40),
        ("minimax-m2.5", 0.30, 1.20),
        ("devstral-2", 0.40, 2.00),
        ("dashscope/qwen3-coder", 0.22, 1.80),
        ("openrouter/qwen/qwen3-coder", 0.22, 1.80),
    ] {
        let p = ModelPricing::for_model(Some(id));
        assert_eq!(p.input_per_mtok, exp_in, "{id}");
        assert_eq!(p.output_per_mtok, exp_out, "{id}");
    }

    // Local/self-hosted namespaces and bare Qwen stay $0.
    for free_id in [
        "ollama-localhost/qwen3.6:35b",
        "ollama-plato/deepseek-v4.1-flash",
        "lmstudio-localhost/glm-5.2",
        "llama.cpp/kimi-k2",
        "bonsai2-local/bonsai-2-27b",
        "plato/qwen3.8-flash-next",
        "hal9000/qwen3-coder",
        "qwen3-coder",
        "codex-auto-review",
    ] {
        let p = ModelPricing::for_model(Some(free_id));
        assert_eq!(p.input_per_mtok, 0.0, "{free_id} must be free");
        assert_eq!(p.output_per_mtok, 0.0, "{free_id} must be free");
    }
    assert_eq!(ModelPricing::name(Some("codex-auto-review")), "Codex");
}

#[test]
fn claude_1h_cache_writes_edit_files_and_derived_turns_round_trip_through_index() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj = projects.join("-tmp-claude-1h");
    fs::create_dir_all(&proj).unwrap();

    // Sonnet 5.6 ($2 in, $10 out, 5m cw $2.50, 1h cw $4.00 = +$1.50/MTok surcharge).
    // 1M total cache creation with 1M 1h ephemeral => $4.00 (not $2.50).
    let lines = [
        r#"{"type":"user","sessionId":"cl-1h-001","timestamp":"2026-12-30T10:00:00Z","cwd":"/tmp/claude-1h","message":{"role":"user","content":"update lib.rs"}}"#,
        r#"{"type":"assistant","sessionId":"cl-1h-001","timestamp":"2026-12-30T10:00:08Z","cwd":"/tmp/claude-1h","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-5-6","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000,"ephemeral_5m_input_tokens":0}},"content":[{"type":"tool_use","name":"Edit","id":"t1","input":{"file_path":"src/lib.rs"}},{"type":"text","text":"Done"}]}}"#,
    ];
    fs::write(proj.join("cl-1h-001.jsonl"), lines.join("\n")).unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    assert_eq!(store.sync_now(&providers).unwrap(), 1);

    let sum = store
        .query_cost_summary(None, &ResolvedFilter::default())
        .unwrap();
    assert!(
        (sum.cost_usd - 4.0).abs() < 1e-6,
        "expected $4.00 for 1M 1h cache write on Sonnet 5.6, got {}",
        sum.cost_usd
    );

    // Direct TokenUsage unit math check as well.
    let u = TokenUsage {
        cache_creation_tokens: 1_000_000,
        ..Default::default()
    };
    assert!(
        (u.cost_with_details(
            Some("claude-sonnet-5-6"),
            &TokenUsage::default(),
            1_000_000,
            None
        ) - 4.0)
            .abs()
            < 1e-6
    );

    let files = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_path, "src/lib.rs");

    let summary = store.query_summary(&ResolvedFilter::default()).unwrap();
    assert_eq!(summary.median_turn_duration_ms, Some(8000.0));
}

#[test]
fn codex_apply_patch_and_pi_tool_calls_extract_files_and_turns() {
    let tmp = TempDir::new().unwrap();

    // 1. Codex session with custom_tool_call `apply_patch`.
    let codex_dir = tmp.path().join("codex");
    let day = codex_dir.join("sessions/2026/12/30");
    fs::create_dir_all(&day).unwrap();
    let codex_lines = [
        r#"{"type":"session_meta","timestamp":"2026-12-30T10:00:00Z","payload":{"id":"cdx-patch-001","cwd":"/tmp/codex-repo"}}"#,
        r#"{"type":"turn_context","timestamp":"2026-12-30T10:00:00Z","payload":{"model":"gpt-6.2-sol"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-12-30T10:00:00Z","payload":{"type":"user_message","message":"fix parser"}}"#,
        r#"{"type":"response_item","timestamp":"2026-12-30T10:00:03Z","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/parser.rs\n*** Add File: src/new_mod.rs\n*** End Patch"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-12-30T10:00:05Z","payload":{"type":"agent_message","message":"Patched both files."}}"#,
    ];
    fs::write(day.join("rollout-cdx-patch.jsonl"), codex_lines.join("\n")).unwrap();

    // 2. Pi session with `edit` tool call.
    let pi_dir = tmp.path().join("pi-agent");
    let pi_proj = pi_dir.join("sessions/--tmp-pi-repo--");
    fs::create_dir_all(&pi_proj).unwrap();
    let pi_lines = [
        r#"{"type":"session","id":"pi-edit-001","timestamp":"2026-12-30T11:00:00Z","cwd":"/tmp/pi-repo"}"#,
        r#"{"type":"message","timestamp":"2026-12-30T11:00:00Z","message":{"role":"user","content":"edit main"}}"#,
        r#"{"type":"message","timestamp":"2026-12-30T11:00:04Z","message":{"role":"assistant","model":"claude-sonnet-5-6","provider":"anthropic","content":[{"type":"toolCall","id":"c1","name":"edit","arguments":{"path":"src/main.rs"}},{"type":"text","text":"Edited src/main.rs"}],"usage":{"input":100,"output":20,"cost":{"total":0.01}}}}"#,
    ];
    fs::write(pi_proj.join("2026_pi-edit-001.jsonl"), pi_lines.join("\n")).unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![
        Provider::Codex(CodexProvider::at(codex_dir)),
        Provider::Pi(PiProvider::at(pi_dir)),
    ];
    assert_eq!(store.sync_now(&providers).unwrap(), 2);

    let files: Vec<String> = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 10)
        .unwrap()
        .into_iter()
        .map(|f| f.file_path)
        .collect();
    assert!(
        files.contains(&"src/parser.rs".to_string()),
        "got {files:?}"
    );
    assert!(
        files.contains(&"src/new_mod.rs".to_string()),
        "got {files:?}"
    );
    assert!(files.contains(&"src/main.rs".to_string()), "got {files:?}");

    let turns = store
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(turns.len(), 2, "both Codex and Pi should report turn stats");
}

#[test]
fn antigravity_helium_cursor_cli_and_amazonq_kiro_fallback_work() {
    let tmp = TempDir::new().unwrap();

    // Antigravity Helium + stop_reason + turn duration.
    let agy_root = tmp.path().join("agy");
    let agy_log = agy_root.join("brain/conv-helium-1/.system_generated/logs");
    fs::create_dir_all(&agy_log).unwrap();
    let agy_lines = [
        r#"{"source":"USER_EXPLICIT","created_at":"2026-12-30T12:00:00Z","content":"hello"}"#,
        r#"{"source":"MODEL","created_at":"2026-12-30T12:00:06Z","model":"gemini-helium-tiered-xhigh","stop_reason":"STOP","input_tokens":1000000,"output_tokens":100000,"cache_read_tokens":0,"content":"Done!"}"#,
    ];
    fs::write(agy_log.join("transcript.jsonl"), agy_lines.join("\n")).unwrap();

    // Cursor CLI under `<root>/projects/<encoded>/agent-transcripts/*.jsonl`.
    let cursor_root = tmp.path().join("cursor");
    let cursor_tr = cursor_root.join("projects/Users-dev-Projects-demo/agent-transcripts");
    fs::create_dir_all(&cursor_tr).unwrap();
    let cursor_lines = [
        r#"{"role":"user","timestamp":"2026-12-30T12:00:00Z","content":"fix bug"}"#,
        r#"{"role":"assistant","timestamp":"2026-12-30T12:00:03Z","model":"claude-sonnet-5-6","content":[{"type":"tool_use","name":"write_file","input":{"path":"src/fix.rs"}},{"type":"text","text":"Opened https://github.com/utensils/scriber/pull/999"}]}"#,
    ];
    fs::write(cursor_tr.join("cli-sess-1.jsonl"), cursor_lines.join("\n")).unwrap();

    // Legacy Amazon Q JSONL under KiroProvider root.
    let q_root = tmp.path().join("amazonq");
    fs::create_dir_all(&q_root).unwrap();
    fs::write(
        q_root.join("q-sess-1.jsonl"),
        r#"{"role":"user","timestamp":"2026-12-30T12:00:00Z","content":"deploy"}
{"role":"assistant","timestamp":"2026-12-30T12:00:02Z","content":"Opened https://github.com/utensils/scriber/pull/888"}"#,
    )
    .unwrap();

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![
        Provider::Antigravity(AntigravityProvider::at(agy_root)),
        Provider::Cursor(CursorProvider::at(cursor_root)),
        Provider::Kiro(KiroProvider::at(q_root)),
    ];
    assert_eq!(store.sync_now(&providers).unwrap(), 3);

    // Helium priced at $1.50 * 1M + $7.50 * 0.1M = $2.25.
    let agy_filter = ResolvedFilter {
        providers: vec!["antigravity".to_string()],
        ..Default::default()
    };
    let agy_cost = store.query_cost_summary(None, &agy_filter).unwrap();
    assert!((agy_cost.cost_usd - 2.25).abs() < 1e-6);
    let agy_sum = store.query_summary(&agy_filter).unwrap();
    assert_eq!(agy_sum.median_turn_duration_ms, Some(6000.0));
    assert_eq!(agy_sum.top_stop_reasons, vec![("STOP".to_string(), 1)]);

    // Cursor CLI + Kiro PR links extracted.
    let prs = store
        .query_pr_links(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(prs.iter().any(|p| p.pr_number == 999));
    assert!(prs.iter().any(|p| p.pr_number == 888));
}

#[test]
fn new_harnesses_qwen_continue_and_aider_index_and_query_cleanly() {
    let tmp = TempDir::new().unwrap();

    // 1. Qwen Code (`~/.qwen/tmp/<hash>/chats/session-*.json`).
    let qwen_root = tmp.path().join("qwen");
    let qwen_proj = qwen_root.join("tmp/abc123");
    fs::create_dir_all(qwen_proj.join("chats")).unwrap();
    fs::write(qwen_proj.join(".project_root"), "/tmp/qwen-repo\n").unwrap();
    fs::write(
        qwen_proj.join("chats/session-2026-12-30.json"),
        r#"{
          "sessionId": "qwen-s1",
          "startTime": "2026-12-30T10:00:00Z",
          "lastUpdated": "2026-12-30T10:00:05Z",
          "messages": [
            {"type": "user", "timestamp": "2026-12-30T10:00:00Z", "content": "add qwen test"},
            {"type": "qwen", "timestamp": "2026-12-30T10:00:05Z", "model": "dashscope/qwen3-coder",
             "content": "Created https://github.com/utensils/scriber/pull/777",
             "tokens": {"input": 2000, "cached": 500, "output": 400},
             "toolCalls": [{"name": "write_file", "args": {"path": "src/qwen_demo.rs"}}]}
          ]
        }"#,
    )
    .unwrap();

    // 2. Continue (`~/.continue/sessions/*.json`, skipping `sessions.json`).
    let cont_root = tmp.path().join("continue-sessions");
    fs::create_dir_all(&cont_root).unwrap();
    fs::write(cont_root.join("sessions.json"), "[]").unwrap();
    fs::write(
        cont_root.join("cont-s1.json"),
        r#"{
          "sessionId": "cont-s1",
          "workspaceDirectory": "/tmp/continue-repo",
          "dateCreated": "1798624800000",
          "chatModelTitle": "claude-sonnet-5-6",
          "history": [
            {"timestamp": 1798624800000, "message": {"role": "user", "content": "refactor module"}},
            {"timestamp": 1798624804000, "message": {
              "role": "assistant", "content": "Done!",
              "usage": {"promptTokens": 1000, "completionTokens": 200},
              "toolCalls": [{"function": {"name": "edit_file", "arguments": "{\"path\":\"src/cont.rs\"}"}}]
            }}
          ]
        }"#,
    )
    .unwrap();

    // 3. Aider (`.aider.chat.history.md` under an explicit workspace root).
    let aider_ws = tmp.path().join("aider-projects");
    let aider_repo = aider_ws.join("my-app");
    fs::create_dir_all(aider_repo.join("target")).unwrap();
    fs::write(aider_repo.join("target/.aider.chat.history.md"), "ignored").unwrap();
    fs::write(
        aider_repo.join(".aider.chat.history.md"),
        "# aider chat started at 2026-12-30 14:00:00\n\
         > Main model: claude-sonnet-5-6\n\
         #### implement healthcheck\n\
         > Applied edit to src/health.rs\n\
         Added healthcheck and opened https://github.com/utensils/scriber/pull/666\n",
    )
    .unwrap();

    let qwen = QwenProvider::at(qwen_root);
    let cont = ContinueProvider::at(cont_root);
    let aider = AiderProvider::at(aider_ws);
    assert_eq!(qwen.enumerate().unwrap().len(), 1);
    assert_eq!(cont.enumerate().unwrap().len(), 1);
    assert_eq!(aider.enumerate().unwrap().len(), 1);

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![
        Provider::Qwen(qwen),
        Provider::Continue(cont),
        Provider::Aider(aider),
    ];
    assert_eq!(store.sync_now(&providers).unwrap(), 3);
    assert_eq!(store.check_rollup_drift().unwrap(), 0);

    let by_prov = store
        .query_cost_by_provider(None, &ResolvedFilter::default())
        .unwrap();
    let prov_ids: Vec<&str> = by_prov.iter().map(|r| r.provider.as_str()).collect();
    assert!(prov_ids.contains(&"qwen"));
    assert!(prov_ids.contains(&"continue"));
    assert!(prov_ids.contains(&"aider"));

    let files: Vec<String> = store
        .query_file_mods(None, None, &ResolvedFilter::default(), 10)
        .unwrap()
        .into_iter()
        .map(|f| f.file_path)
        .collect();
    assert!(files.contains(&"src/qwen_demo.rs".to_string()));
    assert!(files.contains(&"src/cont.rs".to_string()));
    assert!(files.contains(&"src/health.rs".to_string()));

    let prs = store
        .query_pr_links(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(prs.iter().any(|p| p.pr_number == 777));
    assert!(prs.iter().any(|p| p.pr_number == 666));
}
