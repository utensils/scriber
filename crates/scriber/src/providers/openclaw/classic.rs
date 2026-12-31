use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use super::parse_ts;
use super::trajectory::{
    content_any_text, is_shell_tool, message_command_mentions_gh_pr, model_key, output_text,
    push_message, tool_result_matches, value_mentions_gh_pr,
};
use crate::parser::stream_records;
use crate::providers::ProviderRecord;
use crate::providers::pr::{append_github_pr_links, looks_like_final_pr_text};

#[derive(Default)]
pub(super) struct ParseState {
    pub(super) total_cost: f64,
    pub(super) saw_cost: bool,
    pub(super) pr_links_seen: BTreeSet<String>,
    pub(super) gh_pr_tool_call_ids: BTreeSet<String>,
}

pub(super) fn parse_classic(path: &Path) -> Result<ProviderRecord> {
    let mut entry = ProviderRecord::default();
    let mut current_model: Option<String> = None;
    let mut state = ParseState::default();

    stream_records(path, |record| {
        update_timestamps(&mut entry, record["timestamp"].as_str());
        let ts_ms = record["timestamp"]
            .as_str()
            .and_then(|t| parse_ts(t).map(|d| d.timestamp_millis()));

        match record["type"].as_str() {
            Some("session") => {
                set_session_fields(&mut entry, record);
            }
            Some("model_change") => {
                let provider = record["provider"].as_str().unwrap_or("");
                let model = record["modelId"].as_str().unwrap_or("");
                if !model.is_empty() {
                    current_model = Some(model_key(provider, model));
                    entry.model = current_model.clone();
                }
            }
            Some("message") => {
                handle_classic_message(
                    &mut entry,
                    &record["message"],
                    current_model.as_deref(),
                    &mut state,
                    record["timestamp"].as_str(),
                    ts_ms,
                );
            }
            _ => {}
        }
        true
    })?;

    if state.saw_cost {
        entry.embedded_cost = Some(state.total_cost);
    }
    Ok(entry)
}

fn set_session_fields(entry: &mut ProviderRecord, record: &Value) {
    if let Some(id) = record["id"].as_str() {
        entry.session_id = Some(id.to_string());
    }
    for key in ["cwd", "workspaceDir", "workspace"] {
        if let Some(cwd) = record[key].as_str().filter(|s| !s.is_empty()) {
            entry.project_display = cwd.to_string();
            break;
        }
    }
}

pub(super) fn update_timestamps(entry: &mut ProviderRecord, timestamp: Option<&str>) {
    if let Some(ts) = timestamp.and_then(parse_ts) {
        if entry.first_timestamp.is_none_or(|p| ts < p) {
            entry.first_timestamp = Some(ts);
        }
        if entry.last_timestamp.is_none_or(|p| ts > p) {
            entry.last_timestamp = Some(ts);
        }
    }
}

fn handle_classic_message(
    entry: &mut ProviderRecord,
    msg: &Value,
    fallback_model: Option<&str>,
    state: &mut ParseState,
    timestamp: Option<&str>,
    ts_ms: Option<i64>,
) {
    match msg["role"].as_str() {
        Some("user") => {
            entry.message_count += 1;
            push_message(entry, "user", content_any_text(&msg["content"]), ts_ms);
        }
        Some("assistant") => {
            entry.message_count += 1;
            accumulate_assistant(entry, msg, fallback_model, state, timestamp, ts_ms);
        }
        Some("toolResult") => {
            if tool_result_matches(&state.gh_pr_tool_call_ids, msg)
                && let Some(text) = content_any_text(&msg["content"])
            {
                append_github_pr_links(entry, &mut state.pr_links_seen, &text, timestamp);
            }
        }
        Some("bashExecution") => {
            if message_command_mentions_gh_pr(msg)
                && let Some(text) = content_any_text(&msg["content"]).or_else(|| output_text(msg))
            {
                append_github_pr_links(entry, &mut state.pr_links_seen, &text, timestamp);
            }
        }
        _ => {}
    }
}

fn accumulate_assistant(
    entry: &mut ProviderRecord,
    msg: &Value,
    fallback_model: Option<&str>,
    state: &mut ParseState,
    timestamp: Option<&str>,
    ts_ms: Option<i64>,
) {
    if let Some(content) = msg["content"].as_array() {
        let mut text_parts = Vec::new();
        for block in content {
            match block["type"].as_str() {
                Some("toolCall") => {
                    if let Some(name) = block["name"].as_str().filter(|s| !s.is_empty()) {
                        entry.tool_names.push(name.to_string());
                    }
                    if block["name"].as_str().is_some_and(is_shell_tool)
                        && value_mentions_gh_pr(&block["arguments"])
                        && let Some(id) = block["id"].as_str()
                    {
                        state.gh_pr_tool_call_ids.insert(id.to_string());
                    }
                }
                Some("thinking") => entry.thinking_block_count += 1,
                Some("text") => {
                    if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) {
                        text_parts.push(t.to_string());
                    }
                }
                _ => {}
            }
        }
        if !text_parts.is_empty() {
            let text = text_parts.join(" ");
            push_message(entry, "assistant", Some(text.clone()), ts_ms);
            if looks_like_final_pr_text(&text) {
                append_github_pr_links(entry, &mut state.pr_links_seen, &text, timestamp);
            }
        }
    }

    if let Some(stop) = msg["stopReason"].as_str().filter(|s| !s.is_empty()) {
        *entry
            .stop_reason_counts
            .entry(stop.to_string())
            .or_insert(0) += 1;
    }

    let provider = msg["provider"].as_str().unwrap_or("");
    let model = msg["model"].as_str().unwrap_or("");
    let key = if model.is_empty() {
        fallback_model.unwrap_or("unknown").to_string()
    } else {
        model_key(provider, model)
    };
    entry.model = Some(key.clone());
    let usage = &msg["usage"];
    if usage.is_object() {
        let stats = entry.model_usage.entry(key).or_default();
        stats.usage.input_tokens += usage["input"].as_u64().unwrap_or(0);
        stats.usage.output_tokens += usage["output"].as_u64().unwrap_or(0);
        stats.usage.cache_read_tokens += usage["cacheRead"].as_u64().unwrap_or(0);
        let writes = usage["cacheWrite"].as_u64();
        stats.cache_write_coverage.observe(writes);
        entry.cache_write_coverage.observe(writes);
        stats.usage.cache_creation_tokens += writes.unwrap_or(0);
        stats.assistant_message_count += 1;
        if let Some(cost) = usage["cost"]["total"].as_f64() {
            state.total_cost += cost;
            state.saw_cost = true;
            stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + cost);
        }
    }
}
