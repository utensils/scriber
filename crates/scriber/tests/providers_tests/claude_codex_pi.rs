#![allow(unused_imports)]
//! Unit tests for the provider abstraction. These pin the Claude provider's
//! `enumerate`/`parse` behavior so the move behind the `SessionProvider` trait
//! stays faithful to the original indexing logic.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use scriber::providers::claude::parse_claude_session;
use scriber::providers::{
    ClaudeProvider, CodexProvider, CopilotProvider, CopilotVscodeProvider, DiscoveredFile,
    OpenClawProvider, PiProvider, SessionProvider,
};
use scriber::store::SessionStore;
use tempfile::TempDir;

use super::common::*;

#[test]
fn id_and_root_reflect_the_session_store() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    fs::create_dir_all(&projects).unwrap();
    let provider = provider_at(&projects);
    assert_eq!(provider.id(), "claude");
    assert_eq!(provider.root_dir(), projects.as_path());
    assert!(provider.enabled(), "existing root is enabled");
}

#[test]
fn enumerate_decodes_projects_and_marks_files_present() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a1",
        &[
            r#"{"type":"user","sessionId":"sess-a1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"hi"}}"#,
        ],
    );

    let files = provider_at(&projects).enumerate().unwrap();
    assert_eq!(files.len(), 1);
    let f = &files[0];
    assert_eq!(f.project_display, "/Users/test/Projects/alpha");
    assert!(!f.archived, "Claude transcripts are never archive-sourced");
    assert!(
        f.parent_session_id.is_none(),
        "top-level session has no parent"
    );
}

#[test]
fn enumerate_attaches_parent_session_id_to_subagent_transcripts() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let encoded = "-Users-test-Projects-agents";

    write_session(
        &projects,
        encoded,
        "parent-1",
        &[
            r#"{"type":"user","sessionId":"parent-1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"go"}}"#,
        ],
    );
    write_jsonl(
        &projects
            .join(encoded)
            .join("parent-1/subagents/workflows/run-1/agent-child.jsonl"),
        &[
            r#"{"type":"user","isSidechain":true,"sessionId":"child-1","timestamp":"2026-04-10T10:02:00Z","message":{"content":"sub"}}"#,
        ],
    );

    let files = provider_at(&projects).enumerate().unwrap();
    assert_eq!(files.len(), 2);
    let child = find(&files, "agent-child");
    assert_eq!(
        child.parent_session_id.as_deref(),
        Some("parent-1"),
        "subagent transcript rolls up to its parent session"
    );
    let parent = find(&files, "parent-1");
    assert!(parent.parent_session_id.is_none());
}

#[test]
fn parse_extracts_tokens_tools_thinking_and_fts_content() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a1",
        &[
            r#"{"type":"user","sessionId":"sess-a1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"hello world"}}"#,
            r#"{"type":"assistant","sessionId":"sess-a1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":1000,"output_tokens":500,"cache_creation_input_tokens":200,"cache_read_input_tokens":5000},"content":[{"type":"tool_use","name":"Bash","id":"t1","input":{}},{"type":"thinking","text":"hmm"},{"type":"text","text":"done"}]}}"#,
        ],
    );

    let provider = provider_at(&projects);
    let files = provider.enumerate().unwrap();
    let record = provider.parse(&files[0]).unwrap();

    assert_eq!(record.session_id.as_deref(), Some("sess-a1"));
    assert_eq!(record.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(record.usage.input_tokens, 1000);
    assert_eq!(record.usage.output_tokens, 500);
    assert_eq!(record.usage.cache_creation_tokens, 200);
    assert_eq!(record.usage.cache_read_tokens, 5000);
    assert_eq!(record.tool_names, vec!["Bash".to_string()]);
    assert_eq!(record.thinking_block_count, 1);
    assert_eq!(*record.stop_reason_counts.get("end_turn").unwrap(), 1);
    // One user message + one assistant text message captured for FTS.
    assert_eq!(record.messages.len(), 2);
    assert!(
        record
            .messages
            .iter()
            .any(|m| m.content.contains("hello world")),
        "user content indexed"
    );
    assert!(
        record.messages.iter().any(|m| m.content.contains("done")),
        "assistant text indexed"
    );
    // Provider-derived fields default empty (Claude derives cost from a table).
    assert!(record.embedded_cost.is_none());
    assert!(record.extras.is_none());
}

#[test]
fn claude_parse_prefers_embedded_cwd_over_lossy_storage_key() {
    let tmp = TempDir::new().unwrap();
    let path = write_session(
        &tmp.path().join("projects"),
        "-Users-test-Projects-nyc-real-estate",
        "session-1",
        &[
            r#"{"type":"user","sessionId":"session-1","cwd":"/Users/test/Projects/nyc-real-estate","timestamp":"2026-08-11T00:00:00Z","message":{"content":"hi"}}"#,
        ],
    );

    let rec = parse_claude_session(&path).unwrap();
    assert_eq!(rec.project_display, "/Users/test/Projects/nyc-real-estate");
}

// --- Codex provider ---

#[test]
fn codex_enumerate_flags_archived_and_parse_reads_cwd_tokens_tools() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_lines(
        &codex.join("sessions/2026/05/05/rollout-2026-05-05T00-00-00-codex-a.jsonl"),
        &[
            r#"{"timestamp":"2026-05-05T00:00:00Z","type":"session_meta","payload":{"id":"codex-a","cwd":"/repo","cli_version":"0.99.0"}}"#,
            r#"{"timestamp":"2026-05-05T00:00:30Z","type":"turn_context","payload":{"model":"gpt-5-codex"}}"#,
            r#"{"timestamp":"2026-05-05T00:01:00Z","type":"response_item","payload":{"type":"function_call","name":"shell","call_id":"c"}}"#,
            r#"{"timestamp":"2026-05-05T00:01:30Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"thinking"}}"#,
            r#"{"timestamp":"2026-05-05T00:02:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900010,"cached_input_tokens":900000,"output_tokens":900005},"last_token_usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}}}"#,
            r#"{"timestamp":"2026-05-05T00:03:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":901010,"cached_input_tokens":900200,"output_tokens":900505},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"cache_write_input_tokens":100,"output_tokens":500}}}}"#,
        ],
    );
    write_lines(
        &codex.join("archived_sessions/rollout-2026-01-01T00-00-00-codex-b.jsonl"),
        &[
            r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"codex-b","cwd":"/old"}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    assert_eq!(provider.id(), "codex");
    let files = provider.enumerate().unwrap();
    assert_eq!(files.len(), 2);

    let active = files.iter().find(|f| !f.archived).unwrap();
    let archived = files.iter().find(|f| f.archived).unwrap();
    assert!(archived.archived, "archived_sessions files are flagged");

    let rec = provider.parse(active).unwrap();
    assert_eq!(rec.session_id.as_deref(), Some("codex-a"));
    assert_eq!(rec.project_display, "/repo");
    assert_eq!(rec.model.as_deref(), Some("gpt-5-codex"));
    // Per-turn deltas are summed; inherited cumulative totals are ignored.
    assert_eq!(rec.usage.input_tokens, 710);
    assert_eq!(rec.usage.cache_read_tokens, 200);
    assert_eq!(rec.usage.cache_creation_tokens, 100);
    assert_eq!(rec.usage.output_tokens, 505);
    assert_eq!(rec.tool_names, vec!["shell".to_string()]);
    assert_eq!(rec.thinking_block_count, 1);
    assert!(rec.extras.as_deref().unwrap().contains("0.99.0"));

    let arch = provider.parse(archived).unwrap();
    assert_eq!(arch.project_display, "/old");
}

#[test]
fn codex_token_usage_record_fallback_and_no_double_counting() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");

    // 1. Rollout with only `token_usage_record` (no `turn_context` and no
    //    `event_msg`/`token_count`): recovers both model and summed usage.
    write_lines(
        &codex.join("sessions/2026/12/12/rollout-2026-12-12T10-00-00-usage-only.jsonl"),
        &[
            r#"{"timestamp":"2026-12-12T10:00:00Z","type":"session_meta","payload":{"id":"usage-only","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-12-12T10:00:01Z","type":"token_usage_record","payload":{"model":"gpt-6.3-astra","usage":{"input_tokens":1000,"cached_input_tokens":200,"cache_write_input_tokens":50,"output_tokens":20}}}"#,
            r#"{"timestamp":"2026-12-12T10:00:02Z","type":"token_usage_record","payload":{"model":"gpt-6.3-astra","usage":{"input_tokens":500,"cached_input_tokens":100,"cache_write_input_tokens":0,"output_tokens":10}}}"#,
        ],
    );

    // 2. Multi-turn rollout emitting both `token_usage_record` and
    //    `event_msg`/`token_count` per turn: never double-counts tokens.
    write_lines(
        &codex.join("sessions/2026/12/12/rollout-2026-12-12T11-00-00-both-events.jsonl"),
        &[
            r#"{"timestamp":"2026-12-12T11:00:00Z","type":"session_meta","payload":{"id":"both-events","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-12-12T11:00:01Z","type":"turn_context","payload":{"model":"gpt-6.3-astra"}}"#,
            r#"{"timestamp":"2026-12-12T11:00:02Z","type":"token_usage_record","payload":{"model":"gpt-6.3-astra","usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":30}}}"#,
            r#"{"timestamp":"2026-12-12T11:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":30},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":30}}}}"#,
            r#"{"timestamp":"2026-12-12T11:00:03Z","type":"token_usage_record","payload":{"model":"gpt-6.3-astra","usage":{"input_tokens":2000,"cached_input_tokens":1200,"cache_write_input_tokens":100,"output_tokens":70}}}"#,
            r#"{"timestamp":"2026-12-12T11:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":3000,"cached_input_tokens":1600,"cache_write_input_tokens":100,"output_tokens":100},"last_token_usage":{"input_tokens":2000,"cached_input_tokens":1200,"cache_write_input_tokens":100,"output_tokens":70}}}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    let files = provider.enumerate().unwrap();
    let usage_only = files
        .iter()
        .find(|f| f.path.to_string_lossy().contains("usage-only"))
        .unwrap();
    let both = files
        .iter()
        .find(|f| f.path.to_string_lossy().contains("both-events"))
        .unwrap();

    let rec_only = provider.parse(usage_only).unwrap();
    assert_eq!(rec_only.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(rec_only.usage.input_tokens, 1150);
    assert_eq!(rec_only.usage.cache_read_tokens, 300);
    assert_eq!(rec_only.usage.cache_creation_tokens, 50);
    assert_eq!(rec_only.usage.output_tokens, 30);

    let rec_both = provider.parse(both).unwrap();
    assert_eq!(rec_both.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(rec_both.usage.input_tokens, 1300);
    assert_eq!(rec_both.usage.cache_read_tokens, 1600);
    assert_eq!(rec_both.usage.cache_creation_tokens, 100);
    assert_eq!(rec_both.usage.output_tokens, 100);
}

#[test]
fn codex_parse_records_fork_parent_and_structured_source() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_lines(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-child.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"child","forked_from_id":"parent","cwd":"/repo","originator":"codex_exec","source":{"subagent":"review"},"model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-05-30T00:00:30Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();

    assert_eq!(rec.session_id.as_deref(), Some("child"));
    assert_eq!(rec.parent_session_id.as_deref(), Some("parent"));
    let extras: serde_json::Value = serde_json::from_str(rec.extras.as_deref().unwrap()).unwrap();
    assert_eq!(extras["forked_from_id"].as_str(), Some("parent"));
    assert_eq!(extras["source"]["subagent"].as_str(), Some("review"));
}

#[test]
fn codex_extracts_pr_links_from_gh_pr_output_and_agent_marker() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_lines(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-codex-pr.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"codex-pr","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-05-30T00:01:00Z","type":"event_msg","payload":{"type":"exec_command_end","command":"gh pr create --fill","stdout":"https://github.com/utensils/scriber/pull/38\n"}}"#,
            r#"{"timestamp":"2026-05-30T00:02:00Z","type":"response_item","payload":{"type":"agent_message","message":"::git-create-pr{url=\"https://github.com/utensils/aethon/pull/167\"}"}}"#,
            r#"{"timestamp":"2026-05-30T00:03:00Z","type":"event_msg","payload":{"type":"exec_command_end","command":"gh pr view","stdout":"https://github.com/utensils/scriber/pull/38"}}"#,
            r#"{"timestamp":"2026-05-30T00:04:00Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c1","arguments":"{\"cmd\":\"gh pr view\"}"}}"#,
            r#"{"timestamp":"2026-05-30T00:05:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"https://github.com/utensils/scriber/pull/41"}}"#,
            r#"{"timestamp":"2026-05-30T00:06:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Opened https://github.com/utensils/ptywright/pull/14"}]}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();

    assert_eq!(rec.pr_links.len(), 4);
    assert!(rec.pr_links.iter().any(|(n, url, repo, _)| *n == 38
        && url == "https://github.com/utensils/scriber/pull/38"
        && repo == "utensils/scriber"));
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 167 && repo == "utensils/aethon")
    );
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 41 && repo == "utensils/scriber")
    );
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 14 && repo == "utensils/ptywright")
    );
}

#[test]
fn codex_ignores_pr_links_from_unrelated_tool_output() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_lines(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-codex-read.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"codex-read","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-05-30T00:01:00Z","type":"response_item","payload":{"type":"function_call","name":"read","call_id":"r1","arguments":"{\"path\":\"CHANGELOG.md\"}"}}"#,
            r#"{"timestamp":"2026-05-30T00:02:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"r1","output":"historical note: ::git-create-pr https://github.com/utensils/scriber/pull/1"}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();
    assert!(rec.pr_links.is_empty());
}

#[test]
fn codex_ignores_pr_links_from_non_pr_exec_output() {
    let tmp = TempDir::new().unwrap();
    let codex = tmp.path().join(".codex");
    write_lines(
        &codex.join("sessions/2026/05/30/rollout-2026-05-30T00-00-00-codex-doc.jsonl"),
        &[
            r#"{"timestamp":"2026-05-30T00:00:00Z","type":"session_meta","payload":{"id":"codex-doc","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-05-30T00:01:00Z","type":"event_msg","payload":{"type":"exec_command_end","command":["sed","-n","1,20p","SKILL.md"],"stdout":"example command: gh pr view https://github.com/utensils/scriber/pull/1\n"}}"#,
        ],
    );

    let provider = CodexProvider::at(codex);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();
    assert!(rec.pr_links.is_empty());
}

// --- Pi provider ---

#[test]
fn pi_enumerate_decodes_cwd_and_parse_uses_embedded_cost() {
    let tmp = TempDir::new().unwrap();
    let agent = tmp.path().join(".pi/agent");
    write_lines(
        &agent.join("sessions/--Users-me-Projects-foo--/2026-05-13T22-05-15-161Z_sess-pi.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-pi","timestamp":"2026-05-13T22:05:15.161Z","cwd":"/Users/me/Projects/foo"}"#,
            r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3-opus","timestamp":"2026-05-13T22:05:16Z"}"#,
            r#"{"type":"message","id":"u1","timestamp":"2026-05-13T22:05:35Z","message":{"role":"user","content":[{"type":"text","text":"explore the repo"}]}}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-05-13T22:05:52Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"},{"type":"thinking","text":"hmm"},{"type":"text","text":"on it"}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":100,"output":50,"cacheRead":10,"cacheWrite":5,"cost":{"total":0.42}},"stopReason":"toolUse"}}"#,
        ],
    );

    let provider = PiProvider::at(agent);
    assert_eq!(provider.id(), "pi");
    let files = provider.enumerate().unwrap();
    assert_eq!(files.len(), 1);
    // cwd decoded from the directory name as a fallback…
    assert_eq!(files[0].project_display, "/Users/me/Projects/foo");

    let rec = provider.parse(&files[0]).unwrap();
    assert_eq!(rec.session_id.as_deref(), Some("sess-pi"));
    // …and confirmed from the session record.
    assert_eq!(rec.project_display, "/Users/me/Projects/foo");
    assert_eq!(rec.tool_names, vec!["read".to_string()]);
    assert_eq!(rec.thinking_block_count, 1);
    // Pi supplies its own cost, which the index trusts verbatim.
    assert_eq!(rec.embedded_cost, Some(0.42));
    let model_stats = rec.model_usage.get("anthropic/claude-3-opus").unwrap();
    assert_eq!(model_stats.usage.input_tokens, 100);
    assert_eq!(model_stats.usage.cache_read_tokens, 10);
    assert_eq!(model_stats.embedded_cost, Some(0.42));
    assert_eq!(*rec.stop_reason_counts.get("toolUse").unwrap(), 1);
}

#[test]
fn pi_extracts_pr_links_from_bash_tool_result_and_assistant_text() {
    let tmp = TempDir::new().unwrap();
    let agent = tmp.path().join(".pi/agent");
    write_lines(
        &agent.join("sessions/--repo--/2026-05-30T00-00-00Z_sess-pi-pr.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-pi-pr","timestamp":"2026-05-30T00:00:00Z","cwd":"/repo"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-05-30T00:01:00Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"gh pr create --fill"}},{"type":"text","text":"opening a PR"}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"toolUse"}}"#,
            r#"{"type":"message","id":"t1","timestamp":"2026-05-30T00:02:00Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"https://github.com/utensils/scriber/pull/39"}],"isError":false}}"#,
            r#"{"type":"message","id":"a2","timestamp":"2026-05-30T00:03:00Z","message":{"role":"assistant","content":[{"type":"text","text":"Opened https://github.com/utensils/aethon/pull/168"}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"stop"}}"#,
            r#"{"type":"message","id":"b1","timestamp":"2026-05-30T00:04:00Z","message":{"role":"bashExecution","command":"gh pr view","output":"https://github.com/utensils/ptywright/pull/14"}}"#,
        ],
    );

    let provider = PiProvider::at(agent);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();
    assert_eq!(rec.pr_links.len(), 3);
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 39 && repo == "utensils/scriber")
    );
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 168 && repo == "utensils/aethon")
    );
    assert!(
        rec.pr_links
            .iter()
            .any(|(n, _, repo, _)| *n == 14 && repo == "utensils/ptywright")
    );
}

#[test]
fn pi_ignores_pr_links_from_read_tool_results() {
    let tmp = TempDir::new().unwrap();
    let agent = tmp.path().join(".pi/agent");
    write_lines(
        &agent.join("sessions/--repo--/2026-05-30T00-00-00Z_sess-pi-read.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-pi-read","timestamp":"2026-05-30T00:00:00Z","cwd":"/repo"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-05-30T00:01:00Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"r1","name":"read","arguments":{"path":"CHANGELOG.md"}}],"provider":"anthropic","model":"claude-3-opus","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"toolUse"}}"#,
            r#"{"type":"message","id":"t1","timestamp":"2026-05-30T00:02:00Z","message":{"role":"toolResult","toolCallId":"r1","toolName":"read","content":[{"type":"text","text":"historical note: https://github.com/utensils/scriber/pull/1"}],"isError":false}}"#,
        ],
    );

    let provider = PiProvider::at(agent);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();
    assert!(rec.pr_links.is_empty());
}

#[test]
fn pi_local_ollama_session_reports_zero_cost() {
    let tmp = TempDir::new().unwrap();
    let agent = tmp.path().join(".pi/agent");
    write_lines(
        &agent.join("sessions/--repo--/2026-05-13T22-05-15-161Z_sess-ollama.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-ollama","timestamp":"2026-05-13T22:05:15Z","cwd":"/repo"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-05-13T22:05:52Z","message":{"role":"assistant","content":[{"type":"text","text":"local"}],"provider":"ollama","model":"qwen3","usage":{"input":6000,"output":120,"cacheRead":0,"cacheWrite":0,"cost":{"total":0}},"stopReason":"stop"}}"#,
        ],
    );
    let provider = PiProvider::at(agent);
    let files = provider.enumerate().unwrap();
    let rec = provider.parse(&files[0]).unwrap();
    // Local model has real tokens but zero cost — trusted verbatim, not priced.
    assert_eq!(rec.embedded_cost, Some(0.0));
    let stats = rec.model_usage.get("ollama/qwen3").unwrap();
    assert_eq!(stats.usage.input_tokens, 6000);
    assert_eq!(stats.embedded_cost, Some(0.0));
}

// --- OpenClaw provider ---
