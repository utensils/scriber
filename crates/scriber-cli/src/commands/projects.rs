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

struct RollupAcc {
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

impl RollupAcc {
    fn new(r: &ProjectSummaryRow, display_name: String) -> Self {
        Self {
            project: r.project.clone(),
            display_name,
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
        }
    }

    fn merge_row(&mut self, r: ProjectSummaryRow, is_extra_wt: bool, nice_name: String) {
        if !is_extra_wt
            && (self.display_name.contains("(wt:") || self.display_name.contains("/worktrees/"))
        {
            self.project = r.project.clone();
            self.display_name = nice_name;
            self.label = r.label.clone();
        }
        if self.repo_remote.is_none() && r.repo_remote.is_some() {
            self.repo_remote = r.repo_remote.clone();
        }
        self.hosts.extend(r.hosts);
        self.cache_write_coverage.add(r.cache_write_coverage);
        self.session_count += r.session_count;
        self.input_tokens += r.input_tokens;
        self.output_tokens += r.output_tokens;
        self.cache_creation_tokens += r.cache_creation_tokens;
        self.cache_read_tokens += r.cache_read_tokens;
        if is_extra_wt && r.worktree_count == 0 {
            self.worktree_count += 1;
            self.worktrees.push(WorktreeSummaryRow {
                worktree: r.project.clone(),
                raw_cwd: r.project.clone(),
                session_count: r.session_count,
                cost_usd: r.cost_usd,
                last_timestamp_ms: r.last_timestamp_ms,
            });
        } else {
            self.worktree_count += r.worktree_count;
            self.worktrees.extend(r.worktrees);
        }
        // Preserve cost-weighted ordering of providers and models across merged host rows.
        let n_provs = r.providers.len().max(1);
        for (idx, p) in r.providers.into_iter().enumerate() {
            let weight = r.cost_usd / ((idx + 1) as f64)
                + (r.session_count as f64) * 1e-4 / ((idx + 1) as f64)
                + (n_provs - idx) as f64 * 1e-6;
            let slot = self.provider_rank.entry(p).or_insert((idx, 0.0));
            slot.0 = slot.0.min(idx);
            slot.1 += weight;
        }
        let n_models = r.models.len().max(1);
        for (idx, m) in r.models.into_iter().enumerate() {
            let weight = r.cost_usd / ((idx + 1) as f64) + (n_models - idx) as f64 * 1e-6;
            let slot = self.model_rank.entry(m).or_insert((idx, 0.0));
            slot.0 = slot.0.min(idx);
            slot.1 += weight;
        }
        self.cost_usd += r.cost_usd;
        if let Some(ts) = r.last_timestamp_ms {
            self.last_timestamp_ms = Some(self.last_timestamp_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }

    fn into_rolled(mut self) -> RolledProject {
        self.worktrees.sort_by(|x, y| {
            y.cost_usd
                .partial_cmp(&x.cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| y.session_count.cmp(&x.session_count))
        });
        RolledProject {
            project: self.project,
            display_name: self.display_name,
            label: self.label,
            repo_remote: self.repo_remote,
            session_count: self.session_count,
            worktree_count: self.worktree_count,
            worktrees: self.worktrees,
            providers: sort_ranked(self.provider_rank),
            hosts: self.hosts.into_iter().collect(),
            models: sort_ranked(self.model_rank),
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_write_coverage: self.cache_write_coverage,
            cache_read_tokens: self.cache_read_tokens,
            cost_usd: self.cost_usd,
            last_timestamp_ms: self.last_timestamp_ms,
        }
    }
}

fn sort_ranked(rank_map: HashMap<String, (usize, f64)>) -> Vec<String> {
    let mut items: Vec<(String, (usize, f64))> = rank_map.into_iter().collect();
    items.sort_by(|x, y| {
        y.1.1
            .partial_cmp(&x.1.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| x.1.0.cmp(&y.1.0))
            .then_with(|| x.0.cmp(&y.0))
    });
    items.into_iter().map(|(k, _)| k).collect()
}

fn build_basename_to_canonical(rows: &[ProjectSummaryRow]) -> HashMap<String, Option<String>> {
    // Pass 1: map unambiguous repo basenames to their canonical `owner/repo` key
    // so bare remote Codex worktree paths (`.../codex/worktrees/<id>/downrange`)
    // fold into `jamesbrink/downrange`.
    let mut map: HashMap<String, Option<String>> = HashMap::new();
    for r in rows {
        let key = ui::canonical_repo_key(&r.project, r.repo_remote.as_deref());
        if key.starts_with("basename:") {
            continue;
        }
        if let Some((_, repo)) = key.rsplit_once('/') {
            let repo_key = repo.to_string();
            match map.get(&repo_key) {
                None => {
                    map.insert(repo_key, Some(key));
                }
                Some(Some(existing)) if existing != &key => {
                    map.insert(repo_key, None);
                }
                _ => {}
            }
        }
    }
    map
}

pub fn rollup_projects(rows: Vec<ProjectSummaryRow>) -> Vec<RolledProject> {
    let basename_to_canonical = build_basename_to_canonical(&rows);
    let mut merged: HashMap<String, RollupAcc> = HashMap::new();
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
        let entry = merged
            .entry(group_key)
            .or_insert_with(|| RollupAcc::new(&r, nice_name.clone()));
        entry.merge_row(r, is_extra_wt, nice_name);
    }

    let mut out: Vec<RolledProject> = merged.into_values().map(RollupAcc::into_rolled).collect();
    out.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.session_count.cmp(&a.session_count))
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.project.cmp(&b.project))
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
        return print_projects_json(&rows);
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
            any_collapsed_worktrees |= append_worktree_rows(&mut table, r, project);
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

fn print_projects_json(rows: &[RolledProject]) -> Result<()> {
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
    Ok(())
}

fn append_worktree_rows(table: &mut SmartTable, r: &RolledProject, project: Option<&str>) -> bool {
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
        return true;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use scriber::types::CacheWriteCoverage;

    #[test]
    fn rollup_projects_replaces_antigravity_worktree_label_when_worktree_sorts_first() {
        let wt_row = ProjectSummaryRow {
            project: "/Users/dev/.gemini/antigravity/worktrees/downrange/west_coast".to_string(),
            label: "west_coast".to_string(),
            repo_remote: None,
            session_count: 5,
            worktree_count: 0,
            worktrees: vec![],
            providers: vec!["antigravity".to_string()],
            hosts: vec!["halcyon".to_string()],
            models: vec!["gemini-4-neon".to_string()],
            input_tokens: 1000,
            output_tokens: 200,
            cache_creation_tokens: 0,
            cache_write_coverage: CacheWriteCoverage::default(),
            cache_read_tokens: 0,
            cost_usd: 50.0,
            last_timestamp_ms: Some(2000),
        };
        let main_row = ProjectSummaryRow {
            project: "/Users/dev/Projects/jamesbrink/downrange".to_string(),
            label: "downrange".to_string(),
            repo_remote: Some("github.com/jamesbrink/downrange".to_string()),
            session_count: 1,
            worktree_count: 0,
            worktrees: vec![],
            providers: vec!["claude".to_string()],
            hosts: vec!["halcyon".to_string()],
            models: vec!["claude-opus-5-6".to_string()],
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_tokens: 0,
            cache_write_coverage: CacheWriteCoverage::default(),
            cache_read_tokens: 0,
            cost_usd: 5.0,
            last_timestamp_ms: Some(1000),
        };
        // Pass costlier worktree row FIRST so RollupAcc initializes from it.
        let rolled = rollup_projects(vec![wt_row, main_row]);
        assert_eq!(rolled.len(), 1);
        assert_eq!(rolled[0].display_name, "jamesbrink/downrange");
        assert_eq!(
            rolled[0].project,
            "/Users/dev/Projects/jamesbrink/downrange"
        );
        assert_eq!(rolled[0].session_count, 6);
        assert_eq!(rolled[0].worktree_count, 1);
    }
}
