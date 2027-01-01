//! End-to-end tests: invoke the compiled `scriber` binary as a subprocess
//! against a fixture `$HOME` so every `commands::*::run` path is exercised.
//!
//! `cargo llvm-cov` instruments subprocesses, so these contribute to coverage
//! on the command modules. Tests deliberately set `HOME`, `NO_COLOR`, and
//! `SCRIBER_NO_INDEX_DEFAULT` to keep output stable and avoid drawing spinners.

use std::process::Command;

use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

use super::common::*;

#[test]
fn parse_error_shows_scoped_usage_and_help_hint() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--by", "model", "--since"]);
    assert_eq!(out.status.code(), Some(2), "usage errors exit 2");
    let err = stderr_of(&out);
    assert!(err.contains("a value is required"), "keeps clap's message");
    assert!(
        err.contains("Usage: scriber cost"),
        "shows scoped usage:\n{err}"
    );
    assert!(
        err.contains("--since/--until: YYYY-MM-DD, RFC3339"),
        "shows accepted date formats:\n{err}"
    );
    assert!(
        err.contains("scriber cost --by model --since 30d"),
        "shows command examples:\n{err}"
    );
    assert!(
        err.contains("try 'scriber cost --help'"),
        "scoped help hint:\n{err}"
    );
}

#[test]
fn invalid_since_value_shows_formats_and_examples() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--by", "model", "--since", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("invalid date/time 'nope'"));
    assert!(err.contains("Usage: scriber cost"));
    assert!(err.contains("--since/--until: YYYY-MM-DD, RFC3339"));
    assert!(err.contains("scriber cost --by model --since 30d"));
}

#[test]
fn nested_parse_error_scopes_usage_to_subsubcommand() {
    let home = fixture_home();
    let out = run(home.path(), &["skills", "generate", "--nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(
        err.contains("Usage: scriber skills generate"),
        "scopes to nested command:\n{err}"
    );
    assert!(
        err.contains("scriber skills --dir ./scriber-skills"),
        "shows nested command examples:\n{err}"
    );
    assert!(err.contains("try 'scriber skills generate --help'"));
}

#[test]
fn invalid_skills_target_shows_target_examples() {
    let home = fixture_home();
    let out = run(home.path(), &["skills", "--target", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("invalid value 'nope'"));
    assert!(err.contains("Accepted targets:"));
    assert!(err.contains("claude-code, agents, codex, antigravity (alias: gemini)"));
}

#[test]
fn skills_parent_parse_error_shows_examples() {
    let home = fixture_home();
    let out = run(home.path(), &["skills", "--target", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("Usage: scriber skills"));
    assert!(err.contains("scriber skills --global"));
    assert!(err.contains("scriber skills --dry-run"));
}

#[test]
fn invalid_export_format_is_usage_error_with_examples() {
    let home = fixture_home();
    let out = run(home.path(), &["export", "--format", "xml", "abc12345"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("invalid value 'xml'"));
    assert!(err.contains("possible values: markdown, json"));
    assert!(err.contains("Usage: scriber export"));
    assert!(err.contains("scriber export scriber --json --output session.json"));
}

#[test]
fn invalid_search_role_is_usage_error() {
    let home = fixture_home();
    let out = run(home.path(), &["search", "foo", "--role", "system"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("invalid value 'system'"));
    assert!(err.contains("possible values: user, assistant"));
    assert!(err.contains("Usage: scriber search"));
}

#[test]
fn invalid_completions_shell_is_usage_error_with_examples() {
    let home = fixture_home();
    let out = run(home.path(), &["completions", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("invalid value 'nope'"));
    assert!(err.contains("bash, zsh, fish, elvish, powershell"));
    assert!(err.contains("Usage: scriber completions"));
    assert!(err.contains("source <(scriber completions zsh)"));
}

#[test]
fn unknown_subcommand_falls_back_to_top_level_usage() {
    let home = fixture_home();
    let out = run(home.path(), &["frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(err.contains("Usage: scriber"), "top-level usage:\n{err}");
    assert!(err.contains("try 'scriber --help'"));
}

#[test]
fn help_flag_still_exits_zero_on_stdout() {
    let home = fixture_home();
    let out = run(home.path(), &["--help"]);
    assert!(out.status.success(), "--help exits 0");
    assert!(stdout_of(&out).contains("Usage: scriber"));
    assert!(
        stderr_of(&out).is_empty(),
        "help goes to stdout, not stderr"
    );
}

#[test]
fn representative_help_outputs_include_examples() {
    let home = fixture_home();
    for (args, expected) in [
        (
            &["cost", "--help"][..],
            "scriber cost --by model --since 30d",
        ),
        (&["projects", "--help"][..], "scriber projects --worktrees"),
        (
            &["stats", "--help"][..],
            "scriber stats --tools --canonical --since 2w",
        ),
        (
            &["sync", "--help"][..],
            "scriber sync --status --deep --json",
        ),
        (
            &["search", "--help"][..],
            "scriber search \"panic\" --since 7d",
        ),
        (
            &["export", "--help"][..],
            "scriber export scriber --json --output session.json",
        ),
        (
            &["watch", "--help"][..],
            "scriber watch --follow /tmp/my-claude.log",
        ),
        (
            &["skills", "generate", "--help"][..],
            "scriber skills --dir ./scriber-skills",
        ),
        (&["skills", "--help"][..], "scriber skills --global"),
    ] {
        let out = run(home.path(), args);
        assert!(out.status.success(), "stderr: {}", stderr_of(&out));
        let help = stdout_of(&out);
        assert!(
            help.contains("Examples:"),
            "help should include an examples section:\n{help}"
        );
        assert!(
            help.contains(expected),
            "help should include {expected:?}:\n{help}"
        );
    }
}

// --- tools ---

#[test]
fn tools_aggregate_json() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--tools", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(
        arr.iter()
            .any(|r| r.get("tool").and_then(Value::as_str) == Some("Bash"))
    );
}

#[test]
fn tools_per_session_json() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["stats", "--tools", "--per-session", "--json"],
    );
    assert!(out.status.success());
    assert!(!json_of(&out).as_array().unwrap().is_empty());
}

// --- search ---

#[test]
fn search_finds_matches() {
    let home = fixture_home();
    let out = run(home.path(), &["search", "foo"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).contains("foo"));
}

#[test]
fn search_no_matches_is_quiet() {
    let home = fixture_home();
    let out = run(home.path(), &["search", "this-string-does-not-exist-xyz"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).trim().is_empty());
    assert!(stderr_of(&out).contains("No matches"));
}

#[test]
fn search_case_sensitive_falls_back_to_file_scan() {
    // FTS is case-insensitive; --case-sensitive should still work via the
    // file-scan path.
    let home = fixture_home();
    let out = run(home.path(), &["search", "--case-sensitive", "foo"]);
    assert!(out.status.success());
}

#[test]
fn search_json_returns_structured_hits() {
    let home = fixture_home();
    let out = run(home.path(), &["search", "foo", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(!arr.is_empty());
    assert!(arr[0].get("message_timestamp").is_some());
    assert!(arr[0].get("snippet").is_some());
}

#[test]
fn search_pr_facet_refreshes_stale_codex_pr_derivation() {
    let home = fixture_home_with_codex();
    let indexed = run(home.path(), &["sync"]);
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));

    let db = home.path().join(".scriber/index.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM pr_links WHERE pr_url = 'https://github.com/utensils/scriber/pull/38'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('pr_link_derivation_revision:codex', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let out = run(
        home.path(),
        &[
            "search",
            "hello",
            "--provider",
            "codex",
            "--pr",
            "38",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(
        arr.iter()
            .any(|h| h["session_id"].as_str() == Some("codex-a")),
        "expected stale PR links to be backfilled before search: {arr:?}"
    );
}

#[test]
fn timeline_refreshes_stale_codex_pr_derivation() {
    let home = fixture_home_with_codex();
    let indexed = run(home.path(), &["sync"]);
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));

    let db = home.path().join(".scriber/index.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM pr_links WHERE pr_url = 'https://github.com/utensils/scriber/pull/38'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('pr_link_derivation_revision:codex', '0')",
        [],
    )
    .unwrap();
    drop(conn);

    let out = run(
        home.path(),
        &["stats", "--timeline", "--provider", "codex", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(
        arr.iter().any(|row| row["pr_count"].as_i64() == Some(1)),
        "expected stale PR links to be backfilled before timeline: {arr:?}"
    );
}

#[test]
fn subagent_transcripts_are_indexed_and_scanned() {
    let home = TempDir::new().unwrap();
    let projects = home.path().join(".claude/projects");
    let encoded = "-Users-test-Projects-agents";
    write_session(
        &projects,
        encoded,
        "parent-1",
        &[
            r#"{"type":"user","sessionId":"parent-1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"delegate"}}"#,
            r#"{"type":"assistant","sessionId":"parent-1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":10},"content":[{"type":"text","text":"delegated"}]}}"#,
        ],
    );
    write_jsonl(
        &projects
            .join(encoded)
            .join("parent-1/subagents/workflows/run-1/agent-child.jsonl"),
        &[
            r#"{"type":"user","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:02:00Z","message":{"content":"subagent"}}"#,
            r#"{"type":"assistant","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:03:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":900,"output_tokens":90},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"text","text":"Authenticated the dev app"}]}}"#,
        ],
    );
    write_jsonl(
        &projects
            .join(encoded)
            .join("parent-1/subagents/workflows/run-1/journal.jsonl"),
        &[r#"{"type":"started","agentId":"child-1"}"#],
    );

    let indexed = run(
        home.path(),
        &["search", "Authenticated the dev app", "--json"],
    );
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));
    let indexed_hits = json_of(&indexed).as_array().unwrap().clone();
    assert_eq!(indexed_hits.len(), 1);
    assert_eq!(indexed_hits[0]["session_id"].as_str(), Some("child-1"));

    let scanned = run(
        home.path(),
        &[
            "search",
            "Authenticated the dev app",
            "--json",
            "--no-index",
        ],
    );
    assert!(scanned.status.success(), "stderr: {}", stderr_of(&scanned));
    assert_eq!(json_of(&scanned).as_array().unwrap().len(), 1);

    let cost = run(home.path(), &["cost", "--by", "session", "--json"]);
    assert!(cost.status.success(), "stderr: {}", stderr_of(&cost));
    let rows = json_of(&cost).as_array().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session_id"].as_str(), Some("parent-1"));
    assert_eq!(rows[0]["input_tokens"].as_u64(), Some(1000));

    // The `session` drill-down must roll the subagent up on BOTH paths. The
    // indexed path reads `parent_session_id`; the `--no-index` path discovers
    // and merges the child transcript directly. Their output must match.
    let detail_indexed = run(home.path(), &["show", "parent-1", "--json"]);
    assert!(
        detail_indexed.status.success(),
        "stderr: {}",
        stderr_of(&detail_indexed)
    );
    let detail_scanned = run(home.path(), &["show", "parent-1", "--json", "--no-index"]);
    assert!(
        detail_scanned.status.success(),
        "stderr: {}",
        stderr_of(&detail_scanned)
    );
    let di = json_of(&detail_indexed);
    let ds = json_of(&detail_scanned);
    for v in [&di, &ds] {
        assert_eq!(v["subagent_files"].as_array().unwrap().len(), 1);
        assert!(
            v["subagent_files"][0]
                .as_str()
                .unwrap()
                .ends_with("agent-child.jsonl")
        );
        // Parent (100) + child (900) input tokens rolled up.
        assert_eq!(v["input_tokens"].as_u64(), Some(1000));
        assert_eq!(v["output_tokens"].as_u64(), Some(100));
        // Both models appear in the per-model breakdown.
        assert_eq!(v["models"].as_array().unwrap().len(), 2);
    }
    assert_eq!(di["cost_usd"], ds["cost_usd"]);
    assert_eq!(di["total_tokens"], ds["total_tokens"]);
}

#[test]
fn search_json_snippet_preserves_highlight_markers() {
    // Both indexed and file-scan JSON paths wrap matches in `[[…]]` so
    // downstream consumers can reproduce highlighting deterministically.
    let home = fixture_home();

    let indexed = run(home.path(), &["search", "foo", "--json"]);
    assert!(indexed.status.success(), "stderr: {}", stderr_of(&indexed));
    let arr = json_of(&indexed).as_array().unwrap().clone();
    assert!(
        arr.iter()
            .any(|h| h["snippet"].as_str().unwrap_or_default().contains("[[")),
        "indexed snippets missing markers: {arr:?}"
    );

    let scanned = run(
        home.path(),
        &["search", "foo", "--json", "--case-sensitive"],
    );
    assert!(scanned.status.success(), "stderr: {}", stderr_of(&scanned));
    let arr = json_of(&scanned).as_array().unwrap().clone();
    assert!(
        arr.iter().any(|h| h["snippet"]
            .as_str()
            .unwrap_or_default()
            .contains("[[foo]]")),
        "file-scan snippets missing markers: {arr:?}"
    );
}

// --- summary ---

#[test]
fn summary_json_has_top_level_fields() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    for field in [
        "total_sessions",
        "total_cost_usd",
        "total_input_tokens",
        "top_projects",
        "top_tools",
        "top_stop_reasons",
    ] {
        assert!(v.get(field).is_some(), "missing {field}");
    }
}

#[test]
fn summary_text_has_sections() {
    let home = fixture_home();
    let out = run(home.path(), &["stats"]);
    assert!(out.status.success());
    let s = stdout_of(&out);
    assert!(s.contains("Sessions"));
    assert!(s.contains("Top Projects"));
}

#[test]
fn closed_stdout_pipe_exits_quietly_instead_of_panicking() {
    // `scriber summary | head -1` closes the read end early. Rust ignores
    // SIGPIPE by default, so without restoring it `println!` panics with
    // "failed printing to stdout: Broken pipe" and exits 101.
    let home = fixture_home();
    let mut child = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .env_remove("OPENCLAW_TRAJECTORY_DIR")
        .env_remove("SCRIBER_COPILOT_DIR")
        .env_remove("SCRIBER_VSCODE_USER_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .arg("summary")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn scriber");
    drop(child.stdout.take());
    let out = child.wait_with_output().expect("wait for scriber");
    let stderr = stderr_of(&out);
    assert!(
        !stderr.contains("panicked"),
        "panicked on closed pipe: {stderr}"
    );
    assert_ne!(out.status.code(), Some(101), "stderr: {stderr}");
}

#[test]
fn summary_json_plan_api_is_byte_compatible_with_default() {
    // Explicitly passing `--plan api` must not change the JSON shape — that's
    // the backward-compat contract for users who never set the flag.
    let home = fixture_home();
    // Prime the index first so both reads see the exact same checkpointed DB
    // footprint in `database.{size_bytes,wal_bytes}`.
    let prime = run(home.path(), &["sync"]);
    assert!(prime.status.success(), "stderr: {}", stderr_of(&prime));
    let default = run(home.path(), &["stats", "--json"]);
    let explicit = run(home.path(), &["stats", "--json", "--plan", "api"]);
    assert!(default.status.success() && explicit.status.success());
    assert_eq!(stdout_of(&default), stdout_of(&explicit));

    // Verify `database` metadata appears in both `stats` and `sync --status`.
    let stats_json = json_of(&default);
    assert!(
        stats_json["database"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("index.db"))
    );
    assert!(stats_json["database"]["size_bytes"].as_u64().unwrap_or(0) > 0);
    assert_eq!(stats_json["database"]["schema_version"].as_i64(), Some(15));

    let stats_human = run(home.path(), &["stats"]);
    assert!(stats_human.status.success());
    let stats_out = stdout_of(&stats_human);
    assert!(
        stats_out.contains("Index:") && stats_out.contains("index.db"),
        "expected Index path/size footer in `scriber stats`:\n{stats_out}"
    );

    let status_json_out = run(home.path(), &["sync", "--status", "--json"]);
    assert!(status_json_out.status.success());
    let status_json = json_of(&status_json_out);
    assert!(
        status_json["database"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("index.db"))
    );
    let status_human = run(home.path(), &["sync", "--status"]);
    assert!(status_human.status.success());
    let status_out = stdout_of(&status_human);
    assert!(
        status_out.contains("Database:") && status_out.contains("index.db"),
        "expected Database path/size line in `scriber sync --status`:\n{status_out}"
    );
}

#[test]
fn summary_json_plan_flat_monthly_emits_plan_keys_and_keeps_legacy() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["stats", "--json", "--plan", "flat-monthly:250"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    // Discriminator + new keys.
    assert_eq!(v.get("plan").and_then(Value::as_str), Some("flat-monthly"));
    assert_eq!(
        v.get("actual_monthly_cost_usd").and_then(Value::as_f64),
        Some(250.0)
    );
    for field in [
        "api_equivalent_total_usd",
        "api_equivalent_week_usd",
        "leverage_this_week_multiple",
    ] {
        assert!(v.get(field).is_some(), "missing {field}");
    }
    // Backward-compat keys are still present.
    assert!(v.get("total_cost_usd").is_some());
    assert!(v.get("cost_this_week_usd").is_some());
    // The aliases agree with the legacy keys.
    assert_eq!(v["total_cost_usd"], v["api_equivalent_total_usd"]);
    assert_eq!(v["cost_this_week_usd"], v["api_equivalent_week_usd"]);
}

#[test]
fn summary_text_plan_flat_monthly_renders_leverage_row() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["--color", "never", "stats", "--plan", "flat-monthly:250"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(s.contains("flat-monthly"), "missing plan label: {s}");
    assert!(
        s.contains("Leverage this week"),
        "missing leverage row: {s}"
    );
    assert!(s.contains("API equivalent"), "missing API-equivalent: {s}");
}

#[test]
fn summary_plan_invalid_value_is_rejected() {
    let home = fixture_home();
    let out = run(home.path(), &["stats", "--plan", "flat-monthly:abc"]);
    assert!(!out.status.success(), "expected non-zero exit");
    let err = stderr_of(&out);
    assert!(err.contains("--plan") || err.contains("invalid"));
    assert!(err.contains("Usage: scriber stats"));
    assert!(err.contains("scriber stats --plan flat-monthly:250"));
}

#[test]
fn summary_plan_is_summary_scoped_not_global() {
    // --plan is a `summary`-local flag now (not global). It must not be
    // accepted at the top level alongside another subcommand.
    let home = fixture_home();
    let out = run(home.path(), &["--plan", "flat-monthly:250", "cost"]);
    assert!(
        !out.status.success(),
        "expected --plan to be rejected as a global flag, got success: {}",
        stdout_of(&out)
    );
}

// --- models / prs / files / turns ---

#[test]
fn models_json_lists_model_families() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--by", "model", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    let families: Vec<_> = arr
        .iter()
        .filter_map(|r| r.get("model_family").and_then(Value::as_str))
        .collect();
    assert!(families.contains(&"Opus"));
    assert!(families.contains(&"Sonnet"));
    assert!(arr.iter().all(|r| r.get("cache_read_tokens").is_some()));
}

#[test]
fn claude_local_models_are_grouped_and_priced_as_local_not_sonnet() {
    let home = fixture_home_with_claude_local_models();

    let models = run(home.path(), &["cost", "--by", "model", "--json"]);
    assert!(models.status.success(), "stderr: {}", stderr_of(&models));
    let rows = json_of(&models).as_array().unwrap().clone();
    let qwen = rows
        .iter()
        .find(|r| r["model"].as_str() == Some("qwen3.6-35b-a3b-ud-mlx"))
        .expect("qwen model row");
    assert_eq!(qwen["model_family"].as_str(), Some("Qwen"));
    assert_eq!(qwen["cost_usd"].as_f64(), Some(0.0));
    let gemma = rows
        .iter()
        .find(|r| r["model"].as_str() == Some("ollama/gemma4:31b"))
        .expect("ollama gemma model row");
    assert_eq!(gemma["model_family"].as_str(), Some("Gemma"));
    assert_eq!(gemma["cost_usd"].as_f64(), Some(0.0));
    assert!(
        rows.iter()
            .all(|r| r["model_family"].as_str() != Some("Sonnet")),
        "local/open rows must not be grouped as Sonnet: {rows:?}"
    );

    for args in [
        &["cost", "--json"][..],
        &["cost", "--no-index", "--json"][..],
    ] {
        let cost = run(home.path(), args);
        assert!(cost.status.success(), "stderr: {}", stderr_of(&cost));
        let projects = json_of(&cost).as_array().unwrap().clone();
        assert_eq!(projects.len(), 1, "args: {args:?}");
        assert_eq!(
            projects[0]["cost_usd"].as_f64(),
            Some(0.0),
            "args: {args:?}"
        );
        let families: Vec<_> = projects[0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(families.contains(&"Qwen"), "args: {args:?}");
        assert!(families.contains(&"Gemma"), "args: {args:?}");
        assert!(!families.contains(&"Sonnet"), "args: {args:?}");
    }

    for args in [
        &["stats", "--json"][..],
        &["stats", "--no-index", "--json"][..],
    ] {
        let summary = run(home.path(), args);
        assert!(summary.status.success(), "stderr: {}", stderr_of(&summary));
        let summary_json = json_of(&summary);
        let families: Vec<_> = summary_json["model_distribution"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["model"].as_str())
            .collect();
        assert!(families.contains(&"Qwen"), "args: {args:?}");
        assert!(families.contains(&"Gemma"), "args: {args:?}");
        assert!(!families.contains(&"Sonnet"), "args: {args:?}");
    }
}

#[test]
fn summary_most_recent_indexed_matches_no_index() {
    let home = TempDir::new().unwrap();
    let projects = home.path().join(".claude/projects");
    write_session(
        &projects,
        "-tmp-parity",
        "long-running-dec1-to-dec20",
        &[
            r#"{"type":"user","sessionId":"long-running-dec1-to-dec20","timestamp":"2026-12-01T10:00:00Z","cwd":"/tmp/parity","message":{"role":"user","content":"start"}}"#,
            r#"{"type":"assistant","sessionId":"long-running-dec1-to-dec20","timestamp":"2026-12-20T18:00:00Z","cwd":"/tmp/parity","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"end"}],"usage":{"input_tokens":100,"output_tokens":20}}}"#,
        ],
    );
    write_session(
        &projects,
        "-tmp-parity",
        "short-dec10",
        &[
            r#"{"type":"user","sessionId":"short-dec10","timestamp":"2026-12-10T10:00:00Z","cwd":"/tmp/parity","message":{"role":"user","content":"mid"}}"#,
            r#"{"type":"assistant","sessionId":"short-dec10","timestamp":"2026-12-10T10:05:00Z","cwd":"/tmp/parity","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":100,"output_tokens":20}}}"#,
        ],
    );

    let indexed = json_of(&run(home.path(), &["stats", "--json"]));
    let no_index = json_of(&run(home.path(), &["stats", "--no-index", "--json"]));
    assert_eq!(
        indexed["most_recent"]["session_id"].as_str(),
        Some("long-running-dec1-to-dec20")
    );
    assert_eq!(
        indexed["most_recent"]["session_id"],
        no_index["most_recent"]["session_id"]
    );
}
