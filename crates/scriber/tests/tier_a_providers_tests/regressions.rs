#![allow(unused_imports)]
//! Integration tests for all 10 Tier-A providers added in Phase 3:
//! Antigravity, Cursor, Goose, Zed, Kilo Code, Factory Droid, Kiro,
//! Mistral Vibe, Crush, and OpenHands.

use std::fs;

use rusqlite::Connection;
use tempfile::TempDir;

use scriber::filter::ResolvedFilter;
use scriber::index::{IndexStore, SearchFtsOptions};
use scriber::providers::{
    AntigravityProvider, CrushProvider, CursorProvider, DroidProvider, GooseProvider, KiloProvider,
    KiroProvider, OpenHandsProvider, Provider, SessionProvider, VibeProvider, ZedProvider,
};

use super::common::*;

#[test]
fn kiro_sqlite_multi_conversation_same_directory_is_distinct() {
    let dir = TempDir::new().unwrap();
    let conn = Connection::open(dir.path().join("data.sqlite3")).unwrap();
    conn.execute(
        "CREATE TABLE conversations_v2 (
            key TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            value TEXT NOT NULL,
            created_at INTEGER,
            updated_at INTEGER,
            PRIMARY KEY (key, conversation_id)
        )",
        [],
    )
    .unwrap();
    let c1 = serde_json::json!({
        "conversation_id": "conv-a",
        "model": "claude-sonnet-5-5",
        "history": [{"user": {"content": "First kiro alpha task"}, "assistant": {"Response": {"content": "Done A"}}}]
    });
    let c2 = serde_json::json!({
        "conversation_id": "conv-b",
        "model": "claude-sonnet-5-5",
        "history": [{"user": {"content": "Second kiro beta task"}, "assistant": {"Response": {"content": "Done B"}}}]
    });
    conn.execute(
        "INSERT INTO conversations_v2 VALUES ('/Users/dev/shared-repo', 'conv-a', ?1, 1770000000, 1770000060)",
        [c1.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversations_v2 VALUES ('/Users/dev/shared-repo', 'conv-b', ?1, 1770001000, 1770001120)",
        [c2.to_string()],
    )
    .unwrap();
    drop(conn);

    let p = KiroProvider::at(dir.path().to_path_buf());
    let files = p.enumerate().unwrap();
    assert_eq!(
        files.len(),
        2,
        "both conversations sharing key must be discovered"
    );
    let r1 = p.parse(&files[0]).unwrap();
    let r2 = p.parse(&files[1]).unwrap();
    assert_ne!(r1.session_id, r2.session_id);
    assert!(r1.duration_ms > 0);
    assert!(r2.duration_ms > 0);
}

#[test]
fn zed_older_schema_and_text_json_payload_supported() {
    let dir = TempDir::new().unwrap();
    let conn = Connection::open(dir.path().join("threads.db")).unwrap();
    conn.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            summary TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            data_type TEXT NOT NULL,
            data TEXT NOT NULL
        )",
        [],
    )
    .unwrap();
    let payload = serde_json::json!({
        "model": {"model": "claude-sonnet-5-5"},
        "messages": [{"User": {"content": [{"Text": "Older zed schema works"}]}}]
    });
    conn.execute(
        "INSERT INTO threads VALUES ('legacy-z1', 'Old schema', '2026-11-10T10:00:00Z', 'json', ?1)",
        [payload.to_string()],
    )
    .unwrap();
    drop(conn);

    let p = ZedProvider::at(dir.path().to_path_buf());
    let files = p.enumerate().unwrap();
    assert_eq!(files.len(), 1);
    let rec = p.parse(&files[0]).unwrap();
    assert_eq!(rec.message_count, 1);
}

#[test]
fn mutation_updates_invalidate_fingerprints_for_cursor_vibe_and_openhands() {
    // 1. Cursor bubble-only addition triggers re-index even without composerData change.
    let cdir = TempDir::new().unwrap();
    let gs = cdir.path().join("globalStorage");
    fs::create_dir_all(&gs).unwrap();
    let db_path = gs.join("state.vscdb");
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('composerData:c1', ?1)",
            [r#"{"composerId":"c1","createdAt":1770000000000}"#],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('bubbleId:c1:b1', ?1)",
            [r#"{"type":1,"text":"initial cursor prompt","createdAt":1770000001000}"#],
        )
        .unwrap();
    }
    let idx_dir = TempDir::new().unwrap();
    let mut idx = IndexStore::open_at(&idx_dir.path().join("index.db")).unwrap();
    let p = vec![Provider::Cursor(CursorProvider::at(
        cdir.path().to_path_buf(),
    ))];
    assert_eq!(idx.sync_now(&p).unwrap(), 1);
    assert_eq!(idx.sync_now(&p).unwrap(), 0);
    // Insert a second bubble without touching composerData:c1
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('bubbleId:c1:b2', ?1)",
            [r#"{"type":2,"text":"streamed cursor reply","createdAt":1770000005000}"#],
        )
        .unwrap();
    }
    assert_eq!(
        idx.sync_now(&p).unwrap(),
        1,
        "bubble-only insert must trigger Cursor re-index"
    );

    // 2. Vibe meta.json-only update triggers re-index.
    let vdir = TempDir::new().unwrap();
    let sess = vdir.path().join("s1");
    fs::create_dir_all(&sess).unwrap();
    fs::write(
        sess.join("messages.jsonl"),
        r#"{"role":"user","content":"hi"}"#,
    )
    .unwrap();
    fs::write(
        sess.join("meta.json"),
        r#"{"session_id":"s1","stats":{"session_prompt_tokens":100,"session_completion_tokens":50}}"#,
    )
    .unwrap();
    let vp = vec![Provider::Vibe(VibeProvider::at(vdir.path().to_path_buf()))];
    assert_eq!(idx.sync_now(&vp).unwrap(), 1);
    assert_eq!(idx.sync_now(&vp).unwrap(), 0);
    fs::write(
        sess.join("meta.json"),
        r#"{"session_id":"s1","stats":{"session_prompt_tokens":999,"session_completion_tokens":500,"session_cost":0.15}}"#,
    )
    .unwrap();
    assert_eq!(
        idx.sync_now(&vp).unwrap(),
        1,
        "meta.json-only edit must trigger Vibe re-index"
    );

    // 3. AdditionalProvider with DB-backed provider works cleanly and deduplicates.
    let extra = Provider::Cursor(CursorProvider::at(cdir.path().to_path_buf()))
        .with_session_dirs(vec![cdir.path().to_path_buf()]);
    let files = extra.enumerate().unwrap();
    assert_eq!(files.len(), 1, "virtual DB paths must deduplicate cleanly");
    let _ = extra.source_fingerprint(&files[0]).unwrap();
}

#[test]
fn cursor_turn_duration_revision_repairs_corrupt_index_rows() {
    let cdir = TempDir::new().unwrap();
    let gs = cdir.path().join("globalStorage");
    fs::create_dir_all(&gs).unwrap();
    let db_path = gs.join("state.vscdb");
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('composerData:c-timing', ?1)",
            [r#"{"composerId":"c-timing","createdAt":1767199310000,"lastUpdatedAt":1767199445000}"#],
        )
        .unwrap();
        // Matches real Cursor data: clientStartTime is performance.now() while
        // clientRpcSendTime / clientEndTime are Unix epoch milliseconds.
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('bubbleId:c-timing:b1', ?1)",
            [r#"{"type":2,"text":"done","createdAt":"2025-12-31T16:41:50.411Z","timingInfo":{"clientStartTime":60164771.80000001,"clientRpcSendTime":1767199310411,"clientSettleTime":1767199444186,"clientEndTime":1767199444186}}"#],
        )
        .unwrap();
    }

    let idx_dir = TempDir::new().unwrap();
    let idx_db = idx_dir.path().join("index.db");
    let mut idx = IndexStore::open_at(&idx_db).unwrap();
    let providers = vec![Provider::Cursor(CursorProvider::at(
        cdir.path().to_path_buf(),
    ))];
    assert_eq!(idx.sync_now(&providers).unwrap(), 1);

    let turns = idx
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].max_duration_ms, 133_775);

    // Simulate an older index that had epoch-corrupted turn durations on both
    // the on-disk Cursor session and a retained-only Cursor session, with a
    // fresh `last_sync:cursor` stamp but missing `cursor_turn_duration_revision`.
    {
        let raw = Connection::open(&idx_db).unwrap();
        raw.execute(
            "DELETE FROM meta WHERE key = 'cursor_turn_duration_revision'",
            [],
        )
        .unwrap();
        raw.execute("UPDATE turn_durations SET duration_ms = 1767139279414", [])
            .unwrap();
        raw.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, duration_ms, message_count, indexed_at, provider, present_on_disk, archived_at)
             VALUES ('/archived/cursor-proj', '/archived/state.vscdb/old-comp', 10, 10, 'old-comp', 5000, 1, 1767199444, 'cursor', 0, 1767199444)",
            [],
        )
        .unwrap();
        let archived_id = raw.last_insert_rowid();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 1, 1765986230780, '2025-12-17T15:43:52.891Z')",
            [archived_id],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 2, 4200, '2025-12-17T15:44:00.000Z')",
            [archived_id],
        )
        .unwrap();
    }

    assert!(
        idx.is_any_stale(&providers),
        "missing cursor_turn_duration_revision must trigger automatic refresh"
    );
    idx.ensure_fresh(&providers).unwrap();

    // On-disk session is repaired from source, archived session's corrupt turn
    // is removed while its valid turn is preserved.
    let turns = idx
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(
        turns.iter().all(|t| t.max_duration_ms < 1_000_000),
        "no multi-decade turn durations may remain: {turns:?}"
    );
    assert!(
        turns.iter().any(|t| t.max_duration_ms == 133_775),
        "on-disk Cursor session must be repaired to 133775ms: {turns:?}"
    );
    assert!(
        turns
            .iter()
            .any(|t| t.project == "/archived/cursor-proj" && t.max_duration_ms == 4_200),
        "retained-only Cursor session must keep valid turn durations: {turns:?}"
    );
}

#[test]
fn corrupt_cursor_turns_are_cleaned_on_open_merge_and_failed_reparse() {
    // 1. Open-time cleanup removes corrupt Cursor turns even when Cursor is NOT
    //    installed / never synced on this machine.
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");
    {
        let idx = IndexStore::open_at(&db_path).unwrap();
        drop(idx);
        let raw = Connection::open(&db_path).unwrap();
        raw.execute(
            "DELETE FROM meta WHERE key = 'cursor_corrupt_turn_cleanup_revision'",
            [],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, duration_ms, message_count, indexed_at, provider, present_on_disk)
             VALUES ('/retained/proj', '/retained/state.vscdb/c-old', 10, 10, 'c-old', 5000, 1, 1767199444, 'cursor', 0)",
            [],
        )
        .unwrap();
        let sid = raw.last_insert_rowid();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 1, 1767139279414, '2025-12-31T16:41:50.411Z')",
            [sid],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 2, 8500, '2025-12-31T16:42:00.000Z')",
            [sid],
        )
        .unwrap();
    }
    let idx = IndexStore::open_at(&db_path).unwrap();
    let turns = idx
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_count, 1);
    assert_eq!(turns[0].max_duration_ms, 8_500);

    // 2. merge_from filters epoch-corrupted Cursor turns from legacy source DBs
    //    while keeping valid turn durations intact.
    let src_dir = TempDir::new().unwrap();
    let src_db = src_dir.path().join("legacy-remote.db");
    {
        let _ = IndexStore::open_at(&src_db).unwrap();
        let raw = Connection::open(&src_db).unwrap();
        raw.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, duration_ms, message_count, indexed_at, provider, present_on_disk)
             VALUES ('/remote/cursor-proj', '/remote/state.vscdb/c-remote', 10, 10, 'c-remote', 9000, 1, 1767199444, 'cursor', 1)",
            [],
        )
        .unwrap();
        let sid = raw.last_insert_rowid();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 1, 1765986230780, '2025-12-17T15:43:52.891Z')",
            [sid],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 2, 12345, '2025-12-17T15:44:10.000Z')",
            [sid],
        )
        .unwrap();
    }
    let mut dst = IndexStore::open_at(&dir.path().join("dst.db")).unwrap();
    let report = dst.merge_from(&src_db).unwrap();
    assert_eq!(report.inserted, 1);
    let merged_turns = dst
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert_eq!(merged_turns.len(), 1);
    assert_eq!(merged_turns[0].turn_count, 1);
    assert_eq!(merged_turns[0].max_duration_ms, 12_345);

    // 3. Even if an on-disk Cursor composer fails to parse during the
    //    CURSOR_TURN_DURATION_REVISION pass, its corrupt turn row is cleaned.
    let cdir = TempDir::new().unwrap();
    let gs = cdir.path().join("globalStorage");
    fs::create_dir_all(&gs).unwrap();
    let vscdb = gs.join("state.vscdb");
    {
        let db = Connection::open(&vscdb).unwrap();
        db.execute(
            "CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('composerData:bad-json', '{not-valid-json')",
            [],
        )
        .unwrap();
    }
    let fail_db = dir.path().join("fail-reparse.db");
    {
        let _ = IndexStore::open_at(&fail_db).unwrap();
        let raw = Connection::open(&fail_db).unwrap();
        let vpath = vscdb.join("bad-json").to_string_lossy().into_owned();
        raw.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, duration_ms, message_count, indexed_at, provider, present_on_disk)
             VALUES ('/broken/proj', ?1, 10, 10, 'bad-json', 1000, 1, 1767199444, 'cursor', 1)",
            [&vpath],
        )
        .unwrap();
        let sid = raw.last_insert_rowid();
        raw.execute(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?1, 1, 1767139279414, '2025-12-31T16:41:50.411Z')",
            [sid],
        )
        .unwrap();
    }
    let mut fail_idx = IndexStore::open_at(&fail_db).unwrap();
    let providers = vec![Provider::Cursor(CursorProvider::at(
        cdir.path().to_path_buf(),
    ))];
    fail_idx.ensure_fresh(&providers).unwrap();
    let remaining = fail_idx
        .query_turn_stats(None, &ResolvedFilter::default(), 10)
        .unwrap();
    assert!(
        remaining.is_empty(),
        "corrupt turn on unparseable Cursor composer must still be removed: {remaining:?}"
    );
}
