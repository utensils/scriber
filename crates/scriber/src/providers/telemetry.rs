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

/// Maximum plausible single-turn wall-clock duration (30 minutes) when deriving
/// turn durations from user → assistant message timestamp pairs.
const MAX_DERIVED_TURN_MS: i64 = 30 * 60 * 1000;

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
        if let Some(patch) = args.as_str() {
            extract_patch_modified_files(patch, seen, out);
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

/// Derive turn durations (user prompt → first subsequent assistant message)
/// when a provider transcript does not emit explicit turn-duration events.
pub(crate) fn derive_turn_durations_if_empty(entry: &mut ProviderRecord) {
    if !entry.turn_durations.is_empty() || entry.messages.len() < 2 {
        return;
    }
    entry.turn_durations = derive_turn_durations(&entry.messages);
}

pub(crate) fn derive_turn_durations(messages: &[MessageForFts]) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let mut pending_user_ts: Option<i64> = None;
    for msg in messages {
        let Some(ts) = msg.timestamp_ms else {
            continue;
        };
        if msg.msg_type == "user" {
            pending_user_ts = Some(ts);
        } else if msg.msg_type == "assistant"
            && let Some(start) = pending_user_ts.take()
        {
            let delta = ts - start;
            if delta > 0 && delta <= MAX_DERIVED_TURN_MS {
                let iso = DateTime::<Utc>::from_timestamp_millis(ts)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                out.push((delta as u64, iso));
            }
        }
    }
    out
}

/// Scan assistant messages in a [`ProviderRecord`] for final PR URLs when a
/// provider has not already extracted them during streaming.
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
        append_github_pr_links(entry, &mut seen, &text, iso.as_deref());
    }
}
