#![allow(dead_code, unused_imports)]
//! Integration tests for `IndexStore` query methods.
//!
//! Each test builds a tiny project tree in a TempDir, syncs the index, then
//! asserts against one or more query methods. Uses `SessionStore::at` and
//! `IndexStore::open_at` so tests don't race on `$HOME`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, Local};
use rusqlite::{Connection, params};
use scriber::filter::ResolvedFilter;
use scriber::index::{IndexStore, SearchFtsOptions};
use scriber::providers::{
    ClaudeProvider, CodexProvider, CopilotProvider, CopilotVscodeProvider, OpenClawProvider,
    PiProvider, Provider,
};
use scriber::store::SessionStore;
use tempfile::TempDir;

/// The unfiltered (all-providers, no date/model) filter used by query tests.
pub(super) fn all() -> ResolvedFilter {
    ResolvedFilter::default()
}

/// Wrap a `projects` directory in the single-Claude-provider set the index sync
/// methods now expect.
pub(super) fn claude_providers(projects: PathBuf) -> Vec<Provider> {
    vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))]
}

pub(super) fn codex_providers(codex: PathBuf) -> Vec<Provider> {
    vec![Provider::Codex(CodexProvider::at(codex))]
}

pub(super) fn pi_providers(agent: PathBuf) -> Vec<Provider> {
    vec![Provider::Pi(PiProvider::at(agent))]
}

pub(super) fn openclaw_providers(state: PathBuf) -> Vec<Provider> {
    vec![Provider::OpenClaw(OpenClawProvider::at(state))]
}

pub(super) fn copilot_providers(base: PathBuf) -> Vec<Provider> {
    vec![Provider::Copilot(CopilotProvider::at(base))]
}

pub(super) fn copilot_vscode_providers(user_dir: PathBuf) -> Vec<Provider> {
    vec![Provider::CopilotVscode(CopilotVscodeProvider::at(user_dir))]
}

/// Write a JSONL session file under `<projects>/<encoded_project>/<session>.jsonl`.
pub(super) fn write_session(
    projects: &Path,
    encoded_project: &str,
    session: &str,
    lines: &[&str],
) -> PathBuf {
    let dir = projects.join(encoded_project);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.jsonl"));
    write_jsonl(&path, lines)
}

pub(super) fn write_jsonl(path: &Path, lines: &[&str]) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
    f.flush().unwrap();
    path.to_path_buf()
}

/// Build a fixture with three projects and two sessions each, exercising
/// usage/thinking/turn-duration/tool-use/pr-link/file-history records.
pub(super) fn build_fixture() -> (TempDir, Vec<Provider>, IndexStore) {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");

    // Project A — two sessions with Bash + Edit tools on Opus
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a1",
        &[
            r#"{"type":"user","sessionId":"sess-a1","timestamp":"2026-04-10T10:00:00Z","message":{"content":"hello alpha"}}"#,
            r#"{"type":"assistant","sessionId":"sess-a1","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":1000,"output_tokens":500,"cache_creation_input_tokens":200,"cache_read_input_tokens":5000},"content":[{"type":"tool_use","name":"Bash","id":"t1","input":{}},{"type":"text","text":"ok"}]}}"#,
            r#"{"type":"assistant","sessionId":"sess-a1","timestamp":"2026-04-10T10:02:00Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":10,"cache_read_input_tokens":1000},"content":[{"type":"tool_use","name":"Edit","id":"t2","input":{}},{"type":"thinking","text":"..."}]}}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":5000,"timestamp":"2026-04-10T10:01:30Z","sessionId":"sess-a1"}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":10000,"timestamp":"2026-04-10T10:02:30Z","sessionId":"sess-a1"}"#,
            r#"{"type":"file-history-snapshot","snapshot":{"messageId":"m1","trackedFileBackups":{"src/a.rs":{"backupFileName":"x","version":1}},"timestamp":"2026-04-10T10:02:00Z"}}"#,
            r#"{"type":"pr-link","prNumber":7,"prUrl":"https://github.com/org/alpha/pull/7","prRepository":"org/alpha","timestamp":"2026-04-10T10:03:00Z","sessionId":"sess-a1"}"#,
        ],
    );
    write_session(
        &projects,
        "-Users-test-Projects-alpha",
        "sess-a2",
        &[
            r#"{"type":"user","sessionId":"sess-a2","timestamp":"2026-04-11T09:00:00Z","message":{"content":"search for foo"}}"#,
            r#"{"type":"assistant","sessionId":"sess-a2","timestamp":"2026-04-11T09:00:05Z","message":{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":50,"output_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":500},"content":[{"type":"tool_use","name":"Grep","id":"t3","input":{}},{"type":"text","text":"foo result"}]}}"#,
        ],
    );

    // Project B — Sonnet session with a different tool mix
    write_session(
        &projects,
        "-Users-test-Projects-beta",
        "sess-b1",
        &[
            r#"{"type":"user","sessionId":"sess-b1","timestamp":"2026-04-12T12:00:00Z","message":{"content":"refactor"}}"#,
            r#"{"type":"assistant","sessionId":"sess-b1","timestamp":"2026-04-12T12:00:10Z","message":{"model":"claude-sonnet-4-6","stop_reason":"end_turn","usage":{"input_tokens":200,"output_tokens":80,"cache_creation_input_tokens":0,"cache_read_input_tokens":100},"content":[{"type":"tool_use","name":"Read","id":"t4","input":{}},{"type":"tool_use","name":"Edit","id":"t5","input":{}},{"type":"text","text":"done"}]}}"#,
            r#"{"type":"system","subtype":"turn_duration","durationMs":20000,"timestamp":"2026-04-12T12:00:20Z","sessionId":"sess-b1"}"#,
        ],
    );

    // Project C — empty-ish session to exercise edge cases
    write_session(
        &projects,
        "-Users-test-Projects-gamma",
        "sess-c1",
        &[
            r#"{"type":"user","sessionId":"sess-c1","timestamp":"2026-04-13T00:00:00Z","message":{"content":"ping"}}"#,
        ],
    );

    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();
    (tmp, providers, idx)
}
