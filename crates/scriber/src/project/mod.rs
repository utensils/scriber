//! Canonical project and git-worktree normalization.
//!
//! Coding agents scatter sessions across worktrees (`.claude/worktrees/`,
//! `.codex/worktrees/<id>/<repo>`, `.omp/wt/<prefix>-<branch>`, external
//! `/worktrees/<repo>/<wt>` checkouts), scratchpads (`/private/tmp/claude-*`),
//! and repo subdirectories. This module resolves any raw CWD into a stable
//! canonical project identity using four ordered layers:
//!
//! 1. **User config overrides** (`config.json` `projects` prefix/glob rules).
//! 2. **Git ground truth on disk** (pure filesystem `.git` file/dir walk —
//!    no subprocesses — reading `gitdir`, `commondir`, and `remote.origin.url`).
//! 3. **Transcript-embedded repo metadata** (`repo_remote` / `pr_repository`).
//! 4. **Multi-provider deleted-worktree path heuristics** matched against known
//!    canonical repo roots in the index.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Canonical resolution of a session's working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    /// Original raw path reported by the provider.
    pub raw_cwd: String,
    /// Canonical project path used as the primary grouping key (`sessions.project_name`).
    pub project_root: String,
    /// Worktree label when the session ran inside a git worktree (e.g. `feat-auth`).
    pub worktree_name: Option<String>,
    /// Normalized git remote slug (e.g. `github.com/utensils/scriber`) when known.
    pub repo_remote: Option<String>,
}

/// Normalize a git remote URL into a canonical host/owner/repo slug.
///
/// Examples:
/// - `git@github.com:utensils/scriber.git` → `github.com/utensils/scriber`
/// - `https://github.com/utensils/scriber.git` → `github.com/utensils/scriber`
/// - `ssh://git@github.com/utensils/scriber` → `github.com/utensils/scriber`
/// - `utensils/scriber` → `github.com/utensils/scriber`
pub fn normalize_repo_remote(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);

    // SCP-like syntax: git@github.com:owner/repo
    if let Some(rest) = without_git.strip_prefix("git@")
        && let Some((host, path)) = rest.split_once(':')
    {
        let host = host.trim().to_ascii_lowercase();
        let path = path.trim_start_matches('/').to_ascii_lowercase();
        if !host.is_empty() && path.contains('/') {
            return Some(format!("{host}/{path}"));
        }
    }

    // Scheme URL: https://..., ssh://git@..., git://...
    if let Some((_, after_scheme)) = without_git.split_once("://") {
        let after_auth = after_scheme
            .split_once('@')
            .map_or(after_scheme, |(_, rhs)| rhs);
        let (host, path) = after_auth.split_once('/')?;
        let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
        let path = path.trim_matches('/').to_ascii_lowercase();
        if !host.is_empty() && path.contains('/') {
            return Some(format!("{host}/{path}"));
        }
    }

    // Bare `owner/repo` shorthand (e.g. from GitHub PR metadata or workspace.yaml)
    let parts: Vec<&str> = without_git.split('/').collect();
    if parts.len() == 2
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && !without_git.starts_with('/')
        && !without_git.contains(' ')
    {
        return Some(format!(
            "github.com/{}/{}",
            parts[0].to_ascii_lowercase(),
            parts[1].to_ascii_lowercase()
        ));
    }

    None
}

/// Clean up platform path quirks (`file://`, `/private/var`, trailing `/`).
pub fn clean_path_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = if let Some(rest) = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))
    {
        rest.replace("%20", " ")
    } else {
        trimmed.to_string()
    };
    let normalized = if let Some(rest) = stripped.strip_prefix("/private/var/") {
        format!("/var/{rest}")
    } else if let Some(rest) = stripped.strip_prefix("/private/tmp/") {
        format!("/tmp/{rest}")
    } else {
        stripped
    };
    if normalized.len() > 1 {
        normalized.trim_end_matches('/').to_string()
    } else {
        normalized
    }
}

/// Short human-friendly project label derived from a canonical `project_root`
/// (e.g. `/Users/alice/Projects/utensils/scriber` → `utensils/scriber` or `scriber`).
pub fn short_project_label(project_root: &str, repo_remote: Option<&str>) -> String {
    if let Some(remote) = repo_remote {
        // Drop host prefix (`github.com/owner/repo` -> `owner/repo`) when standard.
        let mut parts = remote.splitn(2, '/');
        let host = parts.next().unwrap_or("");
        if host.contains('.')
            && let Some(owner_repo) = parts.next()
            && !owner_repo.is_empty()
        {
            return owner_repo.to_string();
        }
        return remote.to_string();
    }
    let trimmed = project_root.trim_end_matches('/');
    if trimmed.is_empty() {
        return "(unknown)".to_string();
    }
    let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [.., parent, leaf]
            if !matches!(
                *parent,
                "Users" | "home" | "Projects" | "projects" | "repos" | "src" | "work" | "Volumes"
            ) =>
        {
            format!("{parent}/{leaf}")
        }
        [.., leaf] => (*leaf).to_string(),
        [] => trimmed.to_string(),
    }
}

/// Memoized resolver used across a sync or backfill pass.
pub struct ProjectResolver {
    /// Optional user overrides from `config.json` (`pattern` → `canonical_root`).
    overrides: Vec<(String, String)>,
    /// Whether live filesystem `.git` inspection is permitted. Disabled when
    /// resolving sessions from remote hosts so remote paths (e.g. a macOS
    /// remote's `/Users/...`) never probe the local machine's checkouts.
    allow_local_fs: bool,
    /// Known canonical project roots indexed by lowercase basename (`"mold"` → `["/Users/.../mold"]`).
    known_by_basename: HashMap<String, Vec<String>>,
    /// Known canonical project roots indexed by normalized `repo_remote`.
    known_by_remote: HashMap<String, String>,
    /// Cache of `(raw_cwd, repo_hint)` → `ResolvedProject`.
    cache: HashMap<(String, Option<String>), ResolvedProject>,
    /// Cache of on-disk `.git` inspection per directory path.
    git_cache: HashMap<PathBuf, Option<GitInspection>>,
}

impl Default for ProjectResolver {
    fn default() -> Self {
        Self {
            overrides: Vec::new(),
            allow_local_fs: true,
            known_by_basename: HashMap::new(),
            known_by_remote: HashMap::new(),
            cache: HashMap::new(),
            git_cache: HashMap::new(),
        }
    }
}

mod git;
mod heuristics;
#[cfg(test)]
mod tests;

use git::GitInspection;
pub use heuristics::looks_like_ephemeral_worktree_path;
use heuristics::{extract_worktree_label, matches_override, resolve_deleted_worktree_pattern};

impl ProjectResolver {
    pub fn new(overrides: &BTreeMap<String, String>) -> Self {
        Self::with_local_fs(overrides, true)
    }

    /// Create a resolver for remote-host sessions (disables local filesystem
    /// `.git` inspection while keeping user overrides, `repo_remote`
    /// unification, and deleted-worktree heuristics active).
    pub fn new_remote(overrides: &BTreeMap<String, String>) -> Self {
        Self::with_local_fs(overrides, false)
    }

    pub fn with_local_fs(overrides: &BTreeMap<String, String>, allow_local_fs: bool) -> Self {
        let mut sorted: Vec<(String, String)> = overrides
            .iter()
            .map(|(k, v)| (clean_path_str(k), clean_path_str(v)))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .collect();
        // Match longest / most specific override prefixes first.
        sorted.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
        Self {
            overrides: sorted,
            allow_local_fs,
            ..Self::default()
        }
    }

    /// Seed the resolver with known non-worktree canonical project roots and
    /// remotes so deleted worktrees (`.codex/worktrees/<id>/<repo>`,
    /// `/Volumes/.../worktrees/<repo>/<wt>`, `.omp/wt/<prefix>-<branch>`) can
    /// link back to their real base project even after the worktree is gone.
    ///
    /// Ignores non-absolute sentinels (`"unknown"`, `"(empty window)"`) and
    /// ephemeral worktree paths so they can never poison remote/basename maps.
    pub fn register_known_root(&mut self, root: &str, remote: Option<&str>) {
        let root = clean_path_str(root);
        if root.is_empty()
            || !Path::new(&root).is_absolute()
            || looks_like_ephemeral_worktree_path(&root)
        {
            return;
        }
        // If this path exists on disk inside a git repo, register its true repo
        // root rather than a subdirectory (e.g. `scriber/crates/scriber`).
        let (canonical_root, canonical_remote) = if self.allow_local_fs
            && Path::new(&root).exists()
            && let Some(git) = self.inspect_git_root(Path::new(&root))
            && git.worktree_name.is_none()
        {
            (
                git.repo_root,
                git.repo_remote
                    .or_else(|| remote.and_then(normalize_repo_remote)),
            )
        } else {
            (root, remote.and_then(normalize_repo_remote))
        };

        if let Some(base) = Path::new(&canonical_root)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.strip_suffix(".git").unwrap_or(s).to_ascii_lowercase())
            && !base.is_empty()
        {
            let list = self.known_by_basename.entry(base).or_default();
            if !list.contains(&canonical_root) {
                list.push(canonical_root.clone());
            }
        }
        if let Some(rem) = canonical_remote {
            self.known_by_remote
                .entry(rem)
                .or_insert_with(|| canonical_root.clone());
        }
    }

    /// Resolve a raw CWD and optional transcript-level repo hint.
    pub fn resolve(&mut self, raw_cwd: &str, repo_hint: Option<&str>) -> ResolvedProject {
        let cleaned = clean_path_str(raw_cwd);
        let normalized_hint = repo_hint.and_then(normalize_repo_remote);
        let cache_key = (cleaned.clone(), normalized_hint.clone());
        if let Some(hit) = self.cache.get(&cache_key) {
            return hit.clone();
        }

        let resolved = self.resolve_uncached(&cleaned, normalized_hint);
        // Learn canonical roots discovered via live `.git` inspection so later
        // deleted worktrees in the same sync/backfill pass can match them.
        if resolved.worktree_name.is_none() {
            self.register_known_root(&resolved.project_root, resolved.repo_remote.as_deref());
        }
        self.cache.insert(cache_key, resolved.clone());
        resolved
    }

    fn resolve_uncached(
        &mut self,
        cleaned: &str,
        normalized_hint: Option<String>,
    ) -> ResolvedProject {
        if cleaned.is_empty() {
            let root = normalized_hint
                .as_deref()
                .and_then(|r| self.known_by_remote.get(r).cloned())
                .unwrap_or_default();
            return ResolvedProject {
                raw_cwd: String::new(),
                project_root: root,
                worktree_name: None,
                repo_remote: normalized_hint,
            };
        }

        // Layer 0: Explicit user overrides in config.json (supports trailing `*` glob).
        for (pattern, target) in &self.overrides {
            if matches_override(cleaned, pattern) {
                return ResolvedProject {
                    raw_cwd: cleaned.to_string(),
                    project_root: target.clone(),
                    worktree_name: extract_worktree_label(cleaned),
                    repo_remote: normalized_hint,
                };
            }
        }

        // Layer 1: Live Git ground truth on disk (ONLY for local sessions when
        // the path actually exists — walking upward from deleted paths can lose
        // worktree labels or get hijacked by a dotfiles `$HOME/.git` repo!).
        let path_exists = self.allow_local_fs && Path::new(cleaned).exists();
        if path_exists && let Some(git) = self.inspect_git_root(Path::new(cleaned)) {
            let remote = git.repo_remote.or(normalized_hint);
            // Prefer an already-known absolute root for the same remote if this
            // is a secondary clone on an external volume, otherwise use git.repo_root.
            let root = remote
                .as_deref()
                .and_then(|r| self.known_by_remote.get(r).cloned())
                .unwrap_or(git.repo_root);
            return ResolvedProject {
                raw_cwd: cleaned.to_string(),
                project_root: root,
                worktree_name: git.worktree_name,
                repo_remote: remote,
            };
        }

        // Layer 2: Transcript-embedded remote matches a known canonical project.
        if let Some(ref remote) = normalized_hint
            && let Some(known_root) = self.known_by_remote.get(remote).cloned()
        {
            return ResolvedProject {
                raw_cwd: cleaned.to_string(),
                project_root: known_root,
                worktree_name: extract_worktree_label(cleaned),
                repo_remote: Some(remote.clone()),
            };
        }

        // Layer 3: Multi-provider deleted-worktree & scratchpad path rules.
        if let Some((base, wt)) = resolve_deleted_worktree_pattern(cleaned, &self.known_by_basename)
        {
            let base_git = Path::new(&base)
                .exists()
                .then(|| self.inspect_git_root(Path::new(&base)))
                .flatten();
            let (project_root, repo_remote) = match base_git {
                Some(g) => (g.repo_root, g.repo_remote.or(normalized_hint)),
                None => (base, normalized_hint),
            };
            return ResolvedProject {
                raw_cwd: cleaned.to_string(),
                project_root,
                worktree_name: wt,
                repo_remote,
            };
        }

        ResolvedProject {
            raw_cwd: cleaned.to_string(),
            project_root: cleaned.to_string(),
            worktree_name: None,
            repo_remote: normalized_hint,
        }
    }
}
