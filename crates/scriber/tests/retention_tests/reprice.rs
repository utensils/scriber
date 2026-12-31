#![allow(unused_imports)]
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
use super::common::*;

#[test]
fn reprice_corrects_stale_computed_costs() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");

    // A Claude session priced by an old binary at the pre-4.5 Opus rate.
    // 1M input @ current Opus = $5.00; the stale stored value is $15.00.
    seed_v5_db(
        &db,
        &[(
            "sess-claude",
            "claude",
            "claude-opus-4-6",
            1_000_000,
            0,
            15.0,
        )],
    );

    let _idx = IndexStore::open_at(&db).unwrap();

    let (cost, source) = token_cost(&db, "sess-claude");
    assert_eq!(source, "computed");
    assert!(
        (cost - 5.0).abs() < 1e-9,
        "expected repriced $5.00, got {cost}"
    );
    assert_eq!(meta_val(&db, "schema_version").as_deref(), Some("14"));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_applies_sonnet_5_permanent_rates() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");

    // A row ingested before Sonnet 5 had its dedicated rate card.
    seed_v5_db(
        &db,
        &[(
            "sess-sonnet-5",
            "claude",
            "claude-sonnet-5",
            1_000_000,
            0,
            3.0,
        )],
    );

    let _idx = IndexStore::open_at(&db).unwrap();

    let (cost, source) = token_cost(&db, "sess-sonnet-5");
    assert_eq!(source, "computed");
    assert!(
        (cost - 2.0).abs() < 1e-9,
        "expected repriced $2.00, got {cost}"
    );
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_revision_7_updates_new_models_and_retained_cache_reads() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(
        &db,
        &[
            ("opus", "claude", "claude-opus-5-5", 1_000_000, 0, 0.0),
            ("fable", "claude", "claude-fable-5-1", 0, 0, 0.0),
            ("sol", "codex", "gpt-6-sol", 1_000_000, 0, 0.0),
            ("luna", "codex", "gpt-6-luna", 1_000_000, 0, 0.0),
            ("sol56", "codex", "gpt-5.6", 1_000_000, 0, 5.0),
            ("terra56", "codex", "gpt-5.6-terra", 1_000_000, 0, 2.5),
            ("luna56", "codex", "gpt-5.6-luna", 1_000_000, 0, 1.0),
            ("cyber56", "codex", "gpt-5.6-cyber", 1_000_000, 0, 0.0),
            ("gemini", "copilot", "gemini-3.5-flash", 1_000_000, 0, 0.0),
            ("grok", "copilot", "grok-4.7", 1_000_000, 0, 0.0),
            ("pi", "pi", "openai/gpt-6-sol", 1_000_000, 0, 0.77),
        ],
    );
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 999 WHERE cost_source = 'computed'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE token_usage SET cache_read_tokens = 1000000 WHERE model = 'claude-fable-5-1'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '6' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);

    drop(IndexStore::open_at(&db).unwrap());
    for (session, expected) in [
        ("opus", 4.0),
        ("fable", 0.25),
        ("sol", 2.0),
        ("luna", 0.10),
        ("sol56", 4.0),
        ("terra56", 2.0),
        ("luna56", 0.20),
        ("cyber56", 12.50),
        ("gemini", 1.50),
        ("grok", 2.0),
    ] {
        let (cost, source) = token_cost(&db, session);
        assert_eq!(source, "computed");
        assert!((cost - expected).abs() < 1e-9, "{session}: {cost}");
    }
    assert_eq!(token_cost(&db, "pi"), (0.77, "provider".to_string()));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_revision_8_updates_retained_new_model_rates_without_touching_provider_costs() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(
        &db,
        &[
            ("sonnet55", "claude", "claude-sonnet-5-5", 0, 0, 99.0),
            ("haiku55", "claude", "claude-haiku-5-5", 1_000_000, 0, 99.0),
            ("sol61", "codex", "gpt-6.1-sol", 0, 0, 99.0),
            (
                "rosalind",
                "codex",
                "gpt-rosalind-research",
                1_000_000,
                0,
                99.0,
            ),
            (
                "daybreak",
                "codex",
                "gpt-daybreak-blue-latest",
                1_000_000,
                0,
                99.0,
            ),
            ("embedded", "pi", "claude-haiku-5-5", 1_000_000, 0, 0.73),
        ],
    );
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 99 WHERE cost_source = 'computed'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE token_usage SET cache_read_tokens = 1000000 WHERE model IN ('claude-sonnet-5-5', 'gpt-6.1-sol')", []).unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '7' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(IndexStore::open_at(&db).unwrap());
    for (session, expected) in [
        ("sonnet55", 0.10),
        ("haiku55", 0.10),
        ("sol61", 0.10),
        ("rosalind", 5.0),
        ("daybreak", 4.0),
    ] {
        let (cost, source) = token_cost(&db, session);
        assert_eq!(source, "computed");
        assert!((cost - expected).abs() < 1e-9, "{session}: {cost}");
    }
    assert_eq!(token_cost(&db, "embedded"), (0.73, "provider".to_string()));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_revision_10_applies_november_2026_rates_to_retained_rows() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(
        &db,
        &[
            // Fable 5.2 previously fell through to the $10 Fable 5 card.
            ("fable52", "claude", "claude-fable-5-2", 1_000_000, 0, 10.0),
            ("astra62", "codex", "gpt-6.2-astra", 1_000_000, 0, 0.0),
            ("sol62", "codex", "gpt-6.2-sol", 1_000_000, 0, 0.0),
            ("terra61", "codex", "gpt-6.1-terra", 1_000_000, 0, 0.0),
            ("hydrogen", "gemini", "gemini-4-hydrogen", 1_000_000, 0, 0.0),
            ("grok43", "copilot", "grok-4.3", 1_000_000, 0, 0.0),
            ("embedded", "pi", "openai/gpt-6.2-sol", 1_000_000, 0, 0.42),
        ],
    );
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 99 WHERE cost_source = 'computed'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '9' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(IndexStore::open_at(&db).unwrap());
    for (session, expected) in [
        ("fable52", 8.0),
        ("astra62", 8.0),
        ("sol62", 2.0),
        ("terra61", 1.0),
        ("hydrogen", 1.50),
        ("grok43", 1.25),
    ] {
        let (cost, source) = token_cost(&db, session);
        assert_eq!(source, "computed");
        assert!((cost - expected).abs() < 1e-9, "{session}: {cost}");
    }
    assert_eq!(token_cost(&db, "embedded"), (0.42, "provider".to_string()));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_revision_13_applies_gpt63_astra_rates_to_retained_rows() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(
        &db,
        &[
            ("astra63", "codex", "gpt-6.3-astra", 1_000_000, 0, 0.0),
            (
                "astra63hc",
                "codex",
                "gpt-6.3-astra-healthcare",
                1_000_000,
                0,
                0.0,
            ),
            (
                "astra62hc",
                "codex",
                "gpt-6.2-astra-healthcare",
                1_000_000,
                0,
                0.0,
            ),
            ("embedded", "pi", "openai/gpt-6.3-astra", 1_000_000, 0, 0.77),
        ],
    );
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 0 WHERE cost_source = 'computed'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '12' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(IndexStore::open_at(&db).unwrap());
    for (session, expected) in [("astra63", 8.0), ("astra63hc", 8.0), ("astra62hc", 8.0)] {
        let (cost, source) = token_cost(&db, session);
        assert_eq!(source, "computed");
        assert!((cost - expected).abs() < 1e-9, "{session}: {cost}");
    }
    assert_eq!(token_cost(&db, "embedded"), (0.77, "provider".to_string()));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_revision_14_applies_claude_5_6_rates_to_retained_rows() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(
        &db,
        &[
            (
                "opus56",
                "claude",
                "claude-opus-5-6",
                1_000_000,
                1_000_000,
                30.0,
            ),
            (
                "opus56fast",
                "claude",
                "claude-opus-5-6",
                2_000_000,
                1_000_000,
                40.0,
            ),
            ("sonnet56", "claude", "claude-sonnet-5-6", 0, 0, 0.20),
            (
                "embedded",
                "pi",
                "anthropic/claude-opus-5-6",
                1_000_000,
                0,
                0.77,
            ),
        ],
    );
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE token_usage SET cost_usd = 99 WHERE cost_source = 'computed'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE token_usage SET cache_read_tokens = 1000000 WHERE model = 'claude-sonnet-5-6'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE token_usage
         SET fast_usage = '{\"input_tokens\":1000000,\"output_tokens\":500000,\"cache_creation_tokens\":0,\"cache_read_tokens\":0}'
         WHERE session_id = (SELECT id FROM sessions WHERE session_id = 'opus56fast')",
        [],
    )
    .unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '13' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(IndexStore::open_at(&db).unwrap());
    // opus56: 1M * $4 + 1M * $20 = $24.00
    // opus56fast: standard (1M * $4 + 0.5M * $20 = $14) + fast (1M * $8 + 0.5M * $40 = $28) = $42.00
    // sonnet56: 1M * $0.10 cache read = $0.10
    for (session, expected) in [("opus56", 24.0), ("opus56fast", 42.0), ("sonnet56", 0.10)] {
        let (cost, source) = token_cost(&db, session);
        assert_eq!(source, "computed");
        assert!((cost - expected).abs() < 1e-9, "{session}: {cost}");
    }
    assert_eq!(token_cost(&db, "embedded"), (0.77, "provider".to_string()));
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_applies_astra_rates_to_retained_rows() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");
    seed_v5_db(&db, &[("astra", "codex", "gpt-6-astra", 1_000_000, 0, 0.0)]);
    // Upgrade once, then simulate the immediately preceding pricing revision.
    drop(IndexStore::open_at(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute("UPDATE token_usage SET cost_usd = 0", [])
        .unwrap();
    conn.execute("UPDATE sessions SET present_on_disk = 0", [])
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = '5' WHERE key = 'pricing_revision'",
        [],
    )
    .unwrap();
    drop(conn);
    drop(IndexStore::open_at(&db).unwrap());
    let (cost, source) = token_cost(&db, "astra");
    assert_eq!(source, "computed");
    assert!((cost - 10.0).abs() < 1e-9);
}

#[test]
fn reprice_corrects_open_source_models_mispriced_as_sonnet() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");

    seed_v5_db(
        &db,
        &[
            (
                "sess-qwen",
                "claude",
                "qwen3.6-35b-a3b-ud-mlx",
                1_000_000,
                1_000_000,
                18.0,
            ),
            (
                "sess-ollama",
                "claude",
                "ollama/gemma4:31b",
                1_000_000,
                1_000_000,
                18.0,
            ),
        ],
    );

    let _idx = IndexStore::open_at(&db).unwrap();

    let (qwen, qwen_src) = token_cost(&db, "sess-qwen");
    let (gemma, gemma_src) = token_cost(&db, "sess-ollama");
    assert_eq!(qwen_src, "computed");
    assert_eq!(gemma_src, "computed");
    assert_eq!(qwen, 0.0, "open-weight qwen is not Sonnet-priced");
    assert_eq!(gemma, 0.0, "Ollama Gemma is not Sonnet-priced");
    assert_eq!(
        meta_val(&db, "pricing_revision"),
        Some(scriber::index::PRICING_REVISION.to_string())
    );
}

#[test]
fn reprice_never_clobbers_provider_costs() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");

    // Pi rows carry the provider's own cost: a free local model ($0) and a
    // billed remote one ($1.23). Neither must be recomputed from the tier table.
    seed_v5_db(
        &db,
        &[
            ("sess-local", "pi", "ollama/llama3", 1_000_000, 0, 0.0),
            ("sess-remote", "pi", "claude-opus-4-6", 1_000_000, 0, 1.23),
        ],
    );

    let _idx = IndexStore::open_at(&db).unwrap();

    let (local, local_src) = token_cost(&db, "sess-local");
    let (remote, remote_src) = token_cost(&db, "sess-remote");
    assert_eq!(
        local_src, "provider",
        "pi rows flagged provider by migration"
    );
    assert_eq!(remote_src, "provider");
    assert_eq!(local, 0.0, "free local model stays $0");
    assert!(
        (remote - 1.23).abs() < 1e-9,
        "provider-billed cost preserved, got {remote}"
    );
}

#[test]
fn reprice_runs_once_per_revision() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("index.db");

    seed_v5_db(
        &db,
        &[(
            "sess-claude",
            "claude",
            "claude-opus-4-6",
            1_000_000,
            0,
            15.0,
        )],
    );

    // First open reprices to $5.00 and stamps the current pricing_revision.
    let _idx = IndexStore::open_at(&db).unwrap();
    assert!((token_cost(&db, "sess-claude").0 - 5.0).abs() < 1e-9);

    // Tamper the stored cost; a second open must NOT reprice again (revision is
    // already current), so the sentinel survives.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE token_usage SET cost_usd = 999.0", [])
            .unwrap();
    }
    let _idx2 = IndexStore::open_at(&db).unwrap();
    assert_eq!(
        token_cost(&db, "sess-claude").0,
        999.0,
        "reprice must be a one-off per PRICING_REVISION bump"
    );
}
