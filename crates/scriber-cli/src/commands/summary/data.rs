use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, Local, Utc};

use crate::cli::ResolvedFilter;
use crate::commands::open_fresh_index;
use crate::ui;
use scriber::parser::parse_session;
use scriber::plan::Plan;
use scriber::providers::enabled_default;
use scriber::stats::{canonical_stop_reason, canonical_tool_name};
use scriber::store::{SessionStore, decode_project_name, display_project_name};
use scriber::time_utils::local_day_start_ms;
use scriber::types::{ModelPricing, TokenUsage};

use super::{MostRecentRender, SummaryRenderData, render_summary};

pub(super) fn run_indexed(
    json: bool,
    canonical: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    // Canonicalize tools and stop reasons for human display by default so
    // `Bash`/`bash`/`exec` and `tool_use`/`toolUse` don't duplicate top-5 slots.
    // Pass `canonical_tools_and_stops` + `include_raw_top_projects: json` into
    // `query_summary_with_options` so we scan `tool_calls`, `stop_reasons`, and
    // `sessions` only ONCE instead of twice.
    let effective_canonical = canonical || !json;
    let data = idx.query_summary_with_options(filter, effective_canonical, json)?;
    let db_info = idx.db_info()?;

    if json {
        let mut out = serde_json::json!({
            "total_sessions": data.total_sessions,
            "sessions_today": data.sessions_today,
            "sessions_this_week": data.sessions_this_week,
            "total_input_tokens": data.total_input_tokens,
            "total_output_tokens": data.total_output_tokens,
            "total_cache_creation_tokens": data.total_cache_creation,
            "cache_write_coverage": data.cache_write_coverage,
            "total_cache_read_tokens": data.total_cache_read,
            "total_tokens": data.total_input_tokens + data.total_output_tokens
                            + data.total_cache_creation + data.total_cache_read,
            "thinking_block_count": data.thinking_block_count,
            "avg_turn_duration_ms": data.avg_turn_duration_ms,
            "median_turn_duration_ms": data.median_turn_duration_ms,
            "pr_count": data.pr_count,
            "files_modified_count": data.files_modified_count,
            "top_projects": data.top_projects.iter()
                .map(|(p, c)| serde_json::json!({"project": p, "sessions": c}))
                .collect::<Vec<_>>(),
            "top_tools": data.top_tools.iter()
                .map(|(t, c)| serde_json::json!({"tool": t, "calls": c}))
                .collect::<Vec<_>>(),
            "top_stop_reasons": data.top_stop_reasons.iter()
                .map(|(reason, count)| serde_json::json!({"stop_reason": reason, "count": count}))
                .collect::<Vec<_>>(),
            "model_distribution": data.model_distribution.iter()
                .map(|(m, s, c)| serde_json::json!({"model": m, "sessions": s, "cost_usd": c}))
                .collect::<Vec<_>>(),
            "most_recent": data.most_recent.as_ref().map(|r| {
                let date = DateTime::from_timestamp_millis(r.first_timestamp_ms)
                    .map(|d| d.to_rfc3339());
                serde_json::json!({
                    "project": r.project,
                    "session_id": r.session_id,
                    "date": date,
                    "model": r.model,
                    "message_count": r.message_count,
                })
            }),
            "database": db_info,
        });
        out.as_object_mut()
            .expect("json! macro produces a JSON object")
            .extend(plan.cost_fields(data.total_cost, data.week_cost));
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    // Lightweight session-count rollup (no token_usage/worktrees join) so
    // `stats` Top Projects matches `projects` canonical names in ~15ms.
    let raw_counts = idx.query_project_session_counts(filter)?;
    let mut basename_to_canonical: HashMap<String, Option<String>> = HashMap::new();
    for (proj, remote, _) in &raw_counts {
        let key = ui::canonical_repo_key(proj, remote.as_deref());
        if key.starts_with("basename:") {
            continue;
        }
        if let Some((_, repo)) = key.rsplit_once('/') {
            let repo_key = repo.to_string();
            match basename_to_canonical.get(&repo_key) {
                None => {
                    basename_to_canonical.insert(repo_key, Some(key));
                }
                Some(Some(existing)) if existing != &key => {
                    basename_to_canonical.insert(repo_key, None);
                }
                _ => {}
            }
        }
    }
    let mut proj_merged: HashMap<String, (String, u64)> = HashMap::new();
    for (proj, remote, cnt) in raw_counts {
        let raw_key = ui::canonical_repo_key(&proj, remote.as_deref());
        let group_key = if let Some(base) = raw_key.strip_prefix("basename:") {
            basename_to_canonical
                .get(base)
                .and_then(|v| v.clone())
                .unwrap_or(raw_key)
        } else {
            raw_key
        };
        let nice = ui::smart_project(&proj, remote.as_deref());
        let entry = proj_merged.entry(group_key).or_insert((nice.clone(), 0));
        let entry_is_wt = entry.0.contains("(wt:") || entry.0.contains("/worktrees/");
        let nice_is_wt = nice.contains("(wt:") || nice.contains("/worktrees/");
        if entry_is_wt && !nice_is_wt {
            entry.0 = nice;
        }
        entry.1 += cnt.max(0) as u64;
    }
    let mut top_projects_rolled: Vec<(String, u64)> = proj_merged.into_values().collect();
    top_projects_rolled.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_projects_rolled.truncate(5);

    let render = SummaryRenderData {
        total_sessions: data.total_sessions as u64,
        sessions_today: data.sessions_today as u64,
        sessions_this_week: data.sessions_this_week as u64,
        total_cost: data.total_cost,
        week_cost: data.week_cost,
        input_tokens: data.total_input_tokens as u64,
        output_tokens: data.total_output_tokens as u64,
        cache_write_tokens: data.total_cache_creation as u64,
        cache_read_tokens: data.total_cache_read as u64,
        top_projects: top_projects_rolled,
        top_tools: data
            .top_tools
            .into_iter()
            .map(|(t, c)| (t, c as u64))
            .collect(),
        top_stop_reasons: data
            .top_stop_reasons
            .into_iter()
            .map(|(r, c)| (r, c as u64))
            .collect(),
        model_distribution: data
            .model_distribution
            .into_iter()
            .map(|(m, s, c)| (m, s as u64, c))
            .collect(),
        thinking_block_count: data.thinking_block_count as u64,
        turn_p50_ms: data.median_turn_duration_ms.or(data.avg_turn_duration_ms),
        pr_count: data.pr_count as u64,
        files_modified_count: data.files_modified_count as u64,
        most_recent: data.most_recent.map(|r| MostRecentRender {
            project: r.project,
            timestamp_ms: Some(r.first_timestamp_ms),
            session_id: idx.unique_short_session_id(Some(&r.session_id)),
            model: r.model,
            message_count: r.message_count as u64,
        }),
        database: Some(db_info),
    };
    render_summary(&render, plan, effective_canonical, filter);
    Ok(())
}

struct RecentSession {
    date: DateTime<Utc>,
    project: String,
    session_id: String,
    model: Option<String>,
    message_count: usize,
}

#[derive(Default)]
struct FileSummaryAcc {
    total_sessions: usize,
    sessions_today: usize,
    sessions_this_week: usize,
    total_cost: f64,
    week_cost: f64,
    total_usage: TokenUsage,
    cache_write_coverage: scriber::types::CacheWriteCoverage,
    project_counts: HashMap<String, usize>,
    tool_counts: HashMap<String, u64>,
    stop_reason_counts: HashMap<String, u64>,
    thinking_block_count: u64,
    total_turn_duration_ms: u64,
    total_turn_count: u64,
    all_turn_durations: Vec<i64>,
    pr_urls: std::collections::BTreeSet<String>,
    files_modified: std::collections::BTreeSet<String>,
    model_distribution: HashMap<String, (u64, f64)>,
    most_recent: Option<RecentSession>,
}

impl FileSummaryAcc {
    fn ingest(
        &mut self,
        project_raw: &str,
        stats: scriber::parser::SessionStats,
        canonical: bool,
        today_start_ms: i64,
        week_start_ms: i64,
    ) {
        self.total_sessions += 1;
        let session_cost = stats.cost_usd();
        self.total_cost += session_cost;
        self.total_usage.add(&stats.usage);
        self.cache_write_coverage.add(stats.cache_write_coverage);
        self.thinking_block_count += stats.thinking_block_count;
        self.total_turn_duration_ms += stats
            .turn_durations
            .iter()
            .map(|(dur, _)| *dur)
            .sum::<u64>();
        self.total_turn_count += stats.turn_durations.len() as u64;
        self.all_turn_durations
            .extend(stats.turn_durations.iter().map(|(dur, _)| *dur as i64));

        if let Some(dt) = stats.first_timestamp {
            let active_dt = stats.last_timestamp.unwrap_or(dt);
            let active_ms = active_dt.timestamp_millis();
            if active_ms >= today_start_ms {
                self.sessions_today += 1;
            }
            if active_ms >= week_start_ms {
                self.sessions_this_week += 1;
                self.week_cost += session_cost;
            }

            let sid = stats.session_id.unwrap_or_default();
            let is_newer = self
                .most_recent
                .as_ref()
                .map(|r| active_dt > r.date || (active_dt == r.date && sid < r.session_id))
                .unwrap_or(true);
            if is_newer {
                self.most_recent = Some(RecentSession {
                    date: active_dt,
                    project: display_project_name(&decode_project_name(project_raw)),
                    session_id: sid,
                    model: stats.model.clone(),
                    message_count: stats.message_count,
                });
            }
        }

        let proj = display_project_name(&decode_project_name(project_raw));
        *self.project_counts.entry(proj).or_insert(0) += 1;

        for name in &stats.tool_names {
            let key = if canonical {
                canonical_tool_name(name).to_string()
            } else {
                name.clone()
            };
            *self.tool_counts.entry(key).or_insert(0) += 1;
        }
        for (reason, count) in &stats.stop_reason_counts {
            let key = if canonical {
                canonical_stop_reason(reason).to_string()
            } else {
                reason.clone()
            };
            *self.stop_reason_counts.entry(key).or_insert(0) += *count;
        }
        for (_, url, _, _) in &stats.pr_links {
            if !url.is_empty() {
                self.pr_urls.insert(url.clone());
            }
        }
        for file in &stats.file_paths_modified {
            self.files_modified.insert(file.clone());
        }
        let ts_ms = stats.first_timestamp.map(|d| d.timestamp_millis());
        let mut session_families = std::collections::BTreeSet::new();
        for (model, usage) in &stats.model_usage {
            let family = ModelPricing::name(Some(model)).to_string();
            session_families.insert(family.clone());
            let entry = self.model_distribution.entry(family).or_insert((0, 0.0));
            entry.1 += usage.cost_usd(Some(model), ts_ms);
        }
        if session_families.is_empty()
            && let Some(model) = &stats.model
        {
            let family = ModelPricing::name(Some(model)).to_string();
            session_families.insert(family.clone());
            let entry = self.model_distribution.entry(family).or_insert((0, 0.0));
            entry.1 += session_cost;
        }
        for family in session_families {
            let entry = self.model_distribution.entry(family).or_insert((0, 0.0));
            entry.0 += 1;
        }
    }
}

pub(super) fn run_from_files(
    json: bool,
    canonical: bool,
    plan: Plan,
    filter: &ResolvedFilter,
) -> Result<()> {
    filter.ensure_no_index_supported()?;

    let store = SessionStore::new()?;
    let files = store.all_session_files(None)?;

    let today = Local::now().date_naive();
    let days_since_monday = today.weekday().num_days_from_monday() as i64;
    let week_start = today - Duration::days(days_since_monday);
    let today_start_ms = local_day_start_ms(today);
    let week_start_ms = local_day_start_ms(week_start);

    let mut acc = FileSummaryAcc::default();
    for (project_raw, path) in &files {
        let stats = match parse_session(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !filter.matches("claude", &stats, false) {
            continue;
        }
        acc.ingest(project_raw, stats, canonical, today_start_ms, week_start_ms);
    }

    let mut top_projects: Vec<(String, usize)> = acc.project_counts.into_iter().collect();
    top_projects.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_projects.truncate(5);

    let mut top_tools: Vec<(String, u64)> = acc.tool_counts.into_iter().collect();
    top_tools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_tools.truncate(5);

    let mut top_stop_reasons: Vec<(String, u64)> = acc.stop_reason_counts.into_iter().collect();
    top_stop_reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_stop_reasons.truncate(5);

    let mut model_distribution: Vec<(String, u64, f64)> = acc
        .model_distribution
        .into_iter()
        .map(|(model, (sessions, cost))| (model, sessions, cost))
        .collect();
    model_distribution.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    model_distribution.truncate(5);
    let avg_turn_duration_ms = if acc.total_turn_count == 0 {
        None
    } else {
        Some(acc.total_turn_duration_ms as f64 / acc.total_turn_count as f64)
    };
    let median_turn_duration_ms = median_ms(&mut acc.all_turn_durations);

    if json {
        let mut out = serde_json::json!({
            "total_sessions": acc.total_sessions,
            "sessions_today": acc.sessions_today,
            "sessions_this_week": acc.sessions_this_week,
            "total_input_tokens": acc.total_usage.input_tokens,
            "total_output_tokens": acc.total_usage.output_tokens,
            "total_cache_creation_tokens": acc.total_usage.cache_creation_tokens,
            "cache_write_coverage": acc.cache_write_coverage,
            "total_cache_read_tokens": acc.total_usage.cache_read_tokens,
            "total_tokens": acc.total_usage.total_tokens(),
            "thinking_block_count": acc.thinking_block_count,
            "avg_turn_duration_ms": avg_turn_duration_ms,
            "median_turn_duration_ms": median_turn_duration_ms,
            "pr_count": acc.pr_urls.len(),
            "files_modified_count": acc.files_modified.len(),
            "top_projects": top_projects.iter().map(|(p, c)| serde_json::json!({"project": p, "sessions": c})).collect::<Vec<_>>(),
            "top_tools": top_tools.iter().map(|(t, c)| serde_json::json!({"tool": t, "calls": c})).collect::<Vec<_>>(),
            "top_stop_reasons": top_stop_reasons.iter().map(|(reason, count)| serde_json::json!({"stop_reason": reason, "count": count})).collect::<Vec<_>>(),
            "model_distribution": model_distribution.iter().map(|(m, s, c)| serde_json::json!({"model": m, "sessions": s, "cost_usd": c})).collect::<Vec<_>>(),
            "most_recent": acc.most_recent.as_ref().map(|r| serde_json::json!({
                "project": r.project,
                "session_id": r.session_id,
                "date": r.date.to_rfc3339(),
                "model": r.model,
                "message_count": r.message_count,
            })),
        });
        out.as_object_mut()
            .expect("json! macro produces a JSON object")
            .extend(plan.cost_fields(acc.total_cost, acc.week_cost));
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let render = SummaryRenderData {
        total_sessions: acc.total_sessions as u64,
        sessions_today: acc.sessions_today as u64,
        sessions_this_week: acc.sessions_this_week as u64,
        total_cost: acc.total_cost,
        week_cost: acc.week_cost,
        input_tokens: acc.total_usage.input_tokens,
        output_tokens: acc.total_usage.output_tokens,
        cache_write_tokens: acc.total_usage.cache_creation_tokens,
        cache_read_tokens: acc.total_usage.cache_read_tokens,
        top_projects: top_projects
            .into_iter()
            .map(|(p, c)| (p, c as u64))
            .collect(),
        top_tools,
        top_stop_reasons,
        model_distribution,
        thinking_block_count: acc.thinking_block_count,
        turn_p50_ms: median_turn_duration_ms.or(avg_turn_duration_ms),
        pr_count: acc.pr_urls.len() as u64,
        files_modified_count: acc.files_modified.len() as u64,
        most_recent: acc.most_recent.map(|r| MostRecentRender {
            project: r.project,
            timestamp_ms: Some(r.date.timestamp_millis()),
            session_id: ui::fmt_short_id(Some(&r.session_id)),
            model: r.model,
            message_count: r.message_count as u64,
        }),
        database: None,
    };
    render_summary(&render, plan, canonical, filter);
    Ok(())
}

fn median_ms(durations: &mut [i64]) -> Option<f64> {
    if durations.is_empty() {
        return None;
    }
    durations.sort_unstable();
    let n = durations.len();
    if n.is_multiple_of(2) {
        Some((durations[n / 2 - 1] as f64 + durations[n / 2] as f64) / 2.0)
    } else {
        Some(durations[n / 2] as f64)
    }
}
