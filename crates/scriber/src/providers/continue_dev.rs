//! Continue.dev (VS Code / JetBrains / CLI) provider.
//!
//! Reads per-session JSON transcripts under `~/.continue/sessions/*.json` and
//! joins creation timestamps + workspace directories from sibling
//! `sessions.json` (with file mtime fallback) so date-filtered reports always
//! include Continue sessions. Override via `SCRIBER_CONTINUE_DIR`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::telemetry::extract_tool_modified_files;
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
        let session_id = val["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                file.path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            });
        let manifest = session_id
            .as_deref()
            .and_then(|sid| load_manifest_entry(&file.path, sid));

        let workspace_dir = val["workspaceDirectory"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| manifest.as_ref().and_then(|m| m.workspace_dir.clone()))
            .unwrap_or_default();

        let mut record = ProviderRecord {
            session_id: session_id.clone(),
            source_key: session_id,
            project_display: workspace_dir,
            ..Default::default()
        };

        let created_ts = parse_continue_ts(&val["dateCreated"])
            .or_else(|| manifest.as_ref().and_then(|m| m.date_created))
            .or_else(|| file_mtime_utc(&file.path));
        if let Some(ts) = created_ts {
            record.first_timestamp = Some(ts);
            record.last_timestamp = Some(ts);
        }

        let default_model = val["chatModelTitle"]
            .as_str()
            .or_else(|| val["model"].as_str())
            .filter(|s| !s.is_empty())
            .map(normalize_continue_model);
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

        // Use Continue's session-level `usage.totalCost` ONLY as a fallback
        // for tokenless sessions or models that scriber does not price on its
        // own rate card. Continue CLI's internal estimator falls back to a flat
        // $1/$2 rate (ignoring cache tokens) for Claude 5.x and slash-routed
        // IDs, so priced models with tokens must stay `'computed'` for accurate
        // caching math and future `PRICING_REVISION` upgrades.
        if let Some(total_cost) = val["usage"]["totalCost"]
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            if record.model_usage.is_empty() {
                record.embedded_cost = Some(total_cost);
            } else {
                let all_need_fallback = record.model_usage.iter().all(|(m, s)| {
                    let p = crate::types::ModelPricing::for_model(Some(m));
                    s.usage.total_tokens() == 0
                        || (p.input_per_mtok == 0.0 && p.output_per_mtok == 0.0)
                });
                if all_need_fallback {
                    let total_tok: u64 = record
                        .model_usage
                        .values()
                        .map(|s| s.usage.total_tokens())
                        .sum();
                    let n = record.model_usage.len() as f64;
                    for stats in record.model_usage.values_mut() {
                        let share = if total_tok > 0 {
                            stats.usage.total_tokens() as f64 / total_tok as f64
                        } else {
                            1.0 / n
                        };
                        stats.embedded_cost = Some(total_cost * share);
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

struct ManifestEntry {
    date_created: Option<DateTime<Utc>>,
    workspace_dir: Option<String>,
}

fn load_manifest_entry(session_path: &Path, session_id: &str) -> Option<ManifestEntry> {
    let manifest_path = session_path.parent()?.join("sessions.json");
    let text = std::fs::read_to_string(manifest_path).ok()?;
    let arr = serde_json::from_str::<Value>(&text).ok()?;
    let items = arr.as_array()?;
    let item = items
        .iter()
        .find(|entry| entry["sessionId"].as_str() == Some(session_id))?;
    Some(ManifestEntry {
        date_created: parse_continue_ts(&item["dateCreated"]),
        workspace_dir: item["workspaceDirectory"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

fn file_mtime_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(modified))
}

/// Normalize Continue display titles (e.g. `"Claude Opus 4.5"` → `"claude-opus-4.5"`,
/// `"Claude 4.5 Opus"` → `"claude-opus-4.5"`, `"Claude 3.7 Sonnet (Anthropic)"` →
/// `"claude-sonnet-3.7"`) so display titles resolve to the right pricing tier
/// instead of falling through to legacy rates.
fn normalize_continue_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('/') || !trimmed.contains(' ') {
        return trimmed.to_string();
    }
    let without_paren = trimmed
        .split_once(" (")
        .map(|(head, _)| head.trim())
        .unwrap_or(trimmed);
    let words: Vec<String> = without_paren
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    // Reorder `"claude <ver> <opus|sonnet|haiku|fable|mythos>"` to
    // `"claude-<family>-<ver>"` (keeping `"3"` / `"3.5"` haiku intact).
    if words.len() == 3
        && words[0] == "claude"
        && matches!(
            words[2].as_str(),
            "opus" | "sonnet" | "haiku" | "fable" | "mythos"
        )
        && words[1].chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        if words[2] == "haiku" && matches!(words[1].as_str(), "3" | "3.0" | "3.5") {
            return format!("claude-{}-haiku", words[1].replace('.', "-"));
        }
        return format!("claude-{}-{}", words[2], words[1]);
    }
    words.join("-")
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
        let usage = if msg["usage"].is_object() {
            &msg["usage"]
        } else {
            &item["usage"]
        };
        let model_owned = msg["model"]
            .as_str()
            .or_else(|| item["model"].as_str())
            .or_else(|| usage["model"].as_str())
            .filter(|s| !s.is_empty())
            .map(normalize_continue_model);
        let model = model_owned.as_deref().or(default_model);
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
    let details = if usage["promptTokensDetails"].is_object() {
        &usage["promptTokensDetails"]
    } else {
        &usage["prompt_tokens_details"]
    };
    let cr = details["cachedTokens"]
        .as_u64()
        .or_else(|| details["cache_read_tokens"].as_u64())
        .or_else(|| details["cached_tokens"].as_u64())
        .or_else(|| usage["cacheReadInputTokens"].as_u64())
        .or_else(|| usage["cache_read_input_tokens"].as_u64())
        .unwrap_or(0);
    let cw = details["cacheWriteTokens"]
        .as_u64()
        .or_else(|| details["cache_write_tokens"].as_u64())
        .or_else(|| usage["cacheCreationInputTokens"].as_u64())
        .or_else(|| usage["cache_creation_input_tokens"].as_u64())
        .unwrap_or(0);
    let raw_in = usage["promptTokens"]
        .as_u64()
        .or_else(|| usage["input_tokens"].as_u64())
        .or_else(|| usage["prompt_tokens"].as_u64())
        .unwrap_or(0);
    // Direct Anthropic adapter (`Anthropic.ts` & CLI) sets `promptTokens` to
    // Anthropic's already-uncached `input_tokens`, whereas OpenRouter /
    // OpenAI-compatible adapters (`anthropic/claude-...`, `openrouter/...`)
    // include cached tokens inside `prompt_tokens`. Never subtract when direct
    // Anthropic or when `cr + cw > raw_in`.
    let is_direct_anthropic = model.is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        !lower.contains('/')
            && (lower.contains("claude")
                || lower.contains("opus")
                || lower.contains("sonnet")
                || lower.contains("haiku")
                || lower.contains("fable")
                || lower.contains("mythos"))
    });
    let inp = if details.is_object() && !is_direct_anthropic && raw_in >= cr.saturating_add(cw) {
        raw_in.saturating_sub(cr).saturating_sub(cw)
    } else {
        raw_in
    };
    let out = usage["completionTokens"]
        .as_u64()
        .or_else(|| usage["output_tokens"].as_u64())
        .or_else(|| usage["completion_tokens"].as_u64())
        .unwrap_or(0);
    // Preserve unrounded per-message `totalCost`/`cost` only when tokens are
    // absent or the model has no built-in scriber rate card.
    let model_is_priced = model.is_some_and(|m| {
        let p = crate::types::ModelPricing::for_model(Some(m));
        p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0
    });
    let has_tokens = inp > 0 || out > 0 || cr > 0 || cw > 0;
    let msg_cost = if has_tokens && model_is_priced {
        None
    } else {
        usage["totalCost"]
            .as_f64()
            .or_else(|| usage["cost"].as_f64())
            .filter(|c| c.is_finite() && *c >= 0.0)
    };
    if !has_tokens && msg_cost.is_none() {
        return;
    }
    let key = model.unwrap_or("unknown").to_string();
    let stats = record.model_usage.entry(key).or_default();
    stats.usage.input_tokens += inp;
    stats.usage.output_tokens += out;
    stats.usage.cache_read_tokens += cr;
    stats.usage.cache_creation_tokens += cw;
    stats.assistant_message_count += 1;
    if let Some(c) = msg_cost {
        stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + c);
    }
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
