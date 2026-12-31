//! Cursor CLI (`cursor-agent`) transcript discovery and parsing for
//! `~/.cursor/projects/<encoded-cwd>/agent-transcripts/*.{jsonl,json}`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::telemetry::{
    derive_turn_durations_if_empty, extract_pr_links_from_messages, extract_tool_modified_files,
};
use super::{DiscoveredFile, MessageForFts, ProviderRecord};
use crate::parser::stream_records;

/// Resolve a Cursor CLI projects directory from a root passed to `CursorProvider::at`
/// or `SCRIBER_CURSOR_DIR`. Supports:
/// - `<root>/projects/<encoded>/agent-transcripts/...`
/// - `<root>/<encoded>/agent-transcripts/...` (e.g. `--session-dir cursor=~/.cursor/projects`)
/// - `<root>/agent-transcripts/...` or `<root>` itself named `agent-transcripts`
pub(super) fn resolve_cli_projects_dir(root: &Path) -> Option<PathBuf> {
    let nested = root.join("projects");
    if nested.is_dir() {
        return Some(nested);
    }
    if !root.is_dir() {
        return None;
    }
    if root.file_name().and_then(|n| n.to_str()) == Some("agent-transcripts")
        || root.join("agent-transcripts").is_dir()
    {
        return Some(root.to_path_buf());
    }
    let has_child_transcripts = std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().join("agent-transcripts").is_dir());
    has_child_transcripts.then(|| root.to_path_buf())
}

/// Enumerate Cursor CLI transcripts under `<projects_dir>/*/agent-transcripts/`,
/// `<projects_dir>/agent-transcripts/`, or directly inside `agent-transcripts/`.
pub(super) fn enumerate_cursor_cli_transcripts(projects_dir: &Path) -> Vec<DiscoveredFile> {
    let mut files = Vec::new();
    if projects_dir.file_name().and_then(|n| n.to_str()) == Some("agent-transcripts") {
        let encoded = projects_dir
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let project_display = decode_cursor_project(&encoded);
        collect_cli_files(projects_dir, &project_display, &mut files);
        return files;
    }
    let direct_tr = projects_dir.join("agent-transcripts");
    if direct_tr.is_dir() {
        let encoded = projects_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let project_display = decode_cursor_project(&encoded);
        collect_cli_files(&direct_tr, &project_display, &mut files);
    }
    let Ok(projects) = std::fs::read_dir(projects_dir) else {
        return files;
    };
    for proj_entry in projects.flatten() {
        let proj_path = proj_entry.path();
        if !proj_path.is_dir() {
            continue;
        }
        let transcripts_dir = proj_path.join("agent-transcripts");
        if !transcripts_dir.is_dir() {
            continue;
        }
        let encoded = proj_entry.file_name().to_string_lossy().into_owned();
        let project_display = decode_cursor_project(&encoded);
        collect_cli_files(&transcripts_dir, &project_display, &mut files);
    }
    files
}

fn collect_cli_files(dir: &Path, project_display: &str, out: &mut Vec<DiscoveredFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_cli_files(&path, project_display, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "jsonl" | "json"))
        {
            let sid = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());
            out.push(DiscoveredFile {
                path,
                project_display: project_display.to_string(),
                parent_session_id: None,
                archived: false,
                source_key: sid,
            });
        }
    }
}

fn decode_cursor_project(encoded: &str) -> String {
    if encoded.starts_with("Users-") || encoded.starts_with("home-") {
        crate::store::decode_project_name(&format!("-{encoded}"))
    } else {
        encoded.to_string()
    }
}

pub(super) fn is_cursor_cli_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "jsonl" | "json"))
}

pub(super) fn cursor_cli_projects_dir(home: &Path) -> PathBuf {
    home.join(".cursor").join("projects")
}

pub(super) fn parse_cursor_cli_transcript(file: &DiscoveredFile) -> Result<ProviderRecord> {
    let mut entry = ProviderRecord {
        session_id: file
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned()),
        source_key: file.source_key.clone(),
        project_display: file.project_display.clone(),
        ..Default::default()
    };
    let mut seen_files = BTreeSet::new();

    if file.path.extension().and_then(|e| e.to_str()) == Some("json") {
        let text = std::fs::read_to_string(&file.path)?;
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            if let Some(arr) = val.as_array() {
                for rec in arr {
                    apply_cli_record(&mut entry, rec, &mut seen_files);
                }
            } else if let Some(arr) = val["messages"].as_array() {
                for rec in arr {
                    apply_cli_record(&mut entry, rec, &mut seen_files);
                }
            } else {
                apply_cli_record(&mut entry, &val, &mut seen_files);
            }
        }
    } else {
        stream_records(&file.path, |rec| {
            apply_cli_record(&mut entry, rec, &mut seen_files);
            true
        })?;
    }

    if entry.first_timestamp.is_none()
        && let Ok(meta) = std::fs::metadata(&file.path)
        && let Ok(modified) = meta.modified()
    {
        let dt = DateTime::<Utc>::from(modified);
        entry.first_timestamp = Some(dt);
        entry.last_timestamp = Some(dt);
    }

    if entry.duration_ms == 0
        && let (Some(first), Some(last)) = (entry.first_timestamp, entry.last_timestamp)
    {
        entry.duration_ms = last.signed_duration_since(first).num_milliseconds().max(0) as u64;
    }
    derive_turn_durations_if_empty(&mut entry);
    extract_pr_links_from_messages(&mut entry);
    Ok(entry)
}

fn apply_cli_record(entry: &mut ProviderRecord, rec: &Value, seen_files: &mut BTreeSet<String>) {
    let ts = rec["timestamp"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            rec["timestamp"]
                .as_i64()
                .and_then(DateTime::<Utc>::from_timestamp_millis)
        });
    if let Some(dt) = ts {
        if entry.first_timestamp.is_none_or(|p| dt < p) {
            entry.first_timestamp = Some(dt);
        }
        if entry.last_timestamp.is_none_or(|p| dt > p) {
            entry.last_timestamp = Some(dt);
        }
    }
    let msg = if rec["message"].is_object() {
        &rec["message"]
    } else {
        rec
    };
    let role = msg["role"]
        .as_str()
        .or_else(|| rec["role"].as_str())
        .unwrap_or("");
    if !matches!(role, "user" | "assistant") {
        return;
    }
    entry.message_count += 1;
    if let Some(model) = msg["model"]
        .as_str()
        .or_else(|| rec["model"].as_str())
        .filter(|m| !m.is_empty())
        && entry.model.is_none()
    {
        entry.model = Some(model.to_string());
    }
    let mut text = String::new();
    if let Some(s) = msg["content"].as_str() {
        text.push_str(s);
    } else if let Some(arr) = msg["content"].as_array() {
        for block in arr {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(t) = block["text"].as_str() {
                        if !text.is_empty() {
                            text.push(' ');
                        }
                        text.push_str(t);
                    }
                }
                Some("thinking") => entry.thinking_block_count += 1,
                Some("tool_use") | Some("toolCall") => {
                    if let Some(name) = block["name"].as_str().filter(|n| !n.is_empty()) {
                        entry.tool_names.push(name.to_string());
                        extract_tool_modified_files(
                            name,
                            &block["input"],
                            seen_files,
                            &mut entry.file_paths_modified,
                        );
                    }
                }
                _ => {}
            }
        }
    }
    let effective_ts = ts.or_else(|| extract_inline_timestamp(&text));
    if let Some(dt) = effective_ts {
        if entry.first_timestamp.is_none_or(|p| dt < p) {
            entry.first_timestamp = Some(dt);
        }
        if entry.last_timestamp.is_none_or(|p| dt > p) {
            entry.last_timestamp = Some(dt);
        }
    }
    if !text.trim().is_empty() {
        entry.messages.push(MessageForFts {
            msg_type: role.to_string(),
            content: text,
            timestamp_ms: effective_ts.map(|d| d.timestamp_millis()),
        });
    }
}

/// Extract `<timestamp>...</timestamp>` embedded in Cursor CLI prompt text.
fn extract_inline_timestamp(text: &str) -> Option<DateTime<Utc>> {
    let start = text.find("<timestamp>")? + "<timestamp>".len();
    let end = text[start..].find("</timestamp>")?;
    let raw = text[start..start + end].trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(n) = raw.parse::<i64>() {
        return if n > 100_000_000_000 {
            DateTime::<Utc>::from_timestamp_millis(n)
        } else {
            DateTime::<Utc>::from_timestamp(n, 0)
        };
    }
    None
}
