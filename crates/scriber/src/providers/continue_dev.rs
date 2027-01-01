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
        let mut cost_state = ContinueCostState::default();
        if let Some(history) = val["history"].as_array() {
            for item in history {
                apply_continue_history_item(
                    &mut record,
                    item,
                    default_model.as_deref(),
                    &mut seen_files,
                    &mut cost_state,
                );
            }
        }

        // For any priced model that accumulated tokenized turns: if it also had
        // an isolated positive tokenless turn cost, add that to the computed
        // rate-card total so neither turn is lost; otherwise leave
        // `embedded_cost = None` so the row stays `'computed'`.
        let ts_ms = record.first_timestamp.map(|d| d.timestamp_millis());
        for (model, stats) in &mut record.model_usage {
            let p = crate::types::ModelPricing::for_model_at(Some(model), ts_ms);
            let is_priced = p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0;
            if is_priced && stats.usage.total_tokens() > 0 {
                stats.embedded_cost = None;
                let extra = cost_state
                    .tokenless_priced_cost
                    .get(model)
                    .copied()
                    .unwrap_or(0.0);
                if extra > 0.0 {
                    stats.embedded_cost = Some(stats.cost_usd(Some(model), ts_ms) + extra);
                }
            }
        }

        // Use Continue's session-level `usage.totalCost` ONLY as a fallback
        // for tokenless sessions or sessions without priced models. Continue
        // CLI computes `totalCost` with its own flat $1/$2 estimator for
        // unrecognized models, so subtracting scriber's rate card in a mixed
        // priced+unpriced session would invent or drop spend.
        if let Some(total_cost) = val["usage"]["totalCost"]
            .as_f64()
            .filter(|c| c.is_finite() && *c > 0.0)
        {
            apply_session_total_cost(&mut record, total_cost, &cost_state);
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

#[derive(Default)]
struct ContinueCostState {
    incomplete_cost_models: BTreeSet<String>,
    tokenless_priced_cost: std::collections::BTreeMap<String, f64>,
    local_reported_cost: f64,
}

fn apply_continue_history_item(
    record: &mut ProviderRecord,
    item: &Value,
    default_model: Option<&str>,
    seen_files: &mut BTreeSet<String>,
    cost_state: &mut ContinueCostState,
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
        apply_continue_usage(record, msg, item, model, cost_state);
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

/// Return `true` when `model` is a local self-hosted runtime or `:free`
/// endpoint whose reported `totalCost` should be ignored (unless the user
/// configured an explicit pricing override). Delegates to the single source of
/// truth [`crate::types::ModelPricing::is_local_or_free`].
fn is_local_or_free_continue_model(model: &str) -> bool {
    let p = crate::types::ModelPricing::for_model(Some(model));
    if p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0 {
        return false;
    }
    crate::types::ModelPricing::is_local_or_free(model)
}

fn apply_continue_usage(
    record: &mut ProviderRecord,
    msg: &Value,
    item: &Value,
    model: Option<&str>,
    cost_state: &mut ContinueCostState,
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
    let raw_positive_cost = usage["totalCost"]
        .as_f64()
        .or_else(|| usage["cost"].as_f64())
        .filter(|c| c.is_finite() && *c > 0.0);
    let is_local_free = model.is_some_and(is_local_or_free_continue_model);
    let model_is_priced = model.is_some_and(|m| {
        let p = crate::types::ModelPricing::for_model(Some(m));
        p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0
    });
    let has_tokens = inp > 0 || out > 0 || cr > 0 || cw > 0;
    if is_local_free && let Some(c) = raw_positive_cost {
        cost_state.local_reported_cost += c;
    }
    let positive_msg_cost = if is_local_free || (has_tokens && model_is_priced) {
        None
    } else {
        raw_positive_cost
    };
    if !has_tokens && positive_msg_cost.is_none() {
        return;
    }
    let key = model.unwrap_or("unknown").to_string();
    if positive_msg_cost.is_none() {
        cost_state.incomplete_cost_models.insert(key.clone());
    } else if !has_tokens
        && model_is_priced
        && let Some(c) = positive_msg_cost
    {
        *cost_state
            .tokenless_priced_cost
            .entry(key.clone())
            .or_insert(0.0) += c;
    }
    let stats = record.model_usage.entry(key).or_default();
    stats.usage.input_tokens += inp;
    stats.usage.output_tokens += out;
    stats.usage.cache_read_tokens += cr;
    stats.usage.cache_creation_tokens += cw;
    stats.assistant_message_count += 1;
    if let Some(c) = positive_msg_cost {
        stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + c);
    }
    record.usage.input_tokens += inp;
    record.usage.output_tokens += out;
    record.usage.cache_read_tokens += cr;
    record.usage.cache_creation_tokens += cw;
}

/// Allocate session-level `totalCost` across unpriced, non-local models that
/// lack complete per-message embedded costs. Subtract any ignored local-model
/// costs baked into `totalCost` so bogus Ollama charges never bleed into other
/// models. Skip session-level fallback when priced models with tokens are also
/// present, because Continue's session total mixes its own flat $1/$2 estimate
/// with scriber's rate card.
fn apply_session_total_cost(
    record: &mut ProviderRecord,
    total_cost: f64,
    cost_state: &ContinueCostState,
) {
    if record.model_usage.is_empty() {
        if !record
            .model
            .as_deref()
            .is_some_and(is_local_or_free_continue_model)
        {
            let net = (total_cost - cost_state.local_reported_cost).max(0.0);
            if net > 0.0 {
                record.embedded_cost = Some(net);
            }
        }
        return;
    }

    let ts_ms = record.first_timestamp.map(|d| d.timestamp_millis());
    let mut accounted_usd = cost_state.local_reported_cost;
    let mut fallback_keys = Vec::new();
    for (model, stats) in &record.model_usage {
        if is_local_or_free_continue_model(model) {
            continue;
        }
        let p = crate::types::ModelPricing::for_model_at(Some(model), ts_ms);
        let is_priced = p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0;
        if is_priced && stats.usage.total_tokens() > 0 {
            // Do not subtract scriber's rate card from Continue's flat $1/$2
            // session total; keep per-message costs on unpriced models verbatim.
            return;
        }
        if let Some(c) = stats.embedded_cost {
            accounted_usd += c;
            if cost_state.incomplete_cost_models.contains(model) {
                fallback_keys.push(model.clone());
            }
        } else {
            fallback_keys.push(model.clone());
        }
    }

    let remainder = (total_cost - accounted_usd).max(0.0);
    if fallback_keys.is_empty() || remainder <= 0.0 {
        return;
    }
    let total_tok: u64 = fallback_keys
        .iter()
        .filter_map(|k| record.model_usage.get(k))
        .map(|s| s.usage.total_tokens())
        .sum();
    let n = fallback_keys.len() as f64;
    for key in fallback_keys {
        if let Some(stats) = record.model_usage.get_mut(&key) {
            let share = if total_tok > 0 {
                stats.usage.total_tokens() as f64 / total_tok as f64
            } else {
                1.0 / n
            };
            stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + remainder * share);
        }
    }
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
