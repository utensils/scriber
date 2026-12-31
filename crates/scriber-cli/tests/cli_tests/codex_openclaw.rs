#![allow(unused_imports)]
//! End-to-end tests: invoke the compiled `scriber` binary as a subprocess
//! against a fixture `$HOME` so every `commands::*::run` path is exercised.
//!
//! `cargo llvm-cov` instruments subprocesses, so these contribute to coverage
//! on the command modules. Tests deliberately set `HOME`, `NO_COLOR`, and
//! `SCRIBER_NO_INDEX_DEFAULT` to keep output stable and avoid drawing spinners.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

use super::common::*;

#[test]
fn codex_sessions_appear_in_unified_index() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["sessions", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let projects: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["project"].as_str())
        .collect();
    assert!(
        projects.iter().any(|p| p.contains("codexproj")),
        "codex session must surface in unified sessions, got: {projects:?}"
    );
    // Claude fixture sessions remain present too — the index spans providers.
    assert!(
        projects
            .iter()
            .any(|p| p.contains("alpha") || p.contains("beta")),
        "claude sessions must still be present, got: {projects:?}"
    );
}

#[test]
fn codex_cost_uses_last_cumulative_tokens_and_gpt_pricing() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["cost", "--by", "session", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let codex = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["project"]
                .as_str()
                .is_some_and(|p| p.contains("codexproj"))
        })
        .expect("codex session present in cost");
    // Last cumulative total: input 1,000,000 (200,000 cached → cache_read),
    // billed input = 800,000; output 500,000.
    assert_eq!(codex["input_tokens"].as_i64(), Some(800_000));
    assert_eq!(codex["cache_read_tokens"].as_i64(), Some(200_000));
    assert_eq!(codex["output_tokens"].as_i64(), Some(500_000));
    // gpt-5: 0.8*1.25 + 0.2*0.125 + 0.5*10.0 = 1.0 + 0.025 + 5.0 = $6.025
    let cost = codex["cost_usd"].as_f64().unwrap();
    assert!((cost - 6.025).abs() < 0.001, "expected ~$6.025, got {cost}");
}

#[test]
fn astra_codex_cost_and_family() {
    let home = fixture_home_with_codex();
    let path = home
        .path()
        .join(".codex/sessions/2026/05/05/rollout-2026-05-05T00-00-00-codex-a.jsonl");
    let transcript = fs::read_to_string(&path)
        .unwrap()
        .replace("gpt-5-codex", "gpt-6-astra");
    fs::write(path, transcript).unwrap();
    let out = run(home.path(), &["cost", "--json"]);
    assert!(out.status.success());
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["project"]
                .as_str()
                .is_some_and(|p| p.contains("codexproj"))
        })
        .unwrap();
    // 800K uncached input + 200K cached input + 500K output.
    assert!((row["cost_usd"].as_f64().unwrap() - 33.2).abs() < 1e-9);
    assert!(
        row["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "Astra")
    );
    let out = run(home.path(), &["cost", "--by", "model"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Astra"));
}

#[test]
fn astra_6_3_codex_rollout_cost_family_and_drilldown() {
    let home = TempDir::new().unwrap();
    let sess_dir = home.path().join(".codex/sessions/2026/12/12");
    fs::create_dir_all(&sess_dir).unwrap();
    let sid = "01a26c68-d375-7602-85dd-5e559df7a4e0";
    let rollout = sess_dir.join(format!("rollout-2026-12-12T15-38-59-{sid}.jsonl"));
    // Matches the live Codex v0.177.4 rollout format for gpt-6.3-astra.
    let transcript = [
        serde_json::json!({
            "timestamp": "2026-12-12T22:38:59.845Z",
            "type": "session_meta",
            "payload": {
                "id": sid,
                "cwd": "/Users/test/astra63proj",
                "originator": "codex_exec",
                "cli_version": "0.177.4",
                "source": "exec",
                "model_provider": "openai"
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-12T22:39:01.038Z",
            "type": "turn_context",
            "payload": {
                "cwd": "/Users/test/astra63proj",
                "model": "gpt-6.3-astra",
                "effort": "high"
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-12T22:39:01.100Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Reply with the single word pong"}]
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-12T22:39:02.900Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{"type": "output_text", "text": "pong"}]
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-12T22:39:02.992Z",
            "type": "token_usage_record",
            "payload": {
                "model": "gpt-6.3-astra",
                "usage": {
                    "input_tokens": 25_620,
                    "cached_input_tokens": 11_008,
                    "cache_write_input_tokens": 0,
                    "output_tokens": 5
                }
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-12T22:39:02.996Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 25_620,
                        "cached_input_tokens": 11_008,
                        "cache_write_input_tokens": 0,
                        "output_tokens": 5
                    },
                    "last_token_usage": {
                        "input_tokens": 25_620,
                        "cached_input_tokens": 11_008,
                        "cache_write_input_tokens": 0,
                        "output_tokens": 5
                    }
                }
            }
        }),
    ]
    .iter()
    .map(|r| format!("{r}\n"))
    .collect::<String>();
    fs::write(&rollout, transcript).unwrap();

    // Uncached input = 25,620 - 11,008 = 14,612; cached input = 11,008; output = 5.
    // Cost = (14,612 * 8.0 + 11,008 * 0.40 + 5 * 40.0) / 1_000_000 = 0.1214992.
    let expected_cost = (14_612.0 * 8.0 + 11_008.0 * 0.40 + 5.0 * 40.0) / 1_000_000.0;

    let out = run(
        home.path(),
        &[
            "cost",
            "--by",
            "model",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let model_row = rows.as_array().unwrap().first().unwrap();
    assert_eq!(model_row["model"].as_str(), Some("gpt-6.3-astra"));
    assert_eq!(model_row["model_family"].as_str(), Some("Astra"));
    assert_eq!(model_row["cache_creation_tokens"], 0);
    assert_eq!(
        model_row["cache_write_coverage"],
        serde_json::json!({"reported":1,"unreported":0,"unknown":0})
    );
    assert_eq!(model_row["input_tokens"].as_u64(), Some(14_612));
    assert_eq!(model_row["cache_read_tokens"].as_u64(), Some(11_008));
    assert_eq!(model_row["output_tokens"].as_u64(), Some(5));
    assert!((model_row["cost_usd"].as_f64().unwrap() - expected_cost).abs() < 1e-9);

    let out = run(home.path(), &["show", sid, "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let shown = json_of(&out);
    assert_eq!(shown["session_id"].as_str(), Some(sid));
    assert_eq!(shown["model"].as_str(), Some("gpt-6.3-astra"));
    assert!((shown["cost_usd"].as_f64().unwrap() - expected_cost).abs() < 1e-9);
}

#[test]
fn claude_5_6_opus_and_sonnet_cost_fast_mode_and_drilldown() {
    let home = TempDir::new().unwrap();
    let proj_dir = home
        .path()
        .join(".claude/projects/-Users-test-claude56proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let opus_transcript = [
        serde_json::json!({
            "type": "user",
            "sessionId": "opus56-sess",
            "cwd": "/Users/test/claude56proj",
            "timestamp": "2026-12-21T15:00:00Z",
            "message": {"content": "Plan the refactor"}
        }),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "opus56-sess",
            "cwd": "/Users/test/claude56proj",
            "timestamp": "2026-12-21T15:00:10Z",
            "message": {
                "id": "msg_opus56_std",
                "model": "claude-opus-5-6",
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 100_000,
                    "output_tokens": 50_000,
                    "cache_creation_input_tokens": 20_000,
                    "cache_read_input_tokens": 200_000,
                    "speed": "standard"
                },
                "content": [{"type": "text", "text": "Standard turn"}]
            }
        }),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "opus56-sess",
            "cwd": "/Users/test/claude56proj",
            "timestamp": "2026-12-21T15:00:20Z",
            "message": {
                "id": "msg_opus56_fast",
                "model": "claude-opus-5-6",
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 100_000,
                    "output_tokens": 50_000,
                    "cache_creation_input_tokens": 20_000,
                    "cache_read_input_tokens": 200_000,
                    "speed": "fast"
                },
                "content": [{"type": "text", "text": "Fast turn"}]
            }
        }),
    ]
    .iter()
    .map(|r| format!("{r}\n"))
    .collect::<String>();
    fs::write(proj_dir.join("opus56-sess.jsonl"), opus_transcript).unwrap();

    let sonnet_transcript = [
        serde_json::json!({
            "type": "user",
            "sessionId": "sonnet56-sess",
            "cwd": "/Users/test/claude56proj",
            "timestamp": "2026-12-21T16:00:00Z",
            "message": {"content": "Write tests"}
        }),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "sonnet56-sess",
            "cwd": "/Users/test/claude56proj",
            "timestamp": "2026-12-21T16:00:10Z",
            "message": {
                "id": "msg_sonnet56_1",
                "model": "claude-sonnet-5-6",
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 100_000,
                    "output_tokens": 50_000,
                    "cache_creation_input_tokens": 20_000,
                    "cache_read_input_tokens": 500_000
                },
                "content": [{"type": "text", "text": "Tests ready"}]
            }
        }),
    ]
    .iter()
    .map(|r| format!("{r}\n"))
    .collect::<String>();
    fs::write(proj_dir.join("sonnet56-sess.jsonl"), sonnet_transcript).unwrap();

    // Opus 5.6: standard ($1.54) + fast ($3.08) = $4.62.
    let expected_opus = 1.54 + 3.08;
    // Sonnet 5.6: (100k*2 + 50k*10 + 20k*2.5 + 500k*0.1) / 1M = $0.80.
    let expected_sonnet = 0.80;

    let out = run(
        home.path(),
        &[
            "cost",
            "--by",
            "model",
            "--model",
            "claude-opus-5-6",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let model_row = rows.as_array().unwrap().first().unwrap();
    assert_eq!(model_row["model"].as_str(), Some("claude-opus-5-6"));
    assert_eq!(model_row["model_family"].as_str(), Some("Opus"));
    assert_eq!(model_row["input_tokens"].as_u64(), Some(200_000));
    assert_eq!(model_row["output_tokens"].as_u64(), Some(100_000));
    assert_eq!(model_row["cache_creation_tokens"].as_u64(), Some(40_000));
    assert_eq!(model_row["cache_read_tokens"].as_u64(), Some(400_000));
    assert!((model_row["cost_usd"].as_f64().unwrap() - expected_opus).abs() < 1e-9);

    let out = run(home.path(), &["show", "opus56-sess", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let shown = json_of(&out);
    assert_eq!(shown["session_id"].as_str(), Some("opus56-sess"));
    assert_eq!(shown["model"].as_str(), Some("claude-opus-5-6"));
    assert!((shown["cost_usd"].as_f64().unwrap() - expected_opus).abs() < 1e-9);

    let out = run(
        home.path(),
        &[
            "cost",
            "--by",
            "model",
            "--model",
            "claude-sonnet-5-6",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let model_row = rows.as_array().unwrap().first().unwrap();
    assert_eq!(model_row["model"].as_str(), Some("claude-sonnet-5-6"));
    assert_eq!(model_row["model_family"].as_str(), Some("Sonnet"));
    assert_eq!(model_row["input_tokens"].as_u64(), Some(100_000));
    assert_eq!(model_row["output_tokens"].as_u64(), Some(50_000));
    assert_eq!(model_row["cache_creation_tokens"].as_u64(), Some(20_000));
    assert_eq!(model_row["cache_read_tokens"].as_u64(), Some(500_000));
    assert!((model_row["cost_usd"].as_f64().unwrap() - expected_sonnet).abs() < 1e-9);

    let out = run(home.path(), &["show", "sonnet56-sess", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let shown = json_of(&out);
    assert_eq!(shown["session_id"].as_str(), Some("sonnet56-sess"));
    assert_eq!(shown["model"].as_str(), Some("claude-sonnet-5-6"));
    assert!((shown["cost_usd"].as_f64().unwrap() - expected_sonnet).abs() < 1e-9);
}

#[test]
fn codex_session_drilldown_resolves_indexed_id() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["show", "codex-a", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert_eq!(v["session_id"].as_str(), Some("codex-a"));
    assert!(
        v["project"]
            .as_str()
            .is_some_and(|p| p.contains("codexproj")),
        "expected codex project, got {v}"
    );
}

#[test]
fn indexed_session_drilldown_renders_text_metadata() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["show", "codex-a"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(s.contains("Overview"), "overview section missing: {s}");
    assert!(s.contains("Source:"), "source state missing: {s}");
    assert!(s.contains("live"), "live source missing: {s}");
    assert!(s.contains("Metadata:"), "metadata line missing: {s}");
    assert!(s.contains("0.99.0"), "extras metadata missing: {s}");
}

// --- openclaw provider (unified index) ---

fn fixture_home_with_openclaw() -> TempDir {
    let tmp = fixture_home();
    let sessions = tmp
        .path()
        .join(".openclaw")
        .join("agents")
        .join("main")
        .join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join("sessions.json"),
        r#"{"agent:main:dm":{"sessionId":"sess-open","status":"running","workspaceDir":"/Users/test/openapp","modelProvider":"openai"}}"#,
    )
    .unwrap();
    let mut f = fs::File::create(sessions.join("sess-open.jsonl")).unwrap();
    writeln!(
        f,
        r#"{{"type":"session","version":3,"id":"sess-open","timestamp":"2026-05-30T00:00:00Z","cwd":"/Users/test/openapp"}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"u1","timestamp":"2026-05-30T00:01:00Z","message":{{"role":"user","content":[{{"type":"text","text":"openclaw indexing"}}]}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"a1","timestamp":"2026-05-30T00:02:00Z","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"c1","name":"bash","arguments":{{"command":"gh pr create --fill"}}}},{{"type":"text","text":"opened"}}],"provider":"openai","model":"gpt-5.2","usage":{{"input":100,"output":50,"cacheRead":10,"cacheWrite":5,"cost":{{"total":0.33}}}},"stopReason":"toolUse"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"t1","timestamp":"2026-05-30T00:03:00Z","message":{{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{{"type":"text","text":"https://github.com/utensils/scriber/pull/41"}}]}}}}"#
    )
    .unwrap();
    f.flush().unwrap();
    write_jsonl(
        &sessions.join("sess-traj.trajectory.jsonl"),
        &[
            r#"{"traceSchema":"openclaw-trajectory","schemaVersion":1,"traceId":"sess-traj","source":"runtime","type":"session.started","ts":"2026-05-30T01:00:00Z","seq":1,"sessionId":"sess-traj","workspaceDir":"/Users/test/trajapp","provider":"openai","modelId":"gpt-5.2"}"#,
            r#"{"traceSchema":"openclaw-trajectory","schemaVersion":1,"traceId":"sess-traj","source":"runtime","type":"prompt.submitted","ts":"2026-05-30T01:01:00Z","seq":2,"sessionId":"sess-traj","workspaceDir":"/Users/test/trajapp","provider":"openai","modelId":"gpt-5.2","data":{"prompt":"find trajectory"}}"#,
            r#"{"traceSchema":"openclaw-trajectory","schemaVersion":1,"traceId":"sess-traj","source":"runtime","type":"model.completed","ts":"2026-05-30T01:02:00Z","seq":3,"sessionId":"sess-traj","workspaceDir":"/Users/test/trajapp","provider":"openai","modelId":"gpt-5.2","data":{"assistantText":"trajectory done","usage":{"input":5,"output":4,"cacheRead":1,"cacheWrite":0,"cost":{"total":0.07}}}}"#,
        ],
    );
    tmp
}

#[test]
fn openclaw_sessions_appear_in_unified_index_with_embedded_cost() {
    let home = fixture_home_with_openclaw();
    let out = run(
        home.path(),
        &[
            "cost",
            "--by",
            "session",
            "--provider",
            "openclaw",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert_eq!(
        arr.len(),
        2,
        "classic and trajectory sessions indexed: {rows}"
    );
    assert!(arr.iter().all(|r| r["provider"] == "openclaw"));
    let classic = arr
        .iter()
        .find(|r| r["project"].as_str().is_some_and(|p| p.contains("openapp")))
        .expect("classic openclaw session");
    assert_eq!(classic["input_tokens"].as_i64(), Some(100));
    assert_eq!(classic["cache_read_tokens"].as_i64(), Some(10));
    assert_eq!(classic["cost_usd"].as_f64(), Some(0.33));
}

#[test]
fn openclaw_search_session_tools_and_prs_work() {
    let home = fixture_home_with_openclaw();
    let out = run(
        home.path(),
        &["search", "trajectory", "--provider", "openclaw", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(!json_of(&out).as_array().unwrap().is_empty());

    let out = run(home.path(), &["show", "sess-open", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let session = json_of(&out);
    assert_eq!(session["provider"].as_str(), Some("openclaw"));
    assert_eq!(session["cost_usd"].as_f64(), Some(0.33));

    let out = run(
        home.path(),
        &["stats", "--tools", "--provider", "openclaw", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(
        json_of(&out)
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["tool"] == "bash")
    );

    let out = run(
        home.path(),
        &["stats", "--prs", "--provider", "openclaw", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(
        json_of(&out)
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["pr_url"] == "https://github.com/utensils/scriber/pull/41")
    );
}

#[test]
fn summary_accepts_openclaw_provider_filter() {
    let home = fixture_home_with_openclaw();
    let out = run(home.path(), &["stats", "--provider", "openclaw", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let summary = json_of(&out);
    assert_eq!(summary["total_sessions"].as_i64(), Some(2));
    assert_eq!(summary["total_input_tokens"].as_i64(), Some(105));
    assert_eq!(summary["total_output_tokens"].as_i64(), Some(54));
    assert_eq!(summary["total_cache_read_tokens"].as_i64(), Some(11));

    let projects: Vec<&str> = summary["top_projects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["project"].as_str())
        .collect();
    assert!(
        projects.iter().any(|p| p.contains("openapp")),
        "OpenClaw classic project should be present: {summary}"
    );
    assert!(
        projects
            .iter()
            .all(|p| !p.contains("alpha") && !p.contains("beta")),
        "Claude projects should be filtered out: {summary}"
    );
}

#[test]
fn no_index_rejects_non_claude_provider_filter() {
    let home = fixture_home_with_openclaw();
    let out = run(
        home.path(),
        &["sessions", "--provider", "openclaw", "--no-index", "--json"],
    );
    assert!(!out.status.success(), "stdout: {}", stdout_of(&out));
    let stderr = stderr_of(&out);
    assert!(stderr.contains("--no-index only scans Claude transcripts"));
    assert!(stderr.contains("remove --no-index"));
}

// --- skills subcommand ---
