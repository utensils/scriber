use std::path::{Path, PathBuf};

use super::{ProjectResolver, clean_path_str, normalize_repo_remote};

#[derive(Debug, Clone)]
pub(super) struct GitInspection {
    pub(super) repo_root: String,
    pub(super) worktree_name: Option<String>,
    pub(super) repo_remote: Option<String>,
}

impl ProjectResolver {
    pub(super) fn inspect_git_root(&mut self, path: &Path) -> Option<GitInspection> {
        if !path.is_absolute() {
            return None;
        }
        // Walk upward to find the nearest existing ancestor, then look for `.git`.
        let mut cur = path.to_path_buf();
        while !cur.exists() {
            if !cur.pop() {
                return None;
            }
        }
        if cur.is_file() {
            cur.pop();
        }
        let start = cur.clone();
        if let Some(cached) = self.git_cache.get(&start) {
            return cached.clone();
        }

        let mut visited = Vec::new();
        let mut found = None;
        let mut probe = start.clone();
        loop {
            if let Some(cached) = self.git_cache.get(&probe) {
                found = cached.clone();
                break;
            }
            visited.push(probe.clone());
            let dot_git = probe.join(".git");
            if dot_git.exists() {
                found = inspect_dot_git(&probe, &dot_git);
                break;
            }
            if !probe.pop() {
                break;
            }
        }

        for dir in visited {
            self.git_cache.insert(dir, found.clone());
        }
        found
    }
}

fn inspect_dot_git(work_dir: &Path, dot_git: &Path) -> Option<GitInspection> {
    let meta = std::fs::metadata(dot_git).ok()?;
    if meta.is_dir() {
        let canonical_root = std::fs::canonicalize(work_dir).unwrap_or_else(|_| work_dir.into());
        let repo_root = clean_path_str(&canonical_root.to_string_lossy());
        let repo_remote = read_git_origin_remote(dot_git);
        return Some(GitInspection {
            repo_root,
            worktree_name: None,
            repo_remote,
        });
    }

    // `.git` is a file (git worktree or submodule): parse `gitdir: <path>`.
    let text = std::fs::read_to_string(dot_git).ok()?;
    let gitdir_raw = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("gitdir:")
            .map(|rest| rest.trim().to_string())
    })?;
    let gitdir = if Path::new(&gitdir_raw).is_absolute() {
        PathBuf::from(gitdir_raw)
    } else {
        work_dir.join(gitdir_raw)
    };
    let gitdir = std::fs::canonicalize(&gitdir).unwrap_or(gitdir);

    // Worktrees have `<gitdir>/commondir` (or live under `<main>/.git/worktrees/<name>`).
    // Git submodules have a `.git` file pointing into `.git/modules/<sub_path>` with NO
    // `commondir` and NO `worktrees` parent — treat submodules as standalone repo roots.
    let commondir_file = gitdir.join("commondir");
    let is_worktrees_parent =
        gitdir.parent().and_then(|p| p.file_name()) == Some(std::ffi::OsStr::new("worktrees"));
    if !commondir_file.exists() && !is_worktrees_parent {
        let canonical_sub = std::fs::canonicalize(work_dir).unwrap_or_else(|_| work_dir.into());
        return Some(GitInspection {
            repo_root: clean_path_str(&canonical_sub.to_string_lossy()),
            worktree_name: None,
            repo_remote: read_git_origin_remote(&gitdir),
        });
    }

    let common_git_dir = if let Ok(rel) = std::fs::read_to_string(&commondir_file) {
        let rel = rel.trim();
        let resolved = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            gitdir.join(rel)
        };
        std::fs::canonicalize(&resolved).unwrap_or(resolved)
    } else {
        gitdir.parent()?.parent()?.to_path_buf()
    };

    let main_repo = if common_git_dir.file_name() == Some(std::ffi::OsStr::new(".git")) {
        common_git_dir.parent()?.to_path_buf()
    } else {
        // Bare repo worktree (`<repo>.git/worktrees/<name>`): use the bare repo dir.
        common_git_dir.clone()
    };

    let worktree_name = gitdir
        .file_name()
        .and_then(|n| n.to_str())
        .map(String::from)
        .or_else(|| {
            work_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(String::from)
        });
    let repo_remote = read_git_origin_remote(&common_git_dir);

    Some(GitInspection {
        repo_root: clean_path_str(&main_repo.to_string_lossy()),
        worktree_name,
        repo_remote,
    })
}

/// Extract `[remote "origin"]` URL from `<git_dir>/config` without spawning git.
fn read_git_origin_remote(git_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_origin = false;
    let mut first_remote_url: Option<String> = None;
    let mut in_any_remote = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = &line[1..line.len() - 1];
            in_origin = header.eq_ignore_ascii_case("remote \"origin\"");
            in_any_remote = header
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("remote "));
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let url = v.trim();
            if in_origin {
                return normalize_repo_remote(url);
            }
            if in_any_remote && first_remote_url.is_none() {
                first_remote_url = normalize_repo_remote(url);
            }
        }
    }
    first_remote_url
}
