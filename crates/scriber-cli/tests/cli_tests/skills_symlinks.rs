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

#[test]
fn skills_real_claudex_dir_with_symlinked_skill_md_is_preserved_across_layouts() {
    let home = fixture_home();
    let managed_old = scriber_cli::skill::templates::skill_md(
        scriber_cli::skill::templates::Flavor::ClaudeCode,
        "- `scriber sessions` — Old",
    );

    // 1. `scriber -> claudex` (real dir) where `claudex/SKILL.md -> dotfiles/SKILL.md`
    let c1 = TempDir::new().unwrap();
    let df1 = c1.path().join("dotfiles");
    fs::create_dir_all(&df1).unwrap();
    fs::write(df1.join("SKILL.md"), &managed_old).unwrap();
    let s1 = c1.path().join(".claude/skills");
    fs::create_dir_all(s1.join("claudex")).unwrap();
    symlink(df1.join("SKILL.md"), s1.join("claudex/SKILL.md")).unwrap();
    symlink("claudex", s1.join("scriber")).unwrap();
    let r1 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            c1.path().to_str().unwrap(),
        ],
    );
    assert!(r1.status.success(), "stderr: {}", stderr_of(&r1));
    assert!(
        s1.join("scriber/SKILL.md").exists(),
        "real claudex dir with symlinked SKILL.md must stay intact"
    );

    // 2. `scriber/SKILL.md -> ../claudex/SKILL.md -> dotfiles/SKILL.md`
    let c2 = TempDir::new().unwrap();
    let df2 = c2.path().join("dotfiles");
    fs::create_dir_all(&df2).unwrap();
    fs::write(df2.join("SKILL.md"), &managed_old).unwrap();
    let s2 = c2.path().join(".claude/skills");
    fs::create_dir_all(s2.join("claudex")).unwrap();
    fs::create_dir_all(s2.join("scriber")).unwrap();
    symlink(df2.join("SKILL.md"), s2.join("claudex/SKILL.md")).unwrap();
    symlink("../claudex/SKILL.md", s2.join("scriber/SKILL.md")).unwrap();
    let r2 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            c2.path().to_str().unwrap(),
        ],
    );
    assert!(r2.status.success(), "stderr: {}", stderr_of(&r2));
    assert!(
        s2.join("scriber/SKILL.md").exists(),
        "file-level symlink through real claudex dir must stay intact"
    );

    // 3. Cross-harness conflict with symlinked custom SKILL.md inside real claudex dir
    let c3 = TempDir::new().unwrap();
    let df3 = c3.path().join("dotfiles");
    fs::create_dir_all(&df3).unwrap();
    fs::write(df3.join("SKILL.md"), "custom dotfiles skill\n").unwrap();
    let claude_cx = c3.path().join(".claude/skills/claudex");
    fs::create_dir_all(&claude_cx).unwrap();
    symlink(df3.join("SKILL.md"), claude_cx.join("SKILL.md")).unwrap();
    let codex_sk = c3.path().join(".codex/skills");
    fs::create_dir_all(&codex_sk).unwrap();
    symlink(&claude_cx, codex_sk.join("scriber")).unwrap();
    let r3 = Command::new(BIN)
        .env("HOME", c3.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "claude-code,codex"])
        .output()
        .expect("spawn scriber");
    assert!(!r3.status.success());
    assert!(
        codex_sk.join("scriber/SKILL.md").exists(),
        "codex symlink to real claudex dir with symlinked custom SKILL.md must not dangle"
    );

    // 4. Plugin layout with inner file symlink under real legacy claudex plugin dir
    let c4 = TempDir::new().unwrap();
    let df4 = c4.path().join("dotfiles");
    fs::create_dir_all(&df4).unwrap();
    fs::write(df4.join("SKILL.md"), &managed_old).unwrap();
    let cx_plug = c4.path().join("claudex/skills/claudex");
    fs::create_dir_all(&cx_plug).unwrap();
    symlink(df4.join("SKILL.md"), cx_plug.join("SKILL.md")).unwrap();
    fs::create_dir_all(c4.path().join("scriber/skills")).unwrap();
    symlink(
        "../../claudex/skills/claudex",
        c4.path().join("scriber/skills/scriber"),
    )
    .unwrap();
    let r4 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "plugin",
            "--dir",
            c4.path().to_str().unwrap(),
        ],
    );
    assert!(r4.status.success(), "stderr: {}", stderr_of(&r4));
    assert!(
        c4.path().join("scriber/skills/scriber/SKILL.md").exists(),
        "plugin skill linking through legacy claudex plugin dir must stay intact"
    );

    // 5. `--dir link/../proj` with symlinked `--dir` prefix + chained `scriber -> claudex -> dotfiles`
    let c5 = TempDir::new().unwrap();
    fs::create_dir_all(c5.path().join("other/deep")).unwrap();
    fs::create_dir_all(c5.path().join("other/proj/.claude/skills")).unwrap();
    let df5 = c5.path().join("dotfiles");
    fs::create_dir_all(&df5).unwrap();
    symlink(c5.path().join("other/deep"), c5.path().join("link")).unwrap();
    let s5 = c5.path().join("other/proj/.claude/skills");
    symlink(&df5, s5.join("claudex")).unwrap();
    symlink("claudex", s5.join("scriber")).unwrap();
    let dir_arg = c5.path().join("link/../proj");
    let r5 = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_arg.to_str().unwrap(),
        ],
    );
    assert!(r5.status.success(), "stderr: {}", stderr_of(&r5));
    assert!(
        s5.join("scriber/SKILL.md").exists(),
        "symlinked --dir with .. traversal must still protect chained claudex symlink"
    );
}

#[test]
fn skills_plugin_inner_symlinks_and_unselected_codex_and_hop_limit_are_protected() {
    let home = fixture_home();

    // 1. `claudex/skills/claudex -> ../../scriber/skills/scriber` must NOT delete new plugin skill
    let b = TempDir::new().unwrap();
    fs::create_dir_all(b.path().join("claudex/skills")).unwrap();
    symlink(
        "../../scriber/skills/scriber",
        b.path().join("claudex/skills/claudex"),
    )
    .unwrap();
    let rb = run(
        home.path(),
        &[
            "skills",
            "--target",
            "plugin",
            "--dir",
            b.path().to_str().unwrap(),
        ],
    );
    assert!(rb.status.success(), "stderr: {}", stderr_of(&rb));
    assert!(
        b.path().join("scriber/skills/scriber/SKILL.md").exists(),
        "plugin cleanup must not follow claudex/skills/claudex symlink into scriber"
    );

    // 2. `claudex/.claude-plugin -> ../scriber/.claude-plugin` must NOT delete new plugin.json
    let c = TempDir::new().unwrap();
    fs::create_dir_all(c.path().join("claudex")).unwrap();
    symlink(
        "../scriber/.claude-plugin",
        c.path().join("claudex/.claude-plugin"),
    )
    .unwrap();
    let rc = run(
        home.path(),
        &[
            "skills",
            "--target",
            "plugin",
            "--dir",
            c.path().to_str().unwrap(),
        ],
    );
    assert!(rc.status.success(), "stderr: {}", stderr_of(&rc));
    assert!(
        c.path().join("scriber/.claude-plugin/plugin.json").exists(),
        "plugin cleanup must not follow claudex/.claude-plugin symlink into scriber"
    );

    // 3. `claudex/skills -> ../.claude/skills` with `.claude/skills/scriber -> claudex`
    let i = TempDir::new().unwrap();
    fs::create_dir_all(i.path().join(".claude/skills/claudex")).unwrap();
    symlink("claudex", i.path().join(".claude/skills/scriber")).unwrap();
    fs::create_dir_all(i.path().join("claudex")).unwrap();
    symlink("../.claude/skills", i.path().join("claudex/skills")).unwrap();
    let ri = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code,plugin",
            "--dir",
            i.path().to_str().unwrap(),
        ],
    );
    assert!(ri.status.success(), "stderr: {}", stderr_of(&ri));
    assert!(
        i.path().join(".claude/skills/scriber/SKILL.md").exists(),
        "plugin cleanup must not follow claudex/skills symlink into .claude/skills"
    );

    // 4. `--global --target agents` must NOT break an unselected `~/.codex/skills/scriber -> claudex`
    let ag_home = TempDir::new().unwrap();
    let codex_sk = ag_home.path().join(".codex/skills");
    fs::create_dir_all(codex_sk.join("claudex")).unwrap();
    fs::write(codex_sk.join("claudex/SKILL.md"), "codex skill\n").unwrap();
    symlink("claudex", codex_sk.join("scriber")).unwrap();
    let rag = Command::new(BIN)
        .env("HOME", ag_home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "agents"])
        .output()
        .expect("spawn scriber");
    assert!(rag.status.success(), "stderr: {}", stderr_of(&rag));
    assert!(
        codex_sk.join("scriber/SKILL.md").exists(),
        "--global --target agents must not break unselected codex scriber -> claudex link"
    );

    // 5. >40-hop symlink chain fails closed (preserves legacy claudex symlink)
    let hop_home = TempDir::new().unwrap();
    let claude_sk = hop_home.path().join(".claude/skills");
    fs::create_dir_all(&claude_sk).unwrap();
    let df = hop_home.path().join("dotfiles");
    fs::create_dir_all(&df).unwrap();
    symlink(&df, claude_sk.join("claudex")).unwrap();
    let codex_loop = hop_home.path().join(".codex/skills");
    fs::create_dir_all(&codex_loop).unwrap();
    symlink("a", codex_loop.join("b")).unwrap();
    symlink("b", codex_loop.join("a")).unwrap();
    symlink("a", codex_loop.join("scriber")).unwrap();
    let rhop = Command::new(BIN)
        .env("HOME", hop_home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "claude-code,codex"])
        .output()
        .expect("spawn scriber");
    assert!(!rhop.status.success());
    assert!(
        fs::symlink_metadata(claude_sk.join("claudex")).is_ok(),
        ">40-hop symlink loop must fail closed and preserve legacy claudex link"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn skills_macos_case_variant_claudex_symlink_is_preserved() {
    let home = fixture_home();
    let dir = TempDir::new().unwrap();
    let df = dir.path().join("dotfiles");
    fs::create_dir_all(&df).unwrap();
    let sk = dir.path().join(".claude/skills");
    fs::create_dir_all(&sk).unwrap();
    symlink(&df, sk.join("claudex")).unwrap();
    symlink("CLAUDEX", sk.join("scriber")).unwrap();
    // Skip on case-sensitive APFS volumes where `CLAUDEX` does not alias `claudex`.
    if !sk.join("scriber").exists() {
        return;
    }
    let out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(
        sk.join("scriber/SKILL.md").exists(),
        "case-variant scriber -> CLAUDEX symlink must remain intact on macOS"
    );
}
