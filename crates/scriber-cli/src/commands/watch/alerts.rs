use std::process::{Command, Stdio};

use anyhow::{Result, bail};
use chrono::{Datelike, Local, NaiveDate};
use serde_json::{Value, json};

use super::WatchOptions;
use crate::ui;
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::enabled_default;
use scriber::time_utils::local_day_start_ms;

const DEFAULT_ALERT_THRESHOLDS: &[f64] = &[75.0, 90.0, 100.0];

#[derive(Debug, Clone)]
pub struct BudgetAlertEvent {
    pub month: String,
    pub threshold_pct: f64,
    pub used_pct: f64,
    pub spent_usd: f64,
    pub budget_usd: f64,
    pub projected_month_end_usd: f64,
    pub newly_triggered: bool,
}

impl BudgetAlertEvent {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "month": self.month,
            "threshold_pct": self.threshold_pct,
            "used_pct": self.used_pct,
            "spent_usd": self.spent_usd,
            "budget_usd": self.budget_usd,
            "projected_month_end_usd": self.projected_month_end_usd,
            "newly_triggered": self.newly_triggered,
        })
    }
}

#[derive(Clone)]
pub(super) struct ResolvedAlertConfig {
    pub budget_usd: Option<f64>,
    pub thresholds: Vec<f64>,
    pub alert_cmd: Option<String>,
    pub notify: bool,
    pub alerts_active: bool,
}

pub(super) fn resolve_alert_config(opts: &WatchOptions<'_>) -> Result<ResolvedAlertConfig> {
    let cfg = scriber::config::source_config().unwrap_or_default();
    let cfg_has_watch_alerts = cfg.watch_alerts.is_some();
    let cfg_alerts = cfg.watch_alerts.unwrap_or_default();
    let budget_usd = opts.budget.or(cfg.monthly_budget_usd);
    let mut thresholds = if !opts.alert_thresholds.is_empty() {
        opts.alert_thresholds.clone()
    } else if !cfg_alerts.thresholds_pct.is_empty() {
        cfg_alerts.thresholds_pct.clone()
    } else {
        DEFAULT_ALERT_THRESHOLDS.to_vec()
    };
    for &t in &thresholds {
        if !t.is_finite() || t <= 0.0 {
            bail!("--alert-threshold values must be positive numbers (got {t})");
        }
    }
    thresholds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    thresholds.dedup();

    let alert_cmd = opts.alert_cmd.map(ToOwned::to_owned).or(cfg_alerts.command);
    let notify = opts.notify || cfg_alerts.notify;
    let alerts_active = opts.check_alerts
        || opts.budget.is_some()
        || !opts.alert_thresholds.is_empty()
        || cfg_has_watch_alerts
        || alert_cmd.is_some()
        || notify;

    if let Some(b) = budget_usd
        && (!b.is_finite() || b <= 0.0)
    {
        bail!("--budget must be a positive number");
    }

    Ok(ResolvedAlertConfig {
        budget_usd,
        thresholds,
        alert_cmd,
        notify,
        alerts_active,
    })
}

pub(super) fn run_check_alerts(
    opts: &WatchOptions<'_>,
    alerts: &ResolvedAlertConfig,
) -> Result<()> {
    let Some(budget) = alerts.budget_usd else {
        bail!("--check-alerts requires --budget <USD> or monthly_budget_usd in config.json");
    };
    let providers = enabled_default()?;
    let mut idx = crate::commands::open_fresh_index(&providers)?;
    if opts.remotes {
        super::poll_watch_remotes_on(&mut idx, opts.json);
    }
    let events = evaluate_budget_alerts(
        &mut idx,
        budget,
        &alerts.thresholds,
        alerts.alert_cmd.as_deref(),
        alerts.notify,
    )?;
    if opts.json {
        let arr: Vec<Value> = events.iter().map(BudgetAlertEvent::to_json).collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
    } else if events.is_empty() {
        println!("No monthly budget thresholds crossed.");
    } else {
        for ev in &events {
            let status = if ev.newly_triggered {
                "TRIGGERED"
            } else {
                "already fired"
            };
            println!(
                "[budget alert: {status}] {} crossed {:.0}% ({:.1}% used: {} / {}, projected {})",
                ev.month,
                ev.threshold_pct,
                ev.used_pct,
                ui::fmt_cost(ev.spent_usd),
                ui::fmt_cost(ev.budget_usd),
                ui::fmt_cost(ev.projected_month_end_usd),
            );
        }
    }
    Ok(())
}

pub(super) fn poll_watch_alerts(budget: f64, alerts: &ResolvedAlertConfig) {
    let ts = Local::now().format("%H:%M:%S").to_string();
    let providers = match enabled_default() {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "{} {} failed to discover providers: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[budget alert]")
            );
            return;
        }
    };
    let mut idx = match IndexStore::open() {
        Ok(i) => i,
        Err(err) => {
            eprintln!(
                "{} {} failed to open index: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[budget alert]")
            );
            return;
        }
    };
    if let Err(err) = idx.ensure_fresh(&providers) {
        eprintln!(
            "{} {} local refresh failed: {err:#}",
            ui::timestamp(&ts),
            ui::level_warn("[budget alert]")
        );
    }
    match evaluate_budget_alerts(
        &mut idx,
        budget,
        &alerts.thresholds,
        alerts.alert_cmd.as_deref(),
        alerts.notify,
    ) {
        Ok(events) => {
            for ev in events.into_iter().filter(|e| e.newly_triggered) {
                eprintln!(
                    "{} {} crossed {:.0}% ({:.1}% used: {} / {}, projected {})",
                    ui::level_warn("[budget alert]"),
                    ev.month,
                    ev.threshold_pct,
                    ev.used_pct,
                    ui::fmt_cost(ev.spent_usd),
                    ui::fmt_cost(ev.budget_usd),
                    ui::fmt_cost(ev.projected_month_end_usd),
                );
            }
        }
        Err(err) => {
            eprintln!(
                "{} {} evaluation failed: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[budget alert]")
            );
        }
    }
}

/// Evaluate current month's spend against `thresholds` (% of `budget_usd`),
/// persisting fired keys in `IndexStore` `meta` so each threshold fires at most
/// once per calendar month (per configured budget).
pub fn evaluate_budget_alerts(
    idx: &mut IndexStore,
    budget_usd: f64,
    thresholds: &[f64],
    alert_cmd: Option<&str>,
    notify: bool,
) -> Result<Vec<BudgetAlertEvent>> {
    if !budget_usd.is_finite() || budget_usd <= 0.0 {
        bail!("budget_usd must be a positive finite number");
    }
    let today = Local::now().date_naive();
    let month_key = today.format("%Y-%m").to_string();
    let month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let next_month = if today.month() == 12 {
        NaiveDate::from_ymd_opt(today.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(today.year(), today.month() + 1, 1)
    }
    .unwrap_or(today);
    let days_in_month = (next_month - month_start).num_days().max(1) as f64;
    let day_of_month = today.day().max(1) as f64;
    let month_start_ms = local_day_start_ms(month_start);
    let month_filter = ResolvedFilter {
        since_ms: Some(month_start_ms),
        ..Default::default()
    };

    let totals = idx.query_spend_totals(None, &month_filter)?;
    let used_pct = (totals.total_cost / budget_usd) * 100.0;
    let projected = (totals.total_cost / day_of_month) * days_in_month;

    let mut events = Vec::new();
    for &threshold in thresholds {
        if used_pct < threshold {
            continue;
        }
        // Include budget and exact threshold value so raising the monthly budget
        // mid-month or configuring close fractional thresholds never collides.
        let meta_key = format!("watch_alert:{month_key}:{budget_usd:.2}:{threshold}");
        let newly_triggered = idx.meta_get_value(&meta_key).is_none();
        let event = BudgetAlertEvent {
            month: month_key.clone(),
            threshold_pct: threshold,
            used_pct,
            spent_usd: totals.total_cost,
            budget_usd,
            projected_month_end_usd: projected,
            newly_triggered,
        };
        if newly_triggered {
            let cmd_ok = match alert_cmd {
                Some(cmd) => run_alert_command(cmd, &event),
                None => true,
            };
            if notify {
                send_desktop_notification(&event);
            }
            if cmd_ok {
                idx.meta_set_value(&meta_key, &format!("{used_pct:.2}"))?;
            }
        }
        events.push(event);
    }
    Ok(events)
}

fn run_alert_command(cmd: &str, ev: &BudgetAlertEvent) -> bool {
    let mut command = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    // Route child stdout to stderr (via null/stderr) so `--check-alerts --json`
    // stdout is never corrupted by alert hook echo/logging output.
    match command
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .env("SCRIBER_ALERT_MONTH", &ev.month)
        .env(
            "SCRIBER_ALERT_THRESHOLD_PCT",
            format!("{:.2}", ev.threshold_pct),
        )
        .env("SCRIBER_ALERT_USED_PCT", format!("{:.2}", ev.used_pct))
        .env("SCRIBER_ALERT_SPENT_USD", format!("{:.4}", ev.spent_usd))
        .env("SCRIBER_ALERT_BUDGET_USD", format!("{:.4}", ev.budget_usd))
        .env(
            "SCRIBER_ALERT_PROJECTED_USD",
            format!("{:.4}", ev.projected_month_end_usd),
        )
        .status()
    {
        Ok(status) if status.success() => true,
        Ok(status) => {
            eprintln!("warning: budget alert command exited with {status}");
            false
        }
        Err(err) => {
            eprintln!("warning: failed to spawn budget alert command: {err}");
            false
        }
    }
}

fn send_desktop_notification(ev: &BudgetAlertEvent) {
    let body = format!(
        "{} crossed {:.0}% of {} monthly budget ({:.1}% used, {} spent)",
        ev.month,
        ev.threshold_pct,
        ui::fmt_cost(ev.budget_usd),
        ev.used_pct,
        ui::fmt_cost(ev.spent_usd),
    );
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title \"scriber budget alert\"",
                "-e",
                "end run",
                "--",
                &body,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("notify-send")
            .args(["scriber budget alert", &body])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = body;
    }
}
