//! Regression tests for CLI layout, time-basis consistency, piping contract,
//! and empty-state accuracy.

use std::fs;
use std::process::{Command, Output};

use chrono::{Duration, Utc};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_scriber");

fn run_isolated(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env("HOME", home)
        .env("SCRIBER_DIR", home.join(".scriber"))
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .env_remove("OPENCLAW_TRAJECTORY_DIR")
        .env_remove("SCRIBER_COPILOT_DIR")
        .env_remove("SCRIBER_VSCODE_USER_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("run scriber")
}

#[test]
fn dashboard_today_never_exceeds_last_7d_for_long_running_session() {
    let home = TempDir::new().unwrap();
    let proj_dir = home
        .path()
        .join(".claude")
        .join("projects")
        .join("-Users-test-Projects-acme-app");
    fs::create_dir_all(&proj_dir).unwrap();

    let started = (Utc::now() - Duration::days(10)).to_rfc3339();
    let active_now = Utc::now().to_rfc3339();
    let lines = [
        format!(
            r#"{{"type":"user","sessionId":"long-sess-1","timestamp":"{started}","message":{{"content":"start work"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"long-sess-1","timestamp":"{active_now}","message":{{"model":"claude-opus-5-6","stop_reason":"end_turn","usage":{{"input_tokens":10000,"output_tokens":5000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"content":[{{"type":"text","text":"done"}}]}}}}"#
        ),
    ];
    fs::write(proj_dir.join("long-sess-1.jsonl"), lines.join("\n")).unwrap();

    let out = run_isolated(home.path(), &[]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.contains("1 session (1 today · 1 last 7d)"),
        "dashboard headline must use singular '1 session' and include long-running session in last 7d:\n{s}"
    );
    assert!(
        !s.contains("($0.00 last 7d)"),
        "dashboard 7d cost must match today's active session:\n{s}"
    );
}

#[test]
fn piped_output_has_no_rules_no_ellipsis_and_stderr_empty_state() {
    let home = TempDir::new().unwrap();
    let proj_dir = home
        .path()
        .join(".claude")
        .join("projects")
        .join("-Users-test-Projects-acme-very-long-repository-name");
    fs::create_dir_all(&proj_dir).unwrap();

    let now = Utc::now().to_rfc3339();
    let line = format!(
        r#"{{"type":"assistant","sessionId":"pipe-sess-1","timestamp":"{now}","message":{{"model":"claude-opus-5-6","stop_reason":"end_turn","usage":{{"input_tokens":1000,"output_tokens":500,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"content":[{{"type":"text","text":"hello"}}]}}}}"#
    );
    fs::write(proj_dir.join("pipe-sess-1.jsonl"), line).unwrap();

    // Piped `sessions`: no `─` rule, no `…`, ISO date, clean 2 lines (header + 1 row).
    let sess = run_isolated(home.path(), &["sessions", "-l", "5"]);
    assert!(sess.status.success());
    let sess_out = String::from_utf8_lossy(&sess.stdout);
    assert!(
        !sess_out.contains('─'),
        "piped sessions leaked rule:\n{sess_out}"
    );
    assert!(
        !sess_out.contains('…'),
        "piped sessions truncated:\n{sess_out}"
    );
    assert_eq!(
        sess_out.lines().count(),
        2,
        "expected header + 1 row:\n{sess_out}"
    );

    // Piped `stats`: no `─` rule anywhere on stdout.
    let stats = run_isolated(home.path(), &["stats"]);
    assert!(stats.status.success());
    let stats_out = String::from_utf8_lossy(&stats.stdout);
    assert!(
        !stats_out.contains('─'),
        "piped stats leaked rule:\n{stats_out}"
    );

    // Piped empty filter result: 0 lines on stdout, helpful message on stderr.
    let empty = run_isolated(home.path(), &["sessions", "--project", "nope-xyz"]);
    assert!(empty.status.success());
    assert!(
        empty.stdout.is_empty(),
        "piped empty filter should write 0 lines to stdout, got:\n{}",
        String::from_utf8_lossy(&empty.stdout)
    );
    let empty_err = String::from_utf8_lossy(&empty.stderr);
    assert!(
        empty_err.contains("--project"),
        "expected filter hint on stderr:\n{empty_err}"
    );

    // Populated index with no file modifications must NOT claim index is empty.
    let files = run_isolated(home.path(), &["stats", "--files"]);
    assert!(files.status.success());
    let files_err = String::from_utf8_lossy(&files.stderr);
    assert!(
        files_err.contains("recorded in indexed sessions"),
        "expected populated-index empty message:\n{files_err}"
    );
    assert!(
        !files_err.contains("Checked default transcript directories"),
        "should not claim index is empty when sessions exist:\n{files_err}"
    );
}
