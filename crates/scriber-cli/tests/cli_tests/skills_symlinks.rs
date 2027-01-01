//! Symlink chain & cross-harness legacy cleanup safety tests for `scriber skills`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::process::Command;

use tempfile::TempDir;

use super::common::*;

#[test]
fn skills_cross_harness_customized_legacy_target_survives_conflict() {
    // `~/.codex/skills/scriber` links to `~/.claude/skills/claudex` (a real dir
    // holding a customized SKILL.md). Running `--global --target claude-code,codex`
    // conflicts on codex; claude-code's successful cleanup MUST NOT delete
    // `~/.claude/skills/claudex` and lose the user's customized skill!
    let home = TempDir::new().unwrap();
    let claude_claudex = home.path().join(".claude/skills/claudex");
    fs::create_dir_all(&claude_claudex).unwrap();
    fs::write(claude_claudex.join("SKILL.md"), "my custom skill\n").unwrap();
    let codex_skills = home.path().join(".codex/skills");
    fs::create_dir_all(&codex_skills).unwrap();
    symlink(&claude_claudex, codex_skills.join("scriber")).unwrap();

    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "claude-code,codex"])
        .output()
        .expect("spawn scriber");
    assert!(
        !out.status.success(),
        "customized codex target must conflict"
    );
    assert_eq!(
        fs::read_to_string(claude_claudex.join("SKILL.md")).unwrap(),
        "my custom skill\n",
        "claude-code cleanup must never delete customized skill referenced by conflicted codex"
    );
    assert!(
        codex_skills.join("scriber/SKILL.md").exists(),
        "codex symlink must not dangle"
    );
}

#[test]
fn skills_intermediate_claudex_symlink_chains_are_preserved() {
    let home = fixture_home();

    // Case 1: `scriber/SKILL.md -> ../claudex/SKILL.md` with `claudex -> dotfiles`
    let case1 = TempDir::new().unwrap();
    let dotfiles1 = case1.path().join("dotfiles1");
    fs::create_dir_all(&dotfiles1).unwrap();
    let old_md = scriber_cli::skill::templates::skill_md(
        scriber_cli::skill::templates::Flavor::ClaudeCode,
        "- `scriber sessions` — Old",
    );
    fs::write(dotfiles1.join("SKILL.md"), old_md).unwrap();
    let skills1 = case1.path().join(".claude/skills");
    fs::create_dir_all(skills1.join("scriber")).unwrap();
    symlink(&dotfiles1, skills1.join("claudex")).unwrap();
    symlink("../claudex/SKILL.md", skills1.join("scriber/SKILL.md")).unwrap();

    let out1 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            case1.path().to_str().unwrap(),
        ],
    );
    assert!(out1.status.success(), "stderr: {}", stderr_of(&out1));
    assert!(
        skills1.join("scriber/SKILL.md").exists(),
        "scriber/SKILL.md -> ../claudex/SKILL.md must remain intact"
    );

    // Case 2: `scriber -> claudex/scriber` with `claudex -> dotfiles`
    let case2 = TempDir::new().unwrap();
    let dotfiles2 = case2.path().join("dotfiles2");
    fs::create_dir_all(dotfiles2.join("scriber")).unwrap();
    let skills2 = case2.path().join(".claude/skills");
    fs::create_dir_all(&skills2).unwrap();
    symlink(&dotfiles2, skills2.join("claudex")).unwrap();
    symlink("claudex/scriber", skills2.join("scriber")).unwrap();

    let out2 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            case2.path().to_str().unwrap(),
        ],
    );
    assert!(out2.status.success(), "stderr: {}", stderr_of(&out2));
    assert!(
        skills2.join("scriber/SKILL.md").exists(),
        "scriber -> claudex/scriber must remain intact"
    );
}
