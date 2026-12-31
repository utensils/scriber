use std::collections::HashMap;
use std::path::Path;

use chrono::DateTime;

use scriber::index::{SessionDetail, SessionModelUsageRow, StopReasonRow, ToolRow, TurnStatsRow};
use scriber::parser::{ModelSessionStats, SessionStats};
use scriber::stats::percentile_sorted;
use scriber::types::ModelPricing;

pub(super) fn indexed_json(detail: &SessionDetail) -> serde_json::Value {
    serde_json::json!({
        "host": detail.host,
        "provider": detail.provider,
        "project": detail.project,
        "file_path": detail.file_path,
        "session_id": detail.session_id,
        "date": detail.first_timestamp_ms.and_then(DateTime::from_timestamp_millis).map(|d| d.to_rfc3339()),
        "last_activity": detail.last_timestamp_ms.and_then(DateTime::from_timestamp_millis).map(|d| d.to_rfc3339()),
        "duration_ms": detail.duration_ms,
        "message_count": detail.message_count,
        "model": detail.model,
        "extras": detail.extras.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
        "present_on_disk": detail.present_on_disk,
        "archived_at": detail.archived_at.and_then(|s| DateTime::from_timestamp(s, 0)).map(|d| d.to_rfc3339()),
        "input_tokens": detail.input_tokens,
        "output_tokens": detail.output_tokens,
        "cache_creation_tokens": detail.cache_creation_tokens,
        "cache_write_coverage": detail.cache_write_coverage,
        "cache_read_tokens": detail.cache_read_tokens,
        "total_tokens": detail.input_tokens + detail.output_tokens + detail.cache_creation_tokens + detail.cache_read_tokens,
        "cost_usd": detail.cost_usd,
        "thinking_block_count": detail.thinking_block_count,
        "turn_stats": detail.turn_stats.as_ref().map(turn_stats_json),
        "models": detail.model_usage.iter().map(indexed_model_json).collect::<Vec<_>>(),
        "tools": detail.tools.iter().map(|t| serde_json::json!({"tool": t.tool_name, "count": t.count})).collect::<Vec<_>>(),
        "files_modified": detail.files_modified,
        "pr_links": detail.pr_links.iter().map(|p| serde_json::json!({
            "pr_number": p.pr_number,
            "pr_url": p.pr_url,
            "pr_repository": p.pr_repository,
            "timestamp": p.timestamp,
        })).collect::<Vec<_>>(),
        "stop_reasons": detail.stop_reasons.iter().map(|r| serde_json::json!({"stop_reason": r.stop_reason, "count": r.count})).collect::<Vec<_>>(),
        "attachments": detail.attachments.iter().map(|a| serde_json::json!({"filename": a.filename, "mime_type": a.mime_type})).collect::<Vec<_>>(),
        "permission_changes": detail.permission_changes.iter().map(|p| serde_json::json!({"mode": p.mode, "timestamp": p.timestamp})).collect::<Vec<_>>(),
        "subagent_files": detail.subagent_files,
    })
}

pub(super) fn file_json(
    project: &str,
    path: &Path,
    stats: &SessionStats,
    model_label: &Option<String>,
    subagent_files: &[String],
) -> serde_json::Value {
    let turn_stats = build_turn_stats(project, &stats.turn_durations);
    let stop_reasons = stop_reason_rows(&stats.stop_reason_counts);
    let tools = tool_rows_from_names(&stats.tool_names);
    let ts_ms = stats.first_timestamp.map(|d| d.timestamp_millis());
    serde_json::json!({
        "project": project,
        "file_path": path.to_string_lossy().into_owned(),
        "session_id": stats.session_id.clone().or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())),
        "date": stats.first_timestamp.map(|d| d.to_rfc3339()),
        "last_activity": stats.last_timestamp.map(|d| d.to_rfc3339()),
        "duration_ms": stats.total_duration_ms,
        "message_count": stats.message_count,
        "model": model_label,
        "input_tokens": stats.usage.input_tokens,
        "output_tokens": stats.usage.output_tokens,
        "cache_creation_tokens": stats.usage.cache_creation_tokens,
        "cache_write_coverage": stats.cache_write_coverage,
        "cache_read_tokens": stats.usage.cache_read_tokens,
        "total_tokens": stats.usage.total_tokens(),
        "cost_usd": stats.cost_usd(),
        "thinking_block_count": stats.thinking_block_count,
        "turn_stats": turn_stats.as_ref().map(turn_stats_json),
        "models": model_stats_rows(stats).iter().map(|row| file_model_json(row, ts_ms)).collect::<Vec<_>>(),
        "tools": tools.iter().map(|t| serde_json::json!({"tool": t.tool_name, "count": t.count})).collect::<Vec<_>>(),
        "files_modified": stats.file_paths_modified,
        "pr_links": stats.pr_links.iter().map(|(pr_number, pr_url, pr_repository, timestamp)| serde_json::json!({
            "pr_number": pr_number,
            "pr_url": pr_url,
            "pr_repository": pr_repository,
            "timestamp": timestamp,
        })).collect::<Vec<_>>(),
        "stop_reasons": stop_reasons.iter().map(|r| serde_json::json!({"stop_reason": r.stop_reason, "count": r.count})).collect::<Vec<_>>(),
        "attachments": stats.attachments.iter().map(|(filename, mime_type)| serde_json::json!({"filename": filename, "mime_type": mime_type})).collect::<Vec<_>>(),
        "permission_changes": stats.permission_modes.iter().map(|(mode, timestamp)| serde_json::json!({"mode": mode, "timestamp": timestamp})).collect::<Vec<_>>(),
        "subagent_files": subagent_files,
    })
}

pub(super) fn indexed_model_json(row: &SessionModelUsageRow) -> serde_json::Value {
    serde_json::json!({
        "model": row.model,
        "model_family": ModelPricing::name(Some(&row.model)),
        "assistant_message_count": row.assistant_message_count,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "cache_creation_tokens": row.cache_creation_tokens,
        "cache_write_coverage": row.cache_write_coverage,
        "cache_read_tokens": row.cache_read_tokens,
        "cost_usd": row.cost_usd,
        "inference_geos": row.inference_geos,
        "service_tiers": row.service_tiers,
        "avg_speed": row.avg_speed,
        "iterations": row.iterations,
    })
}

pub(super) fn file_model_json(
    (model, stats): &(String, ModelSessionStats),
    timestamp_ms: Option<i64>,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "model_family": ModelPricing::name(Some(model)),
        "assistant_message_count": stats.assistant_message_count,
        "input_tokens": stats.usage.input_tokens,
        "output_tokens": stats.usage.output_tokens,
        "cache_creation_tokens": stats.usage.cache_creation_tokens,
        "cache_write_coverage": stats.cache_write_coverage,
        "cache_read_tokens": stats.usage.cache_read_tokens,
        "cost_usd": stats.cost_usd(Some(model), timestamp_ms),
        "inference_geos": stats.inference_geos.iter().cloned().collect::<Vec<_>>(),
        "service_tiers": stats.service_tiers.iter().cloned().collect::<Vec<_>>(),
        "avg_speed": stats.avg_speed(),
        "iterations": stats.iterations,
    })
}

pub(super) fn turn_stats_json(turn_stats: &TurnStatsRow) -> serde_json::Value {
    serde_json::json!({
        "turn_count": turn_stats.turn_count,
        "avg_duration_ms": turn_stats.avg_duration_ms,
        "p50_duration_ms": turn_stats.p50_duration_ms,
        "p95_duration_ms": turn_stats.p95_duration_ms,
        "max_duration_ms": turn_stats.max_duration_ms,
    })
}

pub(super) fn model_stats_rows(stats: &SessionStats) -> Vec<(String, ModelSessionStats)> {
    let mut rows = stats
        .model_usage
        .iter()
        // Skip zero-token rows to match the index, which never persists them
        // (e.g. a `<synthetic>` model that carried no usage). Without this the
        // `--no-index` per-model breakdown would show phantom rows the indexed
        // drill-down omits.
        .filter(|(_, detail)| detail.usage.total_tokens() > 0)
        .map(|(model, detail)| (model.clone(), detail.clone()))
        .collect::<Vec<_>>();
    let ts_ms = stats.first_timestamp.map(|d| d.timestamp_millis());
    rows.sort_by(|a, b| {
        b.1.cost_usd(Some(&b.0), ts_ms)
            .partial_cmp(&a.1.cost_usd(Some(&a.0), ts_ms))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

pub(super) fn tool_rows_from_names(names: &[String]) -> Vec<ToolRow> {
    let mut counts = HashMap::new();
    for name in names {
        *counts.entry(name.clone()).or_insert(0i64) += 1;
    }
    let mut rows = counts
        .into_iter()
        .map(|(tool_name, count)| ToolRow { tool_name, count })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });
    rows
}

pub(super) fn stop_reason_rows(counts: &HashMap<String, u64>) -> Vec<StopReasonRow> {
    let mut rows = counts
        .iter()
        .map(|(stop_reason, count)| StopReasonRow {
            stop_reason: stop_reason.clone(),
            count: *count as i64,
        })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.stop_reason.cmp(&b.stop_reason))
    });
    rows
}

pub(super) fn build_turn_stats(project: &str, turns: &[(u64, String)]) -> Option<TurnStatsRow> {
    if turns.is_empty() {
        return None;
    }
    let mut durations = turns.iter().map(|(dur, _)| *dur as i64).collect::<Vec<_>>();
    durations.sort_unstable();
    let turn_count = durations.len() as i64;
    let avg_duration_ms = durations.iter().sum::<i64>() as f64 / turn_count as f64;
    Some(TurnStatsRow {
        project: project.to_string(),
        turn_count,
        avg_duration_ms,
        p50_duration_ms: percentile_sorted(&durations, 50),
        p95_duration_ms: percentile_sorted(&durations, 95),
        max_duration_ms: *durations.last().unwrap_or(&0),
    })
}
