use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use super::classic::{ParseState, update_timestamps};
use super::{SessionStoreMeta, parse_ts, safe_session_file_name};
use crate::parser::stream_records;
use crate::providers::pr::{
    append_github_pr_links, looks_like_final_pr_text, looks_like_gh_pr_command,
};
use crate::providers::{MessageForFts, ProviderRecord};

pub(super) fn parse_trajectory(path: &Path) -> Result<ProviderRecord> {
    let mut entry = ProviderRecord::default();
    let mut state = ParseState::default();

    stream_records(path, |event| {
        update_timestamps(&mut entry, event["ts"].as_str());
        let ts_ms = event["ts"]
            .as_str()
            .and_then(|t| parse_ts(t).map(|d| d.timestamp_millis()));

        if let Some(session_id) = event["sessionId"].as_str().filter(|s| !s.is_empty()) {
            entry.session_id = Some(session_id.to_string());
        }
        if let Some(workspace) = event["workspaceDir"].as_str().filter(|s| !s.is_empty()) {
            entry.project_display = workspace.to_string();
        }
        if let Some(model) = trajectory_model_key(event).filter(|s| !s.is_empty()) {
            entry.model = Some(model);
        }

        match event["type"].as_str() {
            Some("prompt.submitted") => {
                entry.message_count += 1;
                push_message(
                    &mut entry,
                    "user",
                    text_from_fields(&event["data"], &["prompt"]),
                    ts_ms,
                );
            }
            Some("tool.call") => {
                if let Some(name) = event["data"]["name"].as_str().filter(|s| !s.is_empty()) {
                    entry.tool_names.push(name.to_string());
                    if is_shell_tool(name)
                        && value_mentions_gh_pr(&event["data"])
                        && let Some(id) = event["entryId"]
                            .as_str()
                            .or_else(|| event["data"]["id"].as_str())
                    {
                        state.gh_pr_tool_call_ids.insert(id.to_string());
                    }
                }
            }
            Some("tool.result") => {
                if trajectory_tool_result_matches(&state.gh_pr_tool_call_ids, event)
                    && let Some(text) =
                        text_from_fields(&event["data"], &["output", "text", "result"])
                {
                    append_github_pr_links(
                        &mut entry,
                        &mut state.pr_links_seen,
                        &text,
                        event["ts"].as_str(),
                    );
                }
            }
            Some("model.completed") | Some("trace.artifacts") => {
                handle_trajectory_completion(&mut entry, event, &mut state, ts_ms);
            }
            Some("model.fallback_step") => {
                *entry
                    .stop_reason_counts
                    .entry("model_fallback_step".to_string())
                    .or_insert(0) += 1;
            }
            Some("session.ended") => {
                if let Some(status) = event["data"]["status"].as_str().filter(|s| !s.is_empty()) {
                    *entry
                        .stop_reason_counts
                        .entry(status.to_string())
                        .or_insert(0) += 1;
                }
                for key in ["promptError", "terminalError"] {
                    if event["data"][key].as_str().is_some_and(|s| !s.is_empty()) {
                        *entry.stop_reason_counts.entry(key.to_string()).or_insert(0) += 1;
                    }
                }
            }
            Some("compaction") | Some("context.compacted") => {
                *entry
                    .stop_reason_counts
                    .entry("context_compacted".to_string())
                    .or_insert(0) += 1;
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

fn handle_trajectory_completion(
    entry: &mut ProviderRecord,
    event: &Value,
    state: &mut ParseState,
    ts_ms: Option<i64>,
) {
    let data = &event["data"];
    if let Some(text) = text_from_fields(data, &["assistantText", "assistant_text", "text"]) {
        entry.message_count += 1;
        push_message(entry, "assistant", Some(text.clone()), ts_ms);
        if looks_like_final_pr_text(&text) {
            append_github_pr_links(entry, &mut state.pr_links_seen, &text, event["ts"].as_str());
        }
    } else if let Some(parts) = data["assistantTexts"].as_array() {
        let text = parts
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !text.is_empty() {
            entry.message_count += 1;
            push_message(entry, "assistant", Some(text.clone()), ts_ms);
            if looks_like_final_pr_text(&text) {
                append_github_pr_links(
                    entry,
                    &mut state.pr_links_seen,
                    &text,
                    event["ts"].as_str(),
                );
            }
        }
    }

    if let Some(usage) = data.get("usage") {
        let model = trajectory_model_key(event).unwrap_or_else(|| "unknown".to_string());
        let stats = entry.model_usage.entry(model.clone()).or_default();
        stats.usage.input_tokens += usage["input"].as_u64().unwrap_or(0);
        stats.usage.output_tokens += usage["output"].as_u64().unwrap_or(0);
        stats.usage.cache_read_tokens += usage["cacheRead"].as_u64().unwrap_or(0);
        let writes = usage["cacheWrite"].as_u64();
        stats.cache_write_coverage.observe(writes);
        entry.cache_write_coverage.observe(writes);
        stats.usage.cache_creation_tokens += writes.unwrap_or(0);
        stats.assistant_message_count += 1;
        if let Some(cost) = usage["cost"]["total"]
            .as_f64()
            .or_else(|| data["estimatedCostUsd"].as_f64())
        {
            state.total_cost += cost;
            state.saw_cost = true;
            stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + cost);
        }
        entry.model = Some(model);
    }
}

fn trajectory_model_key(event: &Value) -> Option<String> {
    let model = event["modelId"].as_str().filter(|s| !s.is_empty())?;
    let provider = event["provider"].as_str().unwrap_or("");
    Some(model_key(provider, model))
}

pub(super) fn merge_trajectory_metadata(
    entry: &mut ProviderRecord,
    mut trajectory: ProviderRecord,
    path: &Path,
) {
    if entry.project_display.is_empty() {
        entry.project_display = std::mem::take(&mut trajectory.project_display);
    }
    if entry.model.is_none() {
        entry.model = trajectory.model.take();
    }
    if entry.first_timestamp.is_none_or(|first| {
        trajectory
            .first_timestamp
            .is_some_and(|trajectory_first| trajectory_first < first)
    }) {
        entry.first_timestamp = trajectory.first_timestamp;
    }
    if entry.last_timestamp.is_none_or(|last| {
        trajectory
            .last_timestamp
            .is_some_and(|trajectory_last| trajectory_last > last)
    }) {
        entry.last_timestamp = trajectory.last_timestamp;
    }
    if entry.messages.is_empty() {
        entry.messages = std::mem::take(&mut trajectory.messages);
    }
    if entry.message_count == 0 {
        entry.message_count = trajectory.message_count;
    }
    if entry.embedded_cost.is_none() && trajectory.embedded_cost.is_some() {
        entry.embedded_cost = trajectory.embedded_cost;
    }
    if entry.model_usage.is_empty() {
        entry.model_usage = std::mem::take(&mut trajectory.model_usage);
        entry.usage = std::mem::take(&mut trajectory.usage);
        entry.cache_write_coverage = trajectory.cache_write_coverage;
    } else {
        for (model, trajectory_stats) in &trajectory.model_usage {
            let Some(cost) = trajectory_stats.embedded_cost else {
                continue;
            };
            if let Some(stats) = entry.model_usage.get_mut(model)
                && stats.embedded_cost.is_none()
            {
                stats.embedded_cost = Some(cost);
            }
        }
    }
    if entry.tool_names.is_empty() {
        entry.tool_names = std::mem::take(&mut trajectory.tool_names);
    }
    if entry.pr_links.is_empty() {
        entry.pr_links = std::mem::take(&mut trajectory.pr_links);
    }
    if entry.file_paths_modified.is_empty() {
        entry.file_paths_modified = std::mem::take(&mut trajectory.file_paths_modified);
    }
    if entry.attachments.is_empty() {
        entry.attachments = std::mem::take(&mut trajectory.attachments);
    }
    if entry.permission_modes.is_empty() {
        entry.permission_modes = std::mem::take(&mut trajectory.permission_modes);
    }
    if entry.inference_geo.is_none() {
        entry.inference_geo = trajectory.inference_geo.take();
    }
    if entry.speed.is_none() {
        entry.speed = trajectory.speed;
    }
    if entry.service_tier.is_none() {
        entry.service_tier = trajectory.service_tier.take();
    }
    if entry.iterations == 0 {
        entry.iterations = trajectory.iterations;
    }
    for (reason, count) in trajectory.stop_reason_counts {
        *entry.stop_reason_counts.entry(reason).or_insert(0) += count;
    }
    if trajectory.thinking_block_count > 0 {
        entry.thinking_block_count += trajectory.thinking_block_count;
    }
    merge_extras(
        entry,
        "trajectory_path",
        json!(path.to_string_lossy().into_owned()),
    );
}

pub(super) fn enrich_from_store(
    entry: &mut ProviderRecord,
    store: &SessionStoreMeta,
    agent_id: Option<&str>,
) {
    if let Some(agent_id) = agent_id {
        merge_extras(entry, "agent_id", json!(agent_id));
    }
    let Some(session_id) = entry.session_id.as_deref() else {
        return;
    };
    let mut session_keys = Vec::new();
    let mut matched_entries = Vec::new();
    for (key, value) in &store.entries {
        let matches_session = value["sessionId"].as_str() == Some(session_id)
            || value["usageFamilySessionIds"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(session_id)));
        if matches_session {
            session_keys.push(key.clone());
            matched_entries.push(value);
        }
    }
    if session_keys.is_empty() {
        return;
    }
    merge_extras(entry, "session_keys", json!(session_keys));
    if entry.project_display.is_empty() {
        for field in ["workspaceDir", "cwd", "workspace"] {
            if let Some(v) = matched_entries
                .iter()
                .find_map(|e| e[field].as_str().filter(|s| !s.is_empty()))
            {
                entry.project_display = v.to_string();
                break;
            }
        }
    }
    for field in [
        "status",
        "modelProvider",
        "modelOverride",
        "messageProvider",
        "messageChannel",
        "route",
        "origin",
        "fastMode",
        "compactionCount",
        "sessionFile",
        "usageFamilySessionIds",
    ] {
        if let Some(v) = matched_entries.iter().find_map(|e| e.get(field).cloned()) {
            merge_extras(entry, field, v);
        }
    }
}

pub(super) fn merge_extras(entry: &mut ProviderRecord, key: &str, value: Value) {
    let mut map = entry
        .extras
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.insert(key.to_string(), value);
    entry.extras = Some(Value::Object(map).to_string());
}

pub(super) fn trajectory_paths(
    classic_path: &Path,
    session_id: &str,
    trajectory_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let sibling = classic_path.with_file_name(format!("{session_id}.trajectory.jsonl"));
    paths.push(sibling);
    let pointer = classic_path.with_file_name(format!("{session_id}.trajectory-path.json"));
    if let Ok(raw) = std::fs::read_to_string(pointer)
        && let Ok(value) = serde_json::from_str::<Value>(&raw)
        && let Some(runtime_file) = value["runtimeFile"].as_str().filter(|s| !s.is_empty())
    {
        paths.push(PathBuf::from(runtime_file));
    }
    if let Some(dir) = trajectory_dir {
        paths.push(dir.join(format!("{}.jsonl", safe_session_file_name(session_id))));
    }
    paths.sort();
    paths.dedup();
    paths
}

pub(super) fn push_message(
    entry: &mut ProviderRecord,
    msg_type: &str,
    text: Option<String>,
    ts_ms: Option<i64>,
) {
    if let Some(content) = text.filter(|s| !s.is_empty()) {
        entry.messages.push(MessageForFts {
            msg_type: msg_type.to_string(),
            content,
            timestamp_ms: ts_ms,
        });
    }
}

pub(super) fn content_any_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str().filter(|t| !t.is_empty()) {
        return Some(text.to_string());
    }
    let arr = content.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter(|b| matches!(b["type"].as_str(), Some("text") | Some("output_text")))
        .filter_map(|b| b["text"].as_str().filter(|t| !t.is_empty()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn text_from_fields(value: &Value, fields: &[&str]) -> Option<String> {
    fields
        .iter()
        .find_map(|field| value[*field].as_str().filter(|s| !s.is_empty()))
        .map(str::to_string)
}

pub(super) fn output_text(msg: &Value) -> Option<String> {
    text_from_fields(msg, &["output", "stdout", "stderr", "text"])
}

pub(super) fn tool_result_matches(gh_pr_tool_call_ids: &BTreeSet<String>, msg: &Value) -> bool {
    msg["toolName"].as_str().is_some_and(is_shell_tool)
        && ["toolCallId", "tool_call_id", "callId", "id"]
            .iter()
            .filter_map(|field| msg[*field].as_str())
            .any(|id| gh_pr_tool_call_ids.contains(id))
}

fn trajectory_tool_result_matches(gh_pr_tool_call_ids: &BTreeSet<String>, event: &Value) -> bool {
    event["data"]["name"].as_str().is_some_and(is_shell_tool)
        && ["entryId", "parentEntryId"]
            .iter()
            .filter_map(|field| event[*field].as_str())
            .any(|id| gh_pr_tool_call_ids.contains(id))
}

pub(super) fn message_command_mentions_gh_pr(msg: &Value) -> bool {
    ["command", "cmd", "arguments", "args", "input"]
        .iter()
        .any(|field| value_mentions_gh_pr(&msg[*field]))
}

pub(super) fn value_mentions_gh_pr(value: &Value) -> bool {
    match value {
        Value::String(s) => text_mentions_gh_pr(s),
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            text_mentions_gh_pr(&joined) || items.iter().any(value_mentions_gh_pr)
        }
        Value::Object(map) => map.values().any(value_mentions_gh_pr),
        _ => false,
    }
}

fn text_mentions_gh_pr(text: &str) -> bool {
    looks_like_gh_pr_command(text)
}

pub(super) fn is_shell_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "exec" | "exec_command"
    )
}

pub(super) fn model_key(provider: &str, model: &str) -> String {
    if provider.is_empty() {
        model.to_string()
    } else {
        format!("{provider}/{model}")
    }
}
