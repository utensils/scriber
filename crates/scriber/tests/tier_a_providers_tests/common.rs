#![allow(dead_code, unused_imports)]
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

pub(super) fn sync_and_assert(
    provider: Provider,
    expected_id: &str,
    expected_needle: &str,
) -> (TempDir, IndexStore) {
    let db_dir = TempDir::new().unwrap();
    let db_path = db_dir.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![provider];
    let n = idx.sync_now(&providers).unwrap();
    assert!(
        n >= 1,
        "{expected_id}: expected >=1 indexed session, got {n}"
    );

    // Second sync must be incremental no-op (fingerprint stability).
    let n2 = idx.sync_now(&providers).unwrap();
    assert_eq!(
        n2, 0,
        "{expected_id}: second sync should be incremental no-op"
    );

    let filter = ResolvedFilter {
        providers: vec![expected_id.to_string()],
        ..Default::default()
    };
    let sessions = idx.query_sessions(None, None, &filter, 20).unwrap();
    assert!(
        !sessions.is_empty(),
        "{expected_id}: query_sessions returned empty"
    );
    assert_eq!(sessions[0].provider, expected_id);

    let hits = idx
        .search_fts(SearchFtsOptions {
            query: expected_needle,
            project_filter: None,
            filter: &filter,
            role_filter: None,
            tool_filter: None,
            file_filter: None,
            pr_filter: None,
            context: 0,
            limit: 10,
        })
        .unwrap();
    assert!(
        !hits.is_empty(),
        "{expected_id}: expected FTS hit for {expected_needle:?}"
    );
    (db_dir, idx)
}
