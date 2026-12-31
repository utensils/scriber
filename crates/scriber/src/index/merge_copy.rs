use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::helpers::{
    CORRUPT_EPOCH_DURATION_THRESHOLD_MS, compress_message, decompress_message, encode_msg_type,
};
use super::types::MergeReport;

pub(super) struct MergeTableFlags {
    pub(super) src_has_token_usage: bool,
    pub(super) src_has_cost_source: bool,
    pub(super) has_tool_calls: bool,
    pub(super) has_turn_durations: bool,
    pub(super) has_pr_links: bool,
    pub(super) has_file_mods: bool,
    pub(super) has_thinking: bool,
    pub(super) has_stop_reasons: bool,
    pub(super) has_attachments: bool,
    pub(super) has_perms: bool,
    pub(super) src_has_messages: bool,
    pub(super) src_has_legacy_fts: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn copy_session_derived(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    src_session_id: i64,
    dst_rowid: i64,
    provider: &str,
    src_tu_sql: &str,
    flags: &MergeTableFlags,
    legacy_src_to_dst: &mut HashMap<i64, i64>,
    report: &mut MergeReport,
) -> Result<()> {
    let MergeTableFlags {
        src_has_token_usage,
        src_has_cost_source,
        has_tool_calls,
        has_turn_durations,
        has_pr_links,
        has_file_mods,
        has_thinking,
        has_stop_reasons,
        has_attachments,
        has_perms,
        src_has_messages,
        src_has_legacy_fts,
    } = *flags;
    // Copy token_usage (preserving provider costs for legacy v5 `pi` sessions).
    if src_has_token_usage {
        let mut src_st = src.prepare_cached(src_tu_sql)?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO token_usage (
                session_id, model, assistant_message_count, input_tokens, output_tokens,
                cache_creation_tokens, cache_read_tokens, cost_usd,
                inference_geo, speed, service_tier, iterations, cost_source, fast_usage, cache_write_reported, cache_write_unreported
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            let cost_source: String = if !src_has_cost_source && provider == "pi" {
                "provider".to_string()
            } else {
                r.get::<_, String>(11)?
            };
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, Option<String>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, f64>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<f64>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, i64>(10)?,
                cost_source,
                r.get::<_, Option<String>>(12)?,
                r.get::<_, Option<i64>>(13)?,
                r.get::<_, Option<i64>>(14)?,
            ])?;
        }
    }

    if has_tool_calls {
        let mut src_st =
            src.prepare_cached("SELECT tool_name, count FROM tool_calls WHERE session_id = ?")?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO tool_calls (session_id, tool_name, count) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
            ])?;
        }
    }

    if has_turn_durations {
        let mut src_st = src.prepare_cached(
            "SELECT turn_number, duration_ms, timestamp FROM turn_durations WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO turn_durations (session_rowid, turn_number, duration_ms, timestamp) VALUES (?, ?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            let duration_ms: i64 = r.get(1)?;
            if provider == "cursor"
                && !(0..CORRUPT_EPOCH_DURATION_THRESHOLD_MS).contains(&duration_ms)
            {
                continue;
            }
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, i64>(0)?,
                duration_ms,
                r.get::<_, Option<String>>(2)?,
            ])?;
        }
    }

    if has_pr_links {
        let mut src_st = src.prepare_cached(
            "SELECT pr_number, pr_url, pr_repository, timestamp FROM pr_links WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp) VALUES (?, ?, ?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ])?;
        }
    }

    if has_file_mods {
        let mut src_st = src.prepare_cached(
            "SELECT file_path, is_snapshot_update FROM file_modifications WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO file_modifications (session_rowid, file_path, is_snapshot_update) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
            ])?;
        }
    }

    if has_thinking {
        let mut src_st = src.prepare_cached(
            "SELECT thinking_blocks, thinking_tokens FROM thinking_usage WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO thinking_usage (session_rowid, thinking_blocks, thinking_tokens) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
            ])?;
        }
    }

    if has_stop_reasons {
        let mut src_st = src.prepare_cached(
            "SELECT stop_reason, count FROM stop_reasons WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO stop_reasons (session_rowid, stop_reason, count) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
            ])?;
        }
    }

    if has_attachments {
        let mut src_st = src.prepare_cached(
            "SELECT filename, mime_type FROM attachments WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO attachments (session_rowid, filename, mime_type) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
            ])?;
        }
    }

    if has_perms {
        let mut src_st = src.prepare_cached(
            "SELECT mode, timestamp FROM permission_changes WHERE session_rowid = ?",
        )?;
        let mut dst_st = tx.prepare_cached(
            "INSERT INTO permission_changes (session_rowid, mode, timestamp) VALUES (?, ?, ?)",
        )?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            dst_st.execute(params![
                dst_rowid,
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
            ])?;
        }
    }

    // Copy messages + FTS5 postings (v9+ zstd or legacy v5-v8 plaintext).
    if src_has_messages {
        let mut src_st = src.prepare_cached(
            "SELECT message_type, timestamp, content_zstd FROM messages WHERE session_id = ? ORDER BY id ASC",
        )?;
        let mut ins_msg = tx.prepare_cached(
            "INSERT INTO messages (session_id, message_type, timestamp, content_zstd) VALUES (?, ?, ?, ?)",
        )?;
        let mut ins_fts =
            tx.prepare_cached("INSERT INTO messages_fts (rowid, content) VALUES (?, ?)")?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            let msg_type: i64 = r.get(0)?;
            let ts: Option<i64> = r.get(1)?;
            let blob: Vec<u8> = r.get(2)?;
            ins_msg.execute(params![dst_rowid, msg_type, ts, &blob])?;
            let msg_id = tx.last_insert_rowid();
            let text = decompress_message(&blob);
            ins_fts.execute(params![msg_id, text])?;
            report.messages_merged += 1;
        }
    } else if src_has_legacy_fts {
        legacy_src_to_dst.insert(src_session_id, dst_rowid);
    }

    Ok(())
}

pub(super) fn copy_legacy_fts_messages(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    legacy_src_to_dst: &HashMap<i64, i64>,
    report: &mut MergeReport,
) -> Result<()> {
    let mut src_st = src.prepare(
        "SELECT CAST(session_id AS INTEGER),
                message_type,
                CASE
                    WHEN typeof(timestamp) = 'integer' THEN timestamp
                    WHEN typeof(timestamp) = 'text' AND timestamp GLOB '[0-9]*' THEN CAST(timestamp AS INTEGER)
                    ELSE NULL
                END,
                content
         FROM messages_fts
         ORDER BY rowid ASC",
    )?;
    let mut ins_msg = tx.prepare_cached(
        "INSERT INTO messages (session_id, message_type, timestamp, content_zstd) VALUES (?, ?, ?, ?)",
    )?;
    let mut ins_fts =
        tx.prepare_cached("INSERT INTO messages_fts (rowid, content) VALUES (?, ?)")?;
    let mut rows = src_st.query([])?;
    while let Some(r) = rows.next()? {
        let Ok(src_sid) = r.get::<_, i64>(0) else {
            continue;
        };
        let Some(&dst_rowid) = legacy_src_to_dst.get(&src_sid) else {
            continue;
        };
        let role: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
        let ts: Option<i64> = r.get(2)?;
        let text: String = r.get::<_, Option<String>>(3)?.unwrap_or_default();
        let blob = compress_message(&text)?;
        ins_msg.execute(params![dst_rowid, encode_msg_type(&role), ts, &blob])?;
        let msg_id = tx.last_insert_rowid();
        ins_fts.execute(params![msg_id, text])?;
        report.messages_merged += 1;
    }
    Ok(())
}

pub(super) fn reprice_merged_sessions(
    tx: &rusqlite::Transaction<'_>,
    merged_dst_rowids: &[i64],
) -> Result<()> {
    let mut sel = tx.prepare_cached(
        "SELECT rowid, model, input_tokens, output_tokens,
                cache_creation_tokens, cache_read_tokens, cost_usd, fast_usage
         FROM token_usage
         WHERE session_id = ? AND cost_source = 'computed'",
    )?;
    let mut upd = tx.prepare_cached("UPDATE token_usage SET cost_usd = ? WHERE rowid = ?")?;
    type RepriceRow = (i64, Option<String>, i64, i64, i64, i64, f64, Option<String>);
    for dst_id in merged_dst_rowids {
        let to_reprice: Vec<RepriceRow> = sel
            .query_map(params![dst_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (rowid, model, input, output, cache_w, cache_r, old_cost, fast_json) in to_reprice {
            let usage = crate::types::TokenUsage {
                input_tokens: input as u64,
                output_tokens: output as u64,
                cache_creation_tokens: cache_w as u64,
                cache_read_tokens: cache_r as u64,
            };
            let fast = match fast_json.as_deref() {
                Some(s)
                    if !s.is_empty()
                        && s != "{\"input_tokens\":0,\"output_tokens\":0,\"cache_creation_tokens\":0,\"cache_read_tokens\":0}" =>
                {
                    serde_json::from_str::<crate::types::TokenUsage>(s).unwrap_or_default()
                }
                _ => crate::types::TokenUsage::default(),
            };
            let cost = usage.cost_with_fast_usage(model.as_deref(), &fast);
            if !old_cost.is_finite() || (cost - old_cost).abs() > 1e-12 {
                upd.execute(params![cost, rowid])?;
            }
        }
    }
    Ok(())
}
