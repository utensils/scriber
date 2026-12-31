use std::collections::BTreeSet;
use std::io::BufRead;
use std::path::Path;

use anyhow::Result;

use crate::providers::pr::{
    extract_final_pr_links, extract_github_pr_links, looks_like_gh_pr_command,
};

pub(super) fn backfill_codex_pr_links(path: &Path) -> Result<Vec<(i64, String, String, String)>> {
    let reader = crate::parser::transcript_reader(path)?;
    let mut gh_pr_call_ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut links = Vec::new();

    for line in reader.lines() {
        let line = line?;
        if !is_pr_candidate_line(&line) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let timestamp = record["timestamp"].as_str().unwrap_or_default();
        let payload = match record["type"].as_str() {
            Some("response_item") | Some("event_msg") => &record["payload"],
            Some("message") => &record,
            _ => continue,
        };

        match payload["type"].as_str() {
            Some("function_call") | Some("custom_tool_call") => {
                if payload_has_gh_pr_command(payload)
                    && let Some(call_id) = payload["call_id"]
                        .as_str()
                        .or_else(|| payload["id"].as_str())
                {
                    gh_pr_call_ids.insert(call_id.to_string());
                }
            }
            Some("exec_command_end") if payload_has_gh_pr_command(payload) => {
                append_links_from_value_fields(
                    &mut links,
                    &mut seen,
                    payload,
                    timestamp,
                    &["stdout", "stderr", "aggregated_output", "output"],
                );
            }
            Some("function_call_output") | Some("custom_tool_call_output") => {
                let call_id = payload["call_id"]
                    .as_str()
                    .or_else(|| payload["id"].as_str());
                let trusted = call_id.is_some_and(|id| gh_pr_call_ids.contains(id));
                if trusted {
                    append_links_from_value_fields(
                        &mut links,
                        &mut seen,
                        payload,
                        timestamp,
                        &["output", "stdout", "stderr", "aggregated_output"],
                    );
                }
            }
            Some("agent_message") => {
                if let Some(text) = payload["message"].as_str() {
                    append_final_links_from_text(&mut links, &mut seen, text, timestamp);
                }
            }
            Some("message") if payload["role"].as_str() == Some("assistant") => {
                if let Some(text) = codex_message_text(payload) {
                    append_final_links_from_text(&mut links, &mut seen, &text, timestamp);
                }
            }
            _ => {}
        }
    }

    Ok(links)
}

pub(super) fn backfill_pi_pr_links(path: &Path) -> Result<Vec<(i64, String, String, String)>> {
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let mut gh_pr_tool_call_ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut links = Vec::new();

    for line in reader.lines() {
        let line = line?;
        if !is_pr_candidate_line(&line) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if record["type"].as_str() != Some("message") {
            continue;
        }
        let timestamp = record["timestamp"].as_str().unwrap_or_default();
        let msg = &record["message"];
        match msg["role"].as_str() {
            Some("assistant") => {
                if let Some(content) = msg["content"].as_array() {
                    for block in content {
                        match block["type"].as_str() {
                            Some("toolCall") => {
                                if block["name"].as_str().is_some_and(is_shell_tool)
                                    && value_has_gh_pr_command(&block["arguments"])
                                    && let Some(id) = block["id"].as_str()
                                {
                                    gh_pr_tool_call_ids.insert(id.to_string());
                                }
                            }
                            Some("text") => {
                                if let Some(text) = block["text"].as_str() {
                                    append_final_links_from_text(
                                        &mut links, &mut seen, text, timestamp,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("toolResult") => {
                let matched_call = ["toolCallId", "tool_call_id", "callId", "id"]
                    .iter()
                    .filter_map(|field| msg[*field].as_str())
                    .any(|id| gh_pr_tool_call_ids.contains(id));
                if msg["toolName"].as_str().is_some_and(is_shell_tool) && matched_call {
                    append_links_from_text(
                        &mut links,
                        &mut seen,
                        &content_text_any(&msg["content"]),
                        timestamp,
                    );
                }
            }
            Some("bashExecution") if payload_has_gh_pr_command(msg) => {
                append_links_from_value_fields(
                    &mut links,
                    &mut seen,
                    msg,
                    timestamp,
                    &["output", "stdout", "stderr", "text"],
                );
            }
            _ => {}
        }
    }

    Ok(links)
}

pub(super) fn is_pr_candidate_line(line: &str) -> bool {
    line.contains("github.com/") || line.to_ascii_lowercase().contains("gh pr")
}

pub(super) fn append_links_from_value_fields(
    links: &mut Vec<(i64, String, String, String)>,
    seen: &mut BTreeSet<String>,
    value: &serde_json::Value,
    timestamp: &str,
    fields: &[&str],
) {
    for field in fields {
        if let Some(text) = value[*field].as_str() {
            append_links_from_text(links, seen, text, timestamp);
        }
    }
}

pub(super) fn append_links_from_text(
    links: &mut Vec<(i64, String, String, String)>,
    seen: &mut BTreeSet<String>,
    text: &str,
    timestamp: &str,
) {
    for link in extract_github_pr_links(text, timestamp) {
        if seen.insert(link.1.clone()) {
            links.push(link);
        }
    }
}

fn append_final_links_from_text(
    links: &mut Vec<(i64, String, String, String)>,
    seen: &mut BTreeSet<String>,
    text: &str,
    timestamp: &str,
) {
    for link in extract_final_pr_links(text, timestamp) {
        if seen.insert(link.1.clone()) {
            links.push(link);
        }
    }
}

pub(super) fn payload_has_gh_pr_command(payload: &serde_json::Value) -> bool {
    ["command", "cmd", "parsed_cmd", "arguments", "args", "input"]
        .iter()
        .any(|field| value_has_gh_pr_command(&payload[*field]))
}

pub(super) fn value_has_gh_pr_command(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => looks_like_gh_pr_command(s),
        serde_json::Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            looks_like_gh_pr_command(&joined) || items.iter().any(value_has_gh_pr_command)
        }
        serde_json::Value::Object(map) => map.values().any(value_has_gh_pr_command),
        _ => false,
    }
}

pub(super) fn codex_message_text(payload: &serde_json::Value) -> Option<String> {
    if let Some(s) = payload["message"].as_str() {
        return Some(s.to_string());
    }
    let content = payload["content"].as_array()?;
    let parts: Vec<&str> = content
        .iter()
        .filter_map(|b| b["text"].as_str().filter(|t| !t.is_empty()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

pub(super) fn content_text_any(content: &serde_json::Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"].as_str() == Some("text"))
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn is_shell_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "exec"
    )
}
