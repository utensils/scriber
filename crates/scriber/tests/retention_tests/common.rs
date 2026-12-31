#![allow(dead_code, unused_imports)]
//! Tests for the additive/retentive index: non-destructive schema migration,
//! soft-delete retention of vanished files, in-place re-index with a stable
//! rowid, and un-archival of restored files.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, Provider};
use scriber::store::SessionStore;
use tempfile::TempDir;

/// Wrap a `projects` directory in the single-Claude-provider set the sync
/// methods expect.
pub(super) fn claude_providers(projects: PathBuf) -> Vec<Provider> {
    vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))]
}

pub(super) fn write_session(
    projects: &Path,
    encoded_project: &str,
    session: &str,
    lines: &[String],
) -> PathBuf {
    let dir = projects.join(encoded_project);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.jsonl"));
    let mut f = fs::File::create(&path).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
    f.flush().unwrap();
    path
}

pub(super) fn user(session: &str, ts: &str, text: &str) -> String {
    format!(
        r#"{{"type":"user","sessionId":"{session}","timestamp":"{ts}","message":{{"content":"{text}"}}}}"#
    )
}

pub(super) fn assistant(session: &str, ts: &str) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"{session}","timestamp":"{ts}","message":{{"model":"claude-opus-4-6","stop_reason":"end_turn","usage":{{"input_tokens":1000,"output_tokens":500,"cache_creation_input_tokens":200,"cache_read_input_tokens":5000}},"content":[{{"type":"text","text":"ok"}}]}}}}"#
    )
}

/// Open a throwaway read connection to the on-disk index for assertions.
pub(super) fn read_db(db: &Path) -> Connection {
    Connection::open(db).unwrap()
}

pub(super) fn retention(db: &Path, session_id: &str) -> Option<(i64, i64, Option<i64>)> {
    let conn = read_db(db);
    conn.query_row(
        "SELECT id, present_on_disk, archived_at FROM sessions WHERE session_id = ?",
        [session_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )
    .ok()
}

pub(super) fn count(db: &Path, sql: &str, param: &str) -> i64 {
    let conn = read_db(db);
    conn.query_row(sql, [param], |r| r.get::<_, i64>(0))
        .unwrap()
}

pub(super) fn filetime_of(meta: &fs::Metadata) -> std::time::SystemTime {
    meta.modified().unwrap()
}

pub(super) fn set_mtime(path: &Path, when: std::time::SystemTime) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(when).unwrap();
}

pub(super) fn filetime_bump(path: &Path) {
    let meta = fs::metadata(path).unwrap();
    let bumped = meta.modified().unwrap() + std::time::Duration::from_secs(5);
    set_mtime(path, bumped);
}

// --- v5 → v6 automatic reprice (Layer B/C) ---

/// The v5 (pre-cost_source) schema, hand-built so we can stamp stale costs and
/// assert the migration + automatic reprice corrects them.
pub(super) const V5_SCHEMA: &str = r#"
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE sessions (
        id INTEGER PRIMARY KEY, project_name TEXT NOT NULL,
        file_path TEXT NOT NULL UNIQUE, file_size INTEGER NOT NULL,
        file_mtime INTEGER NOT NULL, session_id TEXT, parent_session_id TEXT,
        first_timestamp INTEGER, last_timestamp INTEGER,
        duration_ms INTEGER NOT NULL DEFAULT 0, message_count INTEGER NOT NULL DEFAULT 0,
        model TEXT, indexed_at INTEGER NOT NULL,
        provider TEXT NOT NULL DEFAULT 'claude', present_on_disk INTEGER NOT NULL DEFAULT 1,
        archived_at INTEGER, last_seen INTEGER, extras TEXT
    );
    CREATE TABLE token_usage (
        session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        model TEXT, assistant_message_count INTEGER NOT NULL DEFAULT 0,
        input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
        cache_creation_tokens INTEGER NOT NULL DEFAULT 0, cache_read_tokens INTEGER NOT NULL DEFAULT 0,
        cost_usd REAL NOT NULL DEFAULT 0.0, inference_geo TEXT, speed REAL,
        service_tier TEXT, iterations INTEGER NOT NULL DEFAULT 0
    );
    CREATE VIRTUAL TABLE messages_fts USING fts5(
        session_id UNINDEXED, message_type, content, timestamp UNINDEXED,
        tokenize = 'porter unicode61'
    );
    INSERT INTO meta (key, value) VALUES ('schema_version', '5');
"#;

/// Seed a v5 DB with one session + one token_usage row each.
/// Row tuple: `(session_id, provider, model, input_tokens, output_tokens, cost_usd)`.
pub(super) fn seed_v5_db(db: &Path, rows: &[(&str, &str, &str, i64, i64, f64)]) {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch(V5_SCHEMA).unwrap();
    for (i, (sid, provider, model, input, output, cost)) in rows.iter().enumerate() {
        let id = (i + 1) as i64;
        conn.execute(
            "INSERT INTO sessions
             (id, project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider)
             VALUES (?, ?, ?, 1, 1, ?, 1, ?)",
            rusqlite::params![
                id,
                format!("/p/{sid}"),
                format!("/tmp/{sid}.jsonl"),
                sid,
                provider
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
             VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![id, model, input, output, cost],
        )
        .unwrap();
    }
}

/// `(cost_usd, cost_source)` of a session's single token_usage row.
pub(super) fn token_cost(db: &Path, session_id: &str) -> (f64, String) {
    let conn = read_db(db);
    conn.query_row(
        "SELECT t.cost_usd, t.cost_source FROM token_usage t
         JOIN sessions s ON s.id = t.session_id WHERE s.session_id = ?",
        [session_id],
        |r| Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?)),
    )
    .unwrap()
}

pub(super) fn meta_val(db: &Path, key: &str) -> Option<String> {
    let conn = read_db(db);
    conn.query_row("SELECT value FROM meta WHERE key = ?", [key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}
