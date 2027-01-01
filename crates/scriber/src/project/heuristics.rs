use std::collections::HashMap;

use crate::store::decode_project_name;

pub(crate) fn matches_override(path: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        path == pattern || path.starts_with(&format!("{pattern}/"))
    }
}

fn is_container_work_wt(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/work/")?;
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let seg = parts.next()?;
    let wt = parts.next()?;
    (seg != "wt" && wt == "wt").then_some(seg)
}

pub fn looks_like_ephemeral_worktree_path(path: &str) -> bool {
    path.contains("/.claude/worktrees/")
        || path.contains("/.codex/worktrees/")
        || path.contains("/.omp/wt/")
        || path.contains("/worktrees/")
        || is_container_work_wt(path).is_some()
        || path.starts_with("/private/tmp/claude-")
        || path.starts_with("/tmp/claude-")
}

pub(crate) fn extract_worktree_label(path: &str) -> Option<String> {
    if let Some((_, rest)) = path.split_once("/.claude/worktrees/") {
        return rest
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    if let Some((_, rest)) = path.split_once("/.codex/worktrees/") {
        return rest
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    if let Some((_, rest)) = path.split_once("/.omp/wt/") {
        return rest
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    if let Some((_, rest)) = path.split_once("/worktrees/") {
        // `/.../worktrees/<repo>/<wt>` or `/.../worktrees/<repo>/wt/<wt>`
        let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        return match parts.as_slice() {
            [_, "wt", wt, ..] => Some((*wt).to_string()),
            [_, wt, ..] => Some((*wt).to_string()),
            [wt] => Some((*wt).to_string()),
            _ => None,
        };
    }
    if let Some(seg) = is_container_work_wt(path) {
        return Some(seg.to_string());
    }
    None
}

pub(super) fn resolve_deleted_worktree_pattern(
    path: &str,
    known_by_basename: &HashMap<String, Vec<String>>,
) -> Option<(String, Option<String>)> {
    // 1. Claude worktree: `<base>/.claude/worktrees/<branch>[/...]`
    if let Some((base, rest)) = path.split_once("/.claude/worktrees/")
        && !base.is_empty()
    {
        let wt = rest
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(String::from);
        return Some((base.to_string(), wt));
    }

    // 2. Claude scratchpad: `/private/tmp/claude-<uid>/<encoded-project>/<uuid>/...`
    let scratch_rest = path
        .strip_prefix("/private/tmp/claude-")
        .or_else(|| path.strip_prefix("/tmp/claude-"));
    if let Some(rest) = scratch_rest {
        let mut parts = rest.splitn(3, '/');
        let _uid = parts.next();
        if let Some(encoded_proj) = parts.next()
            && encoded_proj.starts_with('-')
        {
            let decoded = decode_project_name(encoded_proj);
            let wt = Some("scratchpad".to_string());
            return Some((decoded, wt));
        }
    }

    // 3. Codex worktree: `<home>/.codex/worktrees/<id>/<repo>[/...]`
    if let Some((_, rest)) = path.split_once("/.codex/worktrees/") {
        let mut parts = rest.split('/').filter(|s| !s.is_empty());
        let wt_id = parts.next().map(String::from);
        if let Some(repo) = parts.next()
            && let Some(root) = lookup_unique_known_root(repo, known_by_basename)
        {
            return Some((root, wt_id));
        }
    }

    // 4. Generic external worktree dir: `<prefix>/worktrees/<repo>/<wt>` or
    //    `<prefix>/worktrees/<repo>/wt/<wt>`
    if let Some((_, rest)) = path.split_once("/worktrees/") {
        let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(repo) = parts.first()
            && let Some(root) = lookup_unique_known_root(repo, known_by_basename)
        {
            let wt = match parts.as_slice() {
                [_, "wt", wt, ..] => Some((*wt).to_string()),
                [_, wt, ..] => Some((*wt).to_string()),
                _ => None,
            };
            return Some((root, wt));
        }
    }

    // 5. OMP worktree dir: `<home>/.omp/wt/<repo-or-prefix>-<branch>`
    if let Some((_, rest)) = path.split_once("/.omp/wt/")
        && let Some(seg) = rest.split('/').next().filter(|s| !s.is_empty())
    {
        let seg_lower = seg.to_ascii_lowercase();
        // Match the longest known repo basename prefix followed by `-` first
        // (handles hyphenated repos like `my-app-feat` cleanly), then fall back
        // to the first hyphen segment for suffix matches (`factory-_main` -> `omp-factory`).
        let mut best_match: Option<(usize, String)> = None;
        for (base, roots) in known_by_basename {
            if roots.len() == 1
                && seg_lower.starts_with(base)
                && seg_lower.as_bytes().get(base.len()) == Some(&b'-')
                && best_match.as_ref().is_none_or(|(len, _)| base.len() > *len)
            {
                best_match = Some((base.len(), roots[0].clone()));
            }
        }
        if let Some((_, root)) = best_match {
            return Some((root, Some(seg.to_string())));
        }
        if let Some((prefix, _)) = seg.split_once('-')
            && prefix.len() >= 4
            && let Some(root) = lookup_unique_known_root(prefix, known_by_basename)
        {
            return Some((root, Some(seg.to_string())));
        }
    }

    None
}

pub(super) fn lookup_unique_known_root(
    name: &str,
    known_by_basename: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if let Some(matches) = known_by_basename.get(&lower)
        && matches.len() == 1
    {
        return Some(matches[0].clone());
    }
    // Suffix match (e.g. `factory` matches `omp-factory` when unambiguous).
    let suffix = format!("-{lower}");
    let mut suffix_matches: Vec<&str> = Vec::new();
    for (base, roots) in known_by_basename {
        if base.ends_with(&suffix) {
            for r in roots {
                suffix_matches.push(r.as_str());
            }
        }
    }
    if suffix_matches.len() == 1 {
        return Some(suffix_matches[0].to_string());
    }
    None
}
