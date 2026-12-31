//! Continue.dev (VS Code / JetBrains / CLI) provider.
//!
//! Reads per-session JSON transcripts under `~/.continue/sessions/*.json`
//! (skipping the `sessions.json` metadata index). Override via
//! `SCRIBER_CONTINUE_DIR`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::telemetry::{
    derive_turn_durations_if_empty, extract_pr_links_from_messages, extract_tool_modified_files,
};
use super::{DiscoveredFile, MessageForFts, ProviderRecord, SessionProvider, expand_home};

pub struct ContinueProvider {
    sessions_dir: PathBuf,
}

impl ContinueProvider {
    pub fn new() -> Result<Self> {
        let dir = if let Ok(v) = std::env::var("SCRIBER_CONTINUE_DIR")
            && !v.trim().is_empty()
        {
            expand_home(v.trim())?
        } else {
            dirs::home_dir()
                .context("could not find home directory")?
                .join(".continue/sessions")
        };
        Ok(Self::at(dir))
    }

    pub fn at(sessions_dir: PathBuf) -> Self {
        Self { sessions_dir }
    }
}

impl SessionProvider for ContinueProvider {
    fn id(&self) -> &'static str {
        "continue"
    }

    fn root_dir(&self) -> &Path {
        &self.sessions_dir
    }

    fn enabled(&self) -> bool {
        self.sessions_dir.is_dir()
    }

    fn enumerate(&self) -> Result<Vec<DiscoveredFile>> {
        let mut files = Vec::new();
        if !self.sessions_dir.is_dir() {
            return Ok(files);
        }
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Ok(files);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("sessions.json") {
                continue;
            }
            files.push(DiscoveredFile {
                path,
                project_display: String::new(),
                parent_session_id: None,
                archived: false,
                source_key: None,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn parse(&self, file: &DiscoveredFile) -> Result<ProviderRecord> {
        let text = std::fs::read_to_string(&file.path)?;
        let val: Value = serde_json::from_str(&text)?;
        let mut record = ProviderRecord {
            session_id: val["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    file.path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                }),
            project_display: val["workspaceDirectory"].as_str().unwrap_or("").to_string(),
            ..Default::default()
        };
        record.source_key = record.session_id.clone();

        if let Some(ts) = parse_continue_ts(&val["dateCreated"]) {
            record.first_timestamp = Some(ts);
            record.last_timestamp = Some(ts);
        }

        let default_model = val["chatModelTitle"]
            .as_str()
            .or_else(|| val["model"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if default_model.is_some() {
            record.model = default_model.clone();
        }

        let mut seen_files = BTreeSet::new();
        if let Some(history) = val["history"].as_array() {
            for item in history {
                apply_continue_history_item(
                    &mut record,
                    item,
                    default_model.as_deref(),
                    &mut seen_files,
                );
            }
        }

        if record.duration_ms == 0
            && let (Some(first), Some(last)) = (record.first_timestamp, record.last_timestamp)
        {
            record.duration_ms = last.signed_duration_since(first).num_milliseconds().max(0) as u64;
        }
        derive_turn_durations_if_empty(&mut record);
        extract_pr_links_from_messages(&mut record);
        Ok(record)
    }
}

fn apply_continue_history_item(
    record: &mut ProviderRecord,
    item: &Value,
    default_model: Option<&str>,
    seen_files: &mut BTreeSet<String>,
) {
    let msg = if item["message"].is_object() {
        &item["message"]
    } else {
        item
    };
    let role = match msg["role"].as_str() {
        Some("user") => "user",
        Some("assistant") => "assistant",
        Some("thinking") => {
            record.thinking_block_count += 1;
            return;
        }
        _ => return,
    };
    record.message_count += 1;
    let ts = parse_continue_ts(&item["timestamp"]).or_else(|| parse_continue_ts(&msg["timestamp"]));
    if let Some(dt) = ts {
        record.first_timestamp = Some(record.first_timestamp.map_or(dt, |p| p.min(dt)));
        record.last_timestamp = Some(record.last_timestamp.map_or(dt, |p| p.max(dt)));
    }
    let content = continue_text(&msg["content"]);
    if !content.trim().is_empty() {
        record.messages.push(MessageForFts {
            msg_type: role.to_string(),
            content,
            timestamp_ms: ts.map(|d| d.timestamp_millis()),
        });
    }

    if role == "assistant" {
        let model = msg["model"]
            .as_str()
            .or_else(|| item["model"].as_str())
            .filter(|s| !s.is_empty())
            .or(default_model);
        if let Some(m) = model {
            record.model = Some(m.to_string());
        }
        apply_continue_usage(record, msg, item, model);
        if let Some(calls) = msg["toolCalls"]
            .as_array()
            .or_else(|| item["toolCallStates"].as_array())
        {
            for call in calls {
                let name = call["function"]["name"]
                    .as_str()
                    .or_else(|| call["toolCall"]["function"]["name"].as_str())
                    .or_else(|| call["name"].as_str())
                    .filter(|s| !s.is_empty());
                if let Some(name) = name {
                    record.tool_names.push(name.to_string());
                    let args = if !call["function"]["arguments"].is_null() {
                        &call["function"]["arguments"]
                    } else if !call["toolCall"]["function"]["arguments"].is_null() {
                        &call["toolCall"]["function"]["arguments"]
                    } else {
                        &call["arguments"]
                    };
                    extract_tool_modified_files(
                        name,
                        args,
                        seen_files,
                        &mut record.file_paths_modified,
                    );
                }
            }
        }
    }
}

fn apply_continue_usage(
    record: &mut ProviderRecord,
    msg: &Value,
    item: &Value,
    model: Option<&str>,
) {
    let usage = if msg["usage"].is_object() {
        &msg["usage"]
    } else if item["usage"].is_object() {
        &item["usage"]
    } else {
        return;
    };
    let inp = usage["promptTokens"]
        .as_u64()
        .or_else(|| usage["input_tokens"].as_u64())
        .or_else(|| usage["prompt_tokens"].as_u64())
        .unwrap_or(0);
    let out = usage["completionTokens"]
        .as_u64()
        .or_else(|| usage["output_tokens"].as_u64())
        .or_else(|| usage["completion_tokens"].as_u64())
        .unwrap_or(0);
    let cr = usage["cacheReadInputTokens"]
        .as_u64()
        .or_else(|| usage["cache_read_input_tokens"].as_u64())
        .unwrap_or(0);
    let cw = usage["cacheCreationInputTokens"]
        .as_u64()
        .or_else(|| usage["cache_creation_input_tokens"].as_u64())
        .unwrap_or(0);
    if inp == 0 && out == 0 && cr == 0 && cw == 0 {
        return;
    }
    let key = model.unwrap_or("unknown").to_string();
    let stats = record.model_usage.entry(key).or_default();
    stats.usage.input_tokens += inp;
    stats.usage.output_tokens += out;
    stats.usage.cache_read_tokens += cr;
    stats.usage.cache_creation_tokens += cw;
    stats.assistant_message_count += 1;
    record.usage.input_tokens += inp;
    record.usage.output_tokens += out;
    record.usage.cache_read_tokens += cr;
    record.usage.cache_creation_tokens += cw;
}

fn parse_continue_ts(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(s) = v.as_str() {
        if let Ok(ms) = s.parse::<i64>() {
            return DateTime::<Utc>::from_timestamp_millis(ms);
        }
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    } else {
        v.as_i64().and_then(DateTime::<Utc>::from_timestamp_millis)
    }
}

fn continue_text(v: &Value) -> String {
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
