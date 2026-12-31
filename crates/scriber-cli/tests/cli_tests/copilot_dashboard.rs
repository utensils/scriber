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

fn fixture_home_with_copilot() -> TempDir {
    let tmp = fixture_home();
    let dir = tmp
        .path()
        .join(".copilot/session-state/aaaaaaaa-2222-0000-0000-000000000001");
    fs::create_dir_all(&dir).unwrap();
    let mut f = fs::File::create(dir.join("events.jsonl")).unwrap();
    writeln!(
        f,
        r#"{{"type":"session.start","data":{{"sessionId":"copilot-a","copilotVersion":"1.0.61","selectedModel":"claude-sonnet-4.6","context":{{"cwd":"/Users/test/copilotproj","repository":"utensils/demo","branch":"main"}}}},"timestamp":"2026-06-01T10:00:00Z"}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"user.message","data":{{"content":"hello from copilot"}},"timestamp":"2026-06-01T10:00:01Z"}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"assistant.message","data":{{"model":"claude-sonnet-4.6","content":"copilot says hello back","toolRequests":[{{"name":"bash","arguments":{{}}}}]}},"timestamp":"2026-06-01T10:00:05Z"}}"#
    )
    .unwrap();
    writeln!(
        f,
        r#"{{"type":"session.shutdown","data":{{"totalPremiumRequests":1,"modelMetrics":{{"claude-sonnet-4.6":{{"requests":{{"count":1}},"usage":{{"inputTokens":1000000,"outputTokens":100000,"cacheReadTokens":150000,"cacheWriteTokens":50000}}}}}}}},"timestamp":"2026-06-01T10:01:00Z"}}"#
    )
    .unwrap();
    f.flush().unwrap();
    fs::write(
        dir.join("workspace.yaml"),
        "id: copilot-a\ncwd: /Users/test/copilotproj\nname: demo session\n",
    )
    .unwrap();
    tmp
}

/// VS Code chat fixture inside the fake HOME, addressed explicitly through
/// `SCRIBER_VSCODE_USER_DIR` so the test is independent of the platform's
/// config-dir layout.
fn fixture_home_with_copilot_vscode() -> (TempDir, std::path::PathBuf) {
    let tmp = fixture_home();
    let user_dir = tmp.path().join("vscode-user");
    let hash = user_dir.join("workspaceStorage/hash1");
    fs::create_dir_all(hash.join("chatSessions")).unwrap();
    fs::write(
        hash.join("workspace.json"),
        r#"{"folder":"file:///Users/test/vscodeproj"}"#,
    )
    .unwrap();
    fs::write(
        hash.join("chatSessions/vsc-a.json"),
        r#"{"version":3,"sessionId":"vsc-a","creationDate":1769763926111,"lastMessageDate":1769763999999,"customTitle":"Demo Chat","requests":[{"message":{"text":"hello from vscode chat"},"modelId":"copilot/claude-sonnet-4.5","timestamp":1769763934260,"response":[{"value":"vscode chat says hello back"}]}]}"#,
    )
    .unwrap();
    (tmp, user_dir)
}

fn run_vscode(home: &Path, user_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("SCRIBER_VSCODE_USER_DIR", user_dir)
        .env_remove("SCRIBER_COPILOT_DIR")
        .args(args)
        .output()
        .expect("spawn scriber")
}

#[test]
fn copilot_sessions_appear_in_unified_index() {
    let home = fixture_home_with_copilot();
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
        projects.iter().any(|p| p.contains("copilotproj")),
        "copilot session must surface in unified sessions, got: {projects:?}"
    );

    let out = run(
        home.path(),
        &["sessions", "--provider", "copilot", "--json"],
    );
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["provider"].as_str(), Some("copilot"));
}

#[test]
fn copilot_cost_derives_non_cache_input_and_uses_sonnet_pricing() {
    let home = fixture_home_with_copilot();
    let out = run(
        home.path(),
        &["cost", "--by", "session", "--provider", "copilot", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let row = &rows.as_array().unwrap()[0];
    // inputTokens (1,000,000) includes cache; non-cache input is derived:
    // 1,000,000 - 150,000 - 50,000 = 800,000.
    assert_eq!(row["input_tokens"].as_i64(), Some(800_000));
    assert_eq!(row["cache_read_tokens"].as_i64(), Some(150_000));
    assert_eq!(row["cache_creation_tokens"].as_i64(), Some(50_000));
    assert_eq!(row["output_tokens"].as_i64(), Some(100_000));
    // Sonnet: 0.8*3 + 0.15*0.3 + 0.05*3.75 + 0.1*15 = 2.4+0.045+0.1875+1.5 = $4.1325
    let cost = row["cost_usd"].as_f64().unwrap();
    assert!(
        (cost - 4.1325).abs() < 0.001,
        "expected ~$4.1325, got {cost}"
    );
}

#[test]
fn copilot_search_and_session_drilldown_work() {
    let home = fixture_home_with_copilot();
    let out = run(
        home.path(),
        &[
            "search",
            "hello from copilot",
            "--provider",
            "copilot",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    assert!(
        !rows.as_array().unwrap().is_empty(),
        "search must find the copilot user message"
    );

    let out = run(home.path(), &["show", "copilot-a", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let session = json_of(&out);
    assert_eq!(session["provider"].as_str(), Some("copilot"));
}

#[test]
fn copilot_providers_row_and_no_index_rejection() {
    let home = fixture_home_with_copilot();
    let synced = run(home.path(), &["sync"]);
    assert!(synced.status.success(), "stderr: {}", stderr_of(&synced));
    let out = run(home.path(), &["sync", "--status", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let status = json_of(&out);
    let copilot = status["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"].as_str() == Some("copilot"))
        .expect("copilot listed in providers");
    assert_eq!(copilot["discovered_files"].as_i64(), Some(1));
    assert_eq!(copilot["indexed_sessions"].as_i64(), Some(1));

    let out = run(
        home.path(),
        &["sessions", "--provider", "copilot", "--no-index", "--json"],
    );
    assert!(!out.status.success());
    assert!(stderr_of(&out).contains("--no-index only scans Claude transcripts"));
}

#[test]
fn copilot_vscode_sessions_search_and_export() {
    let (home, user_dir) = fixture_home_with_copilot_vscode();

    let out = run_vscode(
        home.path(),
        &user_dir,
        &["sessions", "--provider", "copilot-vscode", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["provider"].as_str(), Some("copilot-vscode"));
    assert!(
        arr[0]["project"]
            .as_str()
            .is_some_and(|p| p.contains("vscodeproj"))
    );

    let out = run_vscode(
        home.path(),
        &user_dir,
        &[
            "search",
            "vscode chat says",
            "--provider",
            "copilot-vscode",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(!json_of(&out).as_array().unwrap().is_empty());

    // Export must replay the session document, not stream it line-by-line.
    let out = run_vscode(home.path(), &user_dir, &["export", "vsc-a"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let md = stdout_of(&out);
    assert!(md.contains("hello from vscode chat"), "markdown: {md}");
    assert!(md.contains("vscode chat says hello back"), "markdown: {md}");

    let out = run_vscode(
        home.path(),
        &user_dir,
        &["export", "vsc-a", "--format", "json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let exported = json_of(&out);
    assert_eq!(
        exported["normalized_messages"][0]["text"].as_str(),
        Some("hello from vscode chat")
    );
}

// --- Phase 4: streamlined CLI features ---

#[test]
fn bare_scriber_renders_executive_dashboard() {
    let home = fixture_home();
    let out = run(home.path(), &[]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let s = stdout_of(&out);
    assert!(s.contains("scriber"), "missing banner: {s}");
    assert!(
        s.contains("Recent Sessions"),
        "missing recent sessions: {s}"
    );
    assert!(s.contains("alpha"), "missing project alpha: {s}");
}

#[test]
fn projects_command_rolls_up_worktrees_and_emits_json() {
    let home = fixture_home();
    // Add a worktree session belonging to alpha
    write_session(
        &home.path().join(".claude/projects"),
        "-Users-test-Projects-alpha-.claude-worktrees-feat-xyz",
        "sess-wt1",
        &[
            r#"{"type":"user","sessionId":"sess-wt1","timestamp":"2026-04-12T10:00:00Z","message":{"content":"worktree work"}}"#,
            r#"{"type":"assistant","sessionId":"sess-wt1","timestamp":"2026-04-12T10:01:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":500,"output_tokens":100},"content":[{"type":"text","text":"done"}]}}"#,
        ],
    );

    let out = run(home.path(), &["projects", "--worktrees", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    let alpha = arr
        .iter()
        .find(|r| r["project"].as_str().is_some_and(|p| p.contains("alpha")))
        .expect("canonical alpha project");
    assert_eq!(
        alpha["worktree_count"].as_u64(),
        Some(1),
        "expected 1 linked worktree rolled into alpha, got: {alpha}"
    );
    assert_eq!(
        alpha["session_count"].as_i64(),
        Some(2),
        "main + worktree sessions rolled up: {alpha}"
    );

    let text = run(home.path(), &["projects", "--worktrees"]);
    assert!(text.status.success(), "stderr: {}", stderr_of(&text));
    let s = stdout_of(&text);
    assert!(s.contains("Worktrees"), "missing Worktrees column: {s}");
    assert!(s.contains("└─"), "missing expanded worktree tree: {s}");
}

#[test]
fn show_messages_and_export_json_shorthand_work() {
    let home = fixture_home();
    let out = run(home.path(), &["show", "sess-a1", "--messages", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    let msgs = v["messages"].as_array().expect("messages array");
    assert!(
        !msgs.is_empty(),
        "expected stored messages in show --messages"
    );

    let exp = run(home.path(), &["export", "sess-a1", "--json"]);
    assert!(exp.status.success(), "stderr: {}", stderr_of(&exp));
    let ev = json_of(&exp);
    assert_eq!(ev["session_id"].as_str(), Some("sess-a1"));
}

#[test]
fn cost_by_provider_and_configured_monthly_budget_work() {
    let home = fixture_home_with_codex();
    let out = run(home.path(), &["cost", "--by", "provider", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let rows = json_of(&out);
    let arr = rows.as_array().unwrap();
    assert!(arr.iter().any(|r| r["provider"] == "claude"));
    assert!(arr.iter().any(|r| r["provider"] == "codex"));

    // Configure monthly_budget_usd in config.json and run bare `cost --budget`
    let cfg = home.path().join("budget.json");
    fs::write(&cfg, r#"{"monthly_budget_usd": 420.0}"#).unwrap();
    let bout = run(
        home.path(),
        &[
            "--config",
            cfg.to_str().unwrap(),
            "cost",
            "--budget",
            "--json",
        ],
    );
    assert!(bout.status.success(), "stderr: {}", stderr_of(&bout));
    assert_eq!(json_of(&bout)["monthly_budget_usd"].as_f64(), Some(420.0));
}

#[test]
fn sync_status_is_read_only_and_does_not_trigger_sync() {
    let home = fixture_home();
    let out = run(home.path(), &["sync", "--status", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let status = json_of(&out);
    assert_eq!(
        status["retention"]["total_sessions"].as_i64(),
        Some(0),
        "sync --status must be read-only before first sync: {status}"
    );
    let claude = status["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == "claude")
        .expect("claude provider row");
    assert!(
        claude["discovered_files"].as_u64().unwrap() >= 2,
        "discovered files still counted read-only"
    );
    assert_eq!(claude["indexed_sessions"].as_i64(), Some(0));
}

#[test]
fn skills_generate_supports_new_harness_targets() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let out = run(
        home.path(),
        &[
            "skills",
            "generate",
            "--target",
            "antigravity,cursor,copilot,opencode,omp",
            "--dir",
            out_dir.path().to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    for rel in [
        ".gemini/skills/scriber/SKILL.md",
        ".cursor/skills/scriber/SKILL.md",
        ".github/skills/scriber/SKILL.md",
        ".opencode/skills/scriber/SKILL.md",
        ".omp/agent/skills/scriber/SKILL.md",
    ] {
        assert!(
            out_dir.path().join(rel).is_file(),
            "expected generated skill at {rel}"
        );
    }
}

#[test]
fn global_config_flag_before_subcommand_preserves_scoped_error_help() {
    let home = fixture_home();
    let out = run(
        home.path(),
        &["--config", "foo.json", "projects", "--unknown-flag"],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = stderr_of(&out);
    assert!(
        err.contains("Usage: scriber projects"),
        "expected scoped projects usage even after --config:\n{err}"
    );
    assert!(err.contains("scriber projects --worktrees"));
}

#[test]
fn sync_rebuild_rejects_provider_filter_and_prune() {
    let home = fixture_home_with_codex();
    // Initial sync populates both providers.
    let init = run(home.path(), &["sync"]);
    assert!(init.status.success(), "stderr: {}", stderr_of(&init));

    let filtered = run(home.path(), &["sync", "--rebuild", "--provider", "claude"]);
    assert!(!filtered.status.success(), "filtered --rebuild must fail");
    let err = stderr_of(&filtered);
    assert!(
        err.contains("--rebuild"),
        "error should explain --rebuild restriction:\n{err}"
    );

    let pruned = run(home.path(), &["sync", "--rebuild", "--prune", "30"]);
    assert!(!pruned.status.success(), "--rebuild --prune must fail");
    assert!(stderr_of(&pruned).contains("--rebuild"));

    // Confirm Codex sessions were not wiped by the rejected command.
    let status = run(home.path(), &["sync", "--status", "--json"]);
    assert!(status.status.success());
    let providers = json_of(&status)["providers"].as_array().unwrap().clone();
    let codex = providers
        .iter()
        .find(|p| p["provider"] == "codex")
        .expect("codex row");
    assert!(
        codex["indexed_sessions"].as_i64().unwrap() >= 1,
        "rejected --rebuild must preserve existing index data"
    );
}

#[test]
fn skills_install_global_replaces_legacy_claudex_skills() {
    let home = fixture_home();
    let root = home.path();

    // Seed legacy claudex skill directories (including pre-v0.17 `~/.pi/skills/claudex`
    // and `~/.codex/skills/claudex`) plus a legacy AGENTS.md block.
    let legacy_dirs = [
        ".claude/skills/claudex",
        ".agents/skills/claudex",
        ".codex/skills/claudex",
        ".gemini/skills/claudex",
        ".pi/skills/claudex",
        ".pi/agent/skills/claudex",
        ".openclaw/skills/claudex",
    ];
    for rel in legacy_dirs {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: claudex\n---\nold").unwrap();
    }
    let agents_md = root.join(".codex/AGENTS.md");
    fs::create_dir_all(agents_md.parent().unwrap()).unwrap();
    fs::write(
        &agents_md,
        "# Team Notes\n\n<!-- claudex:start -->\nold block\n<!-- claudex:end -->\n",
    )
    .unwrap();

    // `generate` must never remove legacy skills.
    let gen_out = run(
        root,
        &[
            "skills",
            "generate",
            "--target",
            "claude-code",
            "--dir",
            root.to_str().unwrap(),
        ],
    );
    assert!(gen_out.status.success(), "stderr: {}", stderr_of(&gen_out));
    assert!(root.join(".claude/skills/claudex/SKILL.md").is_file());

    // `install --global --target all --force --json` writes scriber skills and cleans up legacy ones.
    let out = run(
        root,
        &[
            "skills", "install", "--global", "--target", "all", "--force", "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));

    let val = json_of(&out);
    assert_eq!(val["mode"], "install");
    let removed = val["removed"]
        .as_array()
        .expect("removed array should list cleaned legacy claudex skills");
    assert_eq!(removed.len(), legacy_dirs.len());

    for rel in legacy_dirs {
        assert!(
            !root.join(rel).exists(),
            "legacy skill directory should have been removed: {rel}"
        );
    }

    // New scriber skills are present and AGENTS.md replaced the legacy block cleanly.
    for rel in [
        ".claude/skills/scriber/SKILL.md",
        ".agents/skills/scriber/SKILL.md",
        ".gemini/skills/scriber/SKILL.md",
        ".pi/agent/skills/scriber/SKILL.md",
        ".openclaw/skills/scriber/SKILL.md",
    ] {
        assert!(root.join(rel).is_file(), "expected scriber skill at {rel}");
    }
    let agents_body = fs::read_to_string(&agents_md).unwrap();
    assert!(agents_body.contains("# Team Notes"));
    assert!(agents_body.contains("<!-- scriber:start -->"));
    assert!(!agents_body.contains("<!-- claudex:start -->"));
}

#[test]
fn skills_install_preserves_unrelated_files_in_legacy_claudex_dir_and_cleans_plugin() {
    let home = fixture_home();
    let project = TempDir::new().unwrap();

    // Legacy skill dir containing both SKILL.md and a user-created note.
    let legacy_skill = project.path().join(".claude/skills/claudex");
    fs::create_dir_all(&legacy_skill).unwrap();
    fs::write(legacy_skill.join("SKILL.md"), "old skill").unwrap();
    fs::write(legacy_skill.join("custom-notes.txt"), "keep me").unwrap();

    // Legacy plugin bundle.
    let legacy_plugin = project.path().join("claudex");
    fs::create_dir_all(legacy_plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(legacy_plugin.join("skills/claudex")).unwrap();
    fs::write(legacy_plugin.join(".claude-plugin/plugin.json"), "{}").unwrap();
    fs::write(legacy_plugin.join("skills/claudex/SKILL.md"), "old plugin").unwrap();

    let out = run(
        home.path(),
        &[
            "skills",
            "install",
            "--target",
            "claude-code,plugin",
            "--dir",
            project.path().to_str().unwrap(),
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));

    // Legacy SKILL.md removed, custom user file preserved.
    assert!(!legacy_skill.join("SKILL.md").exists());
    assert!(legacy_skill.join("custom-notes.txt").is_file());
    // Empty legacy plugin directory removed completely.
    assert!(!legacy_plugin.exists());
    assert!(
        project
            .path()
            .join("scriber/.claude-plugin/plugin.json")
            .is_file()
    );
}
