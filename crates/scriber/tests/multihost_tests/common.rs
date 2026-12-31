#![allow(dead_code, unused_imports)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusqlite::{Connection, params};
use scriber::api::{Filter, Scriber, ScriberConfig};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, CodexProvider, OmpProvider, Provider};
use scriber::remote::{RemoteOs, RemotesConfig, build_mirror_providers};
use scriber::store::SessionStore;
use tempfile::TempDir;

pub(super) fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(super) struct HomeGuard {
    prev: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl HomeGuard {
    pub(super) fn set(path: &Path) -> Self {
        let lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", path);
        }
        Self { prev, _lock: lock }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

pub(super) fn write_claude_jsonl(dir: &Path, project_key: &str, sid: &str, cwd: &str, text: &str) {
    let pdir = dir.join(project_key);
    fs::create_dir_all(&pdir).unwrap();
    let content = [
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"{cwd}","timestamp":"2026-12-01T10:00:00Z","message":{{"content":"{text}"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"2026-12-01T10:00:05Z","message":{{"model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"ok {text}"}}],"usage":{{"input_tokens":10000,"output_tokens":2000}}}}}}"#
        ),
    ]
    .join("\n")
        + "\n";
    fs::write(pdir.join(format!("{sid}.jsonl")), content).unwrap();
}

pub(super) fn write_codex_rollout(
    path: &Path,
    uuid: &str,
    cwd: &str,
    input_tokens: u64,
    compressed: bool,
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let content = [
        format!(
            r#"{{"timestamp":"2026-03-15T10:00:00Z","type":"session_meta","payload":{{"id":"{uuid}","cwd":"{cwd}","cli_version":"0.1.0"}}}}"#
        ),
        r#"{"timestamp":"2026-03-15T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4"}}"#.to_string(),
        r#"{"timestamp":"2026-03-15T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"hello from remote"}}"#.to_string(),
        format!(
            r#"{{"timestamp":"2026-03-15T10:00:05Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input_tokens},"output_tokens":1000,"cached_input_tokens":0}}}}}}}}"#
        ),
    ]
    .join("\n")
        + "\n";
    if compressed {
        let compressed_bytes = zstd::bulk::compress(content.as_bytes(), 3).unwrap();
        fs::write(path, compressed_bytes).unwrap();
    } else {
        fs::write(path, content).unwrap();
    }
}
