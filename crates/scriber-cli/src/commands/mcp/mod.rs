//! Built-in stdio Model Context Protocol (MCP) server (`scriber mcp`).
//!
//! Exposes read-only structured tools over newline-delimited JSON-RPC 2.0 on
//! stdin/stdout so coding harnesses (Claude Code, Cursor, Antigravity, Codex,
//! Zed, etc.) can query local cross-harness session history directly without
//! shell escaping.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use serde_json::{Value, json};

use scriber::index::IndexStore;
use scriber::providers::{Provider, enabled_default};

mod tools;

use tools::{call_tool, is_known_tool, tool_definitions};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_MAX_CHARS: usize = 16_000;

pub fn run() -> Result<()> {
    let providers = enabled_default()?;
    let mut idx = IndexStore::open()?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_rpc_line(&mut idx, &providers, trimmed) {
            writeln!(out, "{}", serde_json::to_string(&resp)?)?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Process a single JSON-RPC 2.0 request/notification line and return an
/// optional response object (`None` for notifications without an `id`).
pub fn handle_rpc_line(idx: &mut IndexStore, providers: &[Provider], line: &str) -> Option<Value> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(rpc_error(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };

    let Some(obj) = req.as_object() else {
        return Some(rpc_error(
            Value::Null,
            -32600,
            "invalid JSON-RPC request: expected JSON object".into(),
        ));
    };

    let id = obj.get("id").cloned();
    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return Some(rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                "invalid JSON-RPC request: missing method".into(),
            ));
        }
    };

    // Notifications (no `id`) must not elicit a response per JSON-RPC 2.0.
    let id = id?;

    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": client_ver,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "scriber",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ))
        }
        "ping" => Some(rpc_ok(id, json!({}))),
        "tools/list" => Some(rpc_ok(id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tools_call(idx, providers, id, &params)),
        _ => Some(rpc_error(id, -32601, format!("method not found: {method}"))),
    }
}

fn handle_tools_call(
    idx: &mut IndexStore,
    providers: &[Provider],
    id: Value,
    params: &Value,
) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return rpc_error(id, -32602, "missing tool name".into());
    };
    if !is_known_tool(name) {
        return rpc_error(id, -32602, format!("unknown tool: {name}"));
    }
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return rpc_error(id, -32602, "'arguments' must be a JSON object".into());
        }
    };
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX).clamp(512, 200_000))
        .unwrap_or(DEFAULT_MAX_CHARS);

    match call_tool(idx, providers, name, &args) {
        Ok(payload) => {
            let rendered =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            let text = truncate_utf8(&rendered, max_chars);
            rpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false,
                }),
            )
        }
        Err(err) => rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("error: {err:#}") }],
                "isError": true,
            }),
        ),
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn truncate_utf8(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let suffix = format!(
        "\n… (truncated to {max_chars} chars; narrow your query or pass a higher max_chars)"
    );
    let suffix_chars = suffix.chars().count();
    let keep = max_chars.saturating_sub(suffix_chars);
    let prefix: String = s.chars().take(keep).collect();
    format!("{prefix}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn mcp_initialize_ping_and_tools_list_follow_jsonrpc() {
        let dir = TempDir::new().unwrap();
        let mut idx = IndexStore::open_at(&dir.path().join("index.db")).unwrap();

        let init = handle_rpc_line(
            &mut idx,
            &[],
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        )
        .unwrap();
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "scriber");
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

        // Notification has no id -> no response.
        assert!(
            handle_rpc_line(
                &mut idx,
                &[],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
            )
            .is_none()
        );

        let list = handle_rpc_line(
            &mut idx,
            &[],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"scriber_search"));
        assert!(names.contains(&"scriber_projects"));
        assert!(names.contains(&"scriber_cost"));
        assert!(names.contains(&"scriber_stats"));

        let bad =
            handle_rpc_line(&mut idx, &[], r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#).unwrap();
        assert_eq!(bad["error"]["code"], -32601);
    }
}
