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
fn skills_generate_writes_all_targets() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let out = run(
        home.path(),
        &[
            "skills",
            "generate",
            "--dir",
            out_dir.path().to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    for rel in [
        ".claude/skills/scriber/SKILL.md",
        ".agents/skills/scriber/SKILL.md",
        ".pi/skills/scriber/SKILL.md",
        "skills/scriber/SKILL.md",
        "AGENTS.md",
    ] {
        assert!(
            out_dir.path().join(rel).exists(),
            "{rel} should have been written"
        );
    }
}

#[test]
fn skills_install_global_openclaw_uses_state_dir() {
    let home = fixture_home();
    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("OPENCLAW_STATE_DIR", "~/openclaw-state")
        .args(["skills", "install", "--global", "--target", "openclaw"])
        .output()
        .expect("spawn scriber");
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let skill = home.path().join("openclaw-state/skills/scriber/SKILL.md");
    assert!(skill.exists());
    let md = fs::read_to_string(skill).unwrap();
    assert!(md.contains("OpenClaw"));
    assert!(!md.contains("allowed-tools"));
    assert!(!Path::new("~/openclaw-state/skills/scriber/SKILL.md").exists());
}

#[test]
fn skills_generate_refuses_overwrite_without_force() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let args = [
        "skills",
        "generate",
        "--target",
        "claude-code",
        "--dir",
        out_dir.path().to_str().unwrap(),
    ];
    assert!(run(home.path(), &args).status.success());
    // Second run without --force must fail.
    let second = run(home.path(), &args);
    assert!(!second.status.success(), "should refuse to clobber");
    assert!(stderr_of(&second).contains("already exists"));
    // With --force it succeeds.
    let mut forced = args.to_vec();
    forced.push("--force");
    assert!(run(home.path(), &forced).status.success());
}

#[test]
fn skills_agents_md_splice_is_idempotent() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let args = [
        "skills",
        "generate",
        "--target",
        "agents-md",
        "--dir",
        out_dir.path().to_str().unwrap(),
    ];
    run(home.path(), &args);
    run(home.path(), &args);
    let agents = fs::read_to_string(out_dir.path().join("AGENTS.md")).unwrap();
    assert_eq!(
        agents.matches("<!-- scriber:start -->").count(),
        1,
        "splice must not duplicate the block on re-run"
    );
}

#[test]
fn skills_generate_json_summary_shape() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let out = run(
        home.path(),
        &[
            "skills",
            "generate",
            "--target",
            "claude-code",
            "--dir",
            out_dir.path().to_str().unwrap(),
            "--json",
        ],
    );
    let v = json_of(&out);
    assert_eq!(v["mode"], "generate");
    assert_eq!(v["written"].as_array().unwrap().len(), 1);
    assert!(v["hint"].is_string(), "generate nudges toward install");
}

#[test]
fn skills_command_list_includes_skills_itself() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    run(
        home.path(),
        &[
            "skills",
            "generate",
            "--target",
            "claude-code",
            "--dir",
            out_dir.path().to_str().unwrap(),
        ],
    );
    let md = fs::read_to_string(out_dir.path().join(".claude/skills/scriber/SKILL.md")).unwrap();
    // The command list is clap-derived, so every subcommand appears.
    assert!(md.contains("`scriber sessions`"));
    assert!(md.contains("`scriber skills`"));
    assert!(md.contains("`scriber projects`"));
    assert!(md.contains("`scriber cost`"));
}

#[test]
fn committed_skill_matches_generator_output() {
    // Drift guard: the checked-in .claude/skills/scriber/SKILL.md must be exactly
    // what `scriber skills generate --target claude-code` produces. Regenerate it
    // with `scriber skills generate --target claude-code --dir . --force`.
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    run(
        home.path(),
        &[
            "skills",
            "generate",
            "--target",
            "claude-code",
            "--dir",
            out_dir.path().to_str().unwrap(),
        ],
    );
    let generated =
        fs::read_to_string(out_dir.path().join(".claude/skills/scriber/SKILL.md")).unwrap();
    let committed_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/skills/scriber/SKILL.md");
    let committed = fs::read_to_string(&committed_path).unwrap();
    assert_eq!(
        generated, committed,
        "committed SKILL.md is stale — regenerate with \
         `scriber skills generate --target claude-code --dir . --force`"
    );
}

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
