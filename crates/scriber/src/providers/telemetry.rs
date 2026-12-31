//! Shared telemetry extraction helpers across coding-agent providers:
//! - Unified patch (`apply_patch`) file-path extraction (Codex, Pi, OMP, etc.)
//! - Canonical file-editing tool call path extraction (`Edit`, `Write`, `edit_file`, ...)
//! - Message-timestamp turn duration derivation when explicit turn events are absent
//! - Shared PR-link backfill scan over final assistant messages

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::pr::{append_github_pr_links, looks_like_final_pr_text};
use super::{MessageForFts, ProviderRecord};

/// Maximum plausible single-turn wall-clock duration (4 hours) when deriving
/// turn durations from user → assistant message timestamp pairs. Long enough
/// for multi-step autonomous coding runs while discarding multi-day idle gaps.
const MAX_DERIVED_TURN_MS: i64 = 4 * 60 * 60 * 1000;

/// Extract modified file paths from a Codex/OpenAI `apply_patch` unified patch
/// payload (`*** Update File: path`, `*** Add File: path`, `*** Delete File: path`,
/// `*** Move to: path`).
pub(crate) fn extract_patch_modified_files(
    patch: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    const PREFIXES: &[&str] = &[
        "*** Update File:",
        "*** Add File:",
        "*** Delete File:",
        "*** Move to:",
    ];
    for line in patch.lines() {
        let trimmed = line.trim();
        for prefix in PREFIXES {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                push_clean_path(rest, seen, out);
                break;
            }
        }
    }
}

/// Extract modified file paths from a tool invocation (`tool_name` + parsed
/// JSON `args` or raw JSON string). Covers Claude Code, Codex, Pi, OMP,
/// Antigravity, Cursor, Goose, Gemini, Qwen, Continue, and generic MCP tools.
pub(crate) fn extract_tool_modified_files(
    tool_name: &str,
    args: &Value,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    let lower = tool_name.trim().to_ascii_lowercase();
    if lower == "apply_patch" || lower.ends_with("__apply_patch") {
        if let Some(s) = args.as_str() {
            // `function_call` arguments are often JSON-encoded strings with escaped
            // `\n` (either `"{\"input\":\"*** Update File:...\"}"` or a JSON string).
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                if let Some(patch) = parsed.as_str() {
                    extract_patch_modified_files(patch, seen, out);
                    return;
                }
                if let Some(patch) = parsed["input"]
                    .as_str()
                    .or_else(|| parsed["patch"].as_str())
                    .or_else(|| parsed["diff"].as_str())
                {
                    extract_patch_modified_files(patch, seen, out);
                    return;
                }
            }
            extract_patch_modified_files(s, seen, out);
        } else if let Some(patch) = args["input"]
            .as_str()
            .or_else(|| args["patch"].as_str())
            .or_else(|| args["diff"].as_str())
        {
            extract_patch_modified_files(patch, seen, out);
        }
        return;
    }

    let is_file_edit = matches!(
        lower.as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "multi_edit"
            | "notebookedit"
            | "edit_file"
            | "write_file"
            | "write_to_file"
            | "create_file"
            | "patch_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "str_replace_editor"
            | "str_replace_based_edit_tool"
            | "fs_write"
            | "file_write"
            | "file_edit"
            | "save-file"
            | "edit-file"
    ) || lower.ends_with("__edit")
        || lower.ends_with("__write")
        || lower.ends_with("__edit_file")
        || lower.ends_with("__write_file");
    if !is_file_edit {
        return;
    }

    let parsed_owned;
    let obj = if let Some(s) = args.as_str() {
        parsed_owned = serde_json::from_str::<Value>(s).ok();
        match parsed_owned.as_ref() {
            Some(v) => v,
            None => return,
        }
    } else {
        args
    };

    // Read-only `str_replace_editor` invocations (`command: "view"`) are not file edits.
    if matches!(
        lower.as_str(),
        "str_replace_editor" | "str_replace_based_edit_tool"
    ) && obj["command"]
        .as_str()
        .is_some_and(|c| c.eq_ignore_ascii_case("view"))
    {
        return;
    }

    for key in [
        "file_path",
        "path",
        "Path",
        "TargetFile",
        "target_file",
        "filepath",
        "notebook_path",
        "filename",
    ] {
        if let Some(p) = obj[key].as_str() {
            push_clean_path(p, seen, out);
            return;
        }
    }
}

fn push_clean_path(raw: &str, seen: &mut BTreeSet<String>, out: &mut Vec<String>) {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
    if !cleaned.is_empty() && !cleaned.contains('\n') && seen.insert(cleaned.to_string()) {
        out.push(cleaned.to_string());
    }
}

/// Normalize a modified file path against the session's `cwd` so absolute tool
/// paths (`/repo/src/lib.rs`) and relative snapshot/patch paths (`src/lib.rs`,
/// `./src/lib.rs`) collapse to one canonical repo-relative key before dedup.
pub(crate) fn normalize_modified_file_path(raw: &str, cwd: Option<&str>) -> String {
    let mut s = raw.trim().trim_matches('"').trim_matches('\'');
    if let Some(base) = cwd.map(str::trim).filter(|c| !c.is_empty()) {
        let base_trimmed = base.trim_end_matches('/');
        if let Some(rel) = s.strip_prefix(base_trimmed)
            && let Some(stripped) = rel.strip_prefix('/')
            && !stripped.is_empty()
        {
            s = stripped;
        }
    }
    while let Some(rest) = s.strip_prefix("./") {
        if rest.is_empty() {
            break;
        }
        s = rest;
    }
    s.to_string()
}

/// Normalize and deduplicate `entry.file_paths_modified` in place using the
/// session's `project_display` (raw `cwd` at parse time).
pub(crate) fn normalize_record_modified_files(entry: &mut ProviderRecord) {
    if entry.file_paths_modified.is_empty() {
        return;
    }
    let cwd = (!entry.project_display.is_empty()).then_some(entry.project_display.as_str());
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::with_capacity(entry.file_paths_modified.len());
    for raw in &entry.file_paths_modified {
        let norm = normalize_modified_file_path(raw, cwd);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            deduped.push(norm);
        }
    }
    entry.file_paths_modified = deduped;
}

/// Derive whole-turn durations (user prompt → last assistant reply before the
/// next user prompt) when a provider transcript does not emit explicit
/// turn-duration events.
pub(crate) fn derive_turn_durations_if_empty(entry: &mut ProviderRecord) {
    if !entry.turn_durations.is_empty() || entry.messages.len() < 2 {
        return;
    }
    entry.turn_durations = derive_turn_durations(&entry.messages);
}

pub(crate) fn derive_turn_durations(messages: &[MessageForFts]) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let mut pending_user_ts: Option<i64> = None;
    let mut last_assistant_ts: Option<i64> = None;
    let push_turn = |out: &mut Vec<(u64, String)>, start: i64, end: i64| {
        let delta = end - start;
        if delta > 0 && delta <= MAX_DERIVED_TURN_MS {
            let iso = DateTime::<Utc>::from_timestamp_millis(end)
                .map(|d| d.to_rfc3339())
                .unwrap_or_default();
            out.push((delta as u64, iso));
        }
    };
    for msg in messages {
        let Some(ts) = msg.timestamp_ms else {
            continue;
        };
        if msg.msg_type == "user" {
            if let (Some(start), Some(end)) = (pending_user_ts, last_assistant_ts) {
                push_turn(&mut out, start, end);
            }
            pending_user_ts = Some(ts);
            last_assistant_ts = None;
        } else if msg.msg_type == "assistant" && pending_user_ts.is_some() {
            last_assistant_ts = Some(last_assistant_ts.map_or(ts, |prev| prev.max(ts)));
        }
    }
    if let (Some(start), Some(end)) = (pending_user_ts, last_assistant_ts) {
        push_turn(&mut out, start, end);
    }
    out
}

/// Scan assistant messages in a [`ProviderRecord`] for explicitly created PR
/// URLs on the same line as a creation verb when a provider lacks native PR
/// link extraction.
pub(crate) fn extract_pr_links_from_messages(entry: &mut ProviderRecord) {
    let mut seen: BTreeSet<String> = entry.pr_links.iter().map(|l| l.1.clone()).collect();
    let candidates: Vec<(String, Option<String>)> = entry
        .messages
        .iter()
        .filter(|m| m.msg_type == "assistant" && looks_like_final_pr_text(&m.content))
        .map(|m| {
            let iso = m
                .timestamp_ms
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(|d| d.to_rfc3339());
            (m.content.clone(), iso)
        })
        .collect();
    for (text, iso) in candidates {
        for line in text.lines() {
            if looks_like_final_pr_text(line) {
                append_github_pr_links(entry, &mut seen, line, iso.as_deref());
            }
        }
    }
}
