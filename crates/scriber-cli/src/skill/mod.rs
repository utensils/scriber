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

mod targets;
pub mod templates;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::cli::{SkillArgs, SkillCommand};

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
enum WriteOutcome {
    Created,
    Updated,
    Unchanged,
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
    let top_is_default = top.target == [crate::cli::SkillTarget::Auto];
    let sub_is_default = sub.target == [crate::cli::SkillTarget::Auto];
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
    if mode == Mode::Install && !args.global && args.dir.is_none() && targets::cwd_is_home() {
        args.global = true;
        if !args.json {
            eprintln!(
                "note: running in $HOME — installing globally to detected harness directories (pass --dir . to force project layout)."
            );
        }
    }

    let resolved_targets = targets::expand_targets(mode, &args)?;
    let command_list = templates::command_list(root);

    let mut artifacts = Vec::new();
    let mut legacy_cleanups = Vec::new();
    for target in &resolved_targets {
        artifacts.extend(targets::plan_target(*target, mode, &args, &command_list)?);
        if mode == Mode::Install {
            legacy_cleanups.extend(targets::plan_legacy_cleanup(*target, &args)?);
        }
    }

    // Deduplicate physical targets when two harness skill dirs are symlinked
    // to each other (e.g. `~/.codex/skills/scriber -> ~/.agents/skills/scriber`).
    let mut seen_physical: BTreeSet<PathBuf> = BTreeSet::new();
    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut unchanged = Vec::new();

    for artifact in &artifacts {
        let phys = canonical_or_lexical(&artifact.path);
        if !seen_physical.insert(phys) {
            continue;
        }
        let outcome = write_artifact(artifact, args.force, args.dry_run)?;
        let display = artifact.path.display().to_string();
        match outcome {
            WriteOutcome::Created => created.push(display),
            WriteOutcome::Updated => updated.push(display),
            WriteOutcome::Unchanged => unchanged.push(display),
        }
    }

    let mut removed = Vec::new();
    for cleanup in &legacy_cleanups {
        if let Some(path) = apply_legacy_cleanup(cleanup, args.dry_run)? {
            let rendered = path.display().to_string();
            if !removed.contains(&rendered) {
                removed.push(rendered);
            }
        }
    }

    render_summary(
        args.json,
        mode,
        args.dry_run,
        &created,
        &updated,
        &unchanged,
        &removed,
    );
    Ok(())
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(pc) = fs::canonicalize(parent)
    {
        return pc.join(name);
    }
    path.to_path_buf()
}

fn apply_legacy_cleanup(cleanup: &LegacyCleanup, dry_run: bool) -> Result<Option<PathBuf>> {
    match cleanup {
        LegacyCleanup::SkillDir(dir) => cleanup_legacy_skill_dir(dir, dry_run),
        LegacyCleanup::PluginDir(dir) => cleanup_legacy_plugin_dir(dir, dry_run),
    }
}

fn cleanup_legacy_skill_dir(dir: &Path, dry_run: bool) -> Result<Option<PathBuf>> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() {
        if !dry_run {
            fs::remove_file(dir).with_context(|| {
                format!("could not remove legacy skill symlink {}", dir.display())
            })?;
        }
        return Ok(Some(dir.to_path_buf()));
    }
    if !meta.is_dir() {
        return Ok(None);
    }

    let skill_md = dir.join("SKILL.md");
    if fs::symlink_metadata(&skill_md).is_err() {
        return Ok(None);
    }

    if dry_run {
        return Ok(Some(dir.to_path_buf()));
    }
    fs::remove_file(&skill_md)
        .with_context(|| format!("could not remove legacy skill {}", skill_md.display()))?;
    if fs::remove_dir(dir).is_ok() {
        Ok(Some(dir.to_path_buf()))
    } else {
        Ok(Some(skill_md))
    }
}

fn cleanup_legacy_plugin_dir(dir: &Path, dry_run: bool) -> Result<Option<PathBuf>> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Ok(None);
    }

    let manifest = dir.join(".claude-plugin").join("plugin.json");
    let skill_md = dir.join("skills").join("claudex").join("SKILL.md");
    let present: Vec<&PathBuf> = [&manifest, &skill_md]
        .into_iter()
        .filter(|p| fs::symlink_metadata(p).is_ok())
        .collect();
    if present.is_empty() {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some(dir.to_path_buf()));
    }

    let mut last_removed = None;
    for file in present {
        fs::remove_file(file)
            .with_context(|| format!("could not remove legacy plugin file {}", file.display()))?;
        last_removed = Some(file.to_path_buf());
    }
    for sub in [
        dir.join("skills").join("claudex"),
        dir.join("skills"),
        dir.join(".claude-plugin"),
    ] {
        let _ = fs::remove_dir(sub);
    }
    if fs::remove_dir(dir).is_ok() {
        Ok(Some(dir.to_path_buf()))
    } else {
        Ok(last_removed)
    }
}

fn write_artifact(artifact: &Artifact, force: bool, dry_run: bool) -> Result<WriteOutcome> {
    match &artifact.content {
        Content::Text(text) => write_managed_file(&artifact.path, text.as_bytes(), force, dry_run),
        Content::AgentsBlock(block) => splice_agents(&artifact.path, block, dry_run),
    }
}

/// Write a managed skill or manifest file:
/// - New file → `Created`
/// - Byte-identical existing file → `Unchanged`
/// - Unmodified scriber-managed file (valid SHA-256 marker or legacy pre-marker
///   scriber template) → `Updated` automatically without `--force`
/// - User-customized or unrelated file → error unless `--force` is passed
fn write_managed_file(
    path: &Path,
    new_bytes: &[u8],
    force: bool,
    dry_run: bool,
) -> Result<WriteOutcome> {
    let outcome = if path.exists() {
        let existing =
            fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
        if existing == new_bytes {
            return Ok(WriteOutcome::Unchanged);
        }
        if !force && !is_unmodified_managed_file(path, &existing) {
            bail!(
                "{} has local customizations (use --force to overwrite)",
                path.display()
            );
        }
        WriteOutcome::Updated
    } else {
        WriteOutcome::Created
    };

    if !dry_run {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::write(path, new_bytes)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(outcome)
}

/// Check whether `existing` is an unmodified scriber-managed file that can be
/// safely auto-updated without `--force`.
pub fn is_unmodified_managed_file(path: &Path, existing: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(existing) else {
        return false;
    };
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        return is_unmodified_managed_plugin_json(text);
    }
    is_unmodified_managed_skill_md(text)
}

fn is_unmodified_managed_skill_md(text: &str) -> bool {
    let trimmed = text.trim_end_matches('\n');
    if let Some(marker_pos) = trimmed.rfind(templates::MANAGED_MARKER_PREFIX) {
        let tail = &trimmed[marker_pos + templates::MANAGED_MARKER_PREFIX.len()..];
        let Some(recorded_hash) = tail.strip_suffix(templates::MANAGED_MARKER_SUFFIX) else {
            return false;
        };
        let body = trimmed[..marker_pos].strip_suffix('\n').unwrap_or("");
        return !recorded_hash.is_empty() && templates::short_sha256(body) == recorded_hash;
    }

    // Legacy pre-marker upgrade path (v0.1–v0.23 scriber skills): must match
    // our exact frontmatter header, title, and unedited command footer so
    // custom user files or edited skills are never clobbered silently.
    text.starts_with("---\nname: scriber\n")
        && text.contains("# scriber — ")
        && text.contains("Run `scriber <command> --help` for full flags.")
        && text.contains("## Agent Guardrails")
}

fn is_unmodified_managed_plugin_json(text: &str) -> bool {
    let Ok(mut val) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(obj) = val.as_object_mut() else {
        return false;
    };
    if let Some(recorded) = obj
        .remove("_scriber_managed")
        .and_then(|v| v.as_str().map(str::to_string))
    {
        let canonical = serde_json::to_string_pretty(&val).unwrap_or_default();
        return !recorded.is_empty() && templates::short_sha256(&canonical) == recorded;
    }
    // Legacy pre-marker scriber plugin.json.
    obj.get("name").and_then(Value::as_str) == Some("scriber")
        && obj.get("repository").and_then(Value::as_str)
            == Some("https://github.com/utensils/scriber")
}

const LEGACY_AGENTS_START: &str = "<!-- claudex:start -->";
const LEGACY_AGENTS_END: &str = "<!-- claudex:end -->";

fn splice_agents(path: &Path, block: &str, dry_run: bool) -> Result<WriteOutcome> {
    let existed = path.exists();
    let existing = fs::read_to_string(path).unwrap_or_default();

    let scriber_span = find_marked_span(&existing, templates::AGENTS_START, templates::AGENTS_END);
    let legacy_span = find_marked_span(&existing, LEGACY_AGENTS_START, LEGACY_AGENTS_END);

    let updated = match (scriber_span, legacy_span) {
        (Some((start, end)), None) | (None, Some((start, end))) => {
            format!("{}{}{}", &existing[..start], block, &existing[end..])
        }
        (Some((s_start, s_end)), Some((l_start, l_end))) => {
            let mut text = if s_start > l_start {
                let without_scriber =
                    format!("{}{}{}", &existing[..s_start], block, &existing[s_end..]);
                strip_span(&without_scriber, l_start, l_end)
            } else {
                let without_legacy = strip_span(&existing, l_start, l_end);
                let (ns, ne) = find_marked_span(
                    &without_legacy,
                    templates::AGENTS_START,
                    templates::AGENTS_END,
                )
                .unwrap_or((s_start, s_end));
                format!(
                    "{}{}{}",
                    &without_legacy[..ns],
                    block,
                    &without_legacy[ne..]
                )
            };
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text
        }
        (None, None) if existing.trim().is_empty() => format!("{block}\n"),
        (None, None) => format!("{}\n\n{block}\n", existing.trim_end()),
    };

    if existed && updated == existing {
        return Ok(WriteOutcome::Unchanged);
    }
    if !dry_run {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::write(path, updated).with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(if existed {
        WriteOutcome::Updated
    } else {
        WriteOutcome::Created
    })
}

fn find_marked_span(text: &str, start_marker: &str, end_marker: &str) -> Option<(usize, usize)> {
    let start = text.find(start_marker)?;
    let end = text[start..].find(end_marker)? + start;
    (end > start).then_some((start, end + end_marker.len()))
}

fn strip_span(text: &str, start: usize, end: usize) -> String {
    let before = text[..start].trim_end();
    let after = text[end..].trim_start();
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => after.to_string(),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}"),
    }
}

fn render_summary(
    json: bool,
    mode: Mode,
    dry_run: bool,
    created: &[String],
    updated: &[String],
    unchanged: &[String],
    removed: &[String],
) {
    let hint = (mode == Mode::Generate).then(install_hint);
    let mut written = Vec::with_capacity(created.len() + updated.len());
    written.extend(created.iter().cloned());
    written.extend(updated.iter().cloned());

    if json {
        let mut payload = json!({
            "mode": mode.label(),
            "dry_run": dry_run,
            "written": written,
            "created": created,
            "updated": updated,
            "unchanged": unchanged,
        });
        if !removed.is_empty() {
            payload["removed"] = json!(removed);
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
        for path in created {
            println!("  + {path}");
        }
        for path in updated {
            println!("  ~ {path}");
        }
    }
    if !unchanged.is_empty() {
        println!(
            "{} {} file(s) already up to date:",
            if dry_run { "Would skip" } else { "Up to date" },
            unchanged.len()
        );
        for path in unchanged {
            println!("  = {path}");
        }
    }
    if !removed.is_empty() {
        println!();
        println!(
            "{} {} legacy claudex skill path(s):",
            if dry_run { "Would remove" } else { "Removed" },
            removed.len()
        );
        for path in removed {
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
