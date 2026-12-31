#![allow(dead_code, unused_imports)]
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

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_scriber");

pub(super) fn write_session(
    projects: &Path,
    encoded_project: &str,
    session: &str,
    lines: &[&str],
) -> PathBuf {
    let path = projects
        .join(encoded_project)
        .join(format!("{session}.jsonl"));
    write_jsonl(&path, lines)
}

pub(super) fn write_jsonl(path: &Path, lines: &[&str]) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
    f.flush().unwrap();
    path.to_path_buf()
}

/// Build a tempdir set up as a fake `$HOME` with `.claude/projects/...`
/// sessions ready to be indexed by the binary.
pub(super) fn fixture_home() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join(".claude").join("projects");

    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a1",
        &[
            r#"{"type":"user","sessionId":"sess-a1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"find the foo bug"}}"#,
            r#"{"type":"assistant","sessionId":"sess-a1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":1000,"output_tokens":500,"cache_creation_input_tokens":200,"cache_read_input_tokens":5000},"content":[{"type":"tool_use","name":"Bash","id":"t1","input":{}},{"type":"text","text":"fixed"}]}}"#,
            r#"{"type":"assistant","sessionId":"sess-a1","timestamp":"2026-04-10T10:01:15Z","message":{"model":"claude-sonnet-4-6","stop_reason":"tool_use","usage":{"input_tokens":300,"output_tokens":120,"cache_creation_input_tokens":0,"cache_read_input_tokens":200},"content":[{"type":"thinking","text":"checking follow-up"},{"type":"tool_use","name":"Edit","id":"t1b","input":{}},{"type":"text","text":"follow up on foo"}]}}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":5000,"timestamp":"2026-04-10T10:01:30Z","sessionId":"sess-a1"}"#,
            r#"{"type":"file-history-snapshot","snapshot":{"messageId":"m1","trackedFileBackups":{"src/a.rs":{"backupFileName":"x","version":1}},"timestamp":"2026-04-10T10:01:00Z"}}"#,
            r#"{"type":"pr-link","prNumber":99,"prUrl":"https://github.com/org/alpha/pull/99","prRepository":"org/alpha","timestamp":"2026-04-10T10:02:00Z","sessionId":"sess-a1"}"#,
            r#"{"type":"attachment","filename":"bug.png","mimeType":"image/png","timestamp":"2026-04-10T10:02:10Z","sessionId":"sess-a1"}"#,
            r#"{"type":"permission-mode","mode":"bypassPermissions","timestamp":"2026-04-10T10:02:20Z","sessionId":"sess-a1"}"#,
        ],
    );

    write_session(
        &projects,
        "-Users-test-Projects-beta",
        "sess-b1",
        &[
            r#"{"type":"user","sessionId":"sess-b1","timestamp":"2026-04-12T12:00:00Z","message":{"content":"refactor the thing"}}"#,
            r#"{"type":"assistant","sessionId":"sess-b1","timestamp":"2026-04-12T12:00:10Z","message":{"model":"claude-sonnet-4-6","stop_reason":"end_turn","usage":{"input_tokens":200,"output_tokens":80,"cache_creation_input_tokens":0,"cache_read_input_tokens":100},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"text","text":"done"}]}}"#,
        ],
    );

    tmp
}

pub(super) fn fixture_home_with_claude_local_models() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join(".claude").join("projects");

    write_session(
        &projects,
        "-Users-test-Projects-local",
        "sess-local-qwen",
        &[
            r#"{"type":"user","sessionId":"sess-local-qwen","timestamp":"2026-04-10T10:00:00Z","message":{"content":"use local qwen"}}"#,
            r#"{"type":"assistant","sessionId":"sess-local-qwen","timestamp":"2026-04-10T10:01:00Z","message":{"model":"qwen3.6-35b-a3b-ud-mlx","usage":{"input_tokens":1000000,"output_tokens":1000000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"local qwen"}]}}"#,
        ],
    );

    write_session(
        &projects,
        "-Users-test-Projects-local",
        "sess-local-ollama",
        &[
            r#"{"type":"user","sessionId":"sess-local-ollama","timestamp":"2026-04-10T11:00:00Z","message":{"content":"use local gemma"}}"#,
            r#"{"type":"assistant","sessionId":"sess-local-ollama","timestamp":"2026-04-10T11:01:00Z","message":{"model":"ollama/gemma4:31b","usage":{"input_tokens":1000000,"output_tokens":1000000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"local gemma"}]}}"#,
        ],
    );

    tmp
}

pub(super) fn run(home: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    for key in [
        "SCRIBER_DIR",
        "SCRIBER_CONFIG",
        "SCRIBER_COPILOT_DIR",
        "SCRIBER_VSCODE_USER_DIR",
        "CLAUDEX_DIR",
        "CLAUDEX_CONFIG",
        "CLAUDEX_COPILOT_DIR",
        "CLAUDEX_VSCODE_USER_DIR",
        "OPENCLAW_STATE_DIR",
        "OPENCLAW_TRAJECTORY_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "PI_CODING_AGENT_DIR",
        "PI_CONFIG_DIR",
        "OMP_PROFILE",
        "PI_PROFILE",
        "SCRIBER_ANTIGRAVITY_DIR",
        "SCRIBER_CURSOR_DIR",
        "GOOSE_PATH_ROOT",
        "SCRIBER_ZED_DIR",
        "SCRIBER_DROID_DIR",
        "SCRIBER_KIRO_DIR",
        "VIBE_HOME",
        "SCRIBER_OPENHANDS_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("HOME", home)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .expect("spawn scriber")
}

pub(super) fn stdout_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(super) fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub(super) fn json_of(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "expected JSON stdout, got error {e}\nstdout: {}\nstderr: {}",
            stdout_of(out),
            stderr_of(out),
        )
    })
}

// --- codex provider (unified index) ---

pub(super) fn fixture_home_with_codex() -> TempDir {
    let tmp = fixture_home();
    let codex = tmp.path().join(".codex");
    let active = codex.join("sessions").join("2026").join("05").join("05");
    fs::create_dir_all(&active).unwrap();
    let mut f = fs::File::create(active.join("rollout-2026-05-05T00-00-00-codex-a.jsonl")).unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:00:00Z","type":"session_meta","payload":{{"id":"codex-a","cwd":"/Users/test/codexproj","originator":"codex_cli_rs","cli_version":"0.99.0","source":"cli"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:00:30Z","type":"turn_context","payload":{{"cwd":"/Users/test/codexproj","model":"gpt-5-codex"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:01:00Z","type":"response_item","payload":{{"type":"user_message","message":"hello from codex"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:01:30Z","type":"response_item","payload":{{"type":"agent_message","message":"codex says hello back"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:03:00Z","type":"response_item","payload":{{"type":"function_call","name":"shell","arguments":"{{}}","call_id":"c"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:03:30Z","type":"event_msg","payload":{{"type":"exec_command_end","command":"gh pr create --fill","stdout":"https://github.com/utensils/scriber/pull/38\n"}}}}"#
    )
    .unwrap();
    // Cumulative token counts: only the LAST must be used (1,000,000 input of
    // which 200,000 cached, 500,000 output) → gpt-5 pricing.
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:02:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5,"total_tokens":15}}}}}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-05-05T00:04:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000000,"cached_input_tokens":200000,"output_tokens":500000,"total_tokens":1500000}}}}}}}}"#
    )
    .unwrap();
    f.flush().unwrap();

    let archived = codex.join("archived_sessions");
    fs::create_dir_all(&archived).unwrap();
    let mut f =
        fs::File::create(archived.join("rollout-2026-01-01T00-00-00-codex-b.jsonl")).unwrap();
    writeln!(
        f,
        r#"{{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{{"id":"codex-b","cwd":"/Users/test/archive","cli_version":"0.98.0"}}}}"#
    )
    .unwrap();
    f.flush().unwrap();

    tmp
}

pub(super) fn fixture_home_with_pi() -> TempDir {
    let tmp = fixture_home();
    let dir = tmp
        .path()
        .join(".pi")
        .join("agent")
        .join("sessions")
        .join("--Users-test-Projects-piapp--");
    fs::create_dir_all(&dir).unwrap();
    let mut f = fs::File::create(dir.join("2026-05-13T22-05-15-161Z_sess-pi.jsonl")).unwrap();
    writeln!(
        f,
        r#"{{"type":"session","version":3,"id":"sess-pi","timestamp":"2026-05-13T22:05:15Z","cwd":"/Users/test/Projects/piapp"}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"u1","timestamp":"2026-05-13T22:05:35Z","message":{{"role":"user","content":[{{"type":"text","text":"do the pithing"}}]}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"a1","timestamp":"2026-05-13T22:05:52Z","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"c1","name":"bash","arguments":{{"command":"gh pr create --fill"}}}},{{"type":"text","text":"on it"}}],"provider":"anthropic","model":"claude-3-opus","usage":{{"input":100,"output":50,"cacheRead":10,"cacheWrite":5,"cost":{{"total":0.75}}}},"stopReason":"toolUse"}}}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","id":"t1","timestamp":"2026-05-13T22:06:00Z","message":{{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{{"type":"text","text":"https://github.com/utensils/scriber/pull/40"}}],"isError":false}}}}"#
    )
    .unwrap();
    f.flush().unwrap();
    tmp
}
