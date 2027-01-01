//! End-to-end tests for `scriber skills` (single command, auto-detection,
//! managed SHA-256 auto-updates, custom-edit protection, symlink dedup, and
//! legacy `generate`/`install` compatibility aliases).

use std::fs;
use std::path::Path;
use std::process::Command;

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
fn skills_managed_auto_updates_without_force_and_protects_custom_edits() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let dir_str = out_dir.path().to_str().unwrap();

    // Bare `scriber skills` creates the managed skill file.
    let first = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_str,
            "--json",
        ],
    );
    assert!(first.status.success(), "stderr: {}", stderr_of(&first));
    let v1 = json_of(&first);
    assert_eq!(v1["created"].as_array().unwrap().len(), 1);
    assert!(v1["updated"].as_array().unwrap().is_empty());

    // Re-running is idempotent without --force (reports unchanged).
    let second = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_str,
            "--json",
        ],
    );
    assert!(second.status.success(), "stderr: {}", stderr_of(&second));
    let v2 = json_of(&second);
    assert!(v2["written"].as_array().unwrap().is_empty());
    assert_eq!(v2["unchanged"].as_array().unwrap().len(), 1);

    // Simulate an older unmodified scriber-managed skill (valid checksum over older body):
    // updates automatically WITHOUT --force!
    let skill_path = out_dir.path().join(".claude/skills/scriber/SKILL.md");
    let old_md = scriber_cli::skill::templates::skill_md(
        scriber_cli::skill::templates::Flavor::ClaudeCode,
        "- `scriber sessions` — Old list",
    );
    fs::write(&skill_path, old_md).unwrap();
    let upgraded = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_str,
            "--json",
        ],
    );
    assert!(
        upgraded.status.success(),
        "stderr: {}",
        stderr_of(&upgraded)
    );
    let v3 = json_of(&upgraded);
    assert_eq!(v3["updated"].as_array().unwrap().len(), 1);

    // Locally customized file MUST fail without --force, and succeed WITH --force.
    let mut customized = fs::read_to_string(&skill_path).unwrap();
    customized.push_str("\n## My local custom note\n");
    fs::write(&skill_path, customized).unwrap();

    let blocked = run(
        home.path(),
        &["skills", "--target", "claude-code", "--dir", dir_str],
    );
    assert!(
        !blocked.status.success(),
        "should refuse to clobber custom edits"
    );
    assert!(stderr_of(&blocked).contains("local customizations"));

    let forced = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_str,
            "--force",
        ],
    );
    assert!(forced.status.success(), "stderr: {}", stderr_of(&forced));
}

#[test]
fn skills_global_auto_detects_installed_harnesses_and_dry_run_writes_nothing() {
    let home = TempDir::new().unwrap();
    fs::create_dir_all(home.path().join(".claude")).unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    fs::create_dir_all(home.path().join(".config/goose")).unwrap();
    fs::create_dir_all(home.path().join(".qwen")).unwrap();

    // --dry-run must report what would be written without creating files.
    let dry = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .args(["skills", "--global", "--dry-run", "--json"])
        .output()
        .expect("spawn scriber");
    assert!(dry.status.success(), "stderr: {}", stderr_of(&dry));
    let dry_json = json_of(&dry);
    assert_eq!(dry_json["dry_run"], true);
    assert!(!home.path().join(".claude/skills/scriber/SKILL.md").exists());

    // Real run writes ONLY to the installed harness dirs (+ ~/.codex/AGENTS.md)
    // and never creates unrequested dirs like ~/.cursor or ~/.kilocode.
    let live = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .args(["skills", "--global", "--json"])
        .output()
        .expect("spawn scriber");
    assert!(live.status.success(), "stderr: {}", stderr_of(&live));
    for expected in [
        ".claude/skills/scriber/SKILL.md",
        ".codex/skills/scriber/SKILL.md",
        ".codex/AGENTS.md",
        ".config/goose/skills/scriber/SKILL.md",
        ".qwen/skills/scriber/SKILL.md",
    ] {
        assert!(
            home.path().join(expected).exists(),
            "expected detected harness skill {expected}"
        );
    }
    for untouched in [".cursor", ".kilocode", ".factory", ".kiro", ".vibe"] {
        assert!(
            !home.path().join(untouched).exists(),
            "auto must not create unused harness dir {untouched}"
        );
    }
}

#[test]
fn skills_target_all_covers_all_harnesses_and_cwd_home_auto_globals() {
    let home = TempDir::new().unwrap();
    fs::create_dir_all(home.path().join(".claude")).unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();

    // Running bare `scriber skills` with CWD == $HOME automatically installs globally
    // instead of dropping project-shaped `./skills/scriber` into $HOME.
    let from_home = Command::new(BIN)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .args(["skills"])
        .output()
        .expect("spawn scriber");
    assert!(
        from_home.status.success(),
        "stderr: {}",
        stderr_of(&from_home)
    );
    assert!(stderr_of(&from_home).contains("running in $HOME"));
    assert!(home.path().join(".claude/skills/scriber/SKILL.md").exists());
    assert!(home.path().join(".codex/skills/scriber/SKILL.md").exists());
    assert!(
        !home.path().join("skills/scriber/SKILL.md").exists(),
        "must not drop project skills/scriber into $HOME"
    );

    // Explicit `--target all` covers every supported harness directory.
    let stage = TempDir::new().unwrap();
    let all_out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "all",
            "--dir",
            stage.path().to_str().unwrap(),
        ],
    );
    assert!(all_out.status.success(), "stderr: {}", stderr_of(&all_out));
    for rel in [
        ".claude/skills/scriber/SKILL.md",
        ".agents/skills/scriber/SKILL.md",
        ".codex/skills/scriber/SKILL.md",
        ".gemini/skills/scriber/SKILL.md",
        ".opencode/skills/scriber/SKILL.md",
        ".github/skills/scriber/SKILL.md",
        ".cursor/skills/scriber/SKILL.md",
        ".omp/agent/skills/scriber/SKILL.md",
        ".pi/skills/scriber/SKILL.md",
        "skills/scriber/SKILL.md",
        ".goose/skills/scriber/SKILL.md",
        ".qwen/skills/scriber/SKILL.md",
        ".factory/skills/scriber/SKILL.md",
        ".cline/skills/scriber/SKILL.md",
        ".roo/skills/scriber/SKILL.md",
        ".kilocode/skills/scriber/SKILL.md",
        ".continue/skills/scriber/SKILL.md",
        ".vibe/skills/scriber/SKILL.md",
        ".kiro/skills/scriber/SKILL.md",
        "AGENTS.md",
    ] {
        assert!(
            stage.path().join(rel).exists(),
            "--target all must write {rel}"
        );
    }
}

#[cfg(unix)]
#[test]
fn skills_deduplicates_symlinked_harness_directories() {
    use std::os::unix::fs::symlink;

    let home = TempDir::new().unwrap();
    let agents_skills = home.path().join(".agents/skills");
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&agents_skills).unwrap();
    fs::create_dir_all(&codex_dir).unwrap();
    symlink(&agents_skills, codex_dir.join("skills")).unwrap();

    let out = Command::new(BIN)
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("OPENCLAW_STATE_DIR")
        .args(["skills", "--global", "--target", "agents,codex", "--json"])
        .output()
        .expect("spawn scriber");
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    // Both targets map to the same physical SKILL.md, so it is written once.
    assert_eq!(v["created"].as_array().unwrap().len(), 1);
}

#[test]
fn skills_agents_md_splice_is_idempotent() {
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    let args = [
        "skills",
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
    // what `scriber skills --target claude-code` produces. Regenerate it
    // with `scriber skills --target claude-code --dir .`.
    let home = fixture_home();
    let out_dir = TempDir::new().unwrap();
    run(
        home.path(),
        &[
            "skills",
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
         `scriber skills --target claude-code --dir .`"
    );
}

#[test]
fn skills_conflict_completes_other_targets_and_protects_non_utf8_agents_md() {
    let home = fixture_home();
    let dir = TempDir::new().unwrap();
    let dir_str = dir.path().to_str().unwrap();

    // Pre-populate a customized .gemini skill; running multiple targets must
    // still write .claude and .pi, report the conflict in JSON, and exit nonzero.
    let gemini = dir.path().join(".gemini/skills/scriber/SKILL.md");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    fs::write(&gemini, "custom gemini skill\n").unwrap();

    let out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code,antigravity,pi",
            "--dir",
            dir_str,
            "--json",
        ],
    );
    assert!(!out.status.success(), "conflicts must exit non-zero");
    let v = json_of(&out);
    assert_eq!(v["created"].as_array().unwrap().len(), 2);
    assert_eq!(v["conflicts"].as_array().unwrap().len(), 1);
    assert!(dir.path().join(".claude/skills/scriber/SKILL.md").exists());
    assert!(dir.path().join(".pi/skills/scriber/SKILL.md").exists());
    assert_eq!(
        fs::read_to_string(&gemini).unwrap(),
        "custom gemini skill\n"
    );

    // Non-UTF-8 AGENTS.md must error instead of being silently wiped.
    let agents_md = dir.path().join("AGENTS.md");
    let latin1 = b"caf\xe9 notes\n";
    fs::write(&agents_md, latin1).unwrap();
    let non_utf8 = run(
        home.path(),
        &["skills", "--target", "agents-md", "--dir", dir_str],
    );
    assert!(
        !non_utf8.status.success(),
        "non-UTF-8 AGENTS.md must fail loudly"
    );
    assert_eq!(
        fs::read(&agents_md).unwrap(),
        latin1,
        "original non-UTF-8 bytes must stay intact"
    );
}

#[cfg(unix)]
#[test]
fn skills_fresh_relative_symlink_dedup_and_dangling_symlink_error() {
    use std::os::unix::fs::symlink;

    let home = fixture_home();
    let proj = TempDir::new().unwrap();
    fs::create_dir_all(proj.path().join(".agents/skills")).unwrap();
    fs::create_dir_all(proj.path().join(".claude")).unwrap();
    symlink("../.agents/skills", proj.path().join(".claude/skills")).unwrap();

    // Fresh relative-path install must deduplicate symlinked dirs on the first run.
    let out = Command::new(BIN)
        .current_dir(proj.path())
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--target", "claude-code,agents", "--json"])
        .output()
        .expect("spawn scriber");
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    assert_eq!(v["created"].as_array().unwrap().len(), 1);
    let written = fs::read_to_string(proj.path().join(".agents/skills/scriber/SKILL.md")).unwrap();
    assert!(
        written.contains("allowed-tools:"),
        "first target (claude-code) flavor must win without being overwritten by symlink alias"
    );

    // Dangling symlink must fail with a clear diagnostic in BOTH --dry-run and live mode.
    let broken = TempDir::new().unwrap();
    let skill_dir = broken.path().join(".claude/skills/scriber");
    fs::create_dir_all(&skill_dir).unwrap();
    symlink("/nonexistent/scriber-target", skill_dir.join("SKILL.md")).unwrap();
    for extra in [&["--dry-run"][..], &[][..]] {
        let mut args = vec![
            "skills",
            "--target",
            "claude-code",
            "--dir",
            broken.path().to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let res = run(home.path(), &args);
        assert!(!res.status.success(), "dangling symlink must fail");
        assert!(
            stderr_of(&res).contains("dangling symlink"),
            "expected dangling symlink diagnostic, got: {}",
            stderr_of(&res)
        );
    }
}

#[test]
fn skills_merge_args_openclaw_dir_and_codex_migration_note() {
    let home = fixture_home();
    let dir = TempDir::new().unwrap();
    let dir_str = dir.path().to_str().unwrap();

    // Flags passed before compatibility subcommand `install` are merged cleanly.
    let merged = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            dir_str,
            "install",
            "--json",
        ],
    );
    assert!(merged.status.success(), "stderr: {}", stderr_of(&merged));
    assert!(dir.path().join(".claude/skills/scriber/SKILL.md").exists());

    // Explicit `--global --dir X --target openclaw` keeps historical `X/skills/scriber` path.
    let oc = TempDir::new().unwrap();
    let oc_out = run(
        home.path(),
        &[
            "skills",
            "--global",
            "--target",
            "openclaw",
            "--dir",
            oc.path().to_str().unwrap(),
        ],
    );
    assert!(oc_out.status.success(), "stderr: {}", stderr_of(&oc_out));
    assert!(oc.path().join("skills/scriber/SKILL.md").exists());

    // Explicit `--target codex` emits migration note when `.agents/skills/scriber/SKILL.md` exists.
    let codex_dir = TempDir::new().unwrap();
    let cdir = codex_dir.path().to_str().unwrap();
    assert!(
        run(
            home.path(),
            &["skills", "--target", "agents", "--dir", cdir]
        )
        .status
        .success()
    );
    let codex_out = run(home.path(), &["skills", "--target", "codex", "--dir", cdir]);
    assert!(
        codex_out.status.success(),
        "stderr: {}",
        stderr_of(&codex_out)
    );
    assert!(
        stderr_of(&codex_out).contains("previously an alias for --target agents"),
        "expected codex migration note, got: {}",
        stderr_of(&codex_out)
    );

    // Repo with only `.github/workflows` must NOT auto-detect Copilot.
    let gh_repo = TempDir::new().unwrap();
    fs::create_dir_all(gh_repo.path().join(".github/workflows")).unwrap();
    let gh_out = run(
        home.path(),
        &["skills", "--dir", gh_repo.path().to_str().unwrap()],
    );
    assert!(gh_out.status.success(), "stderr: {}", stderr_of(&gh_out));
    assert!(
        !gh_repo
            .path()
            .join(".github/skills/scriber/SKILL.md")
            .exists(),
        ".github/workflows alone must not trigger Copilot skill install"
    );
}

#[cfg(unix)]
#[test]
fn skills_per_target_errors_still_finish_other_targets_and_cleanup_protects_symlinked_skill() {
    use std::os::unix::fs::symlink;

    let home = fixture_home();
    let dir = TempDir::new().unwrap();
    let dir_str = dir.path().to_str().unwrap();

    // Create a broken symlink for `.pi` while `.claude` is healthy:
    // `.claude` must still be written and `--json` must report both `created` and `errors`.
    let pi_dir = dir.path().join(".pi/skills/scriber");
    fs::create_dir_all(&pi_dir).unwrap();
    symlink("/nonexistent/pi-target", pi_dir.join("SKILL.md")).unwrap();

    let out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "pi,claude-code",
            "--dir",
            dir_str,
            "--json",
        ],
    );
    assert!(!out.status.success(), "per-target error must exit nonzero");
    let v = json_of(&out);
    assert_eq!(v["created"].as_array().unwrap().len(), 1);
    assert_eq!(v["errors"].as_array().unwrap().len(), 1);
    assert!(dir.path().join(".claude/skills/scriber/SKILL.md").exists());

    // If `skills/scriber` is a symlink to `skills/claudex`, legacy cleanup must NOT
    // delete `skills/claudex` and break the skill we just wrote!
    let sym = TempDir::new().unwrap();
    let claudex_dir = sym.path().join(".claude/skills/claudex");
    fs::create_dir_all(&claudex_dir).unwrap();
    symlink(&claudex_dir, sym.path().join(".claude/skills/scriber")).unwrap();
    let sym_out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            sym.path().to_str().unwrap(),
        ],
    );
    assert!(sym_out.status.success(), "stderr: {}", stderr_of(&sym_out));
    assert!(
        sym.path().join(".claude/skills/scriber/SKILL.md").exists(),
        "legacy cleanup must not delete the symlink target just written to"
    );

    // Conversely, a `claudex -> scriber` symlink IS unlinked cleanly while keeping `scriber/SKILL.md`.
    let rev = TempDir::new().unwrap();
    let scriber_dir = rev.path().join(".claude/skills/scriber");
    fs::create_dir_all(&scriber_dir).unwrap();
    symlink(&scriber_dir, rev.path().join(".claude/skills/claudex")).unwrap();
    let rev_out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            rev.path().to_str().unwrap(),
        ],
    );
    assert!(rev_out.status.success(), "stderr: {}", stderr_of(&rev_out));
    assert!(
        fs::symlink_metadata(rev.path().join(".claude/skills/claudex")).is_err(),
        "claudex -> scriber symlink must be removed"
    );
    assert!(rev.path().join(".claude/skills/scriber/SKILL.md").exists());

    // Legacy `claudex/SKILL.md` MUST survive when writing `scriber/SKILL.md` fails
    // (dangling symlink) OR conflicts (locally customized file without --force).
    let fail_dir = TempDir::new().unwrap();
    let claudex_old = fail_dir.path().join(".claude/skills/claudex/SKILL.md");
    fs::create_dir_all(claudex_old.parent().unwrap()).unwrap();
    fs::write(&claudex_old, "legacy claudex skill\n").unwrap();
    let custom_scriber = fail_dir.path().join(".claude/skills/scriber/SKILL.md");
    fs::create_dir_all(custom_scriber.parent().unwrap()).unwrap();
    fs::write(&custom_scriber, "custom scriber skill\n").unwrap();

    let conflict_run = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            fail_dir.path().to_str().unwrap(),
        ],
    );
    assert!(!conflict_run.status.success());
    assert!(
        claudex_old.exists(),
        "legacy claudex skill must survive when scriber skill conflicts"
    );

    fs::remove_file(&custom_scriber).unwrap();
    symlink("/nonexistent/broken", &custom_scriber).unwrap();
    let err_run = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            fail_dir.path().to_str().unwrap(),
        ],
    );
    assert!(!err_run.status.success());
    assert!(
        claudex_old.exists(),
        "legacy claudex skill must survive when scriber skill fails to write"
    );
}

#[cfg(unix)]
#[test]
fn skills_chained_symlinks_and_failed_shared_or_cross_targets_preserve_legacy() {
    use std::os::unix::fs::symlink;

    let home = fixture_home();

    // Chained symlink (`scriber -> claudex -> dotfiles/skill`): `claudex` must NOT
    // be unlinked, and `scriber/SKILL.md` must still resolve and be readable!
    let chain = TempDir::new().unwrap();
    let dotfiles = chain.path().join("dotfiles/skill");
    fs::create_dir_all(&dotfiles).unwrap();
    let skills_root = chain.path().join(".claude/skills");
    fs::create_dir_all(&skills_root).unwrap();
    symlink(&dotfiles, skills_root.join("claudex")).unwrap();
    symlink("claudex", skills_root.join("scriber")).unwrap();
    let chain_out = run(
        home.path(),
        &[
            "skills",
            "--target",
            "claude-code",
            "--dir",
            chain.path().to_str().unwrap(),
        ],
    );
    assert!(
        chain_out.status.success(),
        "stderr: {}",
        stderr_of(&chain_out)
    );
    assert!(
        skills_root.join("scriber/SKILL.md").exists(),
        "chained scriber -> claudex -> dotfiles symlink must remain intact"
    );

    // Shared physical path + cross-target failure:
    // 1. `~/.codex/skills/scriber -> ~/.agents/skills/scriber`: if `agents` conflicts,
    //    `codex` inherits failure and `~/.codex/skills/claudex` survives.
    let shared_home = TempDir::new().unwrap();
    let a_scriber = shared_home.path().join(".agents/skills/scriber");
    fs::create_dir_all(&a_scriber).unwrap();
    fs::write(a_scriber.join("SKILL.md"), "custom agents skill\n").unwrap();
    let c_skills = shared_home.path().join(".codex/skills");
    fs::create_dir_all(c_skills.join("claudex")).unwrap();
    fs::write(c_skills.join("claudex/SKILL.md"), "old codex claudex\n").unwrap();
    symlink(&a_scriber, c_skills.join("scriber")).unwrap();
    let shared_run = Command::new(BIN)
        .env("HOME", shared_home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "agents,codex"])
        .output()
        .expect("spawn scriber");
    assert!(!shared_run.status.success());
    assert!(
        c_skills.join("claudex/SKILL.md").exists(),
        "shared-path failure must protect ~/.codex/skills/claudex"
    );

    // 2. Cross-target failure: `agents` succeeds, `codex` fails on dangling symlink
    //    -> `agents` cross-target cleanup must NOT delete `~/.codex/skills/claudex`!
    //    AND 1 conflict + 1 error prints the concrete error details in human output!
    let cross_home = TempDir::new().unwrap();
    fs::create_dir_all(cross_home.path().join(".agents")).unwrap();
    let cc_skills = cross_home.path().join(".codex/skills");
    fs::create_dir_all(cc_skills.join("claudex")).unwrap();
    fs::write(cc_skills.join("claudex/SKILL.md"), "old codex claudex\n").unwrap();
    fs::create_dir_all(cc_skills.join("scriber")).unwrap();
    symlink(
        "/nonexistent/codex-broken",
        cc_skills.join("scriber/SKILL.md"),
    )
    .unwrap();
    let claude_custom = cross_home.path().join(".claude/skills/scriber/SKILL.md");
    fs::create_dir_all(claude_custom.parent().unwrap()).unwrap();
    fs::write(&claude_custom, "custom claude\n").unwrap();
    let cross_run = Command::new(BIN)
        .env("HOME", cross_home.path())
        .env("NO_COLOR", "1")
        .args(["skills", "--global", "--target", "claude-code,agents,codex"])
        .output()
        .expect("spawn scriber");
    assert!(!cross_run.status.success());
    assert!(
        cc_skills.join("claudex/SKILL.md").exists(),
        "agents cross-target cleanup must not delete codex legacy skill when codex failed"
    );
    assert!(
        stdout_of(&cross_run).contains("dangling symlink"),
        "1 error + 1 conflict must still print concrete error detail in human output:\n{}",
        stdout_of(&cross_run)
    );
}
