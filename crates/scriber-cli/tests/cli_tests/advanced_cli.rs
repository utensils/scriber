//! End-to-end tests: invoke the compiled `scriber` binary as a subprocess
//! against a fixture `$HOME` so every `commands::*::run` path is exercised.
//!
//! `cargo llvm-cov` instruments subprocesses, so these contribute to coverage
//! on the command modules. Tests deliberately set `HOME`, `NO_COLOR`, and
//! `SCRIBER_NO_INDEX_DEFAULT` to keep output stable and avoid drawing spinners.

use std::fs;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

use super::common::*;

#[test]
fn show_no_index_rejects_provider_and_messages_flags() {
    let home = fixture_home();
    let bad_provider = run(
        home.path(),
        &["show", "sess-a1", "--provider", "codex", "--no-index"],
    );
    assert!(!bad_provider.status.success());
    assert!(stderr_of(&bad_provider).contains("--no-index"));

    let bad_messages = run(
        home.path(),
        &["show", "sess-a1", "--messages", "--no-index"],
    );
    assert!(!bad_messages.status.success());
    assert!(stderr_of(&bad_messages).contains("--messages"));
}

#[test]
fn cost_empty_budget_and_conflicting_stats_flags_are_rejected() {
    let home = fixture_home();
    let empty_budget = run(home.path(), &["cost", "--budget", ""]);
    assert!(!empty_budget.status.success());
    assert!(stderr_of(&empty_budget).contains("--budget"));

    let conflict_stats = run(home.path(), &["stats", "--tools", "--files"]);
    assert!(!conflict_stats.status.success());
    let err = stderr_of(&conflict_stats);
    assert!(
        err.contains("cannot be used with") || err.contains("at most one stats view"),
        "expected conflict message, got:\n{err}"
    );
}

#[test]
fn stats_canonical_normalizes_tools_and_emits_median_turn_duration() {
    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-canon",
        "sess-canon",
        &[
            r#"{"type":"user","sessionId":"sess-canon","timestamp":"2026-12-01T10:00:00Z","message":{"content":"run checks"}}"#,
            r#"{"type":"assistant","sessionId":"sess-canon","timestamp":"2026-12-01T10:00:02Z","message":{"model":"claude-sonnet-4-5-20250929","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","name":"exec","input":{"cmd":"pwd"}},{"type":"tool_use","name":"Read","input":{"file_path":"a.rs"}}],"usage":{"input_tokens":1000,"output_tokens":200}}}"#,
            r#"{"type":"system","subtype":"turn_duration","sessionId":"sess-canon","timestamp":"2026-12-01T10:00:03Z","durationMs":1000}"#,
            r#"{"type":"system","subtype":"turn_duration","sessionId":"sess-canon","timestamp":"2026-12-01T10:00:05Z","durationMs":3000}"#,
            r#"{"type":"system","subtype":"turn_duration","sessionId":"sess-canon","timestamp":"2026-12-01T10:00:10Z","durationMs":90000000}"#,
        ],
    );

    // Canonical tools groups Bash + exec -> shell (2), Read -> read (1).
    let tools = run(
        home.path(),
        &[
            "stats",
            "--tools",
            "--canonical",
            "--project",
            "canon",
            "--json",
        ],
    );
    assert!(tools.status.success(), "stderr: {}", stderr_of(&tools));
    let arr = json_of(&tools);
    let rows = arr.as_array().unwrap();
    let shell = rows
        .iter()
        .find(|r| r["tool"] == "shell")
        .expect("shell row");
    assert_eq!(shell["count"].as_i64(), Some(2));
    let read = rows.iter().find(|r| r["tool"] == "read").expect("read row");
    assert_eq!(read["count"].as_i64(), Some(1));

    // Summary emits median_turn_duration_ms (unaffected by the 90,000,000ms outlier).
    let summary = run(home.path(), &["stats", "--canonical", "--json"]);
    assert!(summary.status.success(), "stderr: {}", stderr_of(&summary));
    let sum_json = json_of(&summary);
    let med = sum_json["median_turn_duration_ms"].as_f64().unwrap();
    assert!(
        med <= 5000.0,
        "median turn duration should resist huge outliers, got {med}"
    );
}

#[test]
fn sync_merge_imports_other_index_and_rejects_conflicting_flags() {
    let home_a = fixture_home();
    let home_b = TempDir::new().unwrap();
    let projects_b = home_b.path().join(".claude").join("projects");
    write_session(
        &projects_b,
        "-Users-test-Projects-remote-box",
        "sess-remote-1",
        &[
            r#"{"type":"user","sessionId":"sess-remote-1","timestamp":"2026-12-02T10:00:00Z","message":{"content":"remote workstation secret token"}}"#,
            r#"{"type":"assistant","sessionId":"sess-remote-1","timestamp":"2026-12-02T10:00:04Z","message":{"model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"remote reply"}],"usage":{"input_tokens":500,"output_tokens":100}}}"#,
        ],
    );
    // Build both indexes.
    assert!(run(home_a.path(), &["sync"]).status.success());
    assert!(run(home_b.path(), &["sync"]).status.success());
    let db_b = home_b.path().join(".scriber").join("index.db");

    // Conflicting flags are rejected.
    let bad = run(
        home_a.path(),
        &["sync", "--merge", db_b.to_str().unwrap(), "--rebuild"],
    );
    assert!(!bad.status.success());

    // Merge B into A.
    let merged = run(
        home_a.path(),
        &["sync", "--merge", db_b.to_str().unwrap(), "--json"],
    );
    assert!(merged.status.success(), "stderr: {}", stderr_of(&merged));
    let payload = json_of(&merged);
    assert_eq!(payload["merge"]["inserted"].as_u64(), Some(1));

    // Merged transcript is searchable in A.
    let search = run(home_a.path(), &["search", "workstation secret", "--json"]);
    assert!(search.status.success());
    assert_eq!(json_of(&search).as_array().unwrap().len(), 1);
}

#[test]
fn mcp_stdio_server_handles_initialize_list_and_tool_calls() {
    use std::io::Write;
    use std::process::Stdio;

    let home = fixture_home();
    assert!(run(home.path(), &["sync"]).status.success());

    let mut child = Command::new(BIN)
        .arg("mcp")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("SCRIBER_DIR")
        .env_remove("CLAUDEX_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scriber mcp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05"}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"scriber_stats","arguments":{{"view":"summary"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"scriber_projects","arguments":{{"limit":5}}}}}}"#
        )
        .unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // 4 requests with ids (notification produces no response).
    assert_eq!(responses.len(), 4, "stdout:\n{stdout}");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "scriber");
    assert!(responses[1]["result"]["tools"].as_array().unwrap().len() >= 6);
    assert_eq!(responses[2]["result"]["isError"], false);
    assert_eq!(responses[3]["result"]["isError"], false);
    let stats_text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let stats_payload: Value = serde_json::from_str(stats_text).unwrap();
    assert!(stats_payload["total_sessions"].as_i64().unwrap() >= 2);
}

#[test]
fn watch_check_alerts_triggers_once_per_month_and_runs_hook() {
    let home = fixture_home();
    // Write a session in the current month so month-to-date spend is > $0.001.
    let now_ts = chrono::Utc::now().to_rfc3339();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-alert-test",
        "sess-alert-now",
        &[
            &format!(
                r#"{{"type":"user","sessionId":"sess-alert-now","timestamp":"{now_ts}","message":{{"content":"spend"}}}}"#
            ),
            &format!(
                r#"{{"type":"assistant","sessionId":"sess-alert-now","timestamp":"{now_ts}","message":{{"model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"done"}}],"usage":{{"input_tokens":100000,"output_tokens":10000}}}}}}"#
            ),
        ],
    );

    let marker = home.path().join("alert-fired.txt");
    let hook = format!(
        "printf '%s:%s\\n' \"$SCRIBER_ALERT_THRESHOLD_PCT\" \"$SCRIBER_ALERT_MONTH\" >> {}",
        marker.display()
    );

    let first = run(
        home.path(),
        &[
            "watch",
            "--check-alerts",
            "--budget",
            "0.01",
            "--alert-threshold",
            "50,100",
            "--alert-cmd",
            &hook,
            "--json",
        ],
    );
    assert!(first.status.success(), "stderr: {}", stderr_of(&first));
    let events1 = json_of(&first);
    let arr1 = events1.as_array().unwrap();
    assert_eq!(arr1.len(), 2);
    assert!(arr1.iter().all(|e| e["newly_triggered"] == true));
    let log_content = fs::read_to_string(&marker).unwrap();
    assert_eq!(log_content.lines().count(), 2);

    // Second check in the same month must NOT re-trigger the hook.
    let second = run(
        home.path(),
        &[
            "watch",
            "--check-alerts",
            "--budget",
            "0.01",
            "--alert-threshold",
            "50,100",
            "--alert-cmd",
            &hook,
            "--json",
        ],
    );
    assert!(second.status.success(), "stderr: {}", stderr_of(&second));
    let events2 = json_of(&second);
    let arr2 = events2.as_array().unwrap();
    assert_eq!(arr2.len(), 2);
    assert!(arr2.iter().all(|e| e["newly_triggered"] == false));
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 2);
}

#[test]
fn watch_sync_only_fails_fast_on_corrupt_db_and_check_alerts_remotes_logs_errors_to_stderr() {
    // 1. Corrupt index.db must fail fast in `--sync-only` instead of looping silently.
    let bad_home = TempDir::new().unwrap();
    let bad_state = bad_home.path().join(".scriber");
    fs::create_dir_all(&bad_state).unwrap();
    fs::write(bad_state.join("index.db"), b"not-a-valid-sqlite-database").unwrap();
    let bad = run(bad_home.path(), &["watch", "--sync-only"]);
    assert!(
        !bad.status.success(),
        "expected --sync-only to fail fast on corrupt index.db"
    );

    // 2. `--check-alerts --remotes --json` with an unreachable remote must
    //    keep stdout valid JSON while surfacing the remote failure on stderr.
    let home = fixture_home();
    let remotes = home.path().join(".scriber").join("remotes.json");
    fs::create_dir_all(remotes.parent().unwrap()).unwrap();
    fs::write(
        &remotes,
        r#"{"remotes":{"broken":{"ssh":"127.0.0.1","ssh_options":["-p","1","-o","ConnectTimeout=1"]}}}"#,
    )
    .unwrap();
    let out = run(
        home.path(),
        &[
            "watch",
            "--check-alerts",
            "--remotes",
            "--budget",
            "999999",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let parsed = json_of(&out);
    assert!(parsed.is_array(), "stdout must stay valid JSON");
    let err_out = stderr_of(&out);
    assert!(
        err_out.contains("[remote sync]") && err_out.contains("broken"),
        "expected remote failure warning on stderr, got: {err_out}"
    );

    // 3. Conflicting watch CLI flags must exit non-zero cleanly.
    for args in [
        &["watch", "--sync-only", "--check-alerts"][..],
        &["watch", "--sync-only", "--follow", "/tmp/log.txt"][..],
        &["watch", "--remotes", "--remote-interval", "0"][..],
    ] {
        let res = run(home.path(), args);
        assert!(
            !res.status.success(),
            "expected watch {args:?} to fail validation"
        );
    }
}

#[test]
fn config_pricing_overrides_price_custom_models_via_cli() {
    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-custom-rate",
        "sess-custom-qwen",
        &[
            r#"{"type":"user","sessionId":"sess-custom-qwen","timestamp":"2026-12-03T10:00:00Z","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","sessionId":"sess-custom-qwen","timestamp":"2026-12-03T10:00:01Z","message":{"model":"my-private-qwen-72b","content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":100000,"output_tokens":20000}}}"#,
        ],
    );
    let cfg = home.path().join("custom-pricing.json");
    fs::write(
        &cfg,
        r#"{"pricing_overrides":{"my-private-qwen-*":{"input_per_mtok":2.0,"output_per_mtok":10.0}}}"#,
    )
    .unwrap();

    let out = run(
        home.path(),
        &[
            "--config",
            cfg.to_str().unwrap(),
            "cost",
            "--by",
            "model",
            "--project",
            "custom-rate",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "my-private-qwen-72b")
        .expect("custom qwen model row");
    // 100k * $2/M ($0.20) + 20k * $10/M ($0.20) = $0.40
    let cost = row["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.40).abs() < 1e-6, "expected $0.40, got {cost}");
}

#[test]
fn concurrent_cli_commands_sync_cleanly_without_unique_constraint_failure() {
    use std::process::Stdio;

    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    for i in 0..12 {
        let sid = format!("sess-parallel-{i:02}");
        let u = format!(
            r#"{{"type":"user","sessionId":"{sid}","timestamp":"2026-12-04T10:{i:02}:00Z","message":{{"content":"parallel query {i}"}}}}"#
        );
        let a = format!(
            r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"2026-12-04T10:{i:02}:05Z","message":{{"model":"claude-sonnet-4-6","content":[{{"type":"text","text":"parallel reply {i}"}}],"usage":{{"input_tokens":200,"output_tokens":40}}}}}}"#
        );
        write_session(&projects, "-Users-test-Projects-parallel", &sid, &[&u, &a]);
    }

    let invocations: &[&[&str]] = &[
        &["stats", "--json"],
        &["cost", "--json"],
        &["projects", "--json"],
        &["sessions", "--json"],
        &["stats", "--turns", "--json"],
        &["sync", "--json"],
    ];

    let children: Vec<_> = invocations
        .iter()
        .map(|args| {
            let child = Command::new(BIN)
                .args(*args)
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env_remove("SCRIBER_DIR")
                .env_remove("CLAUDEX_DIR")
                .env("NO_COLOR", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn scriber");
            (*args, child)
        })
        .collect();

    for (args, child) in children {
        let out = child.wait_with_output().expect("wait for scriber");
        assert!(
            out.status.success(),
            "parallel command `scriber {}` failed: {}",
            args.join(" "),
            stderr_of(&out)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "parallel command `scriber {}` produced invalid JSON ({e}): {}",
                args.join(" "),
                stdout_of(&out)
            )
        });
        // Verify each concurrent command actually observed the synced dataset
        // (12 parallel sessions + fixture_home sessions), not an empty DB.
        match args {
            ["stats", "--json"] => {
                assert!(
                    json["total_sessions"].as_u64().unwrap_or(0) >= 12,
                    "stats saw incomplete index: {json}"
                );
            }
            ["projects", "--json"] => {
                let arr = json.as_array().expect("projects array");
                assert!(
                    arr.iter().any(|p| {
                        p["project"]
                            .as_str()
                            .is_some_and(|s| s.contains("parallel"))
                            && p["session_count"].as_u64() == Some(12)
                    }),
                    "projects missing synced parallel project: {json}"
                );
            }
            ["sessions", "--json"] => {
                let arr = json.as_array().expect("sessions array");
                assert!(
                    arr.len() >= 12,
                    "sessions saw incomplete index: len={}",
                    arr.len()
                );
            }
            ["cost", "--json"] => {
                let arr = json.as_array().expect("cost array");
                assert!(
                    arr.iter().any(|p| {
                        p["project"]
                            .as_str()
                            .is_some_and(|s| s.contains("parallel"))
                            && p["sessions"].as_u64() == Some(12)
                            && p["cost_usd"].as_f64().unwrap_or(0.0) > 0.0
                    }),
                    "cost missing synced parallel project: {json}"
                );
            }
            ["stats", "--turns", "--json"] => {
                assert!(json.is_array(), "turns output must be a JSON array");
            }
            ["sync", "--json"] => {
                assert!(json.is_object(), "sync output must be a JSON object");
            }
            _ => {}
        }
    }
}

#[test]
fn cache_write_late_zero_agrees_with_direct_claude_scan() {
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".claude/projects/-tmp-test");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sample.jsonl"),[
        r#"{"type":"assistant","sessionId":"sample","message":{"id":"a","model":"claude-sonnet-4-6","usage":{"input_tokens":100}}}"#,
        r#"{"type":"assistant","sessionId":"sample","message":{"id":"a","usage":{"input_tokens":100,"cache_creation_input_tokens":0}}}"#,
        r#"{"type":"assistant","sessionId":"sample","message":{"id":"b","model":"claude-sonnet-4-6","usage":{"input_tokens":10}}}"#,
    ].join("\n")).unwrap();
    for args in [
        vec!["stats", "--json"],
        vec!["stats", "--no-index", "--json"],
    ] {
        let out = run(home.path(), &args);
        assert!(out.status.success(), "{}", stderr_of(&out));
        let summary = json_of(&out);
        assert_eq!(summary["total_input_tokens"], 110);
        assert_eq!(summary["total_cache_creation_tokens"], 0);
        assert_eq!(
            summary["cache_write_coverage"],
            serde_json::json!({"reported":1,"unreported":1,"unknown":0})
        );
    }
}

#[test]
fn multihost_merge_host_filter_cost_by_host_and_reassign_guard() {
    let local_home = fixture_home();
    let remote_home = fixture_home();

    // Index remote_home into its own index.db first.
    let remote_sync = run(remote_home.path(), &["sync", "--json"]);
    assert!(
        remote_sync.status.success(),
        "remote sync failed: {}",
        stderr_of(&remote_sync)
    );
    let remote_db = remote_home.path().join(".scriber/index.db");

    // Sync local_home, then merge remote_db attributed to host "hal9000".
    let local_sync = run(local_home.path(), &["sync", "--local-only", "--json"]);
    assert!(
        local_sync.status.success(),
        "local sync failed: {}",
        stderr_of(&local_sync)
    );

    // Add a unique session to remote_home before re-syncing and merging so
    // local and remote have distinct rows.
    let extra_dir = remote_home
        .path()
        .join(".claude/projects/-home-james-remote-app");
    fs::create_dir_all(&extra_dir).unwrap();
    fs::write(
        extra_dir.join("remote-only-sess.jsonl"),
        [
            r#"{"type":"user","sessionId":"remote-only-sess","cwd":"/home/james/remote-app","timestamp":"2026-12-02T10:00:00Z","message":{"content":"hello from hal9000"}}"#,
            r#"{"type":"assistant","sessionId":"remote-only-sess","timestamp":"2026-12-02T10:00:05Z","message":{"model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"reply from hal9000"}],"usage":{"input_tokens":50000,"output_tokens":5000}}}"#,
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    assert!(
        run(remote_home.path(), &["sync", "--json"])
            .status
            .success()
    );

    let merge_out = run(
        local_home.path(),
        &[
            "sync",
            "--merge",
            remote_db.to_str().unwrap(),
            "--merge-host",
            "hal9000",
            "--json",
        ],
    );
    assert!(
        merge_out.status.success(),
        "merge --merge-host failed: {}",
        stderr_of(&merge_out)
    );

    // Filter sessions by --host hal9000.
    let hal_sessions = run(
        local_home.path(),
        &["sessions", "--host", "hal9000", "--json"],
    );
    assert!(
        hal_sessions.status.success(),
        "sessions --host failed: {}",
        stderr_of(&hal_sessions)
    );
    let arr = json_of(&hal_sessions);
    let arr = arr.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["host"], "hal9000");
    assert_eq!(arr[0]["session_id"], "remote-only-sess");

    // `cost --by host --json` reports both local and hal9000.
    let cost_host = run(local_home.path(), &["cost", "--by", "host", "--json"]);
    assert!(
        cost_host.status.success(),
        "cost --by host failed: {}",
        stderr_of(&cost_host)
    );
    let host_rows = json_of(&cost_host);
    let host_rows = host_rows.as_array().unwrap();
    assert_eq!(host_rows.len(), 2);
    assert!(
        host_rows
            .iter()
            .any(|r| r["host"] == "hal9000" && r["is_local"] == false)
    );
    assert!(host_rows.iter().any(|r| r["is_local"] == true));

    // `sync --status --json` includes `"hosts"` array.
    let status = run(local_home.path(), &["sync", "--status", "--json"]);
    assert!(status.status.success(), "{}", stderr_of(&status));
    let status_val = json_of(&status);
    let hosts = status_val["hosts"].as_array().expect("hosts array");
    assert_eq!(hosts.len(), 2);

    // Invalid flag combinations fail cleanly.
    assert!(
        !run(local_home.path(), &["sync", "--all-hosts"])
            .status
            .success()
    );
    assert!(
        !run(local_home.path(), &["sync", "--merge-host", "hal9000"])
            .status
            .success()
    );
    assert!(
        !run(local_home.path(), &["sync", "--reassign-host", "hal9000"])
            .status
            .success()
    );
    assert!(
        !run(
            local_home.path(),
            &["sync", "--local-only", "--remote", "hal9000"]
        )
        .status
        .success()
    );

    // Reassigning an active config.json session_dir must be refused (H1 guard).
    let active_src = local_home.path().join("extra-codex");
    fs::create_dir_all(&active_src).unwrap();
    fs::write(
        local_home.path().join(".scriber/config.json"),
        serde_json::json!({
            "providers": {
                "codex": { "session_dirs": [active_src] }
            }
        })
        .to_string(),
    )
    .unwrap();
    let refused = run(
        local_home.path(),
        &[
            "sync",
            "--reassign-host",
            "hal9000",
            "--path-prefix",
            active_src.to_str().unwrap(),
        ],
    );
    assert!(
        !refused.status.success(),
        "reassign-host must refuse active local session_dir"
    );
}
