//! End-to-end tests: invoke the compiled `scriber` binary as a subprocess
//! against a fixture `$HOME` so every `commands::*::run` path is exercised.
//!
//! `cargo llvm-cov` instruments subprocesses, so these contribute to coverage
//! on the command modules. Tests deliberately set `HOME`, `NO_COLOR`, and
//! `SCRIBER_NO_INDEX_DEFAULT` to keep output stable and avoid drawing spinners.

use std::fs;

use tempfile::TempDir;

use super::common::*;

// --- shared filtering args ---

#[test]
fn provider_filter_scopes_results() {
    let home = fixture_home_with_codex();

    // --provider codex returns only codex sessions.
    let out = run(home.path(), &["sessions", "--provider", "codex", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert!(!arr.is_empty(), "expected codex rows");
    assert!(
        arr.iter().all(|r| r["provider"] == "codex"),
        "every row must be codex, got: {rows}"
    );

    // --provider claude excludes codex.
    let out = run(home.path(), &["sessions", "--provider", "claude", "--json"]);
    let rows = json_of(&out);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|r| r["provider"] == "claude"),
        "every row must be claude, got: {rows}"
    );
    assert!(
        !rows.as_array().unwrap().iter().any(|r| r["project"]
            .as_str()
            .is_some_and(|p| p.contains("codexproj"))),
        "claude scope must not include codex projects"
    );
}

#[test]
fn since_until_filter_by_date() {
    let home = fixture_home();
    // Everything in the fixture is dated 2026-04; a 2027 floor yields nothing.
    let out = run(
        home.path(),
        &["sessions", "--since", "2027-01-01", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(json_of(&out).as_array().unwrap().is_empty());

    // A 2026 floor keeps them.
    let out = run(
        home.path(),
        &["sessions", "--since", "2026-01-01", "--json"],
    );
    assert!(!json_of(&out).as_array().unwrap().is_empty());

    // An --until before the data excludes everything.
    let out = run(
        home.path(),
        &["sessions", "--until", "2026-01-01", "--json"],
    );
    assert!(json_of(&out).as_array().unwrap().is_empty());
}

#[test]
fn model_filter_matches_mixed_model_sessions() {
    // sess-a1 uses claude-opus-4-6 AND claude-sonnet-4-6, so its sessions.model
    // label is "mixed". A --model filter must still match it via its per-model
    // token_usage rows — not just the label.
    let home = fixture_home();
    for needle in ["opus", "sonnet"] {
        let out = run(
            home.path(),
            &["cost", "--by", "session", "--model", needle, "--json"],
        );
        assert!(out.status.success(), "stderr: {}", stderr_of(&out));
        let rows = json_of(&out);
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|r| r["session_id"].as_str() == Some("sess-a1")),
            "--model {needle} must match the mixed-model session, got: {rows}"
        );
    }
    // A model nobody used matches nothing.
    let out = run(
        home.path(),
        &["cost", "--by", "session", "--model", "gpt-5", "--json"],
    );
    assert!(json_of(&out).as_array().unwrap().is_empty());
}

#[test]
fn on_disk_only_excludes_archived_sessions() {
    // The Codex fixture's codex-b lives under archived_sessions/ — on disk but
    // archived. --on-disk-only must drop it.
    let home = fixture_home_with_codex();
    let projects: Vec<String> = json_of(&run(home.path(), &["sessions", "--json"]))
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["project"].as_str().map(str::to_string))
        .collect();
    assert!(
        projects.iter().any(|p| p.contains("archive")),
        "archived codex session is present by default"
    );

    let on_disk: Vec<String> =
        json_of(&run(home.path(), &["sessions", "--on-disk-only", "--json"]))
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["project"].as_str().map(str::to_string))
            .collect();
    assert!(
        !on_disk.iter().any(|p| p.contains("archive")),
        "--on-disk-only must exclude the archived session, got: {on_disk:?}"
    );
    // The live codex session is still there.
    assert!(on_disk.iter().any(|p| p.contains("codexproj")));
}

#[test]
fn no_index_search_applies_date_filter() {
    // "foo" appears in sess-a1 (dated 2026-04). The file-scan search path must
    // honor --since, not just emit every textual match.
    let home = fixture_home();
    let hit = run(home.path(), &["search", "foo", "--no-index", "--json"]);
    assert!(
        !json_of(&hit).as_array().unwrap().is_empty(),
        "baseline: foo is found without a date filter"
    );

    let filtered = run(
        home.path(),
        &[
            "search",
            "foo",
            "--no-index",
            "--since",
            "2027-01-01",
            "--json",
        ],
    );
    assert!(
        json_of(&filtered).as_array().unwrap().is_empty(),
        "a future --since must exclude the 2026 match in the file-scan path"
    );
}

#[test]
fn provider_column_shows_only_when_results_span_providers() {
    // Mixed providers → Provider column present.
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["sessions"]);
    let s = stdout_of(&out);
    assert!(s.contains("Provider"), "mixed providers show a column: {s}");
    assert!(s.contains("codex"), "codex rows labeled");

    // Single provider (claude only) → no Provider column noise.
    let home = fixture_home();
    let out = run(home.path(), &["sessions"]);
    let s = stdout_of(&out);
    assert!(
        !s.contains("Provider"),
        "claude-only output omits the provider column: {s}"
    );
}

#[test]
fn json_always_carries_provider_key() {
    let home = fixture_home();
    for args in [
        vec!["sessions", "--json"],
        vec!["cost", "--by", "session", "--json"],
    ] {
        let out = run(home.path(), &args);
        let rows = json_of(&out);
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .all(|r| r.get("provider").is_some()),
            "{args:?} rows must carry a provider key, got: {rows}"
        );
    }
}

// --- pi provider (unified index) ---

#[test]
fn pi_sessions_appear_in_unified_index_with_embedded_cost() {
    let home = fixture_home_with_pi();
    let out = run(home.path(), &["cost", "--by", "session", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let pi = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["project"].as_str().is_some_and(|p| p.contains("piapp")))
        .expect("pi session present in cost");
    assert_eq!(pi["input_tokens"].as_i64(), Some(100));
    assert_eq!(pi["cache_read_tokens"].as_i64(), Some(10));
    // Pi's own per-message cost is trusted verbatim.
    let cost = pi["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.75).abs() < 0.0001, "expected $0.75, got {cost}");
}

#[test]
fn pi_session_drilldown_resolves_indexed_id() {
    let home = fixture_home_with_pi();
    let out = run(home.path(), &["show", "sess-pi", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert_eq!(v["session_id"].as_str(), Some("sess-pi"));
    assert_eq!(v["cost_usd"].as_f64(), Some(0.75));
}

#[test]
fn pi_search_finds_indexed_content() {
    let home = fixture_home_with_pi();
    let out = run(home.path(), &["search", "pithing", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert!(
        !v.as_array().unwrap().is_empty(),
        "pi transcript content should be full-text searchable, got: {v}"
    );
}

#[test]
fn multi_provider_export_codex_json_includes_records_and_metadata() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["export", "codex-a", "--format", "json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert_eq!(v["provider"], "codex");
    assert_eq!(v["session_id"], "codex-a");
    assert!(v["records"].as_array().is_some_and(|rows| rows.len() >= 4));
    assert_eq!(v["extras"]["cli_version"], "0.99.0");
}

#[test]
fn multi_provider_export_codex_markdown_includes_normalized_messages() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["export", "codex-a"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(
        s.contains("# Session: codex-a"),
        "session heading missing: {s}"
    );
    assert!(
        s.contains("**Provider:** codex"),
        "provider metadata missing: {s}"
    );
    assert!(
        s.contains("**Model:** gpt-5-codex"),
        "model metadata missing: {s}"
    );
    assert!(s.contains("**Metadata:**"), "extras metadata missing: {s}");
    assert!(
        s.contains("## User"),
        "normalized user heading missing: {s}"
    );
    assert!(s.contains("hello from codex"), "message text missing: {s}");
}

#[test]
fn search_facets_and_context_are_available_in_json() {
    let home = fixture_home_with_codex();
    let out = run(
        home.path(),
        &[
            "search",
            "hello",
            "--provider",
            "codex",
            "--role",
            "user",
            "--tool",
            "shell",
            "--context",
            "1",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1, "expected one faceted hit: {arr:?}");
    assert_eq!(arr[0]["provider"], "codex");
    assert_eq!(arr[0]["message_type"], "user");
    assert!(arr[0].get("context_before").is_some());
    assert!(arr[0].get("context_after").is_some());
}

#[test]
fn indexed_search_facets_and_context_render_text() {
    let home = fixture_home_with_codex();
    let out = run(
        home.path(),
        &[
            "search",
            "hello",
            "--provider",
            "codex",
            "--role",
            "user",
            "--tool",
            "shell",
            "--context",
            "1",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(s.contains("codexproj"), "project headline missing: {s}");
    assert!(s.contains("user"), "role missing: {s}");
    assert!(s.contains("hello from codex"), "hit snippet missing: {s}");
    assert!(
        s.contains("assistant") || s.contains("shell"),
        "context output missing: {s}"
    );
}

#[test]
fn no_index_search_facets_filter_file_scan() {
    let home = fixture_home();
    let matched = run(
        home.path(),
        &[
            "search",
            "foo",
            "--no-index",
            "--role",
            "assistant",
            "--tool",
            "Edit",
            "--file",
            "src/a.rs",
            "--pr",
            "99",
            "--limit",
            "1",
        ],
    );
    assert!(matched.status.success(), "stderr: {}", stderr_of(&matched));
    let s = stdout_of(&matched);
    assert!(s.contains("alpha"), "expected filtered hit: {s}");
    assert!(
        s.contains("follow up on foo"),
        "expected assistant text: {s}"
    );

    let missed = run(
        home.path(),
        &["search", "foo", "--no-index", "--tool", "MissingTool"],
    );
    assert!(missed.status.success(), "stderr: {}", stderr_of(&missed));
    assert!(stdout_of(&missed).contains("No matches"));
}

#[test]
fn opencode_custom_prefix_honors_config_pricing_overrides() {
    let home = TempDir::new().unwrap();
    let cfg_dir = home.path().join(".scriber");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.json"),
        r#"{"pricing_overrides":{"homelab/*":{"input_per_mtok":2.0,"output_per_mtok":10.0}}}"#,
    )
    .unwrap();

    let oc_dir = home.path().join(".local/share/opencode");
    let sess_dir = oc_dir.join("storage/session/proj1");
    let msg_dir = oc_dir.join("storage/message/ses_custom1");
    fs::create_dir_all(&sess_dir).unwrap();
    fs::create_dir_all(&msg_dir).unwrap();
    fs::write(
        sess_dir.join("ses_custom1.json"),
        r#"{"id":"ses_custom1","directory":"/tmp/homelab-app","time":{"created":1760000000000,"updated":1760000005000}}"#,
    )
    .unwrap();
    fs::write(
        msg_dir.join("msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_custom1","role":"assistant","providerID":"homelab","modelID":"my-llm","cost":0,"tokens":{"input":1000000,"output":0,"cache":{"read":0,"write":0}},"time":{"created":1760000001000,"completed":1760000003000}}"#,
    )
    .unwrap();

    let out = run(home.path(), &["cost", "--by", "session", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "expected 1 opencode session: {rows}");
    let cost = arr[0]["cost_usd"].as_f64().unwrap();
    assert!(
        (cost - 2.0).abs() < 0.001,
        "custom homelab/* override should price 1M input tokens at $2.00, got {cost}"
    );
}

#[test]
fn activity_json_uses_canonical_turn_rollup() {
    let home = fixture_home();
    let sync = run(home.path(), &["sync"]);
    assert!(sync.status.success(), "stderr: {}", stderr_of(&sync));

    let db = home.path().join(".scriber/index.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    for (id, proj, remote, dur) in [
        (
            901,
            "/Users/dev/Projects/utensils/demo",
            Some("github.com/utensils/demo"),
            2_000,
        ),
        (902, "/Users/dev/.codex/worktrees/ab12/demo", None, 8_000),
    ] {
        conn.execute(
            "INSERT INTO sessions (id, project_name, file_path, file_size, file_mtime, session_id, first_timestamp, last_timestamp, indexed_at, provider, host, present_on_disk, repo_remote)
             VALUES (?1, ?2, ?3, 10, 1000, ?4, 1760000000000, 1760000005000, 1000, 'codex', '', 1, ?5)",
            rusqlite::params![id, proj, format!("/tmp/act-{id}.jsonl"), format!("act-{id}"), remote],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp)
             VALUES (?1, 1, ?2, '2026-12-31T00:00:00Z')",
            rusqlite::params![id, dur],
        )
        .unwrap();
    }
    drop(conn);

    let act = json_of(&run(
        home.path(),
        &["stats", "--activity", "--provider", "codex", "--json"],
    ));
    let slow = act["slow_projects"].as_array().unwrap();
    assert_eq!(
        slow.len(),
        1,
        "worktree must roll up in activity --json: {slow:?}"
    );
    assert_eq!(slow[0]["project"].as_str(), Some("utensils/demo"));
    assert_eq!(slow[0]["turn_count"].as_i64(), Some(2));
}
