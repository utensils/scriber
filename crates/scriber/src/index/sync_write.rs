use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::params;

use super::helpers::{
    CLAUDE_PROJECT_PATH_REVISION, CLAUDE_USAGE_REVISION, CODEX_TOKEN_USAGE_REVISION,
    CORRUPT_EPOCH_DURATION_THRESHOLD_MS, CURSOR_TURN_DURATION_REVISION, PROVIDER_COST_REVISION,
    PROVIDER_TELEMETRY_REVISION, claude_project_from_stored_path, encode_usage_modifiers_json,
    inherit_codex_exec_wrapper_models_tx, join_strings, now_unix_secs, reconcile_codex_copies,
};
use super::types::KnownFile;
use crate::providers::{Provider, ProviderRecord};

pub(super) struct RederiveState {
    pub(super) codex_rev_key: String,
    pub(super) claude_rev_key: String,
    pub(super) claude_usage_rev_key: String,
    pub(super) cursor_rev_key: String,
    pub(super) provider_cost_rev_key: String,
    pub(super) telemetry_rev_key: String,
    pub(super) rederive_claude_project_paths: bool,
    pub(super) rederive_cursor_turn_durations: bool,
    pub(super) rederive_provider_cost: bool,
    pub(super) rederive_any: bool,
}

pub(super) fn soft_delete_missing_sessions(
    tx: &rusqlite::Transaction<'_>,
    root_dir: &Path,
    known: &HashMap<String, KnownFile>,
    seen: &HashSet<String>,
    rederive_claude_paths: bool,
    now_secs: i64,
) -> Result<()> {
    let mut upd_proj = tx.prepare_cached("UPDATE sessions SET project_name = ? WHERE id = ?")?;
    let mut upd_soft = tx.prepare_cached(
        "UPDATE sessions SET present_on_disk = 0, archived_at = COALESCE(archived_at, ?) WHERE id = ?",
    )?;
    for (path, k) in known {
        if rederive_claude_paths
            && !seen.contains(path)
            && let Some(project) = claude_project_from_stored_path(root_dir, path)
        {
            upd_proj.execute(params![project, k.id])?;
        }
        if !seen.contains(path) && k.present == 1 {
            upd_soft.execute(params![now_secs, k.id])?;
        }
    }
    Ok(())
}

pub(super) fn stamp_provider_sync_meta(
    tx: &rusqlite::Transaction<'_>,
    provider: &Provider,
    host: &str,
    rederive: &RederiveState,
) -> Result<()> {
    let provider_id = provider.id();
    if provider_id == "codex" {
        reconcile_codex_copies(tx)?;
        inherit_codex_exec_wrapper_models_tx(tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.codex_rev_key,
                CODEX_TOKEN_USAGE_REVISION.to_string()
            ],
        )?;
    } else if provider_id == "claude" {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.claude_rev_key,
                CLAUDE_PROJECT_PATH_REVISION.to_string()
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.claude_usage_rev_key,
                CLAUDE_USAGE_REVISION.to_string()
            ],
        )?;
    } else if provider_id == "cursor" {
        if rederive.rederive_cursor_turn_durations {
            tx.execute(
                "DELETE FROM turn_durations
                 WHERE (duration_ms >= ? OR duration_ms < 0)
                   AND session_rowid IN (
                       SELECT id FROM sessions WHERE provider = 'cursor' AND host = ?
                   )",
                params![CORRUPT_EPOCH_DURATION_THRESHOLD_MS, host],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.cursor_rev_key,
                CURSOR_TURN_DURATION_REVISION.to_string()
            ],
        )?;
    } else if matches!(provider_id, "opencode" | "kilo" | "continue") {
        if rederive.rederive_provider_cost && matches!(provider_id, "opencode" | "kilo") {
            repair_retained_opencode_zero_costs(tx, provider_id, host)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.provider_cost_rev_key,
                PROVIDER_COST_REVISION.to_string()
            ],
        )?;
    }

    if provider_id != "claude" {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                rederive.telemetry_rev_key,
                PROVIDER_TELEMETRY_REVISION.to_string()
            ],
        )?;
    }

    if host.is_empty() {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                format!("last_sync:{provider_id}"),
                now_unix_secs().to_string()
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                format!("sessions_root:{provider_id}"),
                provider.source_stamp()
            ],
        )?;
    } else {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                format!("last_sync_host:{host}:{provider_id}"),
                now_unix_secs().to_string()
            ],
        )?;
    }
    Ok(())
}

struct RetainedZeroCostRow {
    rowid: i64,
    model: Option<String>,
    inp: i64,
    out: i64,
    cw: i64,
    cr: i64,
    first_ts: Option<i64>,
}

/// Upgrade retained (off-disk) OpenCode and OpenCode-format Kilo DB
/// (`*.db/<id>`) `token_usage` rows that were stored as
/// `cost_source = 'provider', cost_usd = 0.0` on known priced cloud models
/// (excluding Copilot, Copilot Enterprise, custom self-hosted prefixes, and
/// Cline-style VS Code Kilo extension tasks) to computed rate-card costs so
/// historical retained totals match live reparsed sessions.
fn repair_retained_opencode_zero_costs(
    tx: &rusqlite::Transaction<'_>,
    provider_id: &str,
    host: &str,
) -> Result<()> {
    let rows: Vec<RetainedZeroCostRow> = {
        let mut stmt = tx.prepare(
            "SELECT tu.rowid, tu.model, tu.input_tokens, tu.output_tokens,
                    tu.cache_creation_tokens, tu.cache_read_tokens, s.first_timestamp
             FROM token_usage tu
             JOIN sessions s ON s.id = tu.session_id
             WHERE s.provider = ?1
               AND s.host = ?2
               AND s.present_on_disk = 0
               AND (s.provider = 'opencode' OR s.file_path LIKE '%.db/%')
               AND tu.model IS NOT NULL
               AND tu.model <> ''
               AND tu.cost_source = 'provider'
               AND tu.cost_usd = 0.0
               AND (tu.input_tokens + tu.output_tokens + tu.cache_creation_tokens + tu.cache_read_tokens) > 0",
        )?;
        stmt.query_map(params![provider_id, host], |r| {
            Ok(RetainedZeroCostRow {
                rowid: r.get(0)?,
                model: r.get(1)?,
                inp: r.get(2)?,
                out: r.get(3)?,
                cw: r.get(4)?,
                cr: r.get(5)?,
                first_ts: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let _ = apply_retained_opencode_zero_cost_repairs(tx, rows)?;
    Ok(())
}

/// Global variant of `repair_retained_opencode_zero_costs` across all hosts
/// and both `opencode` / OpenCode-format `kilo` sessions. Invoked once on index
/// open (via `RETAINED_PROVIDER_COST_REVISION`) so retained sessions on machines
/// without an active OpenCode directory receive accurate costs (both promoting
/// eligible `$0 provider` cloud rows and reverting ineligible `computed` rows
/// such as legacy costless `github-copilot/*` entries).
pub(super) fn repair_retained_opencode_zero_costs_all_hosts(
    tx: &rusqlite::Transaction<'_>,
) -> Result<usize> {
    let rows: Vec<RetainedZeroCostRow> = {
        let mut stmt = tx.prepare(
            "SELECT tu.rowid, tu.model, tu.input_tokens, tu.output_tokens,
                    tu.cache_creation_tokens, tu.cache_read_tokens, s.first_timestamp
             FROM token_usage tu
             JOIN sessions s ON s.id = tu.session_id
             WHERE s.provider IN ('opencode', 'kilo')
               AND (s.present_on_disk = 0 OR s.host <> '')
               AND (s.provider = 'opencode' OR s.file_path LIKE '%.db/%')
               AND tu.model IS NOT NULL
               AND tu.model <> ''
               AND tu.cost_source = 'provider'
               AND tu.cost_usd = 0.0
               AND (tu.input_tokens + tu.output_tokens + tu.cache_creation_tokens + tu.cache_read_tokens) > 0",
        )?;
        stmt.query_map([], |r| {
            Ok(RetainedZeroCostRow {
                rowid: r.get(0)?,
                model: r.get(1)?,
                inp: r.get(2)?,
                out: r.get(3)?,
                cw: r.get(4)?,
                cr: r.get(5)?,
                first_ts: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut changed = apply_retained_opencode_zero_cost_repairs(tx, rows)?;
    changed += revert_ineligible_opencode_computed_rows(
        tx,
        Some("(s.present_on_disk = 0 OR s.host <> '')"),
    )?;
    Ok(changed)
}

/// Reconcile OpenCode and OpenCode-format Kilo DB `token_usage` rows for a
/// specific set of merged session rowids (regardless of `host` or
/// `present_on_disk`):
/// 1. Revert `cost_source = 'computed'` rows whose model is NOT eligible for
///    zero-cost fallback under the destination machine's active overrides back
///    to `cost_usd = 0.0, cost_source = 'provider'` (preventing override-promoted
///    Copilot/self-hosted rows from picking up built-in rates on merge).
/// 2. Promote `cost_source = 'provider', cost_usd = 0.0` rows whose model IS
///    eligible under the destination machine's active rate card / overrides.
pub(super) fn reconcile_opencode_costs_for_sessions(
    tx: &rusqlite::Transaction<'_>,
    session_ids: &[i64],
) -> Result<usize> {
    if session_ids.is_empty() {
        return Ok(0);
    }
    let filter = super::helpers::id_filter(session_ids, "s.id");
    let mut changed = revert_ineligible_opencode_computed_rows(tx, Some(&filter))?;
    let rows = select_zero_cost_opencode_rows(tx, Some(&filter))?;
    changed += apply_retained_opencode_zero_cost_repairs(tx, rows)?;
    Ok(changed)
}

/// Re-evaluate ALL OpenCode and OpenCode-format Kilo DB `token_usage` rows
/// when `pricing_overrides` changes:
/// 1. Promote `cost_source = 'provider', cost_usd = 0.0` rows (including live
///    local rows) to `'computed'` when an active override now prices them.
/// 2. Revert `cost_source = 'computed'` rows back to `cost_usd = 0.0,
///    cost_source = 'provider'` when an override was removed and
///    `opencode_should_fallback_zero_cost` is now `false` (e.g. `github-copilot/*`
///    or `homelab/*`), so removing an override never leaves permanent built-in
///    charges behind.
pub(super) fn repair_opencode_zero_costs_for_overrides(
    tx: &rusqlite::Transaction<'_>,
) -> Result<usize> {
    let rows = select_zero_cost_opencode_rows(tx, None)?;
    let mut changed = apply_retained_opencode_zero_cost_repairs(tx, rows)?;
    changed += revert_ineligible_opencode_computed_rows(tx, None)?;
    Ok(changed)
}

fn select_zero_cost_opencode_rows(
    tx: &rusqlite::Transaction<'_>,
    extra_filter: Option<&str>,
) -> Result<Vec<RetainedZeroCostRow>> {
    let extra = extra_filter
        .map(|f| format!(" AND {f}"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT tu.rowid, tu.model, tu.input_tokens, tu.output_tokens,
                tu.cache_creation_tokens, tu.cache_read_tokens, s.first_timestamp
         FROM token_usage tu
         JOIN sessions s ON s.id = tu.session_id
         WHERE s.provider IN ('opencode', 'kilo')
           AND (s.provider = 'opencode' OR s.file_path LIKE '%.db/%')
           AND tu.model IS NOT NULL
           AND tu.model <> ''
           AND tu.cost_source = 'provider'
           AND tu.cost_usd = 0.0
           AND (tu.input_tokens + tu.output_tokens + tu.cache_creation_tokens + tu.cache_read_tokens) > 0{extra}"
    );
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(RetainedZeroCostRow {
                rowid: r.get(0)?,
                model: r.get(1)?,
                inp: r.get(2)?,
                out: r.get(3)?,
                cw: r.get(4)?,
                cr: r.get(5)?,
                first_ts: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn revert_ineligible_opencode_computed_rows(
    tx: &rusqlite::Transaction<'_>,
    extra_filter: Option<&str>,
) -> Result<usize> {
    let extra = extra_filter
        .map(|f| format!(" AND {f}"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT tu.rowid, tu.model, s.first_timestamp
         FROM token_usage tu
         JOIN sessions s ON s.id = tu.session_id
         WHERE s.provider IN ('opencode', 'kilo')
           AND (s.provider = 'opencode' OR s.file_path LIKE '%.db/%')
           AND tu.model IS NOT NULL
           AND tu.model <> ''
           AND tu.cost_source = 'computed'{extra}"
    );
    let computed_rows: Vec<(i64, String, Option<i64>)> = {
        let mut stmt = tx.prepare(&sql)?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if computed_rows.is_empty() {
        return Ok(0);
    }
    let mut changed = 0usize;
    let mut revert = tx.prepare_cached(
        "UPDATE token_usage SET cost_usd = 0.0, cost_source = 'provider' WHERE rowid = ?1",
    )?;
    for (rowid, model, _first_ts) in computed_rows {
        if crate::providers::opencode::opencode_is_ineligible_namespace(&model) {
            revert.execute(params![rowid])?;
            changed += 1;
        }
    }
    Ok(changed)
}

fn apply_retained_opencode_zero_cost_repairs(
    tx: &rusqlite::Transaction<'_>,
    rows: Vec<RetainedZeroCostRow>,
) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut upd = tx.prepare_cached(
        "UPDATE token_usage SET cost_usd = ?1, cost_source = 'computed' WHERE rowid = ?2",
    )?;
    let mut repaired = 0usize;
    for row in rows {
        let Some(model) = row.model.as_deref().filter(|m| !m.trim().is_empty()) else {
            continue;
        };
        if !crate::providers::opencode::opencode_should_fallback_zero_cost(model, row.first_ts) {
            continue;
        }
        let usage = crate::types::TokenUsage {
            input_tokens: row.inp.max(0) as u64,
            output_tokens: row.out.max(0) as u64,
            cache_creation_tokens: row.cw.max(0) as u64,
            cache_read_tokens: row.cr.max(0) as u64,
        };
        let cost = usage.cost_for_model_at(Some(model), row.first_ts);
        if cost > 0.0 {
            upd.execute(params![cost, row.rowid])?;
            repaired += 1;
        }
    }
    Ok(repaired)
}

/// Write all derived child rows (`token_usage`, `tool_calls`, `stop_reasons`,
/// `file_modifications`, `pr_links`, `thinking_blocks`, `turn_durations`, and
/// compressed `messages` + FTS5) for a single indexed session row.
pub(super) fn write_session_derived(
    tx: &rusqlite::Transaction<'_>,
    row_id: i64,
    entry: &ProviderRecord,
    precompressed_msgs: Vec<(i64, Option<i64>, String, Vec<u8>)>,
) -> Result<()> {
    write_token_usage(tx, row_id, entry)?;
    write_analytics_rows(tx, row_id, entry)?;
    write_messages(tx, row_id, precompressed_msgs)?;
    Ok(())
}

fn write_token_usage(
    tx: &rusqlite::Transaction<'_>,
    row_id: i64,
    entry: &ProviderRecord,
) -> Result<()> {
    let first_ts = entry.first_timestamp.map(|dt| dt.timestamp_millis());
    if entry.model_usage.is_empty()
        && (entry.usage.total_tokens() > 0
            || entry.cache_write_coverage.reported > 0
            || entry.embedded_cost.is_some())
    {
        let coverage = entry.cache_write_coverage.for_usage(&entry.usage);
        let (cost, cost_source) = match entry.embedded_cost {
            Some(c) => (c, "provider"),
            None => (
                entry
                    .usage
                    .cost_for_model_at(entry.model.as_deref(), first_ts),
                "computed",
            ),
        };
        let mut stmt = tx.prepare_cached(
            r#"INSERT INTO token_usage
           (session_id, model, assistant_message_count, input_tokens, output_tokens,
            cache_creation_tokens, cache_read_tokens, cost_usd,
            inference_geo, speed, service_tier, iterations, cost_source, cache_write_reported, cache_write_unreported)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )?;
        stmt.execute(params![
            row_id,
            entry.model,
            0i64,
            entry.usage.input_tokens as i64,
            entry.usage.output_tokens as i64,
            entry.usage.cache_creation_tokens as i64,
            entry.usage.cache_read_tokens as i64,
            cost,
            entry.inference_geo,
            entry.speed,
            entry.service_tier,
            entry.iterations as i64,
            cost_source,
            coverage.reported,
            coverage.unreported,
        ])?;
    } else if !entry.model_usage.is_empty() {
        let session_total_tokens: u64 = entry.usage.total_tokens()
            + entry
                .model_usage
                .values()
                .map(|u| u.usage.total_tokens())
                .sum::<u64>();
        let mut stmt = tx.prepare_cached(
            r#"INSERT INTO token_usage
           (session_id, model, assistant_message_count, input_tokens, output_tokens,
            cache_creation_tokens, cache_read_tokens, cost_usd,
            inference_geo, speed, service_tier, iterations, cost_source, fast_usage, cache_write_reported, cache_write_unreported)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )?;
        let mut models_sorted: Vec<(&String, &crate::parser::ModelSessionStats)> =
            entry.model_usage.iter().collect();
        models_sorted.sort_by(|a, b| a.0.cmp(b.0));
        for (model, usage) in models_sorted {
            let coverage = usage.cache_write_coverage.for_usage(&usage.usage);
            if usage.usage.total_tokens() == 0
                && usage.embedded_cost.is_none()
                && (session_total_tokens > 0 || model.is_empty())
            {
                continue;
            }
            let model_opt = if model.is_empty() {
                None
            } else {
                Some(model.as_str())
            };
            let (cost, cost_source) = match usage.embedded_cost {
                Some(c) => (c, "provider"),
                None => (usage.cost_usd(model_opt, first_ts), "computed"),
            };
            let fast_json = encode_usage_modifiers_json(
                &usage.fast_usage,
                usage.cache_creation_1h_tokens,
                usage.fast_cache_creation_1h_tokens,
            )?;
            stmt.execute(params![
                row_id,
                model_opt,
                usage.assistant_message_count as i64,
                usage.usage.input_tokens as i64,
                usage.usage.output_tokens as i64,
                usage.usage.cache_creation_tokens as i64,
                usage.usage.cache_read_tokens as i64,
                cost,
                join_strings(&usage.inference_geos),
                usage.avg_speed(),
                join_strings(&usage.service_tiers),
                usage.iterations as i64,
                cost_source,
                fast_json,
                coverage.reported,
                coverage.unreported,
            ])?;
        }
    }
    Ok(())
}

fn write_analytics_rows(
    tx: &rusqlite::Transaction<'_>,
    row_id: i64,
    entry: &ProviderRecord,
) -> Result<()> {
    if !entry.tool_names.is_empty() {
        let mut tool_counts: HashMap<&str, i64> = HashMap::new();
        for name in &entry.tool_names {
            *tool_counts.entry(name.as_str()).or_insert(0) += 1;
        }
        let mut stmt = tx.prepare_cached(
            "INSERT INTO tool_calls (session_id, tool_name, count) VALUES (?, ?, ?)",
        )?;
        for (tool_name, count) in tool_counts {
            stmt.execute(params![row_id, tool_name, count])?;
        }
    }

    if !entry.turn_durations.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?, ?, ?, ?)",
        )?;
        for (i, (dur, ts)) in entry.turn_durations.iter().enumerate() {
            stmt.execute(params![row_id, (i + 1) as i64, *dur as i64, ts])?;
        }
    }

    if !entry.pr_links.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp) VALUES (?, ?, ?, ?, ?)",
        )?;
        for (pr_num, url, repo, ts) in &entry.pr_links {
            stmt.execute(params![row_id, pr_num, url, repo, ts])?;
        }
    }

    if !entry.file_paths_modified.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO file_modifications (session_rowid, file_path, is_snapshot_update) VALUES (?, ?, 1)",
        )?;
        for fp in &entry.file_paths_modified {
            stmt.execute(params![row_id, fp])?;
        }
    }

    if entry.thinking_block_count > 0 || entry.thinking_tokens.is_some() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO thinking_usage (session_rowid, thinking_blocks, thinking_tokens) VALUES (?, ?, ?)",
        )?;
        stmt.execute(params![
            row_id,
            entry.thinking_block_count as i64,
            entry.thinking_tokens.map(|t| t as i64),
        ])?;
    }

    if !entry.stop_reason_counts.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO stop_reasons (session_rowid, stop_reason, count) VALUES (?, ?, ?)",
        )?;
        for (reason, count) in &entry.stop_reason_counts {
            stmt.execute(params![row_id, reason, *count as i64])?;
        }
    }

    if !entry.attachments.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO attachments (session_rowid, filename, mime_type) VALUES (?, ?, ?)",
        )?;
        for (filename, mime) in &entry.attachments {
            stmt.execute(params![row_id, filename, mime])?;
        }
    }

    if !entry.permission_modes.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO permission_changes (session_rowid, mode, timestamp) VALUES (?, ?, ?)",
        )?;
        for (mode, ts) in &entry.permission_modes {
            stmt.execute(params![row_id, mode, ts])?;
        }
    }

    Ok(())
}

fn write_messages(
    tx: &rusqlite::Transaction<'_>,
    row_id: i64,
    precompressed_msgs: Vec<(i64, Option<i64>, String, Vec<u8>)>,
) -> Result<()> {
    if precompressed_msgs.is_empty() {
        return Ok(());
    }
    let mut ins_msg = tx.prepare_cached(
        "INSERT INTO messages (session_id, message_type, timestamp, content_zstd)
         VALUES (?, ?, ?, ?)",
    )?;
    let mut ins_fts =
        tx.prepare_cached("INSERT INTO messages_fts (rowid, content) VALUES (?, ?)")?;
    for (msg_type, ts, content, blob) in precompressed_msgs {
        ins_msg.execute(params![row_id, msg_type, ts, blob])?;
        let msg_id = tx.last_insert_rowid();
        ins_fts.execute(params![msg_id, content])?;
    }
    Ok(())
}
