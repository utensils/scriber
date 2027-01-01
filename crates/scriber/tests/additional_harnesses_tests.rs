//! Generic fixtures for the Gemini CLI and OpenCode on-disk schemas.
use std::{fs, path::Path};

use rusqlite::{Connection, params};
use scriber::{
    filter::ResolvedFilter,
    index::IndexStore,
    providers::{GeminiProvider, OpenCodeProvider, Provider, SessionProvider},
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

#[test]
fn gemini_json_recovers_project_tools_cache_and_reasoning() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("tmp/project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(".project_root"), "/work/example\n").unwrap();
    write(
        &project.join("chats/session-example.json"),
        &json!({
            "sessionId":"gemini-example","startTime":"2026-10-01T10:00:00Z","lastUpdated":"2026-10-01T10:01:00Z",
            "messages":[{"type":"user","content":[{"text":"Inspect the module"}],"timestamp":"2026-10-01T10:00:00Z"},
            {"type":"gemini","model":"gemini-2.5-pro","content":"Checked the module","tokens":{"input":1000,"cached":400,"output":30,"thoughts":20},"toolCalls":[{"id":"tool1","name":"read_file"}],"thoughts":[{"subject":"inspect"}]}]
        }),
    );
    let provider = GeminiProvider::at(tmp.path().to_path_buf());
    let files = provider.enumerate().unwrap();
    assert_eq!(files.len(), 1);
    let record = provider.parse(&files[0]).unwrap();
    assert_eq!(record.project_display, "/work/example");
    assert_eq!(record.message_count, 2);
    assert_eq!(record.messages[0].content, "Inspect the module");
    let stats = &record.model_usage["gemini-2.5-pro"];
    assert_eq!(stats.usage.input_tokens, 600);
    assert_eq!(stats.usage.cache_read_tokens, 400);
    assert_eq!(stats.usage.output_tokens, 50);
    assert_eq!(record.tool_names, vec!["read_file"]);
    assert_eq!(record.duration_ms, 60000);
}

#[test]
fn gemini_jsonl_materializes_updates_patches_rewind_and_partial_tail() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("session-new.jsonl");
    let values = [
        json!({"sessionId":"new","startTime":"2026-10-01T10:00:00Z","directories":["/work/example"]}),
        json!({"id":"u","type":"user","content":"hello"}),
        json!({"id":"a","type":"gemini","model":"gemini-2.5-flash","content":"partial","tokens":{"input":100,"output":10}}),
        json!({"id":"removed","type":"gemini","model":"gemini-2.5-flash","content":"discarded","tokens":{"input":9999}}),
        json!({"$rewindTo":"removed"}),
        json!({"$patch":{"id":"a","content":[{"text":"complete"}],"tokens":{"input":200,"output":20}}}),
        json!({"$set":{"lastUpdated":"2026-10-01T10:01:00Z"}}),
    ];
    fs::write(
        path,
        values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n{\"id\":",
    )
    .unwrap();
    let provider = GeminiProvider::at(tmp.path().to_path_buf());
    let record = provider.parse(&provider.enumerate().unwrap()[0]).unwrap();
    assert_eq!(record.session_id.as_deref(), Some("new"));
    assert_eq!(record.project_display, "/work/example");
    assert_eq!(record.message_count, 2);
    assert_eq!(record.messages[1].content, "complete");
    assert_eq!(
        record.model_usage["gemini-2.5-flash"].usage.input_tokens,
        200
    );
}

fn fixture_database(root: &Path, modern: bool) -> Connection {
    let conn = Connection::open(root.join("opencode.db")).unwrap();
    let session = if modern { "session_v2" } else { "session" };
    let message = if modern { "session_message" } else { "message" };
    conn.execute_batch(&format!("PRAGMA journal_mode=WAL;
        CREATE TABLE {session}(id TEXT PRIMARY KEY,directory TEXT,parent_id TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);
        CREATE TABLE {message}(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);
        CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);
        INSERT INTO {session} VALUES ('s1','/work/example',NULL,1000000,1060000,NULL);
        INSERT INTO {session} VALUES ('s2','/work/other','s1',1000000,1060000,NULL);")).unwrap();
    conn
}

fn insert_assistant(conn: &Connection, modern: bool) {
    let message = if modern { "session_message" } else { "message" };
    let data = if modern {
        json!({"type":"assistant","model":{"providerID":"anthropic","id":"claude-sonnet-4-6"},"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":40,"write":10}},"cost":0.012,"content":[{"type":"text","text":"Implemented the change"},{"type":"tool","name":"edit","state":{"input":{"filePath":"/work/example/src/lib.rs"}}},{"type":"reasoning","text":"plan"}],"time":{"created":1000000,"completed":1002000}})
    } else {
        json!({"role":"assistant","modelID":"claude-sonnet-4-6","providerID":"anthropic","tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":40,"write":10}},"cost":0.012,"time":{"created":1000000,"completed":1002000}})
    };
    conn.execute(
        &format!("INSERT INTO {message} VALUES (?1,'s1',1000000,?2)"),
        params!["m1", data.to_string()],
    )
    .unwrap();
    if !modern {
        for (id, part) in [
            ("p1", json!({"type":"text","text":"Implemented the change"})),
            (
                "p2",
                json!({"type":"tool","tool":"edit","state":{"input":{"filePath":"/work/example/src/lib.rs"}}}),
            ),
            ("p3", json!({"type":"reasoning","text":"plan"})),
        ] {
            conn.execute(
                "INSERT INTO part VALUES (?1,'m1',1000000,?2)",
                params![id, part.to_string()],
            )
            .unwrap();
        }
    }
}

#[test]
fn opencode_old_and_current_sqlite_schemas_have_independent_index_rows() {
    for modern in [false, true] {
        let tmp = TempDir::new().unwrap();
        let conn = fixture_database(tmp.path(), modern);
        insert_assistant(&conn, modern);
        let provider = OpenCodeProvider::at(tmp.path().to_path_buf());
        let files = provider.enumerate().unwrap();
        assert_eq!(files.len(), 2);
        assert_ne!(files[0].path, files[1].path);
        let record = provider.parse(&files[0]).unwrap();
        assert_eq!(record.messages[0].content, "Implemented the change");
        assert_eq!(record.project_display, "/work/example");
        assert_eq!(record.tool_names, vec!["edit"]);
        assert_eq!(record.file_paths_modified, vec!["/work/example/src/lib.rs"]);
        assert_eq!(record.embedded_cost, Some(0.012));
        assert_eq!(record.thinking_block_count, 1);
        let stats = &record.model_usage["anthropic/claude-sonnet-4-6"];
        assert_eq!(stats.usage.input_tokens, 100);
        assert_eq!(stats.usage.output_tokens, 25);
        assert_eq!(stats.usage.cache_read_tokens, 40);
        assert_eq!(stats.usage.cache_creation_tokens, 10);
        let before = provider.source_fingerprint(&files[0]).unwrap();
        conn.execute("INSERT INTO part VALUES ('new','m1',1000001,'{\"type\":\"text\",\"text\":\"additional text\"}')",[]).unwrap();
        assert_ne!(
            provider.source_fingerprint(&files[0]).unwrap(),
            before,
            "WAL-only writes must invalidate the index"
        );
        let mut index = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
        let providers = [Provider::OpenCode(provider)];
        assert_eq!(index.sync_now(&providers).unwrap(), 2);
        let sessions = index
            .query_sessions(None, None, &ResolvedFilter::default(), 100)
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            index.sync_now(&providers).unwrap(),
            0,
            "unchanged DB should not reparse"
        );
        conn.execute("DELETE FROM part WHERE id='new'", []).unwrap();
        assert_eq!(
            index.sync_now(&providers).unwrap(),
            2,
            "WAL changes must refresh virtual session sources"
        );
    }
}

#[test]
fn opencode_legacy_json_discovers_parts_and_detects_independent_updates() {
    let tmp = TempDir::new().unwrap();
    let storage = tmp.path().join("storage");
    write(
        &storage.join("session/project/custom-name.json"),
        &json!({"id":"s1","directory":"/work/example","time":{"created":1000000,"updated":1060000}}),
    );
    write(
        &storage.join("message/s1/m1.json"),
        &json!({"id":"m1","role":"assistant","modelID":"local-model","providerID":"local","cost":0,"tokens":{"input":20,"output":10}}),
    );
    let part = storage.join("part/m1/p1.json");
    write(&part, &json!({"type":"text","text":"initial answer"}));
    let provider = OpenCodeProvider::at(tmp.path().to_path_buf());
    let files = provider.enumerate().unwrap();
    assert_eq!(files.len(), 1);
    let before = provider.source_fingerprint(&files[0]).unwrap();
    let record = provider.parse(&files[0]).unwrap();
    assert_eq!(record.messages[0].content, "initial answer");
    assert_eq!(record.embedded_cost, Some(0.0));
    write(
        &part,
        &json!({"type":"text","text":"updated and longer answer"}),
    );
    assert_ne!(before, provider.source_fingerprint(&files[0]).unwrap());
    assert_eq!(
        provider.parse(&files[0]).unwrap().messages[0].content,
        "updated and longer answer"
    );
}

#[test]
#[ignore = "opt-in read-only proof against installed Gemini and OpenCode sources"]
fn installed_additional_harness_smoke() {
    for provider in [
        Provider::Gemini(GeminiProvider::new().unwrap()),
        Provider::OpenCode(OpenCodeProvider::new().unwrap()),
    ] {
        if !provider.enabled() {
            continue;
        }
        let files = provider.enumerate().unwrap();
        let mut messages = 0;
        let mut models = std::collections::BTreeSet::new();
        for file in &files {
            let before = provider.source_fingerprint(file).unwrap();
            let record = provider.parse(file).unwrap();
            messages += record.message_count;
            models.extend(record.model_usage.keys().cloned());
            assert_eq!(
                before,
                provider.source_fingerprint(file).unwrap(),
                "parsing must never mutate source storage"
            );
        }
        let tmp = TempDir::new().unwrap();
        let mut index = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
        let id = provider.id();
        let count = index.sync_now(&[provider]).unwrap();
        assert_eq!(count, files.len());
        assert_eq!(
            index
                .query_sessions(None, None, &ResolvedFilter::default(), usize::MAX)
                .unwrap()
                .len(),
            files.len()
        );
        eprintln!(
            "{id}: parsed and independently indexed {} sessions, {messages} messages, {} model keys",
            files.len(),
            models.len()
        );
    }
}

#[test]
#[cfg(unix)]
fn opencode_symlink_database_aliases_share_virtual_identity() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let _conn = fixture_database(&real, false);
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let canonical = OpenCodeProvider::at(real).enumerate().unwrap();
    let aliased = OpenCodeProvider::at(alias).enumerate().unwrap();
    assert_eq!(
        canonical.iter().map(|f| &f.path).collect::<Vec<_>>(),
        aliased.iter().map(|f| &f.path).collect::<Vec<_>>()
    );
}

#[test]
fn opencode_additional_legacy_root_is_self_describing_for_export() {
    let tmp = TempDir::new().unwrap();
    let storage = tmp.path().join("storage");
    write(
        &storage.join("session/project/s1.json"),
        &json!({"id":"s1","directory":"/work/example"}),
    );
    write(
        &storage.join("message/s1/m1.json"),
        &json!({"id":"m1","role":"assistant","modelID":"model","cost":0}),
    );
    write(
        &storage.join("part/m1/p1.json"),
        &json!({"type":"text","text":"custom source answer"}),
    );
    let files = OpenCodeProvider::at(tmp.path().to_path_buf())
        .enumerate()
        .unwrap();
    let default = OpenCodeProvider::new().unwrap();
    assert_eq!(
        default.parse(&files[0]).unwrap().messages[0].content,
        "custom source answer"
    );
    assert!(default.source_fingerprint(&files[0]).unwrap().0 > 0);
}

#[test]
fn opencode_zero_cost_priced_cloud_model_falls_back_to_rate_card() {
    let tmp = TempDir::new().unwrap();
    let storage = tmp.path().join("storage");
    write(
        &storage.join("session/project/s1.json"),
        &json!({"id":"s1","directory":"/work/example","time":{"created":1000000,"updated":1060000}}),
    );
    // Priced cloud model reporting `cost: 0` with real tokens should fall back
    // to scriber's rate card (`computed`), whereas `github-copilot/*` and
    // `github-copilot-enterprise/*` stay $0.
    write(
        &storage.join("message/s1/m1.json"),
        &json!({"id":"m1","role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","cost":0,"tokens":{"input":1000000,"output":100000,"cache":{"read":0,"write":0}}}),
    );
    write(
        &storage.join("message/s1/m2.json"),
        &json!({"id":"m2","role":"assistant","modelID":"gpt-5.5","providerID":"github-copilot","cost":0,"tokens":{"input":500000,"output":50000,"cache":{"read":0,"write":0}}}),
    );
    write(
        &storage.join("message/s1/m3.json"),
        &json!({"id":"m3","role":"assistant","modelID":"claude-opus-4-1","providerID":"github-copilot-enterprise","cost":0,"tokens":{"input":1000000,"output":100000,"cache":{"read":0,"write":0}}}),
    );
    // Custom self-hosted provider prefixes (`my-llama-server/`, `homelab/`)
    // reporting `cost: 0` must stay $0 verbatim even if the model suffix looks
    // like a known open-weight family.
    write(
        &storage.join("message/s1/m4.json"),
        &json!({"id":"m4","role":"assistant","modelID":"deepseek-r1","providerID":"my-llama-server","cost":0,"tokens":{"input":1000000,"output":100000,"cache":{"read":0,"write":0}}}),
    );
    write(
        &storage.join("message/s1/m5.json"),
        &json!({"id":"m5","role":"assistant","modelID":"codestral","providerID":"homelab","cost":0,"tokens":{"input":1000000,"output":100000,"cache":{"read":0,"write":0}}}),
    );
    write(
        &storage.join("part/m1/p1.json"),
        &json!({"type":"text","text":"opus reply"}),
    );

    let provider = OpenCodeProvider::at(tmp.path().to_path_buf());
    let db_path = tmp.path().join("index.db");
    let mut index = IndexStore::open_at(&db_path).unwrap();
    assert_eq!(index.sync_now(&[Provider::OpenCode(provider)]).unwrap(), 1);

    let models = index
        .query_model_usage(None, &ResolvedFilter::default())
        .unwrap();
    let opus = models
        .iter()
        .find(|m| m.model.contains("claude-opus-4-1"))
        .expect("opus model row");
    assert!(
        opus.cost_usd > 20.0,
        "expected rate-card cost for anthropic/claude-opus-4-1, got {}",
        opus.cost_usd
    );
    let copilot = models
        .iter()
        .find(|m| m.model == "github-copilot/gpt-5.5")
        .expect("copilot model row");
    assert_eq!(copilot.cost_usd, 0.0);
    let copilot_ent = models
        .iter()
        .find(|m| m.model == "github-copilot-enterprise/claude-opus-4-1")
        .expect("copilot enterprise model row");
    assert_eq!(copilot_ent.cost_usd, 0.0);
    for custom_local in ["my-llama-server/deepseek-r1", "homelab/codestral"] {
        let row = models
            .iter()
            .find(|m| m.model == custom_local)
            .unwrap_or_else(|| panic!("expected row for {custom_local}"));
        assert_eq!(
            row.cost_usd, 0.0,
            "self-hosted prefix {custom_local} must stay $0"
        );
    }
}

#[test]
fn continue_mixed_session_free_model_and_tokenless_cost_edge_cases() {
    use scriber::providers::ContinueProvider;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("continue");
    let sess = root.join("sessions");
    fs::create_dir_all(&sess).unwrap();

    // 1. Local/Ollama `:free` model with bogus totalCost must remain $0.
    write(
        &sess.join("free-local.json"),
        &json!({
            "sessionId": "free-local",
            "workspaceDirectory": "/work/local",
            "usage": { "totalCost": 9.99 },
            "history": [
                { "message": { "role": "user", "content": "hi" } },
                { "message": { "role": "assistant", "model": "ollama/llama3:8b", "content": "hello", "usage": { "promptTokens": 1000, "completionTokens": 200, "totalCost": 9.99 } } }
            ]
        }),
    );

    // 2. Priced model with 1 tokenized turn ($3.00) + 1 tokenless turn ($5.00)
    //    must preserve BOTH ($8.00) instead of discarding either turn.
    write(
        &sess.join("priced-plus-tokenless.json"),
        &json!({
            "sessionId": "priced-plus-tokenless",
            "workspaceDirectory": "/work/priced",
            "history": [
                { "message": { "role": "user", "content": "go" } },
                { "message": { "role": "assistant", "model": "claude-sonnet-5-6", "content": "a", "usage": { "promptTokens": 1000000, "completionTokens": 100000 } } },
                { "message": { "role": "assistant", "model": "claude-sonnet-5-6", "content": "b", "usage": { "cost": 5.0 } } }
            ]
        }),
    );

    // 3. Mixed Haiku 5.5 + unpriced model with Continue's flat $1/$2 session
    //    total ($1.2014): Haiku uses scriber's rate card and unpriced does NOT
    //    get fabricated $1.05 leftover from subtracting mismatched estimators.
    write(
        &sess.join("mixed-haiku-unpriced.json"),
        &json!({
            "sessionId": "mixed-haiku-unpriced",
            "workspaceDirectory": "/work/mixed",
            "usage": { "totalCost": 1.2014 },
            "history": [
                { "message": { "role": "user", "content": "mix" } },
                { "message": { "role": "assistant", "model": "claude-haiku-5-5", "content": "p", "usage": { "promptTokens": 1000000, "completionTokens": 100000 } } },
                { "message": { "role": "assistant", "model": "custom/vendor-x", "content": "u", "usage": { "promptTokens": 1000, "completionTokens": 200 } } }
            ]
        }),
    );

    // 4. Ollama (bogus $9.99) + unpriced model in session totalCost $10.00 ->
    //    Ollama stays $0 and unpriced gets only the $0.01 net remainder.
    write(
        &sess.join("ollama-plus-unpriced.json"),
        &json!({
            "sessionId": "ollama-plus-unpriced",
            "workspaceDirectory": "/work/ollama-mix",
            "usage": { "totalCost": 10.0 },
            "history": [
                { "message": { "role": "assistant", "model": "ollama/qwen3:8b", "content": "l", "usage": { "promptTokens": 500, "completionTokens": 100, "totalCost": 9.99 } } },
                { "message": { "role": "assistant", "model": "custom/vendor-y", "content": "u", "usage": { "promptTokens": 500, "completionTokens": 100 } } }
            ]
        }),
    );

    let db_path = tmp.path().join("index.db");
    let mut index = IndexStore::open_at(&db_path).unwrap();
    let provider = Provider::Continue(ContinueProvider::at(sess));
    assert_eq!(index.sync_now(&[provider]).unwrap(), 4);

    let models = index
        .query_model_usage(None, &ResolvedFilter::default())
        .unwrap();
    let ollama = models
        .iter()
        .find(|m| m.model == "ollama/llama3:8b")
        .expect("ollama row");
    assert_eq!(ollama.cost_usd, 0.0);

    let custom_x = models
        .iter()
        .find(|m| m.model == "custom/vendor-x")
        .expect("custom-x row");
    assert_eq!(custom_x.cost_usd, 0.0);

    let custom_y = models
        .iter()
        .find(|m| m.model == "custom/vendor-y")
        .expect("custom-y row");
    assert!(
        (custom_y.cost_usd - 0.01).abs() < 0.001,
        "expected $0.01 net after subtracting bogus Ollama $9.99, got {}",
        custom_y.cost_usd
    );

    let sonnet = models
        .iter()
        .find(|m| m.model == "claude-sonnet-5-6")
        .expect("sonnet row");
    assert!(
        (sonnet.cost_usd - 8.0).abs() < 0.02,
        "expected $3.00 tokenized + $5.00 tokenless = $8.00, got {}",
        sonnet.cost_usd
    );
}

#[test]
fn opencode_empty_and_mixed_cost_messages_and_continue_partial_cost_and_upgrade_revisions() {
    use scriber::providers::{ContinueProvider, KiloProvider};

    let tmp = TempDir::new().unwrap();
    let oc_root = tmp.path().join("opencode");
    let storage = oc_root.join("storage");

    // OpenCode session 1: one empty aborted message with `cost: 0` PLUS a
    // tokenized Opus 4.1 turn with `cost: 0` -> must still fall back to $22.50.
    write(
        &storage.join("session/project/oc-aborted.json"),
        &json!({"id":"oc-aborted","directory":"/work/oc","time":{"created":1000000,"updated":1060000}}),
    );
    write(
        &storage.join("message/oc-aborted/m0.json"),
        &json!({"id":"m0","role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","cost":0,"tokens":{"input":0,"output":0}}),
    );
    write(
        &storage.join("message/oc-aborted/m1.json"),
        &json!({"id":"m1","role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","cost":0,"tokens":{"input":1000000,"output":100000}}),
    );

    // OpenCode session 2: mixed positive $0.05 turn + zero-cost 1M/100K turn
    // on Opus 4.1 -> must total $22.55 (never drop the zero-cost tokens).
    write(
        &storage.join("session/project/oc-mixed.json"),
        &json!({"id":"oc-mixed","directory":"/work/oc","time":{"created":1000000,"updated":1060000}}),
    );
    write(
        &storage.join("message/oc-mixed/m0.json"),
        &json!({"id":"m0","role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","cost":0.05,"tokens":{"input":100,"output":50}}),
    );
    write(
        &storage.join("message/oc-mixed/m1.json"),
        &json!({"id":"m1","role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","cost":0,"tokens":{"input":1000000,"output":100000}}),
    );

    // Continue sessions: unpriced model with (a) `cost: 0` message + session $5.00
    // and (b) one $0.01 message + one missing-cost message + session $5.00.
    let cont_sess = tmp.path().join("continue/sessions");
    fs::create_dir_all(&cont_sess).unwrap();
    write(
        &cont_sess.join("unpriced-zero-msg.json"),
        &json!({
            "sessionId": "unpriced-zero-msg",
            "workspaceDirectory": "/work/c1",
            "usage": { "totalCost": 5.0 },
            "history": [
                { "message": { "role": "assistant", "model": "custom/zero-msg", "content": "a", "usage": { "promptTokens": 1000, "completionTokens": 200, "cost": 0.0 } } }
            ]
        }),
    );
    write(
        &cont_sess.join("unpriced-partial-msg.json"),
        &json!({
            "sessionId": "unpriced-partial-msg",
            "workspaceDirectory": "/work/c2",
            "usage": { "totalCost": 5.0 },
            "history": [
                { "message": { "role": "assistant", "model": "custom/partial-msg", "content": "a", "usage": { "promptTokens": 1000, "completionTokens": 200, "cost": 0.01 } } },
                { "message": { "role": "assistant", "model": "custom/partial-msg", "content": "b", "usage": { "promptTokens": 1000, "completionTokens": 200 } } }
            ]
        }),
    );

    // Kilo DB using OpenCode parser with Opus 4.1 `cost: 0`.
    let kilo_root = tmp.path().join("kilo");
    fs::create_dir_all(&kilo_root).unwrap();
    let kconn = Connection::open(kilo_root.join("kilo.db")).unwrap();
    kconn
        .execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY,directory TEXT,parent_id TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);
             CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);
             INSERT INTO session VALUES ('ks1','/work/kilo',NULL,1000000,1060000,NULL);",
        )
        .unwrap();
    let kmsg = json!({"role":"assistant","modelID":"claude-opus-4-1","providerID":"anthropic","tokens":{"input":1000000,"output":100000},"cost":0});
    kconn
        .execute(
            "INSERT INTO message VALUES ('km1','ks1',1000000,?1)",
            params![kmsg.to_string()],
        )
        .unwrap();
    drop(kconn);

    let db_path = tmp.path().join("index.db");
    let mut index = IndexStore::open_at(&db_path).unwrap();
    let providers = [
        Provider::OpenCode(OpenCodeProvider::at(oc_root)),
        Provider::Continue(ContinueProvider::at(cont_sess)),
        Provider::Kilo(KiloProvider::at(kilo_root)),
    ];
    assert_eq!(index.sync_now(&providers).unwrap(), 5);

    // Simulate pre-upgrade stale cost rows (revision missing, cost_usd=0.0),
    // including a retained off-disk OpenCode session (present_on_disk=0),
    // a NULL-model retained row, and a retained Kilo VS Code extension task.
    seed_retained_upgrade_rows(&mut index, &db_path);

    index.ensure_fresh(&providers).unwrap();

    let models = index
        .query_model_usage(None, &ResolvedFilter::default())
        .unwrap();
    let opus = models
        .iter()
        .find(|m| m.model == "anthropic/claude-opus-4-1")
        .expect("opus row");
    // 4 sessions: oc-aborted ($22.50) + oc-mixed ($22.55) + kilo.db ($22.50) + retained opencode ($22.50) = $90.05
    // (retained Kilo VS Code extension task stays $0 and does NOT add another $22.50!)
    assert!(
        (opus.cost_usd - 90.05).abs() < 0.05,
        "expected ~$90.05 across live + retained OpenCode & kilo.db Opus 4.1 sessions, got {}",
        opus.cost_usd
    );
    let ret_ent = models
        .iter()
        .find(|m| m.model == "github-copilot-enterprise/claude-opus-4-1")
        .expect("retained copilot enterprise row");
    assert_eq!(ret_ent.cost_usd, 0.0);

    let zero_msg = models
        .iter()
        .find(|m| m.model == "custom/zero-msg")
        .expect("zero-msg row");
    assert!((zero_msg.cost_usd - 5.0).abs() < 0.01);

    let partial_msg = models
        .iter()
        .find(|m| m.model == "custom/partial-msg")
        .expect("partial-msg row");
    assert!((partial_msg.cost_usd - 5.0).abs() < 0.01);
}

fn seed_retained_upgrade_rows(index: &mut IndexStore, db_path: &Path) {
    for key in [
        "provider_cost_revision:opencode",
        "provider_cost_revision:kilo",
        "provider_cost_revision:continue",
    ] {
        index.meta_set_value(key, "0").unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 0.0, cost_source = 'provider'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk)
         VALUES (9999, '/work/retained', '/deleted/opencode/ret.json', 10, 1000, 'ret-oc', 1000, 'opencode', '', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, assistant_message_count, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd, cost_source)
         VALUES (9999, 'anthropic/claude-opus-4-1', 1, 1000000, 100000, 0, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, assistant_message_count, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd, cost_source)
         VALUES (9999, 'github-copilot-enterprise/claude-opus-4-1', 1, 1000000, 100000, 0, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
    // Retained row with NULL model must NEVER crash the upgrade transaction.
    conn.execute(
        "INSERT INTO token_usage (session_id, model, assistant_message_count, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd, cost_source)
         VALUES (9999, NULL, 1, 50000, 5000, 0, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
    // Retained Cline-style VS Code Kilo extension task (NOT `kilo.db/...`)
    // must NOT be rewritten by the OpenCode/kilo.db zero-cost repair.
    conn.execute(
        "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, host, present_on_disk)
         VALUES (9998, '/work/kilo-ext', '/deleted/kilocode/tasks/t1/ui_messages.json', 10, 1000, 'ret-kilo-ext', 1000, 'kilo', '', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_usage (session_id, model, assistant_message_count, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_usd, cost_source)
         VALUES (9998, 'anthropic/claude-opus-4-1', 1, 1000000, 100000, 0, 0, 0.0, 'provider')",
        [],
    )
    .unwrap();
}
