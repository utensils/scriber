//! Qwen Code (`qwen-code`) CLI provider.
//!
//! Indexes Qwen Code's local chat transcripts across both current and legacy
//! storage layouts:
//! - Current: `~/.qwen/projects/<encoded-cwd>/chats/<sessionId>.jsonl`
//!   (`message.parts`, `usageMetadata`, `cwd`, `model`)
//! - Legacy: `~/.qwen/tmp/<project-hash>/chats/session-*.{json,jsonl}`
//!
//! Deliberately excludes `logs.json` (cross-session prompt log that would
//! double-count messages) and `checkpoints/*.json` (state snapshots), matching
//! the Gemini CLI provider. Override root via `SCRIBER_QWEN_DIR`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::telemetry::extract_tool_modified_files;
use super::{DiscoveredFile, MessageForFts, ProviderRecord, SessionProvider, expand_home};

pub struct QwenProvider {
    base_dir: PathBuf,
}

impl QwenProvider {
    pub fn new() -> Result<Self> {
        let dir = if let Ok(v) = std::env::var("SCRIBER_QWEN_DIR")
            && !v.trim().is_empty()
        {
            expand_home(v.trim())?
        } else {
            dirs::home_dir()
                .context("could not find home directory")?
                .join(".qwen")
        };
        Ok(Self::at(dir))
    }

    pub fn at(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    fn scan_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for sub in ["projects", "tmp"] {
            let p = self.base_dir.join(sub);
            if p.is_dir() {
                roots.push(p);
            }
        }
        if roots.is_empty() && self.base_dir.is_dir() {
            roots.push(self.base_dir.clone());
        }
        roots
    }
}

impl SessionProvider for QwenProvider {
    fn id(&self) -> &'static str {
        "qwen"
    }

    fn root_dir(&self) -> &Path {
        &self.base_dir
    }

    fn enabled(&self) -> bool {
        self.base_dir.join("projects").is_dir()
            || self.base_dir.join("tmp").is_dir()
            || (self.base_dir.is_dir() && has_qwen_session_files(&self.base_dir))
    }

    fn enumerate(&self) -> Result<Vec<DiscoveredFile>> {
        let mut files = Vec::new();
        let mut visited = BTreeSet::new();
        for root in self.scan_roots() {
            collect_qwen_files(&root, &mut visited, &mut files)?;
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn parse(&self, file: &DiscoveredFile) -> Result<ProviderRecord> {
        let text = std::fs::read_to_string(&file.path)?;
        let mut record = ProviderRecord {
            session_id: file
                .path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned()),
            project_display: file.project_display.clone(),
            ..Default::default()
        };
        let mut seen_files = BTreeSet::new();

        if file.path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if let Ok(val) = serde_json::from_str::<Value>(line) {
                    apply_qwen_item(&mut record, &val, &mut seen_files);
                }
            }
        } else if let Ok(val) = serde_json::from_str::<Value>(&text) {
            if let Some(arr) = val.as_array() {
                for item in arr {
                    apply_qwen_item(&mut record, item, &mut seen_files);
                }
            } else {
                apply_qwen_root_meta(&mut record, &val);
                if let Some(arr) = val["messages"].as_array() {
                    for item in arr {
                        apply_qwen_item(&mut record, item, &mut seen_files);
                    }
                }
            }
        }

        if record.duration_ms == 0
            && let (Some(first), Some(last)) = (record.first_timestamp, record.last_timestamp)
        {
            record.duration_ms = last.signed_duration_since(first).num_milliseconds().max(0) as u64;
        }
        Ok(record)
    }
}

fn has_qwen_session_files(dir: &Path) -> bool {
    let mut visited = BTreeSet::new();
    let mut found = Vec::new();
    let _ = collect_qwen_files(dir, &mut visited, &mut found);
    !found.is_empty()
}

fn collect_qwen_files(
    dir: &Path,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<DiscoveredFile>,
) -> Result<()> {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canon) {
        return Ok(());
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("checkpoints") {
                continue;
            }
            collect_qwen_files(&path, visited, out)?;
            continue;
        }
        if !is_qwen_chat_file(&path) {
            continue;
        }
        let project = find_project_root(&path).unwrap_or_default();
        out.push(DiscoveredFile {
            path,
            project_display: project,
            parent_session_id: None,
            archived: false,
            source_key: None,
        });
    }
    Ok(())
}

fn is_qwen_chat_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if name == "logs.json" || !matches!(ext, "json" | "jsonl") {
        return false;
    }
    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());
    if parent_name == Some("checkpoints") {
        return false;
    }
    parent_name == Some("chats") || name.starts_with("session-")
}

fn find_project_root(path: &Path) -> Option<String> {
    for anc in path.ancestors().skip(1).take(3) {
        let marker = anc.join(".project_root");
        if let Ok(text) = std::fs::read_to_string(marker) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    // Current layout: `~/.qwen/projects/<encoded-cwd>/chats/<sessionId>.jsonl`
    let chats_dir = path.parent()?;
    if chats_dir.file_name().and_then(|n| n.to_str()) == Some("chats")
        && let Some(proj_dir) = chats_dir.parent()
        && let Some(parent) = proj_dir.parent()
        && parent.file_name().and_then(|n| n.to_str()) == Some("projects")
        && let Some(encoded) = proj_dir.file_name().and_then(|n| n.to_str())
        && encoded.starts_with('-')
    {
        return Some(crate::store::decode_project_name(encoded));
    }
    None
}

fn apply_qwen_root_meta(record: &mut ProviderRecord, val: &Value) {
    if let Some(sid) = val["sessionId"].as_str().filter(|s| !s.is_empty()) {
        record.session_id = Some(sid.to_string());
    }
    if let Some(ts) = parse_ts(&val["startTime"]) {
        record.first_timestamp = Some(record.first_timestamp.map_or(ts, |p| p.min(ts)));
    }
    if let Some(ts) = parse_ts(&val["lastUpdated"]) {
        record.last_timestamp = Some(record.last_timestamp.map_or(ts, |p| p.max(ts)));
    }
    if record.project_display.is_empty()
        && let Some(dir) = val["directories"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| val["cwd"].as_str())
            .filter(|s| !s.is_empty())
    {
        record.project_display = dir.to_string();
    }
}

fn apply_qwen_item(record: &mut ProviderRecord, msg: &Value, seen_files: &mut BTreeSet<String>) {
    if let Some(sid) = msg["sessionId"].as_str().filter(|s| !s.is_empty()) {
        record.session_id = Some(sid.to_string());
    }
    // Authoritative `cwd` inside the JSONL record beats lossy encoded directory names.
    if let Some(cwd) = msg["cwd"].as_str().filter(|s| !s.is_empty()) {
        record.project_display = cwd.to_string();
    }
    let raw_role = msg["type"]
        .as_str()
        .or_else(|| msg["role"].as_str())
        .or_else(|| msg["message"]["role"].as_str())
        .unwrap_or("");
    let role = match raw_role {
        "user" => "user",
        "qwen" | "gemini" | "assistant" | "model" => "assistant",
        _ => return,
    };
    record.message_count += 1;
    let ts = parse_ts(&msg["timestamp"]);
    if let Some(dt) = ts {
        record.first_timestamp = Some(record.first_timestamp.map_or(dt, |p| p.min(dt)));
        record.last_timestamp = Some(record.last_timestamp.map_or(dt, |p| p.max(dt)));
    }

    let text = extract_qwen_message_text(msg, record, seen_files);
    if !text.trim().is_empty() {
        record.messages.push(MessageForFts {
            msg_type: role.to_string(),
            content: text,
            timestamp_ms: ts.map(|d| d.timestamp_millis()),
        });
    }

    if role == "assistant" {
        if let Some(model) = msg["model"].as_str().filter(|m| !m.is_empty()) {
            record.model = Some(model.to_string());
        }
        apply_qwen_tokens(record, msg);
        if let Some(thoughts) = msg["thoughts"].as_array() {
            record.thinking_block_count += thoughts.len() as u64;
        }
        if let Some(calls) = msg["toolCalls"].as_array() {
            for call in calls {
                if let Some(name) = call["name"].as_str().filter(|n| !n.is_empty()) {
                    record.tool_names.push(name.to_string());
                    extract_tool_modified_files(
                        name,
                        &call["args"],
                        seen_files,
                        &mut record.file_paths_modified,
                    );
                }
            }
        }
    }
}

fn extract_qwen_message_text(
    msg: &Value,
    record: &mut ProviderRecord,
    seen_files: &mut BTreeSet<String>,
) -> String {
    if let Some(parts) = msg["message"]["parts"].as_array() {
        let mut texts = Vec::new();
        for part in parts {
            if part["thought"].as_bool() == Some(true) {
                record.thinking_block_count += 1;
                continue;
            }
            if let Some(t) = part["text"].as_str()
                && !t.is_empty()
            {
                texts.push(t.to_string());
            }
            if let Some(fc) = part["functionCall"].as_object()
                && let Some(name) = fc.get("name").and_then(Value::as_str)
                && !name.is_empty()
            {
                record.tool_names.push(name.to_string());
                if let Some(args) = fc.get("args") {
                    extract_tool_modified_files(
                        name,
                        args,
                        seen_files,
                        &mut record.file_paths_modified,
                    );
                }
            }
        }
        return texts.join("\n");
    }
    extract_text(if !msg["content"].is_null() {
        &msg["content"]
    } else {
        &msg["message"]
    })
}

fn apply_qwen_tokens(record: &mut ProviderRecord, msg: &Value) {
    let (raw_in, cached, out) = if let Some(um) = msg["usageMetadata"].as_object() {
        let raw_in = um
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached = um
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // Qwen Code's OpenAI-compatible converter already includes reasoning
        // tokens inside `candidatesTokenCount`; do not add `thoughtsTokenCount`
        // on top or completion tokens are double-counted.
        let out = um
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        (raw_in, cached, out)
    } else {
        let usage = if msg["tokens"].is_object() {
            &msg["tokens"]
        } else if msg["usage"].is_object() {
            &msg["usage"]
        } else {
            return;
        };
        let raw_in = usage["input"]
            .as_u64()
            .or_else(|| usage["input_tokens"].as_u64())
            .or_else(|| usage["prompt_tokens"].as_u64())
            .unwrap_or(0);
        let cached = usage["cached"]
            .as_u64()
            .or_else(|| usage["cache_read_input_tokens"].as_u64())
            .unwrap_or(0);
        let out = usage["output"]
            .as_u64()
            .or_else(|| usage["output_tokens"].as_u64())
            .or_else(|| usage["completion_tokens"].as_u64())
            .unwrap_or(0)
            + usage["thoughts"].as_u64().unwrap_or(0);
        (raw_in, cached, out)
    };

    let inp = raw_in.saturating_sub(cached);
    if inp == 0 && out == 0 && cached == 0 {
        return;
    }
    let model_key = msg["model"]
        .as_str()
        .filter(|m| !m.is_empty())
        .or(record.model.as_deref())
        .unwrap_or("qwen")
        .to_string();
    let stats = record.model_usage.entry(model_key).or_default();
    stats.usage.input_tokens += inp;
    stats.usage.output_tokens += out;
    stats.usage.cache_read_tokens += cached;
    stats.assistant_message_count += 1;
    record.usage.input_tokens += inp;
    record.usage.output_tokens += out;
    record.usage.cache_read_tokens += cached;
}

fn parse_ts(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(s) = v.as_str() {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    } else {
        v.as_i64().and_then(DateTime::<Utc>::from_timestamp_millis)
    }
}

fn extract_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
