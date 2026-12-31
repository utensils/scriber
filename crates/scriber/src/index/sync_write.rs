use std::collections::HashMap;

use anyhow::Result;
use rusqlite::params;

use super::helpers::join_strings;
use crate::providers::ProviderRecord;

/// Insert all per-session derived rows (token_usage, tool_calls, turn_durations,
/// pr_links, file_modifications, thinking_usage, stop_reasons, attachments,
/// permission_changes, and precompressed messages + FTS5 postings).
pub(super) fn write_session_derived(
    tx: &rusqlite::Transaction<'_>,
    row_id: i64,
    entry: &ProviderRecord,
    precompressed_msgs: Vec<(i64, Option<i64>, String, Vec<u8>)>,
) -> Result<()> {
    if entry.model_usage.is_empty()
        && (entry.usage.total_tokens() > 0 || entry.cache_write_coverage.reported > 0)
    {
        let coverage = entry.cache_write_coverage.for_usage(&entry.usage);
        let (cost, cost_source) = match entry.embedded_cost {
            Some(c) => (c, "provider"),
            None => (
                entry.usage.cost_for_model(entry.model.as_deref()),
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
        for (model, usage) in &entry.model_usage {
            let coverage = usage.cache_write_coverage.for_usage(&usage.usage);
            if usage.usage.total_tokens() == 0 && (session_total_tokens > 0 || model.is_empty()) {
                continue;
            }
            let model_opt = if model.is_empty() {
                None
            } else {
                Some(model.as_str())
            };
            let (cost, cost_source) = match usage.embedded_cost {
                Some(c) => (c, "provider"),
                None => (
                    usage
                        .usage
                        .cost_with_fast_usage(model_opt, &usage.fast_usage),
                    "computed",
                ),
            };
            let fast_json = if usage.fast_usage.total_tokens() == 0 {
                None
            } else {
                Some(serde_json::to_string(&usage.fast_usage)?)
            };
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

    if !precompressed_msgs.is_empty() {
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
    }

    Ok(())
}
