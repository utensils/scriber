//! Canonical projects overview (`scriber projects`), rolling up worktrees,
//! subdirectories, hosts, and providers belonging to each base repository.

use std::collections::HashMap;

use anyhow::Result;
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::commands::open_fresh_index;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::{ProjectSummaryRow, WorktreeSummaryRow};
use scriber::providers::enabled_default;

/// Unified display-layer project rollup shared by `dashboard` and `projects`
/// so cross-host checkouts (`/Users/.../Projects/o/r` vs `/home/.../Projects/o/r`)
/// and bare Codex worktrees (`.../codex/worktrees/<id>/repo`) never contradict
/// each other across commands.
pub struct RolledProject {
    pub project: String,
    pub display_name: String,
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
    pub cache_write_coverage: scriber::types::CacheWriteCoverage,
    pub cache_read_tokens: i64,
    pub cost_usd: f64,
    pub last_timestamp_ms: Option<i64>,
}

pub fn rollup_projects(rows: Vec<ProjectSummaryRow>) -> Vec<RolledProject> {
    // Pass 1: map unambiguous repo basenames to their canonical `owner/repo` key
    // so bare remote Codex worktree paths (`.../codex/worktrees/<id>/downrange`)
    // fold into `jamesbrink/downrange`.
    let mut basename_to_canonical: HashMap<String, Option<String>> = HashMap::new();
    for r in &rows {
        let key = ui::canonical_repo_key(&r.project, r.repo_remote.as_deref());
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

    struct Acc {
        project: String,
        display_name: String,
        label: String,
        repo_remote: Option<String>,
        session_count: i64,
        worktree_count: usize,
        worktrees: Vec<WorktreeSummaryRow>,
        provider_rank: HashMap<String, (usize, f64)>,
        hosts: std::collections::BTreeSet<String>,
        model_rank: HashMap<String, (usize, f64)>,
        input_tokens: i64,
        output_tokens: i64,
        cache_creation_tokens: i64,
        cache_write_coverage: scriber::types::CacheWriteCoverage,
        cache_read_tokens: i64,
        cost_usd: f64,
        last_timestamp_ms: Option<i64>,
    }

    let mut merged: HashMap<String, Acc> = HashMap::new();
    for r in rows {
        let raw_key = ui::canonical_repo_key(&r.project, r.repo_remote.as_deref());
        let (group_key, is_extra_wt) = if let Some(base) = raw_key.strip_prefix("basename:") {
            if let Some(Some(canon)) = basename_to_canonical.get(base) {
                (canon.clone(), true)
            } else {
                (raw_key, false)
            }
        } else {
            (raw_key, false)
        };
        let nice_name = ui::smart_project(&r.project, r.repo_remote.as_deref());
        let entry = merged.entry(group_key).or_insert_with(|| Acc {
            project: r.project.clone(),
            display_name: nice_name.clone(),
            label: r.label.clone(),
            repo_remote: r.repo_remote.clone(),
            session_count: 0,
            worktree_count: 0,
            worktrees: Vec::new(),
            provider_rank: HashMap::new(),
            hosts: std::collections::BTreeSet::new(),
            model_rank: HashMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_tokens: 0,
            cache_write_coverage: scriber::types::CacheWriteCoverage::default(),
            cache_read_tokens: 0,
            cost_usd: 0.0,
            last_timestamp_ms: None,
        });
        if !is_extra_wt && entry.display_name.contains("(wt:") {
            entry.project = r.project.clone();
            entry.display_name = nice_name;
            entry.label = r.label.clone();
        }
        if entry.repo_remote.is_none() && r.repo_remote.is_some() {
            entry.repo_remote = r.repo_remote.clone();
        }
        entry.hosts.extend(r.hosts);
        entry.cache_write_coverage.add(r.cache_write_coverage);
        entry.session_count += r.session_count;
        entry.input_tokens += r.input_tokens;
        entry.output_tokens += r.output_tokens;
        entry.cache_creation_tokens += r.cache_creation_tokens;
        entry.cache_read_tokens += r.cache_read_tokens;
        if is_extra_wt && r.worktree_count == 0 {
            entry.worktree_count += 1;
            entry.worktrees.push(WorktreeSummaryRow {
                worktree: r.project.clone(),
                raw_cwd: r.project.clone(),
                session_count: r.session_count,
                cost_usd: r.cost_usd,
                last_timestamp_ms: r.last_timestamp_ms,
            });
        } else {
            entry.worktree_count += r.worktree_count;
            entry.worktrees.extend(r.worktrees);
        }
        // Preserve cost-weighted ordering of providers and models across merged host rows.
        let n_provs = r.providers.len().max(1);
        for (idx, p) in r.providers.into_iter().enumerate() {
            let weight = r.cost_usd / ((idx + 1) as f64)
                + (r.session_count as f64) * 1e-4 / ((idx + 1) as f64)
                + (n_provs - idx) as f64 * 1e-6;
            let slot = entry.provider_rank.entry(p).or_insert((idx, 0.0));
            slot.0 = slot.0.min(idx);
            slot.1 += weight;
        }
        let n_models = r.models.len().max(1);
        for (idx, m) in r.models.into_iter().enumerate() {
            let weight = r.cost_usd / ((idx + 1) as f64) + (n_models - idx) as f64 * 1e-6;
            let slot = entry.model_rank.entry(m).or_insert((idx, 0.0));
            slot.0 = slot.0.min(idx);
            slot.1 += weight;
        }
        entry.cost_usd += r.cost_usd;
        if let Some(ts) = r.last_timestamp_ms {
            entry.last_timestamp_ms = Some(entry.last_timestamp_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }

    let mut out: Vec<RolledProject> = merged
        .into_values()
        .map(|mut a| {
            a.worktrees.sort_by(|x, y| {
                y.cost_usd
                    .partial_cmp(&x.cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| y.session_count.cmp(&x.session_count))
            });
            let mut providers: Vec<(String, (usize, f64))> = a.provider_rank.into_iter().collect();
            providers.sort_by(|x, y| {
                y.1.1
                    .partial_cmp(&x.1.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| x.1.0.cmp(&y.1.0))
                    .then_with(|| x.0.cmp(&y.0))
            });
            let mut models: Vec<(String, (usize, f64))> = a.model_rank.into_iter().collect();
            models.sort_by(|x, y| {
                y.1.1
                    .partial_cmp(&x.1.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| x.1.0.cmp(&y.1.0))
                    .then_with(|| x.0.cmp(&y.0))
            });
            RolledProject {
                project: a.project,
                display_name: a.display_name,
                label: a.label,
                repo_remote: a.repo_remote,
                session_count: a.session_count,
                worktree_count: a.worktree_count,
                worktrees: a.worktrees,
                providers: providers.into_iter().map(|(p, _)| p).collect(),
                hosts: a.hosts.into_iter().collect(),
                models: models.into_iter().map(|(m, _)| m).collect(),
                input_tokens: a.input_tokens,
                output_tokens: a.output_tokens,
                cache_creation_tokens: a.cache_creation_tokens,
                cache_write_coverage: a.cache_write_coverage,
                cache_read_tokens: a.cache_read_tokens,
                cost_usd: a.cost_usd,
                last_timestamp_ms: a.last_timestamp_ms,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        b.cost_usd
            .partial_cmp(&a.cost_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.session_count.cmp(&a.session_count))
    });
    out
}

pub fn run(
    project: Option<&str>,
    worktrees: bool,
    limit: usize,
    json: bool,
    filter: &ResolvedFilter,
) -> Result<()> {
    let providers = enabled_default()?;
    let idx = open_fresh_index(&providers)?;
    let all_rows = idx.query_projects(project, filter, usize::MAX)?;

    let rolled = rollup_projects(all_rows);
    let total_project_count = rolled.len();
    let mut rows = rolled;
    rows.truncate(limit);

    if json {
        let output: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "project": r.project,
                    "label": r.label,
                    "repo_remote": r.repo_remote,
                    "session_count": r.session_count,
                    "worktree_count": r.worktree_count,
                    "providers": r.providers,
                    "hosts": r.hosts,
                    "models": r.models,
                    "input_tokens": r.input_tokens,
                    "output_tokens": r.output_tokens,
                    "cache_creation_tokens": r.cache_creation_tokens,
                    "cache_write_coverage": r.cache_write_coverage,
                    "cache_read_tokens": r.cache_read_tokens,
                    "cost_usd": r.cost_usd,
                    "last_activity": r.last_timestamp_ms
                        .and_then(DateTime::from_timestamp_millis)
                        .map(|d| d.to_rfc3339()),
                    "worktrees": r.worktrees.iter().map(|w| {
                        serde_json::json!({
                            "worktree": w.worktree,
                            "raw_cwd": w.raw_cwd,
                            "session_count": w.session_count,
                            "cost_usd": w.cost_usd,
                            "last_activity": w.last_timestamp_ms
                                .and_then(DateTime::from_timestamp_millis)
                                .map(|d| d.to_rfc3339()),
                        })
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if rows.is_empty() {
        ui::print_empty_filtered("projects", project, None, filter);
        return Ok(());
    }

    // Use `query_cost_summary` for TOTAL distinct sessions & spend so TOTAL
    // matches `dashboard`, `stats`, and `cost --by *` identically without
    // double-counting sessions that span multiple project paths.
    let summary = idx.query_cost_summary(project, filter)?;

    let mut table = SmartTable::new(vec![
        Col::flex_project("Project", 18),
        Col::fixed_right("Worktrees").priority(1),
        Col::fixed_right("Sessions"),
        Col::flex_list("Providers", 14).max_width(26).priority(2),
        Col::flex_list("Models", 14).max_width(22).priority(3),
        Col::fixed_right("Cost"),
        Col::fixed_right("Active").priority(1),
    ]);

    let mut any_collapsed_worktrees = false;
    for r in &rows {
        let wt_cell = if r.worktree_count > 0 {
            SmartCell::dim(ui::fmt_count(r.worktree_count as u64))
        } else {
            SmartCell::dim("-")
        };
        let active = r
            .last_timestamp_ms
            .map(ui::fmt_relative_age)
            .unwrap_or_else(|| "-".to_string());

        table.add_row(vec![
            SmartCell::project(&r.display_name),
            wt_cell,
            SmartCell::count(r.session_count as u64),
            SmartCell::provider_list(r.providers.clone()),
            SmartCell::model_list(r.models.clone()),
            SmartCell::cost(r.cost_usd),
            SmartCell::dim(active),
        ]);

        if worktrees && !r.worktrees.is_empty() {
            let wt_sessions: i64 = r.worktrees.iter().map(|w| w.session_count).sum();
            let wt_cost: f64 = r.worktrees.iter().map(|w| w.cost_usd).sum();
            let main_sessions = (r.session_count - wt_sessions).max(0);
            let main_cost = (r.cost_usd - wt_cost).max(0.0);

            // Combine main checkout + worktrees into one cost-sorted list so
            // rows strictly descend by spend and always sum to the repo total.
            struct TreeItem {
                label: String,
                sessions: i64,
                cost_usd: f64,
                active: String,
            }
            let mut items: Vec<TreeItem> = Vec::with_capacity(r.worktrees.len() + 1);
            if main_sessions > 0 || main_cost > 0.005 {
                items.push(TreeItem {
                    label: "(main checkout)".to_string(),
                    sessions: main_sessions,
                    cost_usd: main_cost,
                    active: r
                        .last_timestamp_ms
                        .map(ui::fmt_relative_age)
                        .unwrap_or_else(|| "-".to_string()),
                });
            }
            for wt in &r.worktrees {
                let raw_label = ui::display_project(&wt.worktree);
                items.push(TreeItem {
                    label: compact_worktree_label(&raw_label),
                    sessions: wt.session_count,
                    cost_usd: wt.cost_usd,
                    active: wt
                        .last_timestamp_ms
                        .map(ui::fmt_relative_age)
                        .unwrap_or_else(|| "-".to_string()),
                });
            }
            items.sort_by(|a, b| {
                b.cost_usd
                    .partial_cmp(&a.cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.sessions.cmp(&a.sessions))
            });

            let max_show = if project.is_some() {
                items.len()
            } else {
                items.len().min(5)
            };
            let hidden = items.len().saturating_sub(max_show);

            for (i, item) in items.iter().take(max_show).enumerate() {
                let is_last = i + 1 == max_show && hidden == 0;
                let branch = if is_last { "  └─ " } else { "  ├─ " };
                table.add_row(vec![
                    SmartCell::tree_child(branch, item.label.clone()),
                    SmartCell::plain(""),
                    SmartCell::count(item.sessions as u64),
                    SmartCell::plain(""),
                    SmartCell::plain(""),
                    SmartCell::cost(item.cost_usd),
                    SmartCell::dim(item.active.clone()),
                ]);
            }
            if hidden > 0 {
                any_collapsed_worktrees = true;
                let hidden_sessions: i64 = items[max_show..].iter().map(|w| w.sessions).sum();
                let hidden_cost: f64 = items[max_show..].iter().map(|w| w.cost_usd).sum();
                table.add_row(vec![
                    SmartCell::tree_child(
                        "  └─ ",
                        format!("+{} more worktrees", ui::fmt_count(hidden as u64)),
                    ),
                    SmartCell::plain(""),
                    SmartCell::dim(ui::fmt_count(hidden_sessions as u64)),
                    SmartCell::plain(""),
                    SmartCell::plain(""),
                    SmartCell::dim(ui::fmt_cost(hidden_cost)),
                    SmartCell::plain(""),
                ]);
            }
        }
    }

    if total_project_count > 1 {
        table.set_total_row(vec![
            SmartCell::bold("TOTAL"),
            SmartCell::plain(""),
            SmartCell::bold(ui::fmt_count(summary.session_count as u64)),
            SmartCell::plain(""),
            SmartCell::plain(""),
            SmartCell::cost_bold(summary.cost_usd),
            SmartCell::plain(""),
        ]);
    }
    println!("{table}");
    table.print_hidden_hint();
    if any_collapsed_worktrees {
        ui::print_advisory_note(
            "Expand all worktrees for one repo: scriber projects --worktrees -p <project>",
        );
    }
    ui::print_truncation_note(rows.len(), total_project_count, "projects");
    Ok(())
}

/// Compact raw 36-char UUID worktree directory names (`a8e60e6f-e507-4c03-9907-ec96637d0ec1`
/// -> `a8e60e6f…0ec1`) while leaving human-readable branch names untouched.
fn compact_worktree_label(label: &str) -> String {
    if label.len() == 36
        && label.as_bytes()[8] == b'-'
        && label.as_bytes()[13] == b'-'
        && label.as_bytes()[18] == b'-'
        && label.as_bytes()[23] == b'-'
        && label.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return format!("{}…{}", &label[..8], &label[32..]);
    }
    label.to_string()
}
