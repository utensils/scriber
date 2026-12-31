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
fn prs_json_returns_linked_pr() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--prs", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0].get("pr_number").unwrap().as_i64(), Some(99));
}

#[test]
fn prs_provider_filter_returns_codex_extracted_links() {
    let home = fixture_home_with_codex();
    let out = run(
        home.path(),
        &["stats", "--prs", "--provider", "codex", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1, "expected one Codex PR, got {arr:?}");
    assert_eq!(arr[0]["provider"].as_str(), Some("codex"));
    assert_eq!(arr[0]["pr_number"].as_i64(), Some(38));
    assert_eq!(
        arr[0]["pr_url"].as_str(),
        Some("https://github.com/utensils/scriber/pull/38")
    );
}

#[test]
fn prs_provider_filter_returns_pi_extracted_links() {
    let home = fixture_home_with_pi();
    let out = run(
        home.path(),
        &["stats", "--prs", "--provider", "pi", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1, "expected one Pi PR, got {arr:?}");
    assert_eq!(arr[0]["provider"].as_str(), Some("pi"));
    assert_eq!(arr[0]["pr_number"].as_i64(), Some(40));
    assert_eq!(
        arr[0]["pr_url"].as_str(),
        Some("https://github.com/utensils/scriber/pull/40")
    );
}

#[test]
fn files_json_lists_modified_files() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--files", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(
        arr.iter()
            .any(|r| r.get("file_path").and_then(Value::as_str) == Some("src/a.rs"))
    );
    assert!(
        arr.iter()
            .all(|r| r.get("distinct_session_count").is_some())
    );
    assert!(arr.iter().all(|r| r.get("top_project").is_some()));
}

#[test]
fn files_path_filter_limits_results() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["stats", "--files", "--json", "--path", "src/a.rs"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["file_path"].as_str(), Some("src/a.rs"));
}

#[test]
fn turns_json_returns_percentile_stats() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--turns", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(!arr.is_empty());
    assert!(arr[0].get("p95_duration_ms").is_some());
}

// --- index command ---

#[test]
fn index_command_sync() {
    let home = fixture_home();
    let out = run(home.path(), &["sync"]);
    assert!(out.status.success());
    // Success line goes to stdout, progress goes to stderr.
    assert!(stdout_of(&out).contains("Updated"));
}

#[test]
fn index_command_force_rebuild() {
    let home = fixture_home();
    let out = run(home.path(), &["sync", "--rebuild"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(stdout_of(&out).contains("Indexed"));
}

#[test]
fn index_status_prune_and_vacuum_report_retention() {
    let home = fixture_home();
    let retained = write_session(
        &home.path().join(".claude/projects"),
        "-Users-test-Projects-alpha",
        "sess-prune",
        &[
            r#"{"type":"user","sessionId":"sess-prune","timestamp":"2026-04-11T10:00:00Z","message":{"content":"old retained session"}}"#,
        ],
    );

    let indexed = run(home.path(), &["sync"]);
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));
    fs::remove_file(&retained).unwrap();
    let synced = run(home.path(), &["sync"]);
    assert!(synced.status.success(), "stderr: {}", stderr_of(&synced));
    let retained_marked = run(home.path(), &["sync", "--status"]);
    assert!(
        retained_marked.status.success(),
        "stderr: {}",
        stderr_of(&retained_marked)
    );
    let status = stdout_of(&retained_marked);
    assert!(
        status.contains("Retained"),
        "retention status missing: {status}"
    );

    let db_path = home.path().join(".scriber/index.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE sessions SET archived_at = 1 WHERE session_id = 'sess-prune'",
        [],
    )
    .unwrap();

    let pruned = run(
        home.path(),
        &["sync", "--prune", "0", "--vacuum", "--status"],
    );
    assert!(pruned.status.success(), "stderr: {}", stderr_of(&pruned));
    let s = stdout_of(&pruned);
    assert!(
        s.contains("Pruned 1 retained sessions"),
        "prune line missing: {s}"
    );
    assert!(
        s.contains("Vacuumed index database"),
        "vacuum line missing: {s}"
    );
    assert!(s.contains("Total"), "status table missing: {s}");
}

// --- export ---

#[test]
fn export_markdown_by_project() {
    let home = fixture_home();
    let out = run(home.path(), &["export", "alpha"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    // Markdown transcript should include the user message content.
    assert!(s.contains("foo bug"), "got: {s}");
    assert!(
        s.contains("**Tool: Bash**"),
        "indexed Claude markdown should preserve tool-use blocks: {s}"
    );
}

#[test]
fn export_json_by_session_id() {
    let home = fixture_home();
    let out = run(home.path(), &["export", "sess-a1", "--format", "json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("expected JSON, got: {e}\nstdout: {}", stdout_of(&out)));
    // Export emits either an object or array depending on selector; both OK.
    assert!(v.is_object() || v.is_array());
}

#[test]
fn export_json_by_project_is_valid_array() {
    let home = fixture_home();
    let out = run(home.path(), &["export", "projects", "--format", "json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert!(v.is_array(), "expected JSON array, got: {v:?}");
}

#[test]
fn export_to_file() {
    let home = fixture_home();
    let out_path = home.path().join("out.md");
    let out = run(
        home.path(),
        &["export", "alpha", "--output", out_path.to_str().unwrap()],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let contents = fs::read_to_string(&out_path).expect("output file");
    assert!(contents.contains("foo bug"));
}

#[test]
fn export_missing_selector_does_not_truncate_output_file() {
    let home = fixture_home();
    let out_path = home.path().join("keep.md");
    fs::write(&out_path, "keep me").unwrap();

    let out = run(
        home.path(),
        &[
            "export",
            "this-session-does-not-exist",
            "--output",
            out_path.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success(), "expected missing selector to fail");
    assert_eq!(fs::read_to_string(&out_path).unwrap(), "keep me");
}

#[test]
fn export_falls_back_to_files_when_index_is_unreadable() {
    let home = fixture_home();
    let scriber_dir = home.path().join(".scriber");
    fs::create_dir_all(&scriber_dir).unwrap();
    fs::write(scriber_dir.join("index.db"), "not a sqlite database").unwrap();

    let out = run(home.path(), &["export", "alpha"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(stdout_of(&out).contains("foo bug"));
}

#[test]
fn export_project_exports_retained_index_rows_from_index() {
    let home = fixture_home();
    let retained = write_session(
        &home.path().join(".claude/projects"),
        "-Users-test-Projects-alpha",
        "sess-retained",
        &[
            r#"{"type":"user","sessionId":"sess-retained","timestamp":"2026-04-11T10:00:00Z","message":{"content":"deleted but retained"}}"#,
        ],
    );
    let indexed = run(home.path(), &["sync"]);
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));
    fs::remove_file(&retained).unwrap();
    let retained_marked = run(home.path(), &["sync"]);
    assert!(
        retained_marked.status.success(),
        "stderr: {}",
        stderr_of(&retained_marked)
    );

    let out = run(home.path(), &["export", "alpha"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(
        s.contains("foo bug"),
        "live matching session should export: {s}"
    );
    assert!(
        s.contains("deleted but retained"),
        "retained off-disk rows should export from compressed index messages: {s}"
    );
}

// --- color flag ---

#[test]
fn color_never_strips_ansi_even_on_tty_force() {
    let home = fixture_home();
    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env_remove("NO_COLOR")
        .args(["--color", "never", "stats"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!stdout_of(&out).contains('\x1b'));
}

#[test]
fn color_always_emits_ansi_even_when_piped() {
    let home = fixture_home();
    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env_remove("NO_COLOR")
        .args(["--color", "always", "stats"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(stdout_of(&out).contains('\x1b'));
}

// --- --no-index fallbacks (exercises the file-scan path in each command) ---

#[test]
fn tools_no_index_matches_indexed() {
    let home = fixture_home();
    let indexed = run(home.path(), &["stats", "--tools", "--json"]);
    let scanned = run(home.path(), &["stats", "--tools", "--json", "--no-index"]);
    assert_eq!(
        json_of(&indexed).as_array().unwrap().len(),
        json_of(&scanned).as_array().unwrap().len()
    );
}

#[test]
fn tools_per_session_no_index() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["stats", "--tools", "--per-session", "--json", "--no-index"],
    );
    assert!(out.status.success());
    assert!(!json_of(&out).as_array().unwrap().is_empty());
}

#[test]
fn tools_per_session_no_index_sorts_missing_dates_last() {
    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-delta",
        "sess-d1",
        &[
            r#"{"type":"assistant","sessionId":"sess-d1","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"tool_use","name":"Read","id":"t9","input":{}},{"type":"text","text":"ok"}]}}"#,
        ],
    );

    let indexed = run(
        home.path(),
        &["stats", "--tools", "--per-session", "--json"],
    );
    let scanned = run(
        home.path(),
        &["stats", "--tools", "--per-session", "--json", "--no-index"],
    );
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));
    assert!(scanned.status.success(), "stderr: {}", stderr_of(&scanned));

    let indexed_rows = json_of(&indexed).as_array().unwrap().clone();
    let scanned_rows = json_of(&scanned).as_array().unwrap().clone();
    assert_eq!(
        indexed_rows
            .iter()
            .map(|r| r["session_id"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        scanned_rows
            .iter()
            .map(|r| r["session_id"].as_str().unwrap_or_default())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        scanned_rows.last().and_then(|r| r["session_id"].as_str()),
        Some("sess-d1")
    );
}

#[test]
fn cost_per_session_no_index() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["cost", "--by", "session", "--json", "--no-index"],
    );
    assert!(out.status.success());
    assert!(!json_of(&out).as_array().unwrap().is_empty());
}

#[test]
fn summary_no_index_matches_indexed() {
    let home = fixture_home();
    let indexed = run(home.path(), &["stats", "--json"]);
    let scanned = run(home.path(), &["stats", "--json", "--no-index"]);
    let a = json_of(&indexed);
    let b = json_of(&scanned);
    assert_eq!(a["total_sessions"], b["total_sessions"]);
    assert_eq!(a["total_input_tokens"], b["total_input_tokens"]);
    assert_eq!(a["pr_count"], b["pr_count"]);
}

#[test]
fn search_no_index_file_scan() {
    let home = fixture_home();
    let out = run(home.path(), &["search", "--no-index", "foo"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).contains("foo"));
}

#[test]
fn tools_text_output_has_table() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--tools"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).contains("Bash"));
}

#[test]
fn models_text_output_has_total() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--by", "model"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).contains("TOTAL"));
}

// --- empty-index edge cases ---

#[test]
fn sessions_on_empty_home_returns_empty_array() {
    let empty = TempDir::new().unwrap();
    // No .claude/projects dir at all.
    let out = run(empty.path(), &["sessions", "--json"]);
    assert!(out.status.success());
    assert_eq!(json_of(&out).as_array().unwrap().len(), 0);
}

#[test]
fn prs_on_home_without_pr_links_is_empty() {
    let tmp = TempDir::new().unwrap();
    // Session with no pr-link.
    write_session(
        &tmp.path().join(".claude").join("projects"),
        "-p",
        "s",
        &[
            r#"{"type":"user","sessionId":"s","timestamp":"2026-04-10T10:00:00Z","message":{"content":"x"}}"#,
        ],
    );
    let out = run(tmp.path(), &["stats", "--prs", "--json"]);
    assert!(out.status.success());
    assert_eq!(json_of(&out).as_array().unwrap().len(), 0);
}

// --- completions (hit every supported shell) ---

#[test]
fn completions_bash() {
    let out = Command::new(BIN)
        .args(["completions", "bash"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!out.stdout.is_empty());
}

#[test]
fn completions_fish() {
    let out = Command::new(BIN)
        .args(["completions", "fish"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!out.stdout.is_empty());
}

#[test]
fn prs_dedupes_by_pr_url() {
    // Two sessions reference the same PR URL; `prs` should emit one row, not two.
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a",
        &[
            r#"{"type":"user","sessionId":"sess-a","timestamp":"2026-04-10T10:00:00Z","message":{"content":"open pr"}}"#,
            r#"{"type":"pr-link","prNumber":42,"prUrl":"https://github.com/org/alpha/pull/42","prRepository":"org/alpha","timestamp":"2026-04-10T10:01:00Z","sessionId":"sess-a"}"#,
        ],
    );
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-b",
        &[
            r#"{"type":"user","sessionId":"sess-b","timestamp":"2026-04-10T11:00:00Z","message":{"content":"checked pr"}}"#,
            r#"{"type":"pr-link","prNumber":42,"prUrl":"https://github.com/org/alpha/pull/42","prRepository":"org/alpha","timestamp":"2026-04-10T11:05:00Z","sessionId":"sess-b"}"#,
        ],
    );
    let out = run(tmp.path(), &["stats", "--prs", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1, "PRs should dedupe by pr_url; got: {arr:?}");
    assert_eq!(arr[0]["pr_number"].as_i64(), Some(42));
}

#[test]
fn files_text_column_header_is_modifications() {
    // Files should report both edit events and distinct sessions now.
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--files", "--limit", "5"]);
    assert!(out.status.success());
    let s = stdout_of(&out);
    assert!(
        s.contains("Modifications"),
        "expected header 'Modifications'; got:\n{s}"
    );
    assert!(
        s.contains("Sessions"),
        "expected header 'Sessions'; got:\n{s}"
    );
}

#[test]
fn session_json_returns_drilldown_fields() {
    let home = fixture_home();
    let out = run(home.path(), &["show", "sess-a1", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    for field in [
        "project",
        "file_path",
        "cost_usd",
        "models",
        "tools",
        "files_modified",
        "pr_links",
        "stop_reasons",
        "attachments",
        "permission_changes",
    ] {
        assert!(v.get(field).is_some(), "missing {field}");
    }
}

#[test]
fn session_no_index_matches_indexed_core_fields() {
    let home = fixture_home();
    let indexed = run(home.path(), &["show", "sess-a1", "--json"]);
    let scanned = run(home.path(), &["show", "sess-a1", "--json", "--no-index"]);
    let a = json_of(&indexed);
    let b = json_of(&scanned);
    assert_eq!(a["session_id"], b["session_id"]);
    assert_eq!(a["message_count"], b["message_count"]);
    assert_eq!(a["files_modified"], b["files_modified"]);
    // Mixed-model sessions must collapse to `"mixed"` in both paths.
    assert_eq!(a["model"].as_str(), Some("mixed"));
    assert_eq!(b["model"].as_str(), Some("mixed"));
}

#[test]
fn session_uuid_like_selector_does_not_fallback_to_project_matching() {
    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-e1a2f4-app",
        "sess-c1",
        &[
            r#"{"type":"user","sessionId":"sess-c1","timestamp":"2026-04-18T10:00:00Z","message":{"content":"hi"}}"#,
        ],
    );

    let out = run(home.path(), &["show", "e1a2f4", "--json"]);
    assert!(!out.status.success());
    assert!(
        stderr_of(&out).contains("no sessions found matching"),
        "stderr: {}",
        stderr_of(&out)
    );
}

#[test]
fn scriber_dir_resyncs_when_sessions_root_changes() {
    // Codex review P1: a SCRIBER_DIR shared across different $HOME values must
    // not serve stale rows from a previous HOME for the staleness window.
    // home_a has 2 sessions; home_b has 1 — a stale-cache bug would make the
    // second run return 2 instead of 1.
    let state = tempfile::tempdir().expect("state tempdir");
    let home_a = fixture_home();

    let home_b = TempDir::new().unwrap();
    let projects_b = home_b.path().join(".claude").join("projects");
    write_session(
        &projects_b,
        "-Users-test-Projects-gamma",
        "sess-g1",
        &[
            r#"{"type":"user","sessionId":"sess-g1","timestamp":"2026-04-15T09:00:00Z","message":{"content":"hi from home b"}}"#,
        ],
    );

    let run_with = |home: &Path| -> Vec<Value> {
        let out = Command::new(BIN)
            .env("HOME", home)
            .env("NO_COLOR", "1")
            .env("SCRIBER_DIR", state.path())
            .args(["sessions", "--json"])
            .output()
            .expect("spawn scriber");
        assert!(out.status.success(), "stderr: {}", stderr_of(&out));
        json_of(&out).as_array().unwrap().clone()
    };

    let rows_a = run_with(home_a.path());
    assert_eq!(rows_a.len(), 2, "home_a should have two sessions");

    let rows_b = run_with(home_b.path());
    // The index is additive: home_a's sessions are retained (soft-deleted, not
    // purged) when its files vanish from this root. The root change must still
    // trigger a re-sync that indexes home_b — a stale-cache bug would return
    // only home_a's two sessions, with gamma absent.
    assert!(
        rows_b
            .iter()
            .any(|r| r["project"].as_str().unwrap_or("").contains("gamma")),
        "sharing SCRIBER_DIR across HOMEs must trigger a re-sync that indexes home_b; got {rows_b:?}"
    );
}

#[test]
fn scriber_dir_env_override_creates_index_under_custom_path() {
    // Confirms that `SCRIBER_DIR=...` redirects index.db away from
    // `~/.scriber/`. Documented in guide/installation.md and reference/environment.md.
    let home = fixture_home();
    let state = tempfile::tempdir().expect("state tempdir");
    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("SCRIBER_DIR", state.path())
        .args(["stats", "--json"])
        .output()
        .expect("spawn scriber");
    assert!(out.status.success(), "scriber failed: {}", stderr_of(&out));
    // Index lives under the overridden dir, not under $HOME/.scriber.
    assert!(
        state.path().join("index.db").is_file(),
        "index.db should exist under SCRIBER_DIR; got: {:?}",
        std::fs::read_dir(state.path())
            .map(|it| it.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
            .unwrap_or_default()
    );
    assert!(
        !home.path().join(".scriber").exists(),
        "$HOME/.scriber should NOT be created when SCRIBER_DIR is set"
    );
}

#[test]
fn update_help_mentions_supported_install_sources() {
    // The long help is the public contract for how users discover what the
    // update command does with non-managed installs. Keep the recipes findable.
    let out = Command::new(BIN)
        .args(["update", "--help"])
        .output()
        .expect("spawn scriber");
    assert!(
        out.status.success(),
        "update --help failed: {}",
        stderr_of(&out)
    );
    let help = stdout_of(&out);
    assert!(help.contains("--check"));
    assert!(help.contains("--force"));
    assert!(help.contains("--version"));
    assert!(help.contains("Nix"));
    assert!(help.contains("cargo"));
    assert!(help.contains("Homebrew"));
    assert!(help.contains("pacman"));
}

#[test]
fn update_fails_gracefully_without_curl() {
    // `update` shells out to curl for network I/O. When curl is missing the
    // command should exit non-zero with a clear "curl is required" message —
    // not panic, not emit a confusing rusage error. We point PATH at an
    // empty temp dir to guarantee curl isn't resolvable without blanking
    // PATH (which on some platforms falls back to system directories).
    let empty = TempDir::new().unwrap();
    let out = Command::new(BIN)
        .env("HOME", TempDir::new().unwrap().path())
        .env("NO_COLOR", "1")
        .env("PATH", empty.path())
        .args(["update", "--check"])
        .output()
        .expect("spawn scriber");
    assert!(!out.status.success());
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("not found in PATH"),
        "expected curl-missing message, got: {stderr}"
    );
}

// --- copilot providers (unified index) ---
