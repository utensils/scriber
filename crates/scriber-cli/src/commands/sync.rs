//! Index synchronization, multi-host remote sync, maintenance, and provider/host
//! health (`scriber sync`).
//!
//! `--status` and `--deep` are strictly read-only when no write flag
//! (`--remote`, `--rebuild`, `--prune`, `--merge`, `--reassign-host`, `--vacuum`)
//! is supplied.

use std::path::Path;

use anyhow::{Result, bail};
use chrono::DateTime;

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::filter::ProviderKind;
use scriber::index::MergeReport;
use scriber::providers::enabled_default;
use scriber::remote::{
    RemoteSyncMode, RemoteSyncOutcome, RemoteSyncReport, RemoteTarget, remotes_config, sync_remote,
    sync_remote_targets_best_effort,
};

pub struct SyncOptions<'a> {
    pub remotes: &'a [String],
    pub remote_mode: Option<RemoteSyncMode>,
    pub local_only: bool,
    pub rebuild: bool,
    pub all_hosts: bool,
    pub status: bool,
    pub deep: bool,
    pub prune_days: Option<u64>,
    pub merge: Option<&'a Path>,
    pub merge_host: Option<&'a str>,
    pub reassign_host: Option<&'a str>,
    pub path_prefix: Option<&'a str>,
    pub vacuum: bool,
    pub json: bool,
    pub filter: &'a ResolvedFilter,
}

pub fn run(opts: SyncOptions<'_>) -> Result<()> {
    let has_remotes = !opts.remotes.is_empty();
    let has_reassign = opts.reassign_host.is_some() || opts.path_prefix.is_some();

    if opts.reassign_host.is_some() != opts.path_prefix.is_some() {
        bail!("--reassign-host and --path-prefix must be provided together");
    }
    if has_reassign
        && (has_remotes || opts.rebuild || opts.merge.is_some() || opts.prune_days.is_some())
    {
        bail!("--reassign-host cannot be combined with --remote, --rebuild, --merge, or --prune");
    }
    if opts.merge_host.is_some() && opts.merge.is_none() {
        bail!("--merge-host requires --merge <PATH>");
    }
    if opts.remote_mode.is_some() && !has_remotes {
        bail!("--remote-mode requires --remote <SSH_HOST>");
    }
    if opts.local_only && has_remotes {
        bail!("--local-only and --remote cannot be combined");
    }
    if opts.all_hosts && !opts.rebuild {
        bail!("--all-hosts requires --rebuild");
    }
    if opts.all_hosts && has_remotes {
        bail!("--all-hosts cannot be combined with --remote");
    }
    if opts.rebuild && opts.prune_days.is_some() {
        bail!("--rebuild and --prune cannot be combined");
    }
    if opts.rebuild && opts.merge.is_some() {
        bail!("--rebuild and --merge cannot be combined");
    }
    if opts.merge.is_some() && opts.prune_days.is_some() {
        bail!("--merge and --prune cannot be combined");
    }
    if has_remotes && (opts.merge.is_some() || opts.prune_days.is_some()) {
        bail!("--remote cannot be combined with --merge or --prune");
    }
    if opts.merge.is_some() && !opts.filter.is_unfiltered() {
        bail!(
            "--merge imports all deduplicated sessions and cannot be combined with filters (--provider/--host/--model/--since/--until/--on-disk-only)"
        );
    }
    if opts.rebuild && !has_remotes && !opts.filter.is_unfiltered() {
        bail!(
            "--rebuild wipes the target host index and cannot be combined with filters (--provider/--host/--model/--since/--until/--on-disk-only)"
        );
    }

    let read_only_inspect = (opts.status || opts.deep)
        && !has_remotes
        && !has_reassign
        && !opts.rebuild
        && opts.prune_days.is_none()
        && opts.merge.is_none()
        && !opts.vacuum;

    if !read_only_inspect
        && opts.prune_days.is_none()
        && (opts.filter.model.is_some()
            || opts.filter.since_ms.is_some()
            || opts.filter.until_ms.is_some()
            || opts.filter.on_disk_only
            || !opts.filter.hosts.is_empty())
    {
        bail!(
            "--host, --model, --since, --until, and --on-disk-only apply to --status, --deep, or --prune (use --remote <SSH_HOST> to sync a remote host)"
        );
    }

    // For `--deep` inspection, enumerate all 21 configured providers (including
    // harnesses whose default directory doesn't exist yet) so `--deep` always
    // shows every checked path instead of returning an empty table.
    let all_providers = if opts.deep && read_only_inspect {
        scriber::providers::all_configured(&scriber::config::source_config()?)?
    } else {
        enabled_default()?
    };
    let mut idx = crate::commands::open_index_with_progress()?;

    let mut indexed_count: Option<usize> = None;
    let mut pruned_count: Option<usize> = None;
    let mut reassigned_count: Option<usize> = None;
    let mut merge_report: Option<MergeReport> = None;
    let mut remote_reports: Vec<RemoteSyncReport> = Vec::new();
    let mut remote_outcomes: Vec<RemoteSyncOutcome> = Vec::new();
    let mut explicit_remote_failures: Vec<String> = Vec::new();
    let mut vacuumed = false;

    if let (Some(new_host), Some(prefix)) = (opts.reassign_host, opts.path_prefix) {
        // H1 + M1 guard (also enforced inside IndexStore::reassign_host_by_path_prefix).
        ensure_not_active_local_session_dir(prefix, new_host, idx.local_host())?;
        let updated = idx.reassign_host_by_path_prefix(prefix, new_host)?;
        reassigned_count = Some(updated);
        if !opts.json {
            println!(
                "Reassigned {} sessions under {} to host '{}'.",
                ui::fmt_count(updated as u64),
                ui::shorten_home(prefix),
                new_host
            );
        }
    } else if has_remotes {
        let cfg = remotes_config()?;
        let mut targets = resolve_cli_remote_targets(opts.remotes, &cfg)?;
        let provider_filter: Vec<ProviderKind> = opts
            .filter
            .providers
            .iter()
            .filter_map(|id| ProviderKind::ALL.iter().copied().find(|k| k.id() == id))
            .collect();

        // M7 + M9: intersect configured target.providers with --provider, and
        // continue syncing remaining hosts if one remote fails so earlier
        // reports are preserved before exiting non-zero.
        for target in &mut targets {
            if let Some(mode) = opts.remote_mode {
                target.mode = mode;
            }
            if !provider_filter.is_empty() {
                if target.providers.is_empty() {
                    target.providers = provider_filter.clone();
                } else {
                    target.providers.retain(|p| provider_filter.contains(p));
                    if target.providers.is_empty() {
                        continue;
                    }
                }
            }
            let label = target
                .host
                .as_deref()
                .unwrap_or(&target.ssh_target)
                .to_string();
            let spinner = ui::Spinner::start(format!("Syncing remote {label}..."));
            let res = sync_remote(&mut idx, target, opts.rebuild);
            spinner.finish();
            match res {
                Ok(report) => {
                    if !opts.json {
                        print_remote_report(&report);
                    }
                    remote_reports.push(report);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    if !opts.json {
                        eprintln!("error: remote {label} failed: {msg}");
                    }
                    remote_outcomes.push(RemoteSyncOutcome {
                        host: label.clone(),
                        ssh_target: target.ssh_target.clone(),
                        report: None,
                        error: Some(msg.clone()),
                    });
                    explicit_remote_failures.push(format!("{label}: {msg}"));
                }
            }
        }
    } else if let Some(merge_path) = opts.merge {
        let spinner = ui::Spinner::start(format!(
            "Merging index from {}...",
            ui::shorten_home(&merge_path.display().to_string())
        ));
        let res = idx.merge_from_host(merge_path, opts.merge_host);
        spinner.finish();
        let report = res?;
        if !opts.json {
            println!(
                "Merged {}: {} inserted, {} updated, {} skipped ({} messages).",
                ui::shorten_home(&merge_path.display().to_string()),
                ui::fmt_count(report.inserted as u64),
                ui::fmt_count(report.updated as u64),
                ui::fmt_count(report.skipped as u64),
                ui::fmt_count(report.messages_merged as u64),
            );
        }
        merge_report = Some(report);
    } else if opts.rebuild {
        let msg = if opts.all_hosts {
            "Rebuilding index (all hosts)..."
        } else {
            "Rebuilding local host index..."
        };
        let spinner = ui::Spinner::start(msg);
        let res = if opts.all_hosts {
            idx.force_rebuild_all_hosts(&all_providers)
        } else {
            idx.force_rebuild(&all_providers)
        };
        spinner.finish();
        let count = res?;
        indexed_count = Some(count);
        if !opts.json {
            println!("Indexed {count} sessions.");
        }
    } else if let Some(days) = opts.prune_days {
        let secs = (days as i64).saturating_mul(86_400);
        let pruned = idx.prune_retained(secs, opts.filter)?;
        pruned_count = Some(pruned);
        if !opts.json {
            println!("Pruned {pruned} retained sessions older than {days} days.");
        }
    } else if !read_only_inspect && !opts.vacuum {
        let owned_scoped: Vec<_> = all_providers
            .into_iter()
            .filter(|p| opts.filter.includes_provider(p.id()))
            .collect();
        let spinner = ui::Spinner::start("Updating local index...");
        let res = idx.sync_now(&owned_scoped);
        spinner.finish();
        let count = res?;
        indexed_count = Some(count);
        if !opts.json {
            println!("Updated {count} local sessions.");
        }

        // Bare `scriber sync` (unless `--local-only`) also syncs every
        // `auto_sync` remote configured in `remotes.json` (best-effort so an
        // offline remote warns instead of aborting local sync).
        if !opts.local_only {
            let cfg = remotes_config()?;
            let mut auto_targets = cfg.auto_sync_targets();
            if !opts.filter.providers.is_empty() {
                let provider_filter: Vec<ProviderKind> = opts
                    .filter
                    .providers
                    .iter()
                    .filter_map(|id| ProviderKind::ALL.iter().copied().find(|k| k.id() == id))
                    .collect();
                auto_targets.retain_mut(|t| {
                    if t.providers.is_empty() {
                        t.providers = provider_filter.clone();
                        true
                    } else {
                        t.providers.retain(|p| provider_filter.contains(p));
                        !t.providers.is_empty()
                    }
                });
            }
            if !auto_targets.is_empty() {
                let spinner = ui::Spinner::start(format!(
                    "Syncing {} configured remote{}...",
                    auto_targets.len(),
                    if auto_targets.len() == 1 { "" } else { "s" }
                ));
                remote_outcomes = sync_remote_targets_best_effort(&mut idx, &auto_targets);
                spinner.finish();
                if !opts.json {
                    for outcome in &remote_outcomes {
                        if let Some(ref rep) = outcome.report {
                            print_remote_report(rep);
                        } else if let Some(ref err) = outcome.error {
                            eprintln!("warning: remote {} failed: {}", outcome.host, err);
                        }
                    }
                }
            }
        }

        let status_providers = if opts.status || opts.deep {
            owned_scoped
        } else {
            Vec::new()
        };
        return finish_sync(
            &idx,
            &status_providers,
            &opts,
            FinishPayload {
                indexed_count,
                pruned_count,
                reassigned_count,
                merge_report: merge_report.as_ref(),
                remote_reports: &remote_reports,
                remote_outcomes: &remote_outcomes,
                vacuumed,
            },
        );
    }

    if opts.vacuum {
        let spinner = ui::Spinner::start("Vacuuming index database...");
        let res = idx.vacuum();
        spinner.finish();
        res?;
        vacuumed = true;
        if !opts.json {
            println!("Vacuumed index database.");
        }
    }

    let owned_scoped: Vec<_> = all_providers
        .into_iter()
        .filter(|p| opts.filter.includes_provider(p.id()))
        .collect();
    finish_sync(
        &idx,
        &owned_scoped,
        &opts,
        FinishPayload {
            indexed_count,
            pruned_count,
            reassigned_count,
            merge_report: merge_report.as_ref(),
            remote_reports: &remote_reports,
            remote_outcomes: &remote_outcomes,
            vacuumed,
        },
    )?;
    if !explicit_remote_failures.is_empty() {
        bail!(
            "one or more remote syncs failed: {}",
            explicit_remote_failures.join("; ")
        );
    }
    Ok(())
}

fn ensure_not_active_local_session_dir(
    prefix: &str,
    new_host: &str,
    local_host: &str,
) -> Result<()> {
    if new_host.is_empty()
        || new_host.eq_ignore_ascii_case("local")
        || new_host.eq_ignore_ascii_case(local_host)
    {
        return Ok(());
    }
    let cfg = scriber::config::source_config()?;
    let target = scriber::providers::expand_home_public(prefix)?;
    let target_canon = std::fs::canonicalize(&target).unwrap_or(target);
    for (prov, paths) in &cfg.providers {
        for dir in &paths.session_dirs {
            let dir_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if target_canon == dir_canon
                || target_canon.starts_with(&dir_canon)
                || dir_canon.starts_with(&target_canon)
            {
                bail!(
                    "path prefix {} overlaps active local config.json session_dir {} (provider {prov:?}); remove that directory from config.json before reassigning its sessions to remote host {new_host:?}",
                    ui::shorten_home(&target_canon.display().to_string()),
                    ui::shorten_home(&dir_canon.display().to_string()),
                );
            }
        }
    }
    Ok(())
}

fn resolve_cli_remote_targets(
    raw_remotes: &[String],
    cfg: &scriber::remote::RemotesConfig,
) -> Result<Vec<RemoteTarget>> {
    let mut targets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in raw_remotes {
        let trimmed = item.trim();
        if trimmed.eq_ignore_ascii_case("all") {
            let all = cfg.all_targets();
            if all.is_empty() {
                bail!(
                    "--remote all requested, but no remotes are configured in remotes.json (~/.scriber/remotes.json)"
                );
            }
            for t in all {
                let key = t.host.clone().unwrap_or_else(|| t.ssh_target.clone());
                if seen.insert(key) {
                    targets.push(t);
                }
            }
        } else {
            let t = cfg.resolve_target(trimmed)?;
            let key = t.host.clone().unwrap_or_else(|| t.ssh_target.clone());
            if seen.insert(key) {
                targets.push(t);
            }
        }
    }
    Ok(targets)
}

fn print_remote_report(report: &RemoteSyncReport) {
    if let Some(ref merge) = report.merge {
        println!(
            "Synced remote {} ({}, mode=index): {} inserted, {} updated, {} skipped ({} messages).",
            report.host,
            report.ssh_target,
            ui::fmt_count(merge.inserted as u64),
            ui::fmt_count(merge.updated as u64),
            ui::fmt_count(merge.skipped as u64),
            ui::fmt_count(merge.messages_merged as u64),
        );
    } else {
        let provs = if report.providers_synced.is_empty() {
            "none".to_string()
        } else {
            report.providers_synced.join(", ")
        };
        println!(
            "Synced remote {} ({}): {} updated sessions (providers: {}).",
            report.host,
            report.ssh_target,
            ui::fmt_count(report.updated_sessions as u64),
            provs,
        );
    }
    for warn in &report.warnings {
        eprintln!("warning ({}): {}", report.host, warn);
    }
}

struct FinishPayload<'a> {
    indexed_count: Option<usize>,
    pruned_count: Option<usize>,
    reassigned_count: Option<usize>,
    merge_report: Option<&'a MergeReport>,
    remote_reports: &'a [RemoteSyncReport],
    remote_outcomes: &'a [RemoteSyncOutcome],
    vacuumed: bool,
}

fn finish_sync(
    idx: &scriber::index::IndexStore,
    scoped_providers: &[scriber::providers::Provider],
    opts: &SyncOptions<'_>,
    data: FinishPayload<'_>,
) -> Result<()> {
    let count_key = if opts.rebuild {
        "indexed_sessions"
    } else {
        "updated_sessions"
    };

    if opts.status || opts.deep {
        let retention = idx.retention_stats(opts.filter)?;
        let host_rows = idx.host_status(opts.filter)?;
        // L3: When `--host` explicitly selects only remote host(s), skip the
        // local-filesystem provider table so local roots/file counts are not
        // mixed with remote session counts.
        let include_local_providers = opts.filter.includes_host("", idx.local_host());
        let provider_rows = if include_local_providers {
            idx.provider_status(scoped_providers, opts.deep, opts.filter)?
        } else {
            Vec::new()
        };

        if opts.json {
            let hosts_json: Vec<_> = host_rows
                .iter()
                .map(|h| {
                    serde_json::json!({
                        "host": h.host,
                        "is_local": h.is_local,
                        "ssh_target": h.ssh_target,
                        "providers": h.providers,
                        "indexed_sessions": h.indexed_sessions,
                        "live_sessions": h.live_sessions,
                        "retained_sessions": h.retained_sessions,
                        "archived_sessions": h.archived_sessions,
                        "last_sync": h.last_sync
                            .and_then(|s| DateTime::from_timestamp(s, 0))
                            .map(|d| d.to_rfc3339()),
                    })
                })
                .collect();
            let providers_json: Vec<_> = provider_rows
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "provider": r.provider,
                        "root_dir": r.root_dir,
                        "root_dirs": scoped_providers
                            .iter()
                            .find(|p| p.id() == r.provider)
                            .map(|p| p.root_dirs())
                            .unwrap_or_default(),
                        "enabled": r.enabled,
                        "discovered_files": r.discovered_files,
                        "parse_failures": r.parse_failures,
                        "indexed_sessions": r.indexed_sessions,
                        "live_sessions": r.live_sessions,
                        "retained_sessions": r.retained_sessions,
                        "archived_sessions": r.archived_sessions,
                        "last_sync": r.last_sync
                            .and_then(|s| DateTime::from_timestamp(s, 0))
                            .map(|d| d.to_rfc3339()),
                    })
                })
                .collect();
            let mut payload = serde_json::json!({
                "retention": {
                    "total_sessions": retention.total_sessions,
                    "live_sessions": retention.live_sessions,
                    "retained_sessions": retention.retained_sessions,
                    "archived_sessions": retention.archived_sessions,
                },
                "hosts": hosts_json,
                "providers": providers_json,
            });
            if let Some(n) = data.indexed_count {
                payload[count_key] = serde_json::json!(n);
            }
            if let Some(n) = data.pruned_count {
                payload["pruned_sessions"] = serde_json::json!(n);
            }
            if let Some(n) = data.reassigned_count {
                payload["reassigned_sessions"] = serde_json::json!(n);
            }
            if let Some(m) = data.merge_report {
                payload["merge"] = serde_json::json!(m);
            }
            if !data.remote_reports.is_empty() {
                payload["remotes"] = serde_json::json!(data.remote_reports);
            } else if !data.remote_outcomes.is_empty() {
                payload["remotes"] = serde_json::json!(data.remote_outcomes);
            }
            if data.vacuumed {
                payload["vacuumed"] = serde_json::json!(true);
            }
            println!("{}", serde_json::to_string_pretty(&payload)?);
            return Ok(());
        }

        ui::print_section_header("Index Summary", true);
        let on_disk_archived = retention
            .archived_sessions
            .saturating_sub(retention.retained_sessions);
        let mut ret_table = SmartTable::new(vec![
            Col::fixed_right("Total"),
            Col::fixed_right("Live"),
            Col::fixed_right("Retained"),
            Col::fixed_right("Archived"),
        ]);
        ret_table.add_row(vec![
            SmartCell::bold(ui::fmt_count(retention.total_sessions as u64)),
            SmartCell::good(ui::fmt_count(retention.live_sessions as u64)),
            SmartCell::count(retention.retained_sessions as u64),
            SmartCell::count(on_disk_archived as u64),
        ]);
        println!("{ret_table}");

        if retention.total_sessions == 0 && provider_rows.is_empty() && host_rows.is_empty() {
            println!();
            ui::print_note_wrapped(
                "No coding-agent transcripts found in default directories (~/.claude, ~/.codex, ~/.copilot, ~/.gemini, ~/.pi, ~/.omp, ...).",
            );
            ui::print_note_wrapped(
                "Next: run 'scriber sync --status --deep' to inspect all 21 provider paths, or pass '--session-dir <provider>=<path>'.",
            );
            return Ok(());
        }

        if host_rows.len() > 1 || host_rows.iter().any(|h| !h.is_local) {
            ui::print_section_header("Hosts", false);
            let show_source = host_rows
                .iter()
                .any(|h| !h.is_local && h.ssh_target.as_deref().is_some_and(|t| t != h.host));
            let mut hcols = vec![Col::fixed("Host")];
            if show_source {
                hcols.push(Col::fixed("Source").priority(2));
            }
            hcols.extend([
                Col::flex_list("Providers", 15).max_width(34).priority(1),
                Col::fixed_right("Indexed"),
                Col::fixed_right("Live"),
                Col::fixed_right("Retained").priority(1),
                Col::fixed_right("Archived").priority(2),
                Col::fixed_right("Synced").priority(1),
            ]);
            let mut htable = SmartTable::new(hcols);
            for h in &host_rows {
                let host_label = if h.is_local {
                    format!("{} (local)", h.host)
                } else {
                    h.host.clone()
                };
                let source = if h.is_local {
                    "local".to_string()
                } else {
                    h.ssh_target.clone().unwrap_or_else(|| "remote".to_string())
                };
                let synced = h
                    .last_sync
                    .map(|s| ui::fmt_relative_age(s * 1_000))
                    .unwrap_or_else(|| "-".to_string());
                let h_superseded = h.archived_sessions.saturating_sub(h.retained_sessions);
                let mut cells = vec![SmartCell::host(host_label)];
                if show_source {
                    cells.push(SmartCell::dim(source));
                }
                cells.extend([
                    SmartCell::provider_list(h.providers.clone()),
                    SmartCell::count(h.indexed_sessions as u64),
                    SmartCell::good(ui::fmt_count(h.live_sessions as u64)),
                    SmartCell::count(h.retained_sessions as u64),
                    SmartCell::count(h_superseded as u64),
                    SmartCell::dim(synced),
                ]);
                htable.add_row(cells);
            }
            println!("{htable}");
            htable.print_hidden_hint();
        }

        if !provider_rows.is_empty() {
            let show_failures = opts.deep
                || provider_rows
                    .iter()
                    .any(|r| r.parse_failures.unwrap_or(0) > 0);
            let latest_sync = provider_rows.iter().filter_map(|r| r.last_sync).max();
            let header_suffix = latest_sync
                .map(|s| {
                    format!(
                        "  {}",
                        ui::note(&format!("synced {}", ui::fmt_relative_age(s * 1_000)))
                    )
                })
                .unwrap_or_default();
            println!("\n{}{header_suffix}", ui::section_title("Local Providers"));

            let mut active_rows = Vec::new();
            let mut empty_names = Vec::new();
            for r in &provider_rows {
                if r.discovered_files == 0
                    && r.indexed_sessions == 0
                    && r.parse_failures.unwrap_or(0) == 0
                    && !opts.deep
                {
                    empty_names.push(r.provider.clone());
                } else {
                    active_rows.push(r);
                }
            }
            if active_rows.is_empty() {
                active_rows.extend(provider_rows.iter());
                empty_names.clear();
            }

            let empty_deep_view = opts.deep
                && retention.total_sessions == 0
                && active_rows
                    .iter()
                    .all(|r| r.discovered_files == 0 && r.indexed_sessions == 0);

            let mut cols = if empty_deep_view {
                vec![
                    Col::fixed("Provider"),
                    Col::fixed("Status"),
                    Col::flex_middle("Root", 24).max_width(54),
                ]
            } else {
                let mut c = vec![
                    Col::fixed("Provider"),
                    Col::flex_middle("Root", 14).max_width(34).priority(1),
                ];
                if opts.deep {
                    c.push(Col::fixed("Status").priority(1));
                }
                c.extend([
                    Col::fixed_right("Files").priority(1),
                    Col::fixed_right("Indexed"),
                    Col::fixed_right("Live"),
                    Col::fixed_right("Retained").priority(1),
                    Col::fixed_right("Archived").priority(2),
                ]);
                if show_failures {
                    c.push(Col::fixed_right("Parse Failures"));
                }
                c
            };

            let mut table = SmartTable::new(std::mem::take(&mut cols));
            for r in &active_rows {
                let p_superseded = r.archived_sessions.saturating_sub(r.retained_sessions);
                let mut cells = if empty_deep_view {
                    vec![
                        SmartCell::provider(&r.provider),
                        if r.enabled {
                            SmartCell::good("found")
                        } else {
                            SmartCell::dim("missing")
                        },
                        SmartCell::dim(ui::shorten_home(&r.root_dir)),
                    ]
                } else {
                    let mut c = vec![
                        SmartCell::provider(&r.provider),
                        SmartCell::dim(ui::shorten_home(&r.root_dir)),
                    ];
                    if opts.deep {
                        c.push(if r.enabled {
                            SmartCell::good("found")
                        } else {
                            SmartCell::dim("missing")
                        });
                    }
                    c.extend([
                        SmartCell::count(r.discovered_files as u64),
                        SmartCell::count(r.indexed_sessions as u64),
                        SmartCell::count(r.live_sessions as u64),
                        SmartCell::count(r.retained_sessions as u64),
                        SmartCell::count(p_superseded as u64),
                    ]);
                    if show_failures {
                        c.push(match r.parse_failures {
                            Some(0) => SmartCell::dim("0"),
                            Some(n) => SmartCell::bad(ui::fmt_count(n as u64)),
                            None => SmartCell::dim("-"),
                        });
                    }
                    c
                };
                table.add_row(std::mem::take(&mut cells));
            }
            println!("{table}");
            table.print_hidden_hint();
            if !opts.deep {
                let total_known = scriber::filter::ProviderKind::ALL.len();
                let missing_count = total_known.saturating_sub(provider_rows.len());
                let hidden_total = empty_names.len() + missing_count;
                if hidden_total > 0 {
                    let detail = match (empty_names.len(), missing_count) {
                        (e, m) if e > 0 && m > 0 => format!("{e} empty, {m} not installed"),
                        (e, 0) => format!("{e} empty"),
                        (0, m) => format!("{m} not installed"),
                        _ => String::new(),
                    };
                    ui::print_advisory_note(&format!(
                        "{hidden_total} inactive {} hidden ({detail}) · --deep for all {total_known}.",
                        ui::plural(hidden_total as u64, "provider", "providers"),
                    ));
                }
            }
        }
        return Ok(());
    }

    if opts.json {
        let mut payload = serde_json::Map::new();
        if let Some(n) = data.indexed_count {
            payload.insert(count_key.to_string(), serde_json::json!(n));
        }
        if let Some(n) = data.pruned_count {
            payload.insert("pruned_sessions".to_string(), serde_json::json!(n));
        }
        if let Some(n) = data.reassigned_count {
            payload.insert("reassigned_sessions".to_string(), serde_json::json!(n));
        }
        if let Some(m) = data.merge_report {
            payload.insert("merge".to_string(), serde_json::json!(m));
        }
        if !data.remote_reports.is_empty() {
            payload.insert(
                "remotes".to_string(),
                serde_json::json!(data.remote_reports),
            );
        } else if !data.remote_outcomes.is_empty() {
            payload.insert(
                "remotes".to_string(),
                serde_json::json!(data.remote_outcomes),
            );
        }
        if data.vacuumed {
            payload.insert("vacuumed".to_string(), serde_json::json!(true));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::Value::Object(payload))?
        );
    }

    Ok(())
}
