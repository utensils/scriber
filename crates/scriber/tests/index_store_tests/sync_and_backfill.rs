#![allow(unused_imports)]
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
use super::common::*;

#[test]
fn sync_now_is_idempotent() {
    let (_tmp, providers, mut idx) = build_fixture();
    let before = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    idx.sync_now(&providers).unwrap();
    idx.sync_now(&providers).unwrap();
    let after = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    assert_eq!(before, after);
}

#[test]
fn sync_picks_up_new_sessions() {
    let (tmp, providers, mut idx) = build_fixture();
    let before = idx.query_sessions(None, None, &all(), 100).unwrap().len();

    // Add a fresh session to an existing project.
    write_session(
        &tmp.path().join("projects"),
        "-Users-test-Projects-alpha",
        "sess-a3",
        &[
            r#"{"type":"user","sessionId":"sess-a3","timestamp":"2026-04-14T00:00:00Z","message":{"content":"new thing"}}"#,
        ],
    );

    idx.sync_now(&providers).unwrap();
    let after = idx.query_sessions(None, None, &all(), 100).unwrap().len();
    assert_eq!(after, before + 1);
}

#[test]
fn openclaw_source_key_reuses_trajectory_row_when_transcript_appears() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    let state = tmp.path().join(".openclaw");
    let sessions = state.join("agents/main/sessions");
    write_jsonl(
        &sessions.join("sess-open.trajectory.jsonl"),
        &[
            r#"{"traceSchema":"openclaw-trajectory","schemaVersion":1,"traceId":"sess-open","source":"runtime","type":"model.completed","ts":"2026-05-30T00:00:00Z","seq":1,"sessionId":"sess-open","workspaceDir":"/repo/traj","provider":"openai","modelId":"gpt-5.2","data":{"assistantText":"trajectory","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}}}}"#,
        ],
    );
    let providers = openclaw_providers(state.clone());
    let mut idx = IndexStore::open_at(&db).unwrap();
    idx.sync_now(&providers).unwrap();

    let first_row: i64 = {
        let conn = Connection::open(&db).unwrap();
        conn.query_row(
            "SELECT id FROM sessions WHERE provider = 'openclaw' AND source_key = 'agent:main:session:sess-open'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };

    write_jsonl(
        &sessions.join("sess-open.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"sess-open","timestamp":"2026-05-30T00:00:00Z","cwd":"/repo/classic"}"#,
        ],
    );
    idx.sync_now(&providers).unwrap();

    let conn = Connection::open(&db).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE provider = 'openclaw' AND source_key = 'agent:main:session:sess-open'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let row_id: i64 = conn
        .query_row(
            "SELECT id FROM sessions WHERE provider = 'openclaw' AND source_key = 'agent:main:session:sess-open'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let path: String = conn
        .query_row(
            "SELECT file_path FROM sessions WHERE id = ?",
            params![row_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(row_id, first_row);
    assert!(path.ends_with("sess-open.jsonl"), "{path}");
    let cost: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(cost_usd), 0) FROM token_usage WHERE session_id = ?",
            params![row_id],
            |row| row.get(0),
        )
        .unwrap();
    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts f JOIN messages m ON m.id = f.rowid
             WHERE m.session_id = ? AND messages_fts MATCH 'trajectory'",
            params![row_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cost, 0.01);
    assert_eq!(fts_hits, 1);
}

#[test]
fn query_sessions_filters_by_touched_file() {
    let (_tmp, _store, idx) = build_fixture();
    let rows = idx
        .query_sessions(None, Some("src/a.rs"), &all(), 100)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id.as_deref(), Some("sess-a1"));
}

#[test]
fn query_session_detail_returns_rich_metrics() {
    let (_tmp, _store, idx) = build_fixture();
    let session = idx.query_sessions(Some("alpha"), None, &all(), 10).unwrap();
    let file_path = session
        .iter()
        .find(|row| row.session_id.as_deref() == Some("sess-a1"))
        .map(|row| row.file_path.clone())
        .unwrap();
    let detail = idx
        .query_session_detail(&file_path)
        .unwrap()
        .expect("session detail");
    assert_eq!(detail.project, "/Users/test/Projects/alpha");
    assert_eq!(detail.message_count, 3);
    assert!(detail.cost_usd > 0.0);
    assert_eq!(detail.thinking_block_count, 1);
    assert_eq!(detail.files_modified, vec!["src/a.rs"]);
    assert!(!detail.tools.is_empty());
    assert!(!detail.pr_links.is_empty());
    assert!(!detail.stop_reasons.is_empty());
}

#[test]
fn mixed_model_sessions_are_split_in_token_usage_and_aggregated_per_session() {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-mixed",
        "sess-mixed",
        &[
            r#"{"type":"user","sessionId":"sess-mixed","timestamp":"2026-04-10T10:00:00Z","message":{"content":"do it"}}"#,
            r#"{"type":"assistant","sessionId":"sess-mixed","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":20,"cache_creation_input_tokens":10,"cache_read_input_tokens":50},"content":[{"type":"text","text":"opus"}]}}"#,
            r#"{"type":"assistant","sessionId":"sess-mixed","timestamp":"2026-04-10T10:02:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":200,"output_tokens":40,"cache_creation_input_tokens":5,"cache_read_input_tokens":25},"content":[{"type":"text","text":"sonnet"}]}}"#,
        ],
    );

    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();

    let rows = idx.query_cost_per_session(None, &all(), 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, 300);
    assert_eq!(rows[0].output_tokens, 60);
    assert_eq!(rows[0].cache_creation_tokens, 15);
    assert_eq!(rows[0].cache_read_tokens, 75);
    assert_eq!(rows[0].models.len(), 2);

    let models = idx.query_model_usage(None, &all()).unwrap();
    assert_eq!(models.len(), 2);
    assert!(models.iter().any(|m| m.model.contains("opus")));
    assert!(models.iter().any(|m| m.model.contains("sonnet")));
}

#[test]
fn zero_token_model_rows_are_skipped() {
    // Mixed-model session where one model records only zero-token assistant
    // messages. The real model should still show up; the zero-token model
    // must not pollute per-model aggregates.
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-zero",
        "sess-zero",
        &[
            r#"{"type":"user","sessionId":"sess-zero","timestamp":"2026-04-10T10:00:00Z","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","sessionId":"sess-zero","timestamp":"2026-04-10T10:01:00Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"real"}]}}"#,
            r#"{"type":"assistant","sessionId":"sess-zero","timestamp":"2026-04-10T10:02:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"empty"}]}}"#,
        ],
    );

    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();

    let models = idx.query_model_usage(None, &all()).unwrap();
    assert_eq!(models.len(), 1);
    assert!(models[0].model.contains("opus"));
}

#[test]
fn copilot_sync_prices_tokens_from_rate_card() {
    let tmp = TempDir::new().unwrap();
    let copilot = tmp.path().join(".copilot");
    write_jsonl(
        &copilot.join("session-state/aaaaaaaa-1111-0000-0000-000000000001/events.jsonl"),
        &[
            r#"{"type":"session.start","data":{"sessionId":"cop-1","selectedModel":"claude-sonnet-4.6","context":{"cwd":"/repo"}},"timestamp":"2026-06-11T10:00:00Z"}"#,
            r#"{"type":"user.message","data":{"content":"hello copilot"},"timestamp":"2026-06-11T10:00:01Z"}"#,
            r#"{"type":"assistant.message","data":{"model":"claude-sonnet-4.6","content":"done"},"timestamp":"2026-06-11T10:00:05Z"}"#,
            r#"{"type":"session.shutdown","data":{"totalPremiumRequests":1,"modelMetrics":{"claude-sonnet-4.6":{"requests":{"count":1},"usage":{"inputTokens":1000000,"outputTokens":100000,"cacheReadTokens":0,"cacheWriteTokens":0}}}},"timestamp":"2026-06-11T10:01:00Z"}"#,
        ],
    );

    let providers = copilot_providers(copilot);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();

    let rows = idx.query_cost_per_session(None, &all(), 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "copilot");
    assert_eq!(rows[0].input_tokens, 1_000_000);
    // Sonnet tier: $3/M input + $15/M output → 1M in + 100k out = $4.50.
    assert!(
        (rows[0].cost_usd - 4.5).abs() < 1e-6,
        "expected rate-card pricing, got {}",
        rows[0].cost_usd
    );
}

#[test]
fn copilot_vscode_token_less_sessions_keep_model_rows() {
    let tmp = TempDir::new().unwrap();
    let user_dir = tmp.path().join("Code/User");
    let dir = user_dir.join("workspaceStorage/hash1/chatSessions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        user_dir.join("workspaceStorage/hash1/workspace.json"),
        r#"{"folder":"file:///Users/me/proj"}"#,
    )
    .unwrap();
    fs::write(
        dir.join("vsc-1.json"),
        r#"{"version":3,"sessionId":"vsc-1","creationDate":1769763926111,"lastMessageDate":1769763999999,"requests":[{"message":{"text":"hi"},"modelId":"copilot/claude-sonnet-4.5","timestamp":1769763934260,"response":[{"value":"hello"}]}]}"#,
    )
    .unwrap();

    let providers = copilot_vscode_providers(user_dir);
    let mut idx = IndexStore::open_at(&tmp.path().join("index.db")).unwrap();
    idx.sync_now(&providers).unwrap();

    // Token-less sessions still materialize their model rows ($0, computed) so
    // `scriber models` and `--model` filtering can see them.
    let models = idx.query_model_usage(None, &all()).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].model, "claude-sonnet-4.5");
    assert_eq!(models[0].input_tokens + models[0].output_tokens, 0);
    assert_eq!(models[0].cost_usd, 0.0);

    let filter = ResolvedFilter {
        model: Some("sonnet".into()),
        ..ResolvedFilter::default()
    };
    let sessions = idx.query_sessions(None, None, &filter, 10).unwrap();
    assert_eq!(sessions.len(), 1, "--model must match token-less sessions");
    assert_eq!(sessions[0].provider, "copilot-vscode");
    assert_eq!(sessions[0].project_name, "/Users/me/proj");
}

#[test]
fn concurrent_ensure_fresh_and_sync_now_never_hit_unique_constraint() {
    use std::sync::{Arc, Barrier};

    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    for i in 0..20 {
        let sid = format!("sess-race-{i:02}");
        let u = format!(
            r#"{{"type":"user","sessionId":"{sid}","timestamp":"2026-04-10T10:{i:02}:00Z","message":{{"content":"hello {i}"}}}}"#
        );
        let a = format!(
            r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"2026-04-10T10:{i:02}:05Z","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":100,"output_tokens":20}},"content":[{{"type":"text","text":"reply {i}"}}]}}}}"#
        );
        write_session(&projects, "-Users-test-Projects-race", &sid, &[&u, &a]);
    }

    let db_path = tmp.path().join("index.db");
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);

    for _ in 0..workers {
        let db = db_path.clone();
        let proj = projects.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let providers = claude_providers(proj);
            bar.wait();
            let mut idx = IndexStore::open_at(&db)?;
            idx.ensure_fresh(&providers)?;
            let sessions = idx.query_sessions(None, None, &all(), 100)?;
            Ok::<usize, anyhow::Error>(sessions.len())
        }));
    }

    for h in handles {
        let count = h
            .join()
            .expect("worker panicked")
            .expect("ensure_fresh failed");
        assert_eq!(count, 20);
    }

    // Add 10 new sessions and run concurrent forced `sync_now` calls so all
    // threads attempt to write the exact same new `file_path` rows at once.
    for i in 20..30 {
        let sid = format!("sess-race-{i:02}");
        let u = format!(
            r#"{{"type":"user","sessionId":"{sid}","timestamp":"2026-04-11T10:{i:02}:00Z","message":{{"content":"hello {i}"}}}}"#
        );
        let a = format!(
            r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"2026-04-11T10:{i:02}:05Z","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":100,"output_tokens":20}},"content":[{{"type":"text","text":"reply {i}"}}]}}}}"#
        );
        write_session(&projects, "-Users-test-Projects-race", &sid, &[&u, &a]);
    }

    let barrier2 = Arc::new(Barrier::new(workers));
    let mut handles2 = Vec::with_capacity(workers);
    for _ in 0..workers {
        let db = db_path.clone();
        let proj = projects.clone();
        let bar = Arc::clone(&barrier2);
        handles2.push(std::thread::spawn(move || {
            let providers = claude_providers(proj);
            let mut idx = IndexStore::open_at(&db)?;
            bar.wait();
            idx.sync_now(&providers)?;
            let sessions = idx.query_sessions(None, None, &all(), 100)?;
            Ok::<usize, anyhow::Error>(sessions.len())
        }));
    }

    for h in handles2 {
        let count = h.join().expect("worker panicked").expect("sync_now failed");
        assert_eq!(count, 30);
    }
}

#[test]
fn concurrent_open_at_upgrades_delete_mode_db_to_wal_without_busy() {
    use std::sync::{Arc, Barrier};

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("legacy-delete.db");
    // Create a pre-existing non-WAL (DELETE journal_mode) database to exercise
    // the lock-guarded WAL transition path under heavy contention.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '4');",
        )
        .unwrap();
    }

    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let db = db_path.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            let idx = IndexStore::open_at(&db)?;
            idx.meta_set_value("concurrent_key", "ok")?;
            let val = idx.meta_get_value("concurrent_key");
            assert_eq!(val.as_deref(), Some("ok"));
            Ok::<(), anyhow::Error>(())
        }));
    }

    for h in handles {
        h.join()
            .expect("worker panicked")
            .expect("concurrent open_at on DELETE-mode DB failed");
    }

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
}

#[test]
fn cache_write_backfill_repairs_matching_usage_once_and_retains_unknowns() {
    use scriber::types::CacheWriteCoverage;
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let db = tmp.path().join("index.db");
    let providers = claude_providers(projects.clone());
    let mut idx = IndexStore::open_at(&db).unwrap();
    for (name, writes) in [
        ("positive", ",\"cache_creation_input_tokens\":10"),
        ("zero", ",\"cache_creation_input_tokens\":0"),
        ("absent", ""),
        ("offdisk", ""),
        ("richer", ""),
        ("provider", ",\"cache_creation_input_tokens\":10"),
    ] {
        write_session(
            &projects,
            "-tmp-demo",
            name,
            &[&format!(
                r#"{{"type":"assistant","sessionId":"{name}","message":{{"model":"claude-sonnet-4-6","usage":{{"input_tokens":100,"speed":"fast"{writes}}},"content":[{{"type":"text","text":"sample"}}]}}}}"#
            )],
        );
    }
    assert_eq!(idx.sync_now(&providers).unwrap(), 6);
    let original = idx.query_cost_summary(None, &all()).unwrap();
    drop(idx);
    fs::remove_file(projects.join("-tmp-demo/offdisk.jsonl")).unwrap();
    let conn = Connection::open(&db).unwrap();
    // Recreate v10, including a lost write counter and a richer retained copy.
    conn.execute_batch("DROP TRIGGER IF EXISTS trg_tu_ai;
        DROP TRIGGER IF EXISTS trg_tu_au;
        DROP TRIGGER IF EXISTS trg_tu_ad;
        DROP INDEX IF EXISTS idx_token_usage_covering;
        ALTER TABLE token_usage DROP COLUMN cache_write_reported;
        ALTER TABLE token_usage DROP COLUMN cache_write_unreported;
        UPDATE meta SET value='10' WHERE key='schema_version';
        UPDATE token_usage SET cost_source='provider',cost_usd=42 WHERE session_id IN (SELECT id FROM sessions WHERE session_id='provider');
        UPDATE token_usage SET cache_creation_tokens=0, fast_usage=NULL, cost_usd=CASE WHEN cost_source='provider' THEN cost_usd ELSE 0 END WHERE cache_creation_tokens>0;
        UPDATE token_usage SET input_tokens=500 WHERE session_id IN (SELECT id FROM sessions WHERE session_id='richer');
        CREATE TRIGGER protect_messages BEFORE DELETE ON messages BEGIN SELECT RAISE(ABORT, 'unexpected message rewrite'); END;").unwrap();
    let mut dest = IndexStore::open_at(&tmp.path().join("legacy-merge.db")).unwrap();
    dest.merge_from(&db).unwrap();
    assert_eq!(
        dest.query_cost_summary(None, &all())
            .unwrap()
            .cache_write_coverage
            .unknown,
        6
    );
    let mut idx = IndexStore::open_at(&db).unwrap();
    assert_eq!(
        idx.query_cost_summary(None, &all())
            .unwrap()
            .cache_write_coverage
            .unknown,
        6
    );
    assert_eq!(idx.sync_now(&providers).unwrap(), 4);
    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
    let cost = idx.query_cost_summary(None, &all()).unwrap();
    assert_eq!(
        cost.cache_write_coverage,
        CacheWriteCoverage {
            reported: 3,
            unreported: 1,
            unknown: 2
        }
    );
    assert_eq!(cost.input_tokens, 1000);
    assert_eq!(cost.cache_creation_tokens, 20);
    assert_eq!(cost.session_count, 6);
    let provider_cost: f64 = conn
        .query_row(
            "SELECT cost_usd FROM token_usage WHERE cost_source='provider'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(provider_cost, 42.0);
    let recovered: f64 = conn.query_row("SELECT cost_usd FROM token_usage WHERE cache_creation_tokens=10 AND fast_usage IS NOT NULL AND cost_source='computed'",[],|r|r.get(0)).unwrap();
    assert!(recovered > 0.0);
    assert!((cost.cost_usd - (original.cost_usd - recovered + provider_cost)).abs() < 1e-9);
}

const LEGACY_BACKFILL_LINE: &str = r#"{"type":"assistant","sessionId":"legacy","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":100,"cache_creation_input_tokens":10},"content":[{"type":"text","text":"sample"}]}}"#;

fn meta_value(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .ok()
}

fn backfill_state(conn: &Connection) -> (Option<String>, Option<i64>, String) {
    conn.query_row(
        "SELECT s.cache_write_backfill_fp, t.cache_write_reported,
                s.file_size || ':' || s.file_mtime
         FROM sessions s JOIN token_usage t ON t.session_id = s.id
         WHERE s.session_id = 'legacy'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// Build a Claude index, then rewind it to a v11 database holding a legacy
/// row whose retained counters (inflated input) can never match a fresh parse.
fn legacy_v11_unmatchable_index(tmp: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
    let projects = tmp.path().join("projects");
    let db = tmp.path().join("index.db");
    let transcript = write_session(&projects, "-tmp-demo", "legacy", &[LEGACY_BACKFILL_LINE]);
    let mut idx = IndexStore::open_at(&db).unwrap();
    assert_eq!(
        idx.sync_now(&claude_providers(projects.clone())).unwrap(),
        1
    );
    drop(idx);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "ALTER TABLE sessions DROP COLUMN cache_write_backfill_fp;
         UPDATE meta SET value='11' WHERE key='schema_version';
         UPDATE token_usage SET cache_write_reported=NULL, cache_write_unreported=NULL,
                                input_tokens=500;
         CREATE TRIGGER protect_messages BEFORE DELETE ON messages
             BEGIN SELECT RAISE(ABORT, 'unexpected message rewrite'); END;",
    )
    .unwrap();
    (projects, db, transcript)
}

#[test]
fn v11_database_migrates_in_place_to_v12_without_rebuild() {
    let tmp = TempDir::new().unwrap();
    let (_projects, db, _transcript) = legacy_v11_unmatchable_index(&tmp);
    let conn = Connection::open(&db).unwrap();
    let indexed_at: i64 = conn
        .query_row("SELECT indexed_at FROM sessions", [], |r| r.get(0))
        .unwrap();
    let messages_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert!(messages_before > 0);
    assert!(IndexStore::needs_upgrade_at(&db));

    // The protect_messages trigger aborts if migration rewrites any message.
    drop(IndexStore::open_at(&db).unwrap());

    assert_eq!(meta_value(&conn, "schema_version").as_deref(), Some("14"));
    let (fp, reported, _) = backfill_state(&conn);
    assert_eq!(fp, None, "migrated rows start with no backfill attempt");
    assert_eq!(reported, None, "unknown coverage must stay NULL");
    let (indexed_at_after, messages_after): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT indexed_at FROM sessions), (SELECT COUNT(*) FROM messages)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(indexed_at_after, indexed_at, "no reparse during migration");
    assert_eq!(messages_after, messages_before);
    assert!(!IndexStore::needs_upgrade_at(&db));
}

#[test]
fn unmatchable_legacy_backfill_is_attempted_once_per_file_fingerprint() {
    let tmp = TempDir::new().unwrap();
    let (projects, db, _transcript) = legacy_v11_unmatchable_index(&tmp);
    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&db).unwrap();
    let conn = Connection::open(&db).unwrap();

    // First sync attempts the backfill once. Nothing matches, so coverage
    // stays unknown but the attempt is stamped with the file fingerprint.
    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
    let (fp, reported, file_fp) = backfill_state(&conn);
    assert_eq!(reported, None);
    assert_eq!(fp.as_deref(), Some(file_fp.as_str()));

    // Make the retained row matchable. A re-parse would repair it, so staying
    // NULL across sync_now and a stale ensure_fresh proves the file was skipped.
    conn.execute("UPDATE token_usage SET input_tokens = 100", [])
        .unwrap();
    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
    idx.meta_set_value("last_sync:claude", "0").unwrap();
    idx.ensure_fresh(&providers).unwrap();
    let (fp_after, reported, _) = backfill_state(&conn);
    assert_eq!(
        reported, None,
        "unchanged fingerprint must not be re-parsed"
    );
    assert_eq!(fp_after, fp);

    // A different recorded fingerprint means this (size, mtime) was not yet
    // attempted, so the backfill runs again and repairs the matchable row.
    conn.execute("UPDATE sessions SET cache_write_backfill_fp = 'stale'", [])
        .unwrap();
    assert_eq!(idx.sync_now(&providers).unwrap(), 1);
    let (fp_repaired, reported, file_fp) = backfill_state(&conn);
    assert_eq!(reported, Some(1));
    assert_eq!(fp_repaired.as_deref(), Some(file_fp.as_str()));
    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
}

#[test]
fn changed_legacy_transcript_is_reindexed_and_clears_backfill_stamp() {
    let tmp = TempDir::new().unwrap();
    let (projects, db, transcript) = legacy_v11_unmatchable_index(&tmp);
    let providers = claude_providers(projects);
    let mut idx = IndexStore::open_at(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute("DROP TRIGGER protect_messages", []).unwrap();

    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
    let (fp, reported, _) = backfill_state(&conn);
    assert!(fp.is_some());
    assert_eq!(reported, None);

    // Growing the transcript changes size/mtime: normal re-indexing resumes,
    // replaces the legacy usage with reported coverage and resets the stamp.
    write_jsonl(&transcript, &[LEGACY_BACKFILL_LINE, LEGACY_BACKFILL_LINE]);
    assert_eq!(idx.sync_now(&providers).unwrap(), 1);
    let (fp, reported, file_fp) = backfill_state(&conn);
    assert_eq!(fp, None);
    assert_eq!(reported, Some(2));
    assert!(file_fp.starts_with(&format!("{}:", fs::metadata(&transcript).unwrap().len())));
    assert_eq!(idx.sync_now(&providers).unwrap(), 0);
}
