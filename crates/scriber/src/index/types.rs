use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::filter::ResolvedFilter;
use crate::types::CacheWriteCoverage;

#[derive(Debug, Clone, Serialize)]
pub struct IndexedSession {
    pub rowid: i64,
    pub host: String,
    pub provider: String,
    pub project_name: String,
    pub session_id: Option<String>,
    pub file_path: String,
    pub first_timestamp_ms: Option<i64>,
    pub last_timestamp_ms: Option<i64>,
    pub message_count: i64,
    pub duration_ms: i64,
    pub model: Option<String>,
    pub extras: Option<String>,
    pub present_on_disk: bool,
    pub archived_at: Option<i64>,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectCostRow {
    pub project: String,
    pub session_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderCostRow {
    pub provider: String,
    pub session_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub models: Vec<String>,
}

/// Spend and token breakdown grouped by host (`scriber cost --by host`).
#[derive(Debug, Clone, Serialize)]
pub struct HostCostRow {
    pub host: String,
    pub is_local: bool,
    pub session_count: i64,
    pub providers: Vec<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub models: Vec<String>,
}

/// Index SQLite database location, on-disk footprint, and schema metadata.
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseInfo {
    pub path: String,
    pub size_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub total_bytes: u64,
    pub schema_version: i64,
    pub page_size: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub reclaimable_bytes: u64,
}

/// Per-host index status summary (`scriber sync --status`).
#[derive(Debug, Clone, Serialize)]
pub struct HostStatusRow {
    pub host: String,
    pub is_local: bool,
    pub ssh_target: Option<String>,
    pub providers: Vec<String>,
    pub indexed_sessions: i64,
    pub live_sessions: i64,
    pub retained_sessions: i64,
    pub archived_sessions: i64,
    pub last_sync: Option<i64>,
}

/// Worktree-level breakdown within a canonical project.
#[derive(Debug, Clone, Serialize)]
pub struct WorktreeSummaryRow {
    pub worktree: String,
    pub raw_cwd: String,
    pub session_count: i64,
    pub cost_usd: f64,
    pub last_timestamp_ms: Option<i64>,
}

/// Canonical project view rolling up all worktrees, subdirectories, and
/// providers belonging to the same repository.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectSummaryRow {
    pub project: String,
    pub label: String,
    pub repo_remote: Option<String>,
    pub session_count: i64,
    pub worktree_count: usize,
    pub worktrees: Vec<WorktreeSummaryRow>,
    pub providers: Vec<String>,
    pub hosts: Vec<String>,
    pub models: Vec<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub last_timestamp_ms: Option<i64>,
}

/// Lightweight spend & session count aggregate (used by `budget` instead of
/// running the 13-query `query_summary` report).
/// Lightweight KPIs for bare `scriber` dashboard (avoids running the 13-query
/// `query_summary` twice).
#[derive(Debug, Clone, Serialize)]
pub struct DashboardKpis {
    pub total_sessions: i64,
    pub sessions_today: i64,
    pub sessions_7d: i64,
    pub total_cost: f64,
    pub cost_7d: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpendTotals {
    pub total_sessions: i64,
    pub total_cost: f64,
}

/// Decompressed message stored in `messages` (enables exporting retained
/// off-disk sessions and fast context retrieval).
#[derive(Debug, Clone, Serialize)]
pub struct StoredMessage {
    pub message_type: String,
    pub content: String,
    pub timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionCostRow {
    pub host: String,
    pub provider: String,
    pub project: String,
    pub session_id: Option<String>,
    pub first_timestamp_ms: Option<i64>,
    pub models: Vec<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
}

/// Unlimited grand-total aggregate for the `cost` views, computed independently
/// of `--limit` so the `TOTAL` row reflects every matching project/session, not
/// just the top-N that are displayed. Matches the model totals reported by
/// [`IndexStore::query_model_usage`] (same `SUM(token_usage.cost_usd)`).
///
/// The two cost views display *different* populations, so two session counts are
/// exposed: `session_count` (every session, matching the `LEFT JOIN` in
/// [`IndexStore::query_cost_by_project`]) drives the by-project `TOTAL`/caption,
/// while `usage_session_count` (token-bearing sessions only, matching
/// [`IndexStore::query_cost_per_session`]) drives the per-session caption.
#[derive(Debug, Clone, Serialize)]
pub struct CostSummary {
    pub session_count: i64,
    pub usage_session_count: i64,
    pub project_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub tool_name: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionToolRow {
    pub project: String,
    pub session_id: Option<String>,
    pub first_timestamp_ms: Option<i64>,
    pub tools: HashMap<String, i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub session_rowid: i64,
    pub message_rowid: i64,
    pub host: String,
    pub provider: String,
    pub project_name: String,
    pub session_id: Option<String>,
    pub message_timestamp_ms: Option<i64>,
    pub message_type: String,
    pub snippet: String,
    pub rank: f64,
    pub context_before: Vec<SearchContextMessage>,
    pub context_after: Vec<SearchContextMessage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchContextMessage {
    pub message_type: String,
    pub content: String,
    pub timestamp_ms: Option<i64>,
}

pub struct SearchFtsOptions<'a> {
    pub query: &'a str,
    pub project_filter: Option<&'a str>,
    pub filter: &'a ResolvedFilter,
    pub role_filter: Option<&'a str>,
    pub tool_filter: Option<&'a str>,
    pub file_filter: Option<&'a str>,
    pub pr_filter: Option<&'a str>,
    pub context: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MergeReport {
    pub inserted: usize,
    pub updated: usize,
    pub skipped: usize,
    pub messages_merged: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SummaryData {
    pub total_sessions: i64,
    pub sessions_today: i64,
    pub sessions_this_week: i64,
    pub total_cost: f64,
    pub week_cost: f64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_creation: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub total_cache_read: i64,
    pub top_projects: Vec<(String, i64)>,
    pub top_tools: Vec<(String, i64)>,
    pub top_stop_reasons: Vec<(String, i64)>,
    pub most_recent: Option<MostRecentSession>,
    // Extended metric summary
    pub thinking_block_count: i64,
    pub avg_turn_duration_ms: Option<f64>,
    pub median_turn_duration_ms: Option<f64>,
    pub pr_count: i64,
    pub files_modified_count: i64,
    pub model_distribution: Vec<(String, i64, f64)>, // (model_family, sessions, cost)
}

#[derive(Debug, Clone, Serialize)]
pub struct MostRecentSession {
    pub project: String,
    pub session_id: String,
    pub first_timestamp_ms: i64,
    pub model: Option<String>,
    pub message_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnStatsRow {
    pub project: String,
    pub turn_count: i64,
    pub avg_duration_ms: f64,
    pub p50_duration_ms: f64,
    pub p95_duration_ms: f64,
    pub max_duration_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrLinkRow {
    pub host: String,
    pub provider: String,
    pub project: String,
    pub session_id: Option<String>,
    pub pr_number: i64,
    pub pr_url: String,
    pub pr_repository: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileModRow {
    pub file_path: String,
    pub modification_count: i64,
    pub distinct_session_count: i64,
    pub last_touched_timestamp_ms: Option<i64>,
    pub top_project: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub session_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub avg_cost_per_session_usd: f64,
    pub avg_tokens_per_session: f64,
    pub service_tiers: Vec<String>,
    pub inference_geos: Vec<String>,
    pub avg_speed: Option<f64>,
    pub total_iterations: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionModelUsageRow {
    pub model: String,
    pub assistant_message_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub inference_geos: Vec<String>,
    pub service_tiers: Vec<String>,
    pub avg_speed: Option<f64>,
    pub iterations: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StopReasonRow {
    pub stop_reason: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentRow {
    pub filename: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PermissionChangeRow {
    pub mode: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionDetail {
    pub host: String,
    pub provider: String,
    pub project: String,
    pub file_path: String,
    pub session_id: Option<String>,
    pub first_timestamp_ms: Option<i64>,
    pub last_timestamp_ms: Option<i64>,
    pub duration_ms: i64,
    pub message_count: i64,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub thinking_block_count: i64,
    pub files_modified: Vec<String>,
    pub tools: Vec<ToolRow>,
    pub pr_links: Vec<PrLinkRow>,
    pub turn_stats: Option<TurnStatsRow>,
    pub stop_reasons: Vec<StopReasonRow>,
    pub attachments: Vec<AttachmentRow>,
    pub permission_changes: Vec<PermissionChangeRow>,
    pub model_usage: Vec<SessionModelUsageRow>,
    pub subagent_files: Vec<String>,
    pub extras: Option<String>,
    pub present_on_disk: bool,
    pub archived_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderStatusRow {
    pub provider: String,
    pub root_dir: String,
    pub enabled: bool,
    pub discovered_files: usize,
    pub parse_failures: Option<usize>,
    pub indexed_sessions: i64,
    pub live_sessions: i64,
    pub retained_sessions: i64,
    pub archived_sessions: i64,
    pub last_sync: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetentionStats {
    pub total_sessions: i64,
    pub live_sessions: i64,
    pub retained_sessions: i64,
    pub archived_sessions: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineRow {
    pub bucket: String,
    pub session_count: i64,
    pub cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_write_coverage: CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub tool_calls: i64,
    pub pr_count: i64,
    pub avg_turn_duration_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityData {
    pub summary: SummaryData,
    pub recent_sessions: Vec<IndexedSession>,
    pub recent_prs: Vec<PrLinkRow>,
    pub hot_files: Vec<FileModRow>,
    pub slow_projects: Vec<TurnStatsRow>,
}

pub(super) type SessionRow = (
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    i64,
    i64,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
);

#[derive(Default)]
pub(super) struct ModelUsageAccumulator {
    pub(super) session_ids: HashSet<String>,
    pub(super) input_tokens: i64,
    pub(super) output_tokens: i64,
    pub(super) cache_creation_tokens: i64,
    pub(super) cache_write_coverage: CacheWriteCoverage,
    pub(super) cache_read_tokens: i64,
    pub(super) cost_usd: f64,
    pub(super) service_tiers: BTreeSet<String>,
    pub(super) inference_geos: BTreeSet<String>,
    pub(super) speed_sum: f64,
    pub(super) speed_samples: u64,
    pub(super) total_iterations: i64,
}

/// A `sessions` row's identity and on-disk fingerprint, loaded at the start of
/// a sync so changed/unchanged/missing files can be reconciled in one pass.
#[derive(Clone)]
pub(super) struct KnownFile {
    pub(super) id: i64,
    pub(super) size: i64,
    pub(super) mtime: i64,
    pub(super) present: i64,
    pub(super) needs_coverage: bool,
    /// `size:mtime` fingerprint of the last cache-write backfill attempt.
    pub(super) backfill_fp: Option<String>,
    pub(super) file_path: String,
}
