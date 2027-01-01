use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::helpers::{
    CORRUPT_EPOCH_DURATION_THRESHOLD_MS, compress_message, decompress_message, encode_msg_type,
};
use super::types::MergeReport;

pub(super) struct SrcSession {
    pub(super) id: i64,
    pub(super) project_name: String,
    pub(super) base_project_name: Option<String>,
    pub(super) file_path: String,
    pub(super) file_size: i64,
    pub(super) file_mtime: i64,
    pub(super) session_id: Option<String>,
    pub(super) parent_session_id: Option<String>,
    pub(super) first_timestamp: Option<i64>,
    pub(super) last_timestamp: Option<i64>,
    pub(super) duration_ms: i64,
    pub(super) message_count: i64,
    pub(super) model: Option<String>,
    pub(super) indexed_at: i64,
    pub(super) provider: String,
    pub(super) archived_at: Option<i64>,
    pub(super) last_seen: Option<i64>,
    pub(super) extras: Option<String>,
    pub(super) source_key: Option<String>,
    pub(super) raw_cwd: Option<String>,
    pub(super) worktree_name: Option<String>,
    pub(super) repo_remote: Option<String>,
    pub(super) host: String,
    pub(super) present_on_disk: bool,
}

pub(super) struct MergeSourceMeta {
    pub(super) src_tag: String,
    pub(super) default_src_local_host: String,
    pub(super) src_select: String,
    pub(super) src_tu_sql: String,
    pub(super) src_has_remote: bool,
    pub(super) flags: MergeTableFlags,
}

pub(super) fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
        params![table],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(cols)
}

pub(super) fn inspect_merge_source(
    src: &Connection,
    source_db: &Path,
    local_host: &str,
    normalized_override: Option<&str>,
) -> Result<MergeSourceMeta> {
    let src_sess_cols = table_columns(src, "sessions")?;
    let src_tu_cols = table_columns(src, "token_usage")?;
    let src_fts_sql: Option<String> = src
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
            [],
            |r| r.get(0),
        )
        .ok();
    let src_has_legacy_fts = src_fts_sql
        .as_deref()
        .is_some_and(|sql| sql.contains("session_id"));
    let src_has_messages = !src_has_legacy_fts && table_exists(src, "messages");
    let col_or_null = |name: &'static str| -> &'static str {
        if src_sess_cols.contains(name) {
            name
        } else {
            "NULL"
        }
    };
    let provider_expr = if src_sess_cols.contains("provider") {
        "provider"
    } else {
        "'claude'"
    };
    let host_expr = if src_sess_cols.contains("host") {
        "COALESCE(host, '')"
    } else {
        "''"
    };
    let superseded_where = if src_sess_cols.contains("superseded_by") {
        "WHERE superseded_by IS NULL"
    } else {
        ""
    };
    let present_expr = if src_sess_cols.contains("present_on_disk") {
        "COALESCE(present_on_disk, 1)"
    } else {
        "1"
    };
    let src_tag = source_db
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("merged")
        .to_string();
    let src_meta_local_host: Option<String> = src
        .query_row("SELECT value FROM meta WHERE key = 'local_host'", [], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .and_then(|s| crate::normalize_host_name(&s).ok());
    let default_src_local_host = if let Some(ov) = normalized_override {
        ov.to_string()
    } else if let Some(ref lh) = src_meta_local_host {
        if lh == local_host {
            String::new()
        } else {
            lh.clone()
        }
    } else {
        crate::normalize_host_name(&src_tag).unwrap_or_else(|_| "merged".to_string())
    };
    let src_select = format!(
        "SELECT id, project_name, file_path, file_size, file_mtime,
                session_id, {}, first_timestamp, last_timestamp,
                duration_ms, message_count, model, indexed_at,
                {provider_expr}, {}, {}, {}, {}, {}, {}, {host_expr}, {present_expr}, {}
         FROM sessions {superseded_where}
         ORDER BY id ASC",
        col_or_null("parent_session_id"),
        col_or_null("archived_at"),
        col_or_null("last_seen"),
        col_or_null("extras"),
        col_or_null("source_key"),
        col_or_null("raw_cwd"),
        col_or_null("worktree_name"),
        col_or_null("base_project_name"),
    );
    let src_has_cost_source = src_tu_cols.contains("cost_source");
    let tu_cost_source_expr = if src_has_cost_source {
        "cost_source"
    } else {
        "'computed'"
    };
    let tu_fast_expr = if src_tu_cols.contains("fast_usage") {
        "fast_usage"
    } else {
        "NULL"
    };
    let coverage_expr = if src_tu_cols.contains("cache_write_reported")
        && src_tu_cols.contains("cache_write_unreported")
    {
        "cache_write_reported, cache_write_unreported"
    } else {
        "NULL, NULL"
    };
    let src_tu_sql = format!(
        "SELECT model, assistant_message_count, input_tokens, output_tokens,
                cache_creation_tokens, cache_read_tokens, cost_usd,
                inference_geo, speed, service_tier, iterations,
                {tu_cost_source_expr}, {tu_fast_expr}, {coverage_expr}
         FROM token_usage WHERE session_id = ?"
    );
    let flags = MergeTableFlags {
        src_has_token_usage: table_exists(src, "token_usage"),
        src_has_cost_source,
        has_tool_calls: table_exists(src, "tool_calls"),
        has_turn_durations: table_exists(src, "turn_durations"),
        has_pr_links: table_exists(src, "pr_links"),
        has_file_mods: table_exists(src, "file_modifications"),
        has_thinking: table_exists(src, "thinking_usage"),
        has_stop_reasons: table_exists(src, "stop_reasons"),
        has_attachments: table_exists(src, "attachments"),
        has_perms: table_exists(src, "permission_changes"),
        src_has_messages,
        src_has_legacy_fts,
    };
    Ok(MergeSourceMeta {
        src_tag,
        default_src_local_host,
        src_select,
        src_tu_sql,
        src_has_remote: src_sess_cols.contains("repo_remote"),
        flags,
    })
}

pub(super) fn load_source_sessions(
    src: &Connection,
    meta: &MergeSourceMeta,
) -> Result<(Vec<SrcSession>, HashMap<i64, i64>)> {
    let src_remotes: HashMap<i64, Option<String>> = if meta.src_has_remote {
        let mut st = src.prepare("SELECT id, repo_remote FROM sessions")?;
        let mapped = st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        mapped.collect::<rusqlite::Result<HashMap<_, _>>>()?
    } else {
        HashMap::new()
    };

    let src_token_totals: HashMap<i64, i64> = if meta.flags.src_has_token_usage {
        let mut st = src.prepare(
            "SELECT session_id, COALESCE(SUM(input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens), 0)
             FROM token_usage GROUP BY session_id",
        )?;
        let mapped = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        mapped.collect::<rusqlite::Result<HashMap<_, _>>>()?
    } else {
        HashMap::new()
    };

    let mut st = src.prepare(&meta.src_select)?;
    let src_sessions = st
        .query_map([], |r| {
            let id: i64 = r.get(0)?;
            Ok(SrcSession {
                id,
                project_name: r.get(1)?,
                file_path: r.get(2)?,
                file_size: r.get(3)?,
                file_mtime: r.get(4)?,
                session_id: r.get(5)?,
                parent_session_id: r.get(6)?,
                first_timestamp: r.get(7)?,
                last_timestamp: r.get(8)?,
                duration_ms: r.get(9)?,
                message_count: r.get(10)?,
                model: r.get(11)?,
                indexed_at: r.get(12)?,
                provider: r.get(13)?,
                archived_at: r.get(14)?,
                last_seen: r.get(15)?,
                extras: r.get(16)?,
                source_key: r.get(17)?,
                raw_cwd: r.get(18)?,
                worktree_name: r.get(19)?,
                repo_remote: src_remotes.get(&id).cloned().flatten(),
                host: r.get::<_, String>(20)?,
                present_on_disk: r.get::<_, i64>(21)? != 0,
                base_project_name: r.get(22)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok((src_sessions, src_token_totals))
}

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

pub(super) struct CopySessionCtx<'a, 'tx> {
    pub(super) src: &'a Connection,
    pub(super) tx: &'a rusqlite::Transaction<'tx>,
    pub(super) src_tu_sql: &'a str,
    pub(super) flags: &'a MergeTableFlags,
}

pub(super) fn copy_session_derived(
    ctx: &CopySessionCtx<'_, '_>,
    src_session_id: i64,
    dst_rowid: i64,
    provider: &str,
    legacy_src_to_dst: &mut HashMap<i64, i64>,
    report: &mut MergeReport,
) -> Result<()> {
    copy_token_usage(ctx, src_session_id, dst_rowid, provider)?;
    copy_core_analytics(ctx, src_session_id, dst_rowid, provider)?;
    copy_extra_analytics(ctx, src_session_id, dst_rowid)?;
    copy_session_messages(ctx, src_session_id, dst_rowid, legacy_src_to_dst, report)?;
    Ok(())
}

fn copy_token_usage(
    ctx: &CopySessionCtx<'_, '_>,
    src_session_id: i64,
    dst_rowid: i64,
    provider: &str,
) -> Result<()> {
    // Copy token_usage (preserving provider costs for legacy v5 `pi` sessions).
    if !ctx.flags.src_has_token_usage {
        return Ok(());
    }
    let mut src_st = ctx.src.prepare_cached(ctx.src_tu_sql)?;
    let mut dst_st = ctx.tx.prepare_cached(
        "INSERT INTO token_usage (
            session_id, model, assistant_message_count, input_tokens, output_tokens,
            cache_creation_tokens, cache_read_tokens, cost_usd,
            inference_geo, speed, service_tier, iterations, cost_source, fast_usage, cache_write_reported, cache_write_unreported
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    let mut rows = src_st.query(params![src_session_id])?;
    while let Some(r) = rows.next()? {
        let cost_source: String = if !ctx.flags.src_has_cost_source && provider == "pi" {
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
    Ok(())
}

fn copy_core_analytics(
    ctx: &CopySessionCtx<'_, '_>,
    src_session_id: i64,
    dst_rowid: i64,
    provider: &str,
) -> Result<()> {
    let flags = ctx.flags;
    if flags.has_tool_calls {
        let mut src_st = ctx
            .src
            .prepare_cached("SELECT tool_name, count FROM tool_calls WHERE session_id = ?")?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_turn_durations {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT turn_number, duration_ms, timestamp FROM turn_durations WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_pr_links {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT pr_number, pr_url, pr_repository, timestamp FROM pr_links WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_file_mods {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT file_path, is_snapshot_update FROM file_modifications WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    Ok(())
}

fn copy_extra_analytics(
    ctx: &CopySessionCtx<'_, '_>,
    src_session_id: i64,
    dst_rowid: i64,
) -> Result<()> {
    let flags = ctx.flags;
    if flags.has_thinking {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT thinking_blocks, thinking_tokens FROM thinking_usage WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_stop_reasons {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT stop_reason, count FROM stop_reasons WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_attachments {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT filename, mime_type FROM attachments WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    if flags.has_perms {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT mode, timestamp FROM permission_changes WHERE session_rowid = ?",
        )?;
        let mut dst_st = ctx.tx.prepare_cached(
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

    Ok(())
}

fn copy_session_messages(
    ctx: &CopySessionCtx<'_, '_>,
    src_session_id: i64,
    dst_rowid: i64,
    legacy_src_to_dst: &mut HashMap<i64, i64>,
    report: &mut MergeReport,
) -> Result<()> {
    // Copy messages + FTS5 postings (v9+ zstd or legacy v5-v8 plaintext).
    if ctx.flags.src_has_messages {
        let mut src_st = ctx.src.prepare_cached(
            "SELECT message_type, timestamp, content_zstd FROM messages WHERE session_id = ? ORDER BY id ASC",
        )?;
        let mut ins_msg = ctx.tx.prepare_cached(
            "INSERT INTO messages (session_id, message_type, timestamp, content_zstd) VALUES (?, ?, ?, ?)",
        )?;
        let mut ins_fts = ctx
            .tx
            .prepare_cached("INSERT INTO messages_fts (rowid, content) VALUES (?, ?)")?;
        let mut rows = src_st.query(params![src_session_id])?;
        while let Some(r) = rows.next()? {
            let msg_type: i64 = r.get(0)?;
            let ts: Option<i64> = r.get(1)?;
            let blob: Vec<u8> = r.get(2)?;
            ins_msg.execute(params![dst_rowid, msg_type, ts, &blob])?;
            let msg_id = ctx.tx.last_insert_rowid();
            let text = decompress_message(&blob);
            ins_fts.execute(params![msg_id, text])?;
            report.messages_merged += 1;
        }
    } else if ctx.flags.src_has_legacy_fts {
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
        "SELECT t.rowid, t.model, t.input_tokens, t.output_tokens,
                t.cache_creation_tokens, t.cache_read_tokens, t.cost_usd,
                t.fast_usage, s.first_timestamp
         FROM token_usage t
         JOIN sessions s ON s.id = t.session_id
         WHERE t.session_id = ? AND t.cost_source = 'computed'",
    )?;
    let mut upd = tx.prepare_cached("UPDATE token_usage SET cost_usd = ? WHERE rowid = ?")?;
    type RepriceRow = (
        i64,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
        f64,
        Option<String>,
        Option<i64>,
    );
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
                    r.get(8)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (rowid, model, input, output, cache_w, cache_r, old_cost, fast_json, first_ts) in
            to_reprice
        {
            let usage = crate::types::TokenUsage {
                input_tokens: input as u64,
                output_tokens: output as u64,
                cache_creation_tokens: cache_w as u64,
                cache_read_tokens: cache_r as u64,
            };
            let mods = super::helpers::parse_usage_modifiers_json(fast_json.as_deref())?;
            let cost = usage.cost_with_usage_details(
                model.as_deref(),
                &mods.fast,
                mods.cache_creation_1h_tokens,
                mods.fast_cache_creation_1h_tokens,
                first_ts,
            );
            if !old_cost.is_finite() || (cost - old_cost).abs() > 1e-12 {
                upd.execute(params![cost, rowid])?;
            }
        }
    }
    Ok(())
}
