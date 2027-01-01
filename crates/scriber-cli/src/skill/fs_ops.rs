//! Filesystem operations, managed SHA-256 verification, symlink chain
//! protection, `AGENTS.md` splicing, and legacy `claudex` cleanup for
//! `scriber skills`.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::templates;
use super::{Artifact, Content, LegacyCleanup, WriteOutcome};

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

/// Resolve `path` to a stable physical path even when the file or several
/// intermediate directories do not exist yet, by canonicalizing the nearest
/// existing ancestor and re-appending the remaining lexical components.
pub(super) fn canonical_or_lexical(path: &Path) -> PathBuf {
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
pub(super) fn check_dangling_symlinks(path: &Path) -> Result<()> {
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

/// Return `(dev, ino)` from `symlink_metadata` for one entry on Unix.
fn entry_dev_ino(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Resolve `path`'s parent physically (handling symlinks before `..`) without
/// dereferencing the final entry name itself.
fn physical_parent_plus_name(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        canonical_or_lexical(parent).join(name)
    } else {
        abs
    }
}

/// Compare two filesystem entries by `(dev, ino)` from `symlink_metadata` on
/// Unix (case-insensitive-FS and `..`-after-symlink proof), falling back to
/// resolved parent + name comparison.
fn same_entry(
    current: &Path,
    candidate_dev_ino: Option<(u64, u64)>,
    candidate_path: &Path,
) -> bool {
    if let (Some(a), Some(b)) = (entry_dev_ino(current), candidate_dev_ino) {
        return a == b;
    }
    physical_parent_plus_name(current) == candidate_path
}

/// Return `true` if resolving `artifact_path` component-by-component visits
/// `candidate` (whether `candidate` is a symlink, a real skill directory whose
/// inner `SKILL.md` symlinks out to dotfiles, or a legacy plugin directory).
/// Fails closed (returns `true`) if the symlink hop limit is exceeded.
fn path_traverses_entry(artifact_path: &Path, candidate: &Path) -> bool {
    let candidate_dev_ino = entry_dev_ino(candidate);
    let candidate_path = physical_parent_plus_name(candidate);
    let abs_start = if artifact_path.is_absolute() {
        artifact_path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(artifact_path)
    } else {
        artifact_path.to_path_buf()
    };

    let mut queue: VecDeque<OsString> = abs_start
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let mut current = PathBuf::new();
    let mut hops = 0usize;

    while let Some(raw_comp) = queue.pop_front() {
        let s = raw_comp.to_string_lossy();
        if s == "." {
            continue;
        }
        if s == ".." {
            current.pop();
            continue;
        }
        current.push(&raw_comp);

        if same_entry(&current, candidate_dev_ino, &candidate_path) {
            return true;
        }

        let is_sym = fs::symlink_metadata(&current)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_sym {
            hops += 1;
            if hops > 40 {
                // Fail closed so we never unlink a chain we couldn't finish resolving.
                return true;
            }
            let Ok(target) = fs::read_link(&current) else {
                return true;
            };
            if target.is_absolute() {
                current.clear();
            } else {
                current.pop();
            }
            let parts: Vec<OsString> = target
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            for part in parts.into_iter().rev() {
                queue.push_front(part);
            }
        }
    }
    false
}

pub(super) fn apply_legacy_cleanup(
    cleanup: &LegacyCleanup,
    seen_physical: &BTreeSet<PathBuf>,
    attempted_paths: &[PathBuf],
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    match cleanup {
        LegacyCleanup::SkillDir(dir) => {
            if attempted_paths.iter().any(|p| path_traverses_entry(p, dir)) {
                return Ok(None);
            }
            let is_symlink = fs::symlink_metadata(dir)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if !is_symlink && dir_contains_written_artifact(dir, seen_physical) {
                return Ok(None);
            }
            cleanup_legacy_skill_dir(dir, dry_run)
        }
        LegacyCleanup::PluginDir(dir) => {
            if attempted_paths.iter().any(|p| path_traverses_entry(p, dir))
                || dir_contains_written_artifact(dir, seen_physical)
            {
                return Ok(None);
            }
            cleanup_legacy_plugin_dir(dir, attempted_paths, dry_run)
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

fn is_symlink_entry(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn cleanup_legacy_plugin_dir(
    dir: &Path,
    attempted_paths: &[PathBuf],
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Ok(None);
    }

    let plugin_meta_dir = dir.join(".claude-plugin");
    let skills_dir = dir.join("skills");
    let claudex_skills_dir = skills_dir.join("claudex");
    let manifest = plugin_meta_dir.join("plugin.json");
    let skill_md = claudex_skills_dir.join("SKILL.md");

    // Never descend into symlinked subdirectories (e.g. `claudex/skills/claudex
    // -> ../../scriber/skills/scriber`) or remove any file traversed by an
    // active artifact.
    let mut present: Vec<PathBuf> = Vec::new();
    if !is_symlink_entry(&plugin_meta_dir)
        && fs::symlink_metadata(&manifest).is_ok()
        && !attempted_paths
            .iter()
            .any(|p| path_traverses_entry(p, &manifest))
    {
        present.push(manifest);
    }
    if !is_symlink_entry(&skills_dir)
        && !is_symlink_entry(&claudex_skills_dir)
        && fs::symlink_metadata(&skill_md).is_ok()
        && !attempted_paths
            .iter()
            .any(|p| path_traverses_entry(p, &skill_md))
    {
        present.push(skill_md);
    }
    if present.is_empty() {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some(dir.to_path_buf()));
    }

    let mut last_removed = None;
    for file in &present {
        fs::remove_file(file)
            .with_context(|| format!("could not remove legacy plugin file {}", file.display()))?;
        last_removed = Some(file.clone());
    }
    if !is_symlink_entry(&skills_dir) && !is_symlink_entry(&claudex_skills_dir) {
        let _ = fs::remove_dir(&claudex_skills_dir);
    }
    for sub in [skills_dir, plugin_meta_dir] {
        if !is_symlink_entry(&sub) {
            let _ = fs::remove_dir(sub);
        }
    }
    if fs::remove_dir(dir).is_ok() {
        Ok(Some(dir.to_path_buf()))
    } else {
        Ok(last_removed)
    }
}

pub(super) fn write_artifact(
    artifact: &Artifact,
    force: bool,
    dry_run: bool,
) -> Result<WriteOutcome> {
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
