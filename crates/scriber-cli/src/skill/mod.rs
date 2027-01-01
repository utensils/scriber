//! `scriber skills` — install or update the agent skill describing scriber.
//!
//! One unified command (`scriber skills`) installs or updates skill files across
//! coding harnesses, automatically detecting installed harnesses in `--global`
//! mode (and auto-enabling `--global` when invoked from `$HOME`).
//!
//! Generated `SKILL.md` and `plugin.json` files embed a managed SHA-256
//! fingerprint so unmodified scriber skills update cleanly without `--force`,
//! while locally customized files are detected and protected unless `--force`
//! is supplied. Legacy `install` and `generate` subcommands remain available as
//! hidden compatibility aliases.

mod fs_ops;
mod targets;
pub mod templates;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::cli::{SkillArgs, SkillCommand, SkillTarget};
pub use fs_ops::is_unmodified_managed_file;
use fs_ops::{apply_legacy_cleanup, canonical_or_lexical, check_dangling_symlinks, write_artifact};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Generate,
    Install,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Generate => "generate",
            Mode::Install => "install",
        }
    }
}

pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) content: Content,
}

pub(super) enum LegacyCleanup {
    SkillDir(PathBuf),
    PluginDir(PathBuf),
}

pub(super) enum Content {
    Text(String),
    AgentsBlock(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteOutcome {
    Created,
    Updated,
    Unchanged,
    Conflict,
}

#[derive(Default)]
struct RunState {
    seen_physical: BTreeMap<PathBuf, bool>,
    attempted_paths: Vec<PathBuf>,
    created: Vec<String>,
    updated: Vec<String>,
    unchanged: Vec<String>,
    conflicts: Vec<String>,
    errors: Vec<String>,
    removed: Vec<String>,
    target_cleanups: Vec<(SkillTarget, Vec<LegacyCleanup>)>,
    failed_targets: Vec<SkillTarget>,
}

/// Entry point dispatched from `main` for bare `scriber skills [ARGS]` or
/// compatibility subcommands `install` / `generate`.
pub fn execute_or_default(
    command: Option<SkillCommand>,
    top_args: SkillArgs,
    root: &clap::Command,
) -> Result<()> {
    match command {
        Some(SkillCommand::Generate(sub_args)) => execute(
            SkillCommand::Generate(merge_skill_args(top_args, sub_args)),
            root,
        ),
        Some(SkillCommand::Install(sub_args)) => execute(
            SkillCommand::Install(merge_skill_args(top_args, sub_args)),
            root,
        ),
        None => run_with_mode(Mode::Install, top_args, root),
    }
}

fn merge_skill_args(top: SkillArgs, mut sub: SkillArgs) -> SkillArgs {
    let top_is_default = top.target == [SkillTarget::Auto];
    let sub_is_default = sub.target == [SkillTarget::Auto];
    if sub_is_default && !top_is_default {
        sub.target = top.target;
    } else if !top_is_default && !sub_is_default {
        let mut combined = top.target;
        combined.extend(sub.target);
        sub.target = combined;
    }
    sub.dir = sub.dir.or(top.dir);
    sub.global = sub.global || top.global;
    sub.force = sub.force || top.force;
    sub.dry_run = sub.dry_run || top.dry_run;
    sub.json = sub.json || top.json;
    sub
}

/// Entry point for explicit `SkillCommand` compatibility subcommands.
pub fn execute(command: SkillCommand, root: &clap::Command) -> Result<()> {
    let (mode, args) = match command {
        SkillCommand::Generate(args) => (Mode::Generate, args),
        SkillCommand::Install(args) => (Mode::Install, args),
    };
    if mode == Mode::Generate && !args.json {
        eprintln!(
            "note: `scriber skills generate` is deprecated; use `scriber skills --dir <path>` or `scriber skills --dry-run`."
        );
    }
    run_with_mode(mode, args, root)
}

fn run_with_mode(mode: Mode, mut args: SkillArgs, root: &clap::Command) -> Result<()> {
    let plugin_only =
        !args.target.is_empty() && args.target.iter().all(|t| *t == SkillTarget::Plugin);
    if mode == Mode::Install
        && !args.global
        && args.dir.is_none()
        && !plugin_only
        && targets::cwd_is_home()
    {
        args.global = true;
        if !args.json {
            eprintln!(
                "note: running in $HOME — installing globally to detected harness directories (pass --dir . to force project layout)."
            );
        }
    }

    let resolved_targets = targets::expand_targets(mode, &args)?;
    let command_list = templates::command_list(root);
    let mut state = RunState::default();

    for &target in &resolved_targets {
        process_target(target, mode, &args, &command_list, &mut state)?;
    }
    run_cleanups(&args, &mut state);
    maybe_print_codex_note(mode, &args, &resolved_targets, &state);
    render_summary(args.json, mode, args.global, args.dry_run, &state);
    finalize_status(&state)
}

fn process_target(
    target: SkillTarget,
    mode: Mode,
    args: &SkillArgs,
    command_list: &str,
    state: &mut RunState,
) -> Result<()> {
    let target_artifacts = targets::plan_target(target, mode, args, command_list)?;
    let mut target_ok = true;
    for artifact in &target_artifacts {
        state.attempted_paths.push(artifact.path.clone());
        if let Err(err) = check_dangling_symlinks(&artifact.path) {
            state.errors.push(format!("{err:#}"));
            target_ok = false;
            continue;
        }
        let phys = canonical_or_lexical(&artifact.path);
        if let Some(&prev_ok) = state.seen_physical.get(&phys) {
            if !prev_ok {
                target_ok = false;
            }
            continue;
        }
        let display = artifact.path.display().to_string();
        let ok = match write_artifact(artifact, args.force, args.dry_run) {
            Ok(WriteOutcome::Created) => {
                state.created.push(display);
                true
            }
            Ok(WriteOutcome::Updated) => {
                state.updated.push(display);
                true
            }
            Ok(WriteOutcome::Unchanged) => {
                state.unchanged.push(display);
                true
            }
            Ok(WriteOutcome::Conflict) => {
                state.conflicts.push(display);
                false
            }
            Err(err) => {
                state.errors.push(format!("{err:#}"));
                false
            }
        };
        state.seen_physical.insert(phys, ok);
        if !ok {
            target_ok = false;
        }
    }
    if !target_ok {
        state.failed_targets.push(target);
    } else if mode == Mode::Install {
        state
            .target_cleanups
            .push((target, targets::plan_legacy_cleanup(target, args)?));
    }
    Ok(())
}

fn run_cleanups(args: &SkillArgs, state: &mut RunState) {
    // Protect EVERY attempted artifact (including conflicted/failed targets)
    // from being deleted by another target's legacy `claudex` cleanup. Also
    // protect `~/.codex/skills/scriber/SKILL.md` so `--global --target agents`
    // never breaks an unselected `~/.codex/skills/scriber -> claudex` symlink.
    let all_physical: BTreeSet<PathBuf> = state.seen_physical.keys().cloned().collect();
    let codex_legacy_dir = targets::codex_legacy_claudex_dir(args).ok();
    let mut protected_paths = state.attempted_paths.clone();
    if let Ok(codex_skill) = targets::codex_skill_path(args) {
        protected_paths.push(codex_skill);
    }
    for (owner, cleanups) in &state.target_cleanups {
        for cleanup in cleanups {
            // If `agents` queued cross-target cleanup for `~/.codex/skills/claudex`,
            // skip it whenever `codex` itself was resolved and failed.
            if *owner == SkillTarget::Agents
                && state.failed_targets.contains(&SkillTarget::Codex)
                && let LegacyCleanup::SkillDir(dir) = cleanup
                && codex_legacy_dir.as_deref() == Some(dir.as_path())
            {
                continue;
            }
            match apply_legacy_cleanup(cleanup, &all_physical, &protected_paths, args.dry_run) {
                Ok(Some(path)) => {
                    let rendered = path.display().to_string();
                    if !state.removed.contains(&rendered) {
                        state.removed.push(rendered);
                    }
                }
                Ok(None) => {}
                Err(err) => state.errors.push(format!("{err:#}")),
            }
        }
    }
}

fn maybe_print_codex_note(
    mode: Mode,
    args: &SkillArgs,
    resolved_targets: &[SkillTarget],
    state: &RunState,
) {
    if !args.json
        && args.target.contains(&SkillTarget::Codex)
        && !resolved_targets.contains(&SkillTarget::Agents)
        && let Ok(agents_path) = targets::agents_skill_path(mode, args)
        && agents_path.exists()
        && !state
            .seen_physical
            .contains_key(&canonical_or_lexical(&agents_path))
    {
        eprintln!(
            "note: --target codex now installs to .codex/skills/scriber/SKILL.md (previously an alias for --target agents); existing {} was left untouched — pass --target agents,codex to update both.",
            agents_path.display()
        );
    }
}

fn finalize_status(state: &RunState) -> Result<()> {
    if !state.errors.is_empty() && !state.conflicts.is_empty() {
        bail!(
            "{} error(s) and {} locally customized file(s) (use --force to overwrite)",
            state.errors.len(),
            state.conflicts.len()
        );
    }
    if state.errors.len() == 1 {
        bail!("{}", state.errors[0]);
    }
    if !state.errors.is_empty() {
        bail!("{} operation(s) failed", state.errors.len());
    }
    if !state.conflicts.is_empty() {
        bail!(
            "{} file(s) have local customizations (use --force to overwrite)",
            state.conflicts.len()
        );
    }
    Ok(())
}

fn render_summary(json: bool, mode: Mode, global: bool, dry_run: bool, state: &RunState) {
    let hint = (mode == Mode::Generate).then(install_hint);
    let mut written = Vec::with_capacity(state.created.len() + state.updated.len());
    written.extend(state.created.iter().cloned());
    written.extend(state.updated.iter().cloned());

    if json {
        let mut payload = json!({
            "mode": mode.label(),
            "global": global,
            "dry_run": dry_run,
            "written": written,
            "created": state.created,
            "updated": state.updated,
            "unchanged": state.unchanged,
        });
        if !state.conflicts.is_empty() {
            payload["conflicts"] = json!(state.conflicts);
        }
        if !state.errors.is_empty() {
            payload["errors"] = json!(state.errors);
        }
        if !state.removed.is_empty() {
            payload["removed"] = json!(state.removed);
        }
        if let Some(hint) = &hint {
            payload["hint"] = Value::String(hint.clone());
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return;
    }

    let prefix = if dry_run { "Would write" } else { "Wrote" };
    if !written.is_empty() {
        println!("{prefix} {} file(s):", written.len());
        for path in &state.created {
            println!("  + {path}");
        }
        for path in &state.updated {
            println!("  ~ {path}");
        }
    }
    if !state.unchanged.is_empty() {
        if dry_run {
            println!(
                "Would skip {} file(s) already up to date:",
                state.unchanged.len()
            );
        } else {
            println!("{} file(s) already up to date:", state.unchanged.len());
        }
        for path in &state.unchanged {
            println!("  = {path}");
        }
    }
    if !state.conflicts.is_empty() {
        println!(
            "Skipped {} locally customized file(s) (use --force to overwrite):",
            state.conflicts.len()
        );
        for path in &state.conflicts {
            println!("  ! {path}");
        }
    }
    if state.errors.len() > 1 || (!state.errors.is_empty() && !state.conflicts.is_empty()) {
        println!("Failed {} operation(s):", state.errors.len());
        for err in &state.errors {
            println!("  x {err}");
        }
    }
    if !state.removed.is_empty() {
        println!();
        println!(
            "{} {} legacy claudex skill path(s):",
            if dry_run { "Would remove" } else { "Removed" },
            state.removed.len()
        );
        for path in &state.removed {
            println!("  - {path}");
        }
    }
    if let Some(hint) = &hint {
        println!();
        println!("{hint}");
    }
}

fn install_hint() -> String {
    "These files are staged for review. Install directly into your harnesses with \
     `scriber skills` (or `scriber skills --global` for user-level config)."
        .to_string()
}
