use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::Path;

use anyhow::Result;
use rusqlite::params;
use rusqlite::types::Value as SqlValue;

use crate::parser::ModelSessionStats;
use crate::store::{canonical_project_path, decode_project_name};
use crate::types::{CacheWriteCoverage, ModelPricing};

/// Convert an optional substring filter into a SQL `LIKE` value, NULL if absent.
pub(super) fn opt_like(filter: Option<&str>) -> SqlValue {
    match filter {
        Some(f) => SqlValue::Text(format!("%{f}%")),
        None => SqlValue::Null,
    }
}

pub(super) fn looks_like_session_id_prefix(selector: &str) -> bool {
    let compact = selector.replace('-', "");
    compact.len() >= 6 && compact.chars().all(|c| c.is_ascii_hexdigit())
}

pub(super) const STALE_SECS: u64 = 300;
pub(super) const SCHEMA_VERSION: i64 = 14;
/// Bump whenever any trigger body changes so `ensure_wal_and_schema` drops and
/// recreates triggers cleanly on existing databases.
pub(super) const TRIGGER_REVISION: i64 = 2;
pub(super) const CLAUDEX_TWIN_DEDUP_REVISION: i64 = 1;

/// Single source of truth for the materialized `sessions` rollup column list
/// and aggregate `SELECT` body shared by triggers, v14 migration backfill, and
/// non-destructive rollup repair.
pub(super) const SESSION_ROLLUP_COLS_SQL: &str =
    "(total_cost_usd, total_input_tokens, total_output_tokens,
     total_cache_creation_tokens, total_cache_read_tokens,
     cw_reported, cw_unreported, cw_unknown, models_summary)";

pub(super) const SESSION_ROLLUP_SELECT_SQL: &str = "SELECT COALESCE(SUM(cost_usd), 0.0),
       COALESCE(SUM(input_tokens), 0),
       COALESCE(SUM(output_tokens), 0),
       COALESCE(SUM(cache_creation_tokens), 0),
       COALESCE(SUM(cache_read_tokens), 0),
       COALESCE(SUM(cache_write_reported), 0),
       COALESCE(SUM(cache_write_unreported), 0),
       COUNT(*) - COUNT(cache_write_reported),
       GROUP_CONCAT(CASE WHEN model IS NOT NULL THEN model || char(30) || COALESCE(cost_usd, 0) END, char(31))
FROM token_usage";

/// Build the canonical SQL expression for `logical_session_key` given a row
/// qualifier prefix (`""`, `"NEW."`, `"s."`).
pub(super) fn logical_key_expr_sql(prefix: &str) -> String {
    format!(
        "{p}provider || char(31) || COALESCE(CASE WHEN {p}provider <> 'codex' THEN {p}parent_session_id END, {p}session_id, {p}file_path)",
        p = prefix
    )
}

/// Build the `UPDATE sessions SET ... = (SELECT ... WHERE session_id = <target>) WHERE id = <target>`
/// statement for triggers, using the single canonical rollup aggregate.
pub(super) fn session_rollup_update_sql(target_expr: &str, extra_where: &str) -> String {
    format!(
        "UPDATE sessions SET {SESSION_ROLLUP_COLS_SQL} = \
         ({SESSION_ROLLUP_SELECT_SQL} WHERE session_id = {target_expr}) \
         WHERE id = {target_expr}{extra_where};"
    )
}

/// Names of all 14 performance-critical indexes checked and auto-healed by
/// `schema_is_current`, `needs_upgrade_at`, `ensure_wal_and_schema`, and `repair_rollups`.
pub(super) const V14_COVERING_INDEX_NAMES: &[&str] = &[
    "idx_sessions_active_primary",
    "idx_sessions_active_ts",
    "idx_sessions_active_sid",
    "idx_sessions_active_provider_ts",
    "idx_sessions_active_activity",
    "idx_token_usage_model_session",
    "idx_token_usage_covering",
    "idx_tool_calls_session_covering",
    "idx_stop_reasons_session_covering",
    "idx_file_mods_session_covering",
    "idx_pr_links_session_covering",
    "idx_thinking_session_covering",
    "idx_turn_durations_session_covering",
    "idx_turn_durations_duration",
];

pub(super) fn all_v14_covering_indexes_present(conn: &rusqlite::Connection) -> bool {
    let placeholders = vec!["?"; V14_COVERING_INDEX_NAMES.len()].join(", ");
    let sql = format!(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ({placeholders})"
    );
    let count: i64 = conn
        .query_row(
            &sql,
            rusqlite::params_from_iter(V14_COVERING_INDEX_NAMES.iter().copied()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    count == V14_COVERING_INDEX_NAMES.len() as i64
}

/// Single source of truth for Schema v14 covering and hot-path indexes shared
/// by fresh database creation (`schema.rs`), v13→v14 migration (`migrate.rs`),
/// and auto-healing on open / `--repair-rollups`.
pub(super) const V14_COVERING_INDEXES_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_sessions_active_primary
    ON sessions(superseded_by, is_usage_primary, provider, host);
CREATE INDEX IF NOT EXISTS idx_sessions_active_ts
    ON sessions(superseded_by, first_timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_active_sid
    ON sessions(superseded_by, session_id);
CREATE INDEX IF NOT EXISTS idx_sessions_active_provider_ts
    ON sessions(superseded_by, provider, first_timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_active_activity
    ON sessions(superseded_by, COALESCE(last_timestamp, first_timestamp));
CREATE INDEX IF NOT EXISTS idx_token_usage_model_session
    ON token_usage(model, session_id);
CREATE INDEX IF NOT EXISTS idx_token_usage_covering
    ON token_usage(session_id, model, cost_usd, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cache_write_reported, cache_write_unreported, service_tier, inference_geo, speed, iterations);
CREATE INDEX IF NOT EXISTS idx_tool_calls_session_covering
    ON tool_calls(session_id, tool_name, count);
CREATE INDEX IF NOT EXISTS idx_stop_reasons_session_covering
    ON stop_reasons(session_rowid, stop_reason, count);
CREATE INDEX IF NOT EXISTS idx_file_mods_session_covering
    ON file_modifications(session_rowid, file_path);
CREATE INDEX IF NOT EXISTS idx_pr_links_session_covering
    ON pr_links(session_rowid, pr_number, pr_url, pr_repository, timestamp);
CREATE INDEX IF NOT EXISTS idx_thinking_session_covering
    ON thinking_usage(session_rowid, thinking_blocks);
CREATE INDEX IF NOT EXISTS idx_turn_durations_session_covering
    ON turn_durations(session_rowid, duration_ms);
CREATE INDEX IF NOT EXISTS idx_turn_durations_duration
    ON turn_durations(duration_ms, session_rowid);
"#;

#[derive(Debug, Default)]
pub(super) struct UsageModifiers {
    pub(super) fast: crate::types::TokenUsage,
    pub(super) cache_creation_1h_tokens: u64,
    pub(super) fast_cache_creation_1h_tokens: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct UsageModifiersJson {
    #[serde(flatten)]
    fast: crate::types::TokenUsage,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    cache_creation_1h_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    fast_cache_creation_1h_tokens: u64,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Canonical `fast_usage` JSON parser shared by in-place repricing (`reprice.rs`)
/// and cross-database merging (`merge_copy.rs`). Backward-compatible with legacy
/// `TokenUsage`-only payloads while also decoding optional Claude 1-hour cache
/// write token counts (`cache_creation_1h_tokens`, `fast_cache_creation_1h_tokens`).
pub(super) fn parse_usage_modifiers_json(fast_json: Option<&str>) -> Result<UsageModifiers> {
    match fast_json {
        Some(s)
            if !s.is_empty()
                && s != "{\"input_tokens\":0,\"output_tokens\":0,\"cache_creation_tokens\":0,\"cache_read_tokens\":0}" =>
        {
            let parsed = serde_json::from_str::<UsageModifiersJson>(s)?;
            Ok(UsageModifiers {
                fast: parsed.fast,
                cache_creation_1h_tokens: parsed.cache_creation_1h_tokens,
                fast_cache_creation_1h_tokens: parsed.fast_cache_creation_1h_tokens,
            })
        }
        _ => Ok(UsageModifiers::default()),
    }
}

pub(super) fn encode_usage_modifiers_json(
    fast: &crate::types::TokenUsage,
    cache_creation_1h_tokens: u64,
    fast_cache_creation_1h_tokens: u64,
) -> Result<Option<String>> {
    if fast.total_tokens() == 0
        && cache_creation_1h_tokens == 0
        && fast_cache_creation_1h_tokens == 0
    {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&UsageModifiersJson {
        fast: fast.clone(),
        cache_creation_1h_tokens,
        fast_cache_creation_1h_tokens,
    })?))
}

// Count legacy usage rows only, excluding the empty side of LEFT JOINs.
pub(super) const COVERAGE_SQL: &str = "SUM(t.cache_write_reported), SUM(t.cache_write_unreported),
                            COUNT(t.session_id) - COUNT(t.cache_write_reported)";

pub(super) fn read_coverage(
    row: &rusqlite::Row<'_>,
    start: usize,
) -> rusqlite::Result<CacheWriteCoverage> {
    Ok(CacheWriteCoverage {
        reported: row.get::<_, Option<i64>>(start)?.unwrap_or_default(),
        unreported: row.get::<_, Option<i64>>(start + 1)?.unwrap_or_default(),
        unknown: row.get::<_, Option<i64>>(start + 2)?.unwrap_or_default(),
    })
}

/// Pricing-table revision. Bump this in any change that alters
/// `ModelPricing::for_model`; on the next open, every `cost_source = 'computed'`
/// row is repriced in place (see `maybe_reprice`). Independent of
/// `SCHEMA_VERSION`, which tracks table shape rather than cost values.
/// Review promotional rates after 2026-12-31 (Gemini 3.6–3.8 Flash, GPT-6
/// Rosalind, GPT-6 / 6.2 Astra for Law, GPT-6.2 / 6.3 Astra Healthcare); any
/// changed published rate needs another bump.
pub const PRICING_REVISION: i64 = 16;

/// Revision for canonical project/worktree normalization. Bump when the
/// 4-layer resolver rules in `crate::project` improve so retained rows are
/// re-normalized in place without losing history.
pub(super) const PROJECT_NORMALIZATION_REVISION: i64 = 1;

/// Revision for provider-derived PR links. Bump when Codex/Pi PR extraction
/// changes; `scriber prs` then performs a targeted, line-prefiltered backfill
/// that only repairs the `pr_links` table.
pub(super) const PR_LINK_DERIVATION_REVISION: i64 = 4;

/// Revision for Codex fork metadata and wrapper model inheritance. Bump when
/// the backfill logic changes; older indexes are repaired in place on open.
pub(super) const CODEX_FORK_MODEL_REVISION: i64 = 1;

/// Revision for Codex token derivation. A bump reparses every Codex transcript
/// in place so retained indexes pick up changes to cumulative/delta handling.
pub(super) const CODEX_TOKEN_USAGE_REVISION: i64 = 2;

/// Revision for Claude project-path derivation. Claude's encoded storage keys
/// are lossy (`-` can mean a slash or a literal hyphen), so current parsing
/// prefers the authoritative `cwd` embedded in each transcript.
pub(super) const CLAUDE_PROJECT_PATH_REVISION: i64 = 6;

/// Revision for Claude usage & telemetry derivation (1-hour ephemeral cache
/// writes `ephemeral_1h_input_tokens` and normalized `Edit`/`Write` file paths).
/// Bumping this reparses on-disk Claude transcripts once without altering
/// retained-only off-disk project paths.
pub(super) const CLAUDE_USAGE_REVISION: i64 = 1;

/// Revision for non-Claude telemetry derivation (Codex `apply_patch` edits &
/// whole-turn durations, Pi/OMP `write`/`edit` files & turns, Antigravity
/// `stop_reason` & turns, virtual-URI file-edit filtering, and code-fence-aware
/// PR extraction). Bumping this reparses on-disk transcripts once per affected
/// provider.
pub(super) const PROVIDER_TELEMETRY_REVISION: i64 = 2;

/// Revision for OpenCode, Kilo Code (which shares OpenCode's parser), and
/// Continue cost-fallback derivation (`cost: 0` on known priced cloud models
/// falls back to scriber's rate card, mixed positive/zero-cost messages price
/// zero-cost tokens separately, and Continue session `totalCost` / free-model
/// edge cases are handled accurately).
pub(super) const PROVIDER_COST_REVISION: i64 = 3;

/// Revision for Cursor turn-duration derivation. Earlier builds subtracted
/// `performance.now()` (`clientStartTime`) from epoch milliseconds
/// (`clientEndTime`), producing ~55-year turn durations. A bump reparses
/// on-disk Cursor sessions in place and removes epoch-corrupted turn durations
/// from retained-only Cursor sessions.
pub(super) const CURSOR_TURN_DURATION_REVISION: i64 = 1;

/// Minimum Unix epoch timestamp in milliseconds (2001-09-09T01:46:40Z).
/// Any `turn_durations.duration_ms` at or above this value (~31.7 years) is an
/// epoch-minus-monotonic corruption artifact.
pub(super) const CORRUPT_EPOCH_DURATION_THRESHOLD_MS: i64 = 1_000_000_000_000;

/// One-time open-time cleanup revision that strips epoch-corrupted Cursor turn
/// durations even on machines where Cursor is no longer installed (and so its
/// provider sync never runs). Kept separate from `CURSOR_TURN_DURATION_REVISION`
/// so machines *with* Cursor still reparse on-disk composers and recover accurate
/// durations.
pub(super) const CURSOR_CORRUPT_TURN_CLEANUP_REVISION: i64 = 1;

/// One-time open-time repair revision for retained (off-disk) OpenCode and
/// OpenCode-format Kilo DB rows stored with `cost_source = 'provider'` and
/// `cost_usd = 0.0` on known priced cloud models (or legacy ineligible
/// `computed` rows like `github-copilot/*`). Running globally on open ensures
/// machines where `~/.local/share/opencode` was removed still receive accurate
/// historical costs; merged sessions are reconciled separately via
/// `reconcile_opencode_costs_for_sessions` during `merge_from`.
pub(super) const RETAINED_PROVIDER_COST_REVISION: i64 = 1;

pub(super) const CODEX_INHERIT_WRAPPER_MODEL_SQL: &str = r#"
UPDATE sessions
SET model = (
    SELECT MIN(c.model)
    FROM sessions c
    WHERE c.provider = 'codex' AND c.superseded_by IS NULL
      AND c.parent_session_id = sessions.session_id
      AND c.model IS NOT NULL
)
WHERE provider = 'codex'
  AND model IS NULL
  AND session_id IS NOT NULL
  AND (
      SELECT COUNT(DISTINCT c.model)
      FROM sessions c
      WHERE c.provider = 'codex' AND c.superseded_by IS NULL
        AND c.parent_session_id = sessions.session_id
        AND c.model IS NOT NULL
  ) = 1
"#;

/// Child tables whose rows hang off a single `sessions` row, paired with the
/// column that references `sessions(id)`. `messages` + `messages_fts` are
/// cleaned up explicitly via indexed rowid lookup before deleting `messages`.
pub(super) const DERIVED_TABLES: &[(&str, &str)] = &[
    ("token_usage", "session_id"),
    ("tool_calls", "session_id"),
    ("turn_durations", "session_rowid"),
    ("pr_links", "session_rowid"),
    ("file_modifications", "session_rowid"),
    ("thinking_usage", "session_rowid"),
    ("stop_reasons", "session_rowid"),
    ("attachments", "session_rowid"),
    ("permission_changes", "session_rowid"),
];

pub(super) const MSG_TYPE_USER: i64 = 0;
pub(super) const MSG_TYPE_ASSISTANT: i64 = 1;

pub(super) fn encode_msg_type(role: &str) -> i64 {
    if role.eq_ignore_ascii_case("user") {
        MSG_TYPE_USER
    } else {
        MSG_TYPE_ASSISTANT
    }
}

pub(super) fn decode_msg_type(code: i64) -> &'static str {
    if code == MSG_TYPE_USER {
        "user"
    } else {
        "assistant"
    }
}

pub(super) fn compress_message(text: &str) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(text.as_bytes(), 3)?)
}

pub(super) fn decompress_message(blob: &[u8]) -> String {
    match zstd::stream::decode_all(blob) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::from_utf8_lossy(blob).into_owned(),
    }
}

/// Delete every derived row for a session id across all child tables. Uses
/// prepared cached statements and O(log N) rowid deletes on contentless
/// `messages_fts` instead of full-table FTS scans.
pub(super) fn delete_session_derived(tx: &rusqlite::Transaction, session_id: i64) -> Result<()> {
    // 1. Delete FTS postings for this session's messages by exact rowid (O(log N)).
    let msg_ids: Vec<i64> = {
        let mut stmt = tx.prepare_cached("SELECT id FROM messages WHERE session_id = ?")?;
        stmt.query_map(params![session_id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !msg_ids.is_empty() {
        let mut del_fts = tx.prepare_cached("DELETE FROM messages_fts WHERE rowid = ?")?;
        for mid in msg_ids {
            del_fts.execute(params![mid])?;
        }
        let mut del_msgs = tx.prepare_cached("DELETE FROM messages WHERE session_id = ?")?;
        del_msgs.execute(params![session_id])?;
    }

    // 2. Delete structured child rows using cached statements.
    for (table, col) in DERIVED_TABLES {
        let sql = match (*table, *col) {
            ("token_usage", _) => "DELETE FROM token_usage WHERE session_id = ?",
            ("tool_calls", _) => "DELETE FROM tool_calls WHERE session_id = ?",
            ("turn_durations", _) => "DELETE FROM turn_durations WHERE session_rowid = ?",
            ("pr_links", _) => "DELETE FROM pr_links WHERE session_rowid = ?",
            ("file_modifications", _) => "DELETE FROM file_modifications WHERE session_rowid = ?",
            ("thinking_usage", _) => "DELETE FROM thinking_usage WHERE session_rowid = ?",
            ("stop_reasons", _) => "DELETE FROM stop_reasons WHERE session_rowid = ?",
            ("attachments", _) => "DELETE FROM attachments WHERE session_rowid = ?",
            ("permission_changes", _) => "DELETE FROM permission_changes WHERE session_rowid = ?",
            _ => continue,
        };
        let mut stmt = tx.prepare_cached(sql)?;
        stmt.execute(params![session_id])?;
    }
    Ok(())
}

/// Compute the canonical provider-scoped logical session key stored in
/// `sessions.logical_session_key` so `COUNT(DISTINCT s.logical_session_key)`
/// avoids repeating `provider || char(31) || COALESCE(...)` across queries.
pub(super) fn compute_logical_session_key(
    provider: &str,
    parent_session_id: Option<&str>,
    session_id: Option<&str>,
    file_path: &str,
) -> String {
    let tail = if provider != "codex" {
        parent_session_id.or(session_id).unwrap_or(file_path)
    } else {
        session_id.unwrap_or(file_path)
    };
    format!("{provider}\x1f{tail}")
}

/// Keep every physical snapshot and its derived history. Only the most complete
/// copy of each rollout contributes to reports; aliases remain recoverable.
/// Also refreshes the materialized `sessions.is_usage_primary` flag so hot read
/// queries filter via `idx_sessions_active_primary` instead of running a full
/// `ROW_NUMBER() OVER (...)` window sort on every query.
pub(super) fn reconcile_codex_copies(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "WITH copies AS (
             SELECT s.id,
                    FIRST_VALUE(s.id) OVER (
                        PARTITION BY s.session_id
                        ORDER BY (s.total_input_tokens + s.total_output_tokens
                                  + s.total_cache_creation_tokens + s.total_cache_read_tokens) DESC,
                                 s.present_on_disk DESC, s.last_timestamp DESC, s.id ASC
                    ) AS canonical_id
             FROM sessions s
             WHERE s.provider = 'codex' AND s.session_id IS NOT NULL
         )
         UPDATE sessions
         SET superseded_by = CASE WHEN copies.id != copies.canonical_id THEN copies.canonical_id END
         FROM copies
         WHERE sessions.id = copies.id
           AND sessions.superseded_by IS NOT (
               CASE WHEN copies.id != copies.canonical_id THEN copies.canonical_id END
           );",
    )?;
    refresh_usage_primary(tx)?;
    Ok(())
}

/// Materialize `sessions.is_usage_primary` (`1` for every active non-Codex row
/// and rank-1 copy of each Codex rollout; `0` for superseded or duplicate-rank
/// Codex copies). Uses `UPDATE ... FROM` for linear single-pass updates.
pub(super) fn refresh_usage_primary(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "UPDATE sessions SET is_usage_primary = 0
         WHERE superseded_by IS NOT NULL AND is_usage_primary != 0;

         UPDATE sessions SET is_usage_primary = 1
         WHERE superseded_by IS NULL AND provider <> 'codex' AND is_usage_primary != 1;

         WITH codex_ranked AS (
             SELECT s.id,
                    CASE WHEN ROW_NUMBER() OVER (
                        PARTITION BY s.provider, s.project_name,
                                     COALESCE(s.source_key, s.session_id, s.file_path)
                        ORDER BY (s.total_input_tokens + s.total_output_tokens
                                  + s.total_cache_creation_tokens + s.total_cache_read_tokens) DESC,
                                 COALESCE(s.last_timestamp, s.first_timestamp, 0) DESC,
                                 s.id DESC
                    ) = 1 THEN 1 ELSE 0 END AS is_prim
             FROM sessions s
             WHERE s.superseded_by IS NULL AND s.provider = 'codex'
         )
         UPDATE sessions
         SET is_usage_primary = codex_ranked.is_prim
         FROM codex_ranked
         WHERE sessions.id = codex_ranked.id
           AND sessions.is_usage_primary != codex_ranked.is_prim;",
    )?;
    Ok(())
}

pub(super) fn inherit_codex_exec_wrapper_models_tx(
    tx: &rusqlite::Transaction<'_>,
) -> Result<usize> {
    Ok(tx.execute(CODEX_INHERIT_WRAPPER_MODEL_SQL, [])?)
}

pub(super) fn codex_forked_from_id_from_file(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let reader = crate::parser::transcript_reader(path)?;

    for line in reader.lines() {
        let line = line?;
        if !line.contains("session_meta") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if record["type"].as_str() != Some("session_meta") {
            continue;
        }
        return Ok(record["payload"]["forked_from_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned));
    }

    Ok(None)
}

pub(super) use crate::time_utils::now_unix_secs;

/// Repair only unknown rows on an unchanged source. Matching the other
/// counters prevents a partial parse from replacing richer retained data.
/// A recovered write may already be included in gross prompt input (Codex).
pub(super) fn backfill_cache_writes(
    tx: &rusqlite::Transaction<'_>,
    id: i64,
    provider: &str,
    entry: &crate::providers::ProviderRecord,
) -> Result<bool> {
    use crate::types::TokenUsage;
    let mut stmt = tx.prepare_cached(
        "UPDATE token_usage
         SET cache_write_reported = ?1, cache_write_unreported = ?2,
             input_tokens = ?3, cache_creation_tokens = ?4,
             cost_usd = CASE WHEN cost_source = 'computed' AND (cache_creation_tokens != ?4 OR ?12)
                             THEN ?5 ELSE cost_usd END,
             fast_usage = CASE WHEN (cache_creation_tokens != ?4 OR ?12) THEN ?6 ELSE fast_usage END
         WHERE session_id = ?7 AND model IS ?8 AND cache_write_reported IS NULL
           AND output_tokens = ?9 AND cache_read_tokens = ?10
           AND (cache_creation_tokens = ?4 OR cache_creation_tokens = 0)
           AND (input_tokens = ?3 OR (?11 AND cache_creation_tokens = 0 AND input_tokens = ?3 + ?4))",
    )?;
    let first_ts = entry.first_timestamp.map(|dt| dt.timestamp_millis());
    let mut update = |model: Option<&str>,
                      usage: &TokenUsage,
                      fast: &TokenUsage,
                      cache_1h: u64,
                      fast_cache_1h: u64,
                      coverage: CacheWriteCoverage|
     -> Result<usize> {
        let coverage = coverage.for_usage(usage);
        let fast_json = encode_usage_modifiers_json(fast, cache_1h, fast_cache_1h)?;
        Ok(stmt.execute(params![
            coverage.reported,
            coverage.unreported,
            usage.input_tokens as i64,
            usage.cache_creation_tokens as i64,
            usage.cost_with_usage_details(model, fast, cache_1h, fast_cache_1h, first_ts),
            fast_json,
            id,
            model,
            usage.output_tokens as i64,
            usage.cache_read_tokens as i64,
            matches!(provider, "codex" | "copilot"),
            cache_1h > 0,
        ])?)
    };
    let mut updated = 0;
    if entry.model_usage.is_empty() {
        updated += update(
            entry.model.as_deref(),
            &entry.usage,
            &TokenUsage::default(),
            0,
            0,
            entry.cache_write_coverage,
        )?;
    } else {
        for (model, stats) in &entry.model_usage {
            updated += update(
                (!model.is_empty()).then_some(model.as_str()),
                &stats.usage,
                &stats.fast_usage,
                stats.cache_creation_1h_tokens,
                stats.fast_cache_creation_1h_tokens,
                stats.cache_write_coverage,
            )?;
        }
    }
    Ok(updated > 0)
}

// --- Internal sync types ---

pub(super) fn claude_project_from_stored_path(
    projects_root: &Path,
    file_path: &str,
) -> Option<String> {
    let relative = Path::new(file_path).strip_prefix(projects_root).ok()?;
    let encoded = relative.components().next()?.as_os_str().to_str()?;
    let decoded = decode_project_name(encoded);
    let canonical = canonical_project_path(&decoded);
    Path::new(canonical).exists().then(|| canonical.to_string())
}

pub(super) fn id_filter(row_ids: &[i64], column: &str) -> String {
    let ids = row_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("{column} IN ({ids})")
}

/// Escape a user search string into a safe FTS5 MATCH expression.
/// Always wraps in double quotes when the query contains whitespace or FTS5
/// syntax characters (`:`, `/`, `-`, `*`, `+`, `^`, `(`, `)`, `"`, `.`) or
/// boolean keywords (`AND`, `OR`, `NOT`, `NEAR`) so queries like `src/main.rs`
/// or `foo-bar` never trigger FTS5 parse errors.
pub(super) fn fts_escape(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let escaped = trimmed.replace('"', "\"\"");
    let needs_quotes = trimmed.split_whitespace().count() > 1
        || trimmed.chars().any(|c| !c.is_alphanumeric() && c != '_')
        || matches!(
            trimmed.to_ascii_uppercase().as_str(),
            "AND" | "OR" | "NOT" | "NEAR"
        );
    if needs_quotes {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

/// Build an FTS5-style snippet (`[[match]]`, `...` ellipsis, ~`max_words` window)
/// directly in Rust from decompressed message content. Unicode-safe, honors
/// `case_sensitive`, and bounds giant whitespace-free tokens (base64/JSON).
pub(super) fn build_snippet(
    content: &str,
    query: &str,
    max_words: usize,
    case_sensitive: bool,
) -> String {
    const MAX_WORD_CHARS: usize = 120;
    let normalized = content.split_whitespace().collect::<Vec<_>>();
    if normalized.is_empty() {
        return String::new();
    }
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if case_sensitive {
                s.to_string()
            } else {
                s.to_lowercase()
            }
        })
        .collect();

    let word_matches = |w: &str| -> bool {
        if terms.is_empty() {
            return false;
        }
        if case_sensitive {
            terms.iter().any(|t| w.contains(t.as_str()))
        } else {
            let lw = w.to_lowercase();
            terms.iter().any(|t| lw.contains(t.as_str()))
        }
    };

    let first_hit = normalized.iter().position(|w| word_matches(w)).unwrap_or(0);

    let half = max_words / 2;
    let start = first_hit.saturating_sub(half);
    let end = (start + max_words).min(normalized.len());
    let start = end.saturating_sub(max_words);

    let mut parts = Vec::with_capacity(end - start);
    for word in &normalized[start..end] {
        let display: String = if word.chars().count() > MAX_WORD_CHARS {
            let mut s: String = word.chars().take(MAX_WORD_CHARS).collect();
            s.push('…');
            s
        } else {
            (*word).to_string()
        };
        if word_matches(word) {
            parts.push(format!("[[{display}]]"));
        } else {
            parts.push(display);
        }
    }
    let mut out = parts.join(" ");
    if start > 0 {
        out = format!("...{out}");
    }
    if end < normalized.len() {
        out.push_str("...");
    }
    out
}

pub(super) const MULTI_VALUE_SEPARATOR: &str = "\u{1f}";

pub(super) fn split_joined_values(raw: Option<&str>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    raw.unwrap_or("")
        .split(['\u{1f}', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| seen.insert((*s).to_string()))
        .map(str::to_string)
        .collect()
}

pub(super) fn join_strings(values: &std::collections::BTreeSet<String>) -> Option<String> {
    if values.is_empty() {
        None
    } else {
        Some(
            values
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(MULTI_VALUE_SEPARATOR),
        )
    }
}

pub(super) fn session_model_label(
    primary_model: Option<&str>,
    model_usage: &BTreeMap<String, ModelSessionStats>,
) -> Option<String> {
    let models = model_usage
        .keys()
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    match models.len() {
        0 => primary_model.map(ToOwned::to_owned),
        1 => Some(models[0].to_string()),
        _ => Some("mixed".to_string()),
    }
}

/// Sort `(key, (cost_usd, count))` entries by cost descending, count descending,
/// then key ascending.
pub(super) fn sort_ranked_by_cost(scores: HashMap<String, (f64, usize)>) -> Vec<String> {
    let mut pairs: Vec<(String, (f64, usize))> = scores.into_iter().collect();
    pairs.sort_by(|a, b| {
        b.1.0
            .partial_cmp(&a.1.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.1.cmp(&a.1.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    pairs.into_iter().map(|(k, _)| k).collect()
}

fn rank_concat_by_cost(raw: Option<&str>, map_key: impl Fn(&str) -> String) -> Vec<String> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let mut scores: HashMap<String, (f64, usize)> = HashMap::new();
    for entry in raw.split('\x1f') {
        if let Some((item, c_str)) = entry.split_once('\x1e') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = map_key(trimmed);
            if key.is_empty() {
                continue;
            }
            let cost: f64 = c_str.parse().unwrap_or(0.0);
            let slot = scores.entry(key).or_insert((0.0, 0));
            slot.0 += cost;
            slot.1 += 1;
        }
    }
    sort_ranked_by_cost(scores)
}

/// Rank distinct model families by total spend descending (with count tie-break)
/// from `GROUP_CONCAT(model || char(30) || cost_usd, char(31))`.
pub(super) fn model_families_by_cost(raw: Option<&str>) -> Vec<String> {
    rank_concat_by_cost(raw, |m| ModelPricing::name(Some(m)).to_string())
}

/// Rank distinct string items (e.g. providers) by total spend descending
/// (count tie-break) from `GROUP_CONCAT(item || char(30) || cost_usd, char(31))`.
pub(super) fn items_by_cost(raw: Option<&str>) -> Vec<String> {
    rank_concat_by_cost(raw, str::to_string)
}
