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
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::cli::{SkillArgs, SkillCommand, SkillTarget};

/// Exact 16-hex SHA-256 fingerprints of unmodified pre-marker `SKILL.md`
/// outputs shipped in `v0.17.0`–`v0.23.0` (across all flavors) so upgrades
/// from earlier releases succeed automatically without `--force`, while ANY
/// user edit to a legacy skill is detected and protected.
const LEGACY_SKILL_SHA256S: &[&str] = &[
    "86c03d6f51002375", // v0.23.0 (claude)
    "52abea6c64976a60", // v0.23.0 (agents)
    "408e932fbc022884", // v0.23.0 (pi)
    "f539b791d1c29f2a", // v0.22.0–v0.22.1 (claude)
    "645c7d1e7fd3ffce", // v0.22.0–v0.22.1 (agents)
    "a5f0ea3dfd842b6c", // v0.22.0–v0.22.1 (pi)
    "0295bf0fa7c8734b", // v0.20.0–v0.21.0 (claude)
    "3db1f2c0689ca1cc", // v0.20.0–v0.21.0 (agents)
    "509ac8993b06db2a", // v0.20.0–v0.21.0 (pi)
    "af27b2ad36e8ad9e", // v0.17.0–v0.19.0 (claude)
    "58c1c8a1ac043c8f", // v0.17.0–v0.19.0 (agents)
    "c16063028ee43c90", // v0.17.0–v0.19.0 (pi)
];

/// Exact 16-hex SHA-256 fingerprints of unmodified pre-marker `plugin.json`
/// manifests shipped in `v0.17.0`–`v0.23.0`.
const LEGACY_PLUGIN_SHA256S: &[&str] = &[
    "faaa742480c8608a", // v0.23.0
    "cde3a85efe208f9b", // v0.22.1
    "1d51449ea8cf8fc6", // v0.22.0
    "838b1921b29ac719", // v0.21.0
    "fc653e81ea756ede", // v0.20.0
    "71727b4b93f9bc93", // v0.19.0
    "73da63e73d8514e1", // v0.18.3
    "590dcfb65e8a56a9", // v0.18.2
    "658c489678dc02a7", // v0.18.1
    "b096b5138636d684", // v0.18.0
    "2a60eeec01cf629b", // v0.17.1
    "b24ac381c4ac40e5", // v0.17.0
];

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
    Conflict,
}

struct SummaryLists<'a> {
    created: &'a [String],
    updated: &'a [String],
    unchanged: &'a [String],
    conflicts: &'a [String],
    errors: &'a [String],
    removed: &'a [String],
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

    let mut seen_physical: BTreeSet<PathBuf> = BTreeSet::new();
    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut unchanged = Vec::new();
    let mut conflicts = Vec::new();
    let mut errors = Vec::new();
    let mut pending_cleanups: Vec<LegacyCleanup> = Vec::new();

    for target in &resolved_targets {
        let target_artifacts = targets::plan_target(*target, mode, &args, &command_list)?;
        let mut target_ok = true;
        for artifact in &target_artifacts {
            if let Err(err) = check_dangling_symlinks(&artifact.path) {
                errors.push(format!("{err:#}"));
                target_ok = false;
                continue;
            }
            let phys = canonical_or_lexical(&artifact.path);
            if !seen_physical.insert(phys) {
                continue;
            }
            let display = artifact.path.display().to_string();
            match write_artifact(artifact, args.force, args.dry_run) {
                Ok(WriteOutcome::Created) => created.push(display),
                Ok(WriteOutcome::Updated) => updated.push(display),
                Ok(WriteOutcome::Unchanged) => unchanged.push(display),
                Ok(WriteOutcome::Conflict) => {
                    conflicts.push(display);
                    target_ok = false;
                }
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    target_ok = false;
                }
            }
        }
        // Only remove legacy `claudex` files for a target when every artifact
        // for that target succeeded cleanly (never leave a harness skill-less
        // on error or conflict).
        if mode == Mode::Install && target_ok {
            pending_cleanups.extend(targets::plan_legacy_cleanup(*target, &args)?);
        }
    }

    let mut removed = Vec::new();
    for cleanup in &pending_cleanups {
        match apply_legacy_cleanup(cleanup, &seen_physical, args.dry_run) {
            Ok(Some(path)) => {
                let rendered = path.display().to_string();
                if !removed.contains(&rendered) {
                    removed.push(rendered);
                }
            }
            Ok(None) => {}
            Err(err) => errors.push(format!("{err:#}")),
        }
    }

    if !args.json
        && args.target.contains(&SkillTarget::Codex)
        && !resolved_targets.contains(&SkillTarget::Agents)
        && let Ok(agents_path) = targets::agents_skill_path(mode, &args)
        && agents_path.exists()
        && !seen_physical.contains(&canonical_or_lexical(&agents_path))
    {
        eprintln!(
            "note: --target codex now installs to .codex/skills/scriber/SKILL.md (previously an alias for --target agents); existing {} was left untouched — pass --target agents,codex to update both.",
            agents_path.display()
        );
    }

    render_summary(
        args.json,
        mode,
        args.global,
        args.dry_run,
        &SummaryLists {
            created: &created,
            updated: &updated,
            unchanged: &unchanged,
            conflicts: &conflicts,
            errors: &errors,
            removed: &removed,
        },
    );

    if !errors.is_empty() && !conflicts.is_empty() {
        bail!(
            "{} error(s) and {} locally customized file(s) (use --force to overwrite)",
            errors.len(),
            conflicts.len()
        );
    }
    if errors.len() == 1 {
        bail!("{}", errors[0]);
    }
    if !errors.is_empty() {
        bail!("{} operation(s) failed", errors.len());
    }
    if !conflicts.is_empty() {
        bail!(
            "{} file(s) have local customizations (use --force to overwrite)",
            conflicts.len()
        );
    }
    Ok(())
}

/// Resolve `path` to a stable physical path even when the file or several
/// intermediate directories do not exist yet, by canonicalizing the nearest
/// existing ancestor and re-appending the remaining lexical components.
fn canonical_or_lexical(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let mut cursor = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(cursor) {
            let mut out = canon;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return normalize_lexical(&out);
        }
        let Some(name) = cursor.file_name() else {
            return normalize_lexical(&abs);
        };
        suffix.push(name.to_os_string());
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
            _ => return normalize_lexical(&abs),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Reject dangling symlinks at `path` or any of its existing ancestors in both
/// `--dry-run` and live modes so broken links fail with a clear diagnostic.
fn check_dangling_symlinks(path: &Path) -> Result<()> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            break;
        }
        if let Ok(meta) = fs::symlink_metadata(p)
            && meta.file_type().is_symlink()
            && !p.exists()
        {
            bail!(
                "{} is a dangling symlink (remove or fix it before running `scriber skills`)",
                p.display()
            );
        }
        cur = p.parent();
    }
    Ok(())
}

fn dir_contains_written_artifact(dir: &Path, seen_physical: &BTreeSet<PathBuf>) -> bool {
    let canon = canonical_or_lexical(dir);
    seen_physical.iter().any(|p| p.starts_with(&canon))
}

fn apply_legacy_cleanup(
    cleanup: &LegacyCleanup,
    seen_physical: &BTreeSet<PathBuf>,
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    match cleanup {
        LegacyCleanup::SkillDir(dir) => {
            // If `claudex` is itself a symlink (e.g. `claudex -> scriber`),
            // unlinking the symlink removes only the alias and never touches
            // the target `scriber/` directory.
            let is_symlink = fs::symlink_metadata(dir)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if !is_symlink && dir_contains_written_artifact(dir, seen_physical) {
                return Ok(None);
            }
            cleanup_legacy_skill_dir(dir, dry_run)
        }
        LegacyCleanup::PluginDir(dir) => {
            if dir_contains_written_artifact(dir, seen_physical) {
                return Ok(None);
            }
            cleanup_legacy_plugin_dir(dir, dry_run)
        }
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
/// - Unmodified scriber-managed file (valid SHA-256 marker or exact released
///   legacy pre-marker hash) → `Updated` automatically without `--force`
/// - User-customized or unrelated file → `Conflict` unless `--force` is passed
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
            return Ok(WriteOutcome::Conflict);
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

    // Legacy pre-marker upgrade path (v0.17.0–v0.23.0): match ONLY exact
    // cryptographic SHA-256 hashes of released scriber outputs so any edited
    // legacy skill or marker-stripped file is protected.
    let hash = templates::short_sha256(text);
    LEGACY_SKILL_SHA256S.contains(&hash.as_str())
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
    // Legacy pre-marker plugin.json upgrade path (v0.17.0–v0.23.0): match ONLY
    // exact SHA-256 hashes of released manifests.
    let canonical = serde_json::to_string_pretty(&val).unwrap_or_default();
    let hash = templates::short_sha256(&canonical);
    LEGACY_PLUGIN_SHA256S.contains(&hash.as_str())
}

const LEGACY_AGENTS_START: &str = "<!-- claudex:start -->";
const LEGACY_AGENTS_END: &str = "<!-- claudex:end -->";

fn splice_agents(path: &Path, block: &str, dry_run: bool) -> Result<WriteOutcome> {
    let (existed, existing) = match fs::read_to_string(path) {
        Ok(s) => (true, s),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, String::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("could not read {} as UTF-8", path.display()));
        }
    };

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

fn render_summary(json: bool, mode: Mode, global: bool, dry_run: bool, lists: &SummaryLists<'_>) {
    let hint = (mode == Mode::Generate).then(install_hint);
    let mut written = Vec::with_capacity(lists.created.len() + lists.updated.len());
    written.extend(lists.created.iter().cloned());
    written.extend(lists.updated.iter().cloned());

    if json {
        let mut payload = json!({
            "mode": mode.label(),
            "global": global,
            "dry_run": dry_run,
            "written": written,
            "created": lists.created,
            "updated": lists.updated,
            "unchanged": lists.unchanged,
        });
        if !lists.conflicts.is_empty() {
            payload["conflicts"] = json!(lists.conflicts);
        }
        if !lists.errors.is_empty() {
            payload["errors"] = json!(lists.errors);
        }
        if !lists.removed.is_empty() {
            payload["removed"] = json!(lists.removed);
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
        for path in lists.created {
            println!("  + {path}");
        }
        for path in lists.updated {
            println!("  ~ {path}");
        }
    }
    if !lists.unchanged.is_empty() {
        if dry_run {
            println!(
                "Would skip {} file(s) already up to date:",
                lists.unchanged.len()
            );
        } else {
            println!("{} file(s) already up to date:", lists.unchanged.len());
        }
        for path in lists.unchanged {
            println!("  = {path}");
        }
    }
    if !lists.conflicts.is_empty() {
        println!(
            "Skipped {} locally customized file(s) (use --force to overwrite):",
            lists.conflicts.len()
        );
        for path in lists.conflicts {
            println!("  ! {path}");
        }
    }
    if lists.errors.len() > 1 {
        println!("Failed {} operation(s):", lists.errors.len());
        for err in lists.errors {
            println!("  x {err}");
        }
    }
    if !lists.removed.is_empty() {
        println!();
        println!(
            "{} {} legacy claudex skill path(s):",
            if dry_run { "Would remove" } else { "Removed" },
            lists.removed.len()
        );
        for path in lists.removed {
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
