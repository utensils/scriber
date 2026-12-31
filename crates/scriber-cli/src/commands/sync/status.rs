use anyhow::Result;
use chrono::DateTime;

use crate::ui::{self, Col, SmartCell, SmartTable};
use scriber::index::MergeReport;
use scriber::remote::{RemoteSyncOutcome, RemoteSyncReport};

use super::SyncOptions;

pub(super) struct FinishPayload<'a> {
    pub(super) indexed_count: Option<usize>,
    pub(super) pruned_count: Option<usize>,
    pub(super) reassigned_count: Option<usize>,
    pub(super) merge_report: Option<&'a MergeReport>,
    pub(super) remote_reports: &'a [RemoteSyncReport],
    pub(super) remote_outcomes: &'a [RemoteSyncOutcome],
    pub(super) vacuumed: bool,
}

pub(super) fn finish_sync(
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
            if opts.deep {
                let drifted = idx.check_rollup_drift()?;
                payload["rollup_drift_sessions"] = serde_json::json!(drifted);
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
            if opts.deep {
                let drifted = idx.check_rollup_drift()?;
                if drifted == 0 {
                    ui::print_advisory_note("Rollup integrity: OK (0 drifted sessions).");
                } else {
                    ui::print_advisory_note(&format!(
                        "Rollup integrity: {drifted} drifted {} detected — run `scriber sync --rebuild` to repair.",
                        ui::plural(drifted as u64, "session", "sessions"),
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
