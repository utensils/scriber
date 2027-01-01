use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::Local;
use serde_json::Value;

use crate::ui;
use scriber::index::IndexStore;
use scriber::providers::enabled_default;
use scriber::remote::{remotes_config, sync_remote_targets_best_effort};

mod alerts;

pub use alerts::{BudgetAlertEvent, evaluate_budget_alerts};
use alerts::{ResolvedAlertConfig, poll_watch_alerts, resolve_alert_config, run_check_alerts};

const MIN_REMOTE_INTERVAL_SECS: u64 = 30;

pub struct WatchOptions<'a> {
    pub raw: bool,
    pub follow: Option<&'a str>,
    pub budget: Option<f64>,
    pub alert_thresholds: Vec<f64>,
    pub alert_cmd: Option<&'a str>,
    pub notify: bool,
    pub check_alerts: bool,
    pub alert_interval_secs: u64,
    pub remotes: bool,
    pub remote_interval_secs: u64,
    pub sync_only: bool,
    pub json: bool,
}

fn validate_watch_options(opts: &WatchOptions<'_>) -> Result<()> {
    if opts.remote_interval_secs == 0 {
        bail!("--remote-interval must be a positive number of seconds");
    }
    if opts.sync_only && opts.check_alerts {
        bail!("--sync-only and --check-alerts cannot be combined");
    }
    if opts.sync_only && opts.follow.is_some() {
        bail!("--sync-only and --follow cannot be combined");
    }
    Ok(())
}

pub(super) fn poll_watch_remotes_on(idx: &mut IndexStore, quiet_info: bool) {
    let ts = Local::now().format("%H:%M:%S").to_string();
    let cfg = match remotes_config() {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "{} {} failed to load remotes.json: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[remote sync]")
            );
            return;
        }
    };
    let targets = cfg.auto_sync_targets();
    if targets.is_empty() {
        return;
    }
    let outcomes = sync_remote_targets_best_effort(idx, &targets);
    let mut info_parts = Vec::new();
    for outcome in &outcomes {
        if let Some(ref rep) = outcome.report {
            for warn in &rep.warnings {
                eprintln!(
                    "{} {} {}: {warn}",
                    ui::timestamp(&ts),
                    ui::level_warn("[remote sync]"),
                    rep.host
                );
            }
            if !quiet_info {
                info_parts.push(format!("{}: {} updated", rep.host, rep.updated_sessions));
            }
        } else if let Some(ref err) = outcome.error {
            eprintln!(
                "{} {} {} failed: {err}",
                ui::timestamp(&ts),
                ui::level_warn("[remote sync]"),
                outcome.host
            );
        }
    }
    if !quiet_info && !info_parts.is_empty() {
        eprintln!(
            "{} {} {}",
            ui::timestamp(&ts),
            ui::level_debug("[remote sync]"),
            info_parts.join(", ")
        );
    }
}

fn poll_watch_remotes() {
    match IndexStore::open() {
        Ok(mut idx) => poll_watch_remotes_on(&mut idx, false),
        Err(err) => {
            let ts = Local::now().format("%H:%M:%S").to_string();
            eprintln!(
                "{} {} failed to open index: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[remote sync]")
            );
        }
    }
}

fn spawn_background_maintenance_if_idle(
    in_flight: &Arc<AtomicBool>,
    do_remotes: bool,
    alert_cfg: Option<(f64, ResolvedAlertConfig)>,
    last_remote_done: &Arc<Mutex<Option<Instant>>>,
    last_alert_done: &Arc<Mutex<Option<Instant>>>,
) {
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let flag = Arc::clone(in_flight);
    let remote_done = Arc::clone(last_remote_done);
    let alert_done = Arc::clone(last_alert_done);
    thread::spawn(move || {
        // Sync remotes BEFORE evaluating budget alerts so thresholds reflect
        // fresh multi-host spend, and keep all SQLite/SSH lock waits completely
        // off the log-tailing thread. Stamp completion times AFTER work finishes
        // so the next interval is measured from completion (avoiding 300s/600s slip).
        if do_remotes {
            poll_watch_remotes();
            if let Ok(mut guard) = remote_done.lock() {
                *guard = Some(Instant::now());
            }
        }
        if let Some((budget, cfg)) = alert_cfg {
            poll_watch_alerts(budget, &cfg);
            if let Ok(mut guard) = alert_done.lock() {
                *guard = Some(Instant::now());
            }
        }
        flag.store(false, Ordering::Release);
    });
}

fn poll_local_sync() {
    let ts = Local::now().format("%H:%M:%S").to_string();
    let providers = match enabled_default() {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "{} {} failed to discover providers: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[sync]")
            );
            return;
        }
    };
    match IndexStore::open() {
        Ok(mut idx) => {
            if let Err(err) = idx.ensure_fresh(&providers) {
                eprintln!(
                    "{} {} local refresh failed: {err:#}",
                    ui::timestamp(&ts),
                    ui::level_warn("[sync]")
                );
            }
        }
        Err(err) => {
            eprintln!(
                "{} {} failed to open index: {err:#}",
                ui::timestamp(&ts),
                ui::level_warn("[sync]")
            );
        }
    }
}

fn print_watch_banners(
    opts: &WatchOptions<'_>,
    alerts: &ResolvedAlertConfig,
    remote_interval: Duration,
) {
    if alerts.alerts_active {
        if let Some(budget) = alerts.budget_usd {
            eprintln!(
                "Budget alerts enabled: {} monthly (thresholds: {}%)",
                ui::fmt_cost(budget),
                alerts
                    .thresholds
                    .iter()
                    .map(|t| format!("{t:.0}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        } else {
            eprintln!(
                "{} alert flags/config are set without a budget — pass --budget <USD> or set monthly_budget_usd in config.json",
                ui::level_warn("warning:")
            );
        }
    }
    if opts.remotes {
        match remotes_config() {
            Ok(cfg) => {
                let count = cfg.auto_sync_targets().len();
                if count == 0 {
                    eprintln!(
                        "{} --remotes enabled, but remotes.json has no hosts with auto_sync enabled — configure ~/.scriber/remotes.json",
                        ui::level_warn("warning:")
                    );
                } else {
                    eprintln!(
                        "Remote sync enabled: every {}s ({count} host(s) from remotes.json)",
                        remote_interval.as_secs()
                    );
                }
            }
            Err(err) => {
                eprintln!(
                    "{} --remotes enabled, but failed to read remotes.json: {err:#}",
                    ui::level_warn("warning:")
                );
            }
        }
    }
}

fn run_sync_only_loop(
    opts: &WatchOptions<'_>,
    alerts: &ResolvedAlertConfig,
    alert_interval: Duration,
    remote_interval: Duration,
) -> Result<()> {
    // Fail fast on a corrupt/unreadable index or broken provider config
    // instead of looping silently.
    let _ = enabled_default()?;
    let _ = IndexStore::open()?;

    eprintln!(
        "Running background sync loop (checking local freshness every {}s; Ctrl-C to exit)",
        alert_interval.as_secs()
    );
    print_watch_banners(opts, alerts, remote_interval);

    let mut last_local_check: Option<Instant> = None;
    let mut last_remote_sync: Option<Instant> = None;

    loop {
        // Sync remotes BEFORE evaluating budget alerts so thresholds always
        // reflect fresh multi-host spend.
        if opts.remotes
            && last_remote_sync
                .map(|t| t.elapsed() >= remote_interval)
                .unwrap_or(true)
        {
            poll_watch_remotes();
            last_remote_sync = Some(Instant::now());
        }

        if last_local_check
            .map(|t| t.elapsed() >= alert_interval)
            .unwrap_or(true)
        {
            if alerts.alerts_active
                && let Some(budget) = alerts.budget_usd
            {
                poll_watch_alerts(budget, alerts);
            } else {
                poll_local_sync();
            }
            last_local_check = Some(Instant::now());
        }

        thread::sleep(Duration::from_secs(1));
    }
}

pub fn run(opts: WatchOptions<'_>) -> Result<()> {
    validate_watch_options(&opts)?;
    let alerts = resolve_alert_config(&opts)?;

    if opts.check_alerts {
        return run_check_alerts(&opts, &alerts);
    }

    let alert_interval = Duration::from_secs(opts.alert_interval_secs.max(5));
    let remote_interval =
        Duration::from_secs(opts.remote_interval_secs.max(MIN_REMOTE_INTERVAL_SECS));

    if opts.sync_only {
        return run_sync_only_loop(&opts, &alerts, alert_interval, remote_interval);
    }

    let path = match opts.follow {
        Some(p) => PathBuf::from(p),
        None => default_debug_log()?,
    };

    eprintln!(
        "Watching {} (Ctrl-C to exit)",
        ui::timestamp(&ui::shorten_home(&path.display().to_string()))
    );
    print_watch_banners(&opts, &alerts, remote_interval);
    if !path.exists() {
        eprintln!(
            "{}  {}",
            ui::timestamp("waiting for"),
            ui::timestamp("claude --debug-file <path>"),
        );
    }

    let mut pos: u64 = file_len(&path);
    // Accumulate raw bytes; split on '\n' at the byte level so multi-byte
    // UTF-8 codepoints that straddle a read boundary stay intact.
    let mut leftover: Vec<u8> = Vec::new();
    let last_alert_done: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let last_remote_done: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let maintenance_in_flight = Arc::new(AtomicBool::new(false));

    loop {
        // Run both remote sync and budget alert evaluation off the tailing
        // thread so SSH/rsync or SQLite index locks never freeze log streaming
        // or miss file truncations.
        if !maintenance_in_flight.load(Ordering::Acquire) {
            let remotes_due = opts.remotes
                && last_remote_done
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .map(|t| t.elapsed() >= remote_interval)
                    .unwrap_or(true);
            let alerts_due = alerts.alerts_active
                && alerts.budget_usd.is_some()
                && last_alert_done
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .map(|t| t.elapsed() >= alert_interval)
                    .unwrap_or(true);
            if remotes_due || alerts_due {
                let alert_payload = if alerts_due {
                    alerts.budget_usd.map(|b| (b, alerts.clone()))
                } else {
                    None
                };
                spawn_background_maintenance_if_idle(
                    &maintenance_in_flight,
                    remotes_due,
                    alert_payload,
                    &last_remote_done,
                    &last_alert_done,
                );
            }
        }

        let len = file_len(&path);
        if len < pos {
            eprintln!(
                "\n{}  {}",
                ui::banner("─── new session"),
                ui::timestamp(&ui::shorten_home(&path.display().to_string()))
            );
            pos = 0;
            leftover.clear();
        }
        if len > pos
            && let Ok(mut f) = fs::File::open(&path)
            && f.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = Vec::new();
            if f.read_to_end(&mut buf).is_ok() {
                pos += buf.len() as u64;
                leftover.extend_from_slice(&buf);
                for line in lines_from_leftover(&mut leftover, opts.raw) {
                    println!("{line}");
                }
            }
        }

        thread::sleep(Duration::from_millis(500));
    }
}

fn default_debug_log() -> Result<PathBuf> {
    default_debug_log_under(&scriber::scriber_dir()?)
}

fn default_debug_log_under(state_dir: &Path) -> Result<PathBuf> {
    let dir = state_dir.join("debug");
    fs::create_dir_all(&dir)?;
    Ok(dir.join("latest.log"))
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Extract every complete (`\n`-terminated) line from `buf` and return them
/// formatted for display. Any trailing partial line stays in `buf` for the
/// next poll. Operates on raw bytes so multi-byte UTF-8 codepoints that
/// straddle chunk boundaries survive intact.
fn lines_from_leftover(buf: &mut Vec<u8>, raw: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..buf.len() {
        if buf[i] == b'\n' {
            let line = String::from_utf8_lossy(&buf[start..i]);
            if !line.trim().is_empty() {
                out.push(if raw {
                    line.into_owned()
                } else {
                    format_line(&line)
                });
            }
            start = i + 1;
        }
    }
    if start > 0 {
        buf.drain(..start);
    }
    out
}

fn format_line(line: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(line) {
        format_json_line(&v, line)
    } else {
        ui::classify_text_line(line)
    }
}

fn format_json_line(v: &Value, raw_line: &str) -> String {
    let ts = v["timestamp"]
        .as_str()
        .or_else(|| v["ts"].as_str())
        .unwrap_or("");
    let ts_short = shorten_ts(ts);

    // Session JSONL record style (has a "type" field)
    if let Some(record_type) = v["type"].as_str() {
        if record_type == "system" {
            let dur = v["durationMs"].as_u64().unwrap_or(0);
            let suffix = if dur > 0 {
                format!(" {dur}ms")
            } else {
                String::new()
            };
            return format!(
                "{} [{}]{}",
                ui::timestamp(ts_short),
                ui::level_debug("system"),
                ui::level_debug(&suffix)
            );
        }
        return format!(
            "{} [{}]",
            ui::timestamp(ts_short),
            ui::record_type(record_type)
        );
    }

    // Structured log style (level + message)
    let level = v["level"]
        .as_str()
        .or_else(|| v["severity"].as_str())
        .unwrap_or("info");
    let msg = v["message"]
        .as_str()
        .or_else(|| v["msg"].as_str())
        .unwrap_or(raw_line);

    let (level_s, msg_s) = match level.to_lowercase().as_str() {
        "error" | "fatal" | "critical" => (ui::level_error(level), ui::level_error(msg)),
        "warn" | "warning" => (ui::level_warn(level), ui::level_warn(msg)),
        "debug" | "trace" => (ui::level_debug(level), ui::level_debug(msg)),
        _ => (level.to_string(), msg.to_string()),
    };

    if ts_short.is_empty() {
        format!("[{level_s}] {msg_s}")
    } else {
        format!("{} [{}] {}", ui::timestamp(ts_short), level_s, msg_s)
    }
}

fn shorten_ts(ts: &str) -> &str {
    // Extract HH:MM:SS from "YYYY-MM-DDTHH:MM:SS..." or "YYYY-MM-DD HH:MM:SS..."
    if ts.len() >= 19 && ts.is_char_boundary(11) && ts.is_char_boundary(19) {
        &ts[11..19]
    } else if ts.len() >= 8 && ts.is_char_boundary(8) {
        &ts[..8]
    } else {
        ts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn shorten_ts_iso_with_t_separator() {
        assert_eq!(shorten_ts("2026-04-18T12:34:56.789Z"), "12:34:56");
    }

    #[test]
    fn shorten_ts_iso_with_space_separator() {
        assert_eq!(shorten_ts("2026-04-18 12:34:56.789"), "12:34:56");
    }

    #[test]
    fn shorten_ts_short_input_returned_as_is() {
        assert_eq!(shorten_ts("12:34:56"), "12:34:56");
        assert_eq!(shorten_ts(""), "");
        assert_eq!(shorten_ts("abc"), "abc");
    }

    #[test]
    fn format_line_handles_structured_json_log() {
        let line = r#"{"timestamp":"2026-04-18T12:34:56.000Z","level":"error","message":"boom"}"#;
        let out = strip_ansi(&format_line(line));
        assert!(out.contains("12:34:56"), "got: {out}");
        assert!(out.contains("error"), "got: {out}");
        assert!(out.contains("boom"), "got: {out}");
    }

    #[test]
    fn format_line_handles_alt_field_names() {
        let line = r#"{"ts":"2026-04-18T09:00:00.000Z","severity":"warn","msg":"slow"}"#;
        let out = strip_ansi(&format_line(line));
        assert!(out.contains("09:00:00"));
        assert!(out.contains("warn"));
        assert!(out.contains("slow"));
    }

    #[test]
    fn format_line_missing_timestamp_omits_ts_prefix() {
        let line = r#"{"level":"info","message":"hello"}"#;
        let out = strip_ansi(&format_line(line));
        assert!(out.starts_with("[info] hello"), "got: {out}");
    }

    #[test]
    fn format_line_session_record_types() {
        for (record_type, ts) in [
            ("user", "2026-04-18T12:00:00.000Z"),
            ("assistant", "2026-04-18T12:00:01.000Z"),
            ("other", "2026-04-18T12:00:02.000Z"),
        ] {
            let line = format!(r#"{{"type":"{record_type}","timestamp":"{ts}"}}"#);
            let out = strip_ansi(&format_line(line.as_str()));
            assert!(out.contains(record_type), "type={record_type} got: {out}");
            assert!(out.contains(&ts[11..19]), "type={record_type} got: {out}");
        }
    }

    #[test]
    fn format_line_system_record_includes_duration() {
        let line = r#"{"type":"system","timestamp":"2026-04-18T12:00:00.000Z","durationMs":250}"#;
        let out = strip_ansi(&format_line(line));
        assert!(out.contains("system"));
        assert!(out.contains("250ms"), "got: {out}");
    }

    #[test]
    fn format_line_system_record_omits_zero_duration() {
        let line = r#"{"type":"system","timestamp":"2026-04-18T12:00:00.000Z"}"#;
        let out = strip_ansi(&format_line(line));
        assert!(out.contains("system"));
        assert!(!out.contains("ms"), "got: {out}");
    }

    #[test]
    fn format_line_falls_back_to_classify_for_non_json() {
        assert_eq!(
            strip_ansi(&format_line("plain log line")),
            strip_ansi(&ui::classify_text_line("plain log line")),
        );
    }

    #[test]
    fn lines_from_leftover_splits_complete_lines() {
        let mut buf = b"a\nb\nc\n".to_vec();
        let lines = lines_from_leftover(&mut buf, true);
        assert_eq!(lines, vec!["a", "b", "c"]);
        assert!(buf.is_empty());
    }

    #[test]
    fn lines_from_leftover_buffers_partial_line() {
        let mut buf = b"hello wor".to_vec();
        let first = lines_from_leftover(&mut buf, true);
        assert!(first.is_empty());
        assert_eq!(buf, b"hello wor");

        buf.extend_from_slice(b"ld\nnext\n");
        let second = lines_from_leftover(&mut buf, true);
        assert_eq!(second, vec!["hello world", "next"]);
        assert!(buf.is_empty());
    }

    #[test]
    fn lines_from_leftover_preserves_utf8_across_chunks() {
        let mut buf = vec![b'a', 0xC3];
        let first = lines_from_leftover(&mut buf, true);
        assert!(first.is_empty());
        buf.push(0xA9);
        buf.push(b'\n');
        let second = lines_from_leftover(&mut buf, true);
        assert_eq!(second, vec!["aé"]);
    }

    #[test]
    fn lines_from_leftover_skips_blank_lines() {
        let mut buf = b"a\n\n   \nb\n".to_vec();
        let lines = lines_from_leftover(&mut buf, true);
        assert_eq!(lines, vec!["a", "b"]);
    }

    #[test]
    fn lines_from_leftover_raw_vs_formatted() {
        let json = br#"{"level":"error","message":"boom"}
"#;
        let mut buf1 = json.to_vec();
        let raw = lines_from_leftover(&mut buf1, true);
        let mut buf2 = json.to_vec();
        let formatted = lines_from_leftover(&mut buf2, false);

        assert_eq!(raw.len(), 1);
        assert_eq!(formatted.len(), 1);
        assert!(raw[0].contains("{\"level\""));
        assert!(!raw[0].contains('\x1b'));
        assert!(
            strip_ansi(&formatted[0]).contains("boom"),
            "got: {}",
            formatted[0]
        );
    }

    #[test]
    fn lines_from_leftover_trailing_newline() {
        let mut buf = b"a\n".to_vec();
        lines_from_leftover(&mut buf, true);
        assert!(buf.is_empty());

        buf.extend_from_slice(b"b");
        lines_from_leftover(&mut buf, true);
        assert_eq!(buf, b"b");

        buf.extend_from_slice(b"\n");
        let lines = lines_from_leftover(&mut buf, true);
        assert_eq!(lines, vec!["b"]);
        assert!(buf.is_empty());
    }

    #[test]
    fn file_len_missing_file_returns_zero() {
        let p = Path::new("/definitely/not/a/real/path/scriber-watch-test-xyz");
        assert_eq!(file_len(p), 0);
    }

    #[test]
    fn file_len_reports_size() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut f = std::fs::File::create(tmp.path()).unwrap();
        f.write_all(b"hello").unwrap();
        assert_eq!(file_len(tmp.path()), 5);
    }

    #[test]
    fn default_debug_log_creates_dir_and_returns_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = default_debug_log_under(tmp.path()).unwrap();
        assert_eq!(path, tmp.path().join("debug/latest.log"));
        assert!(path.parent().unwrap().is_dir());
    }

    #[test]
    fn validate_watch_options_rejects_zero_remote_interval_and_conflicts() {
        let base = WatchOptions {
            raw: false,
            follow: None,
            budget: None,
            alert_thresholds: vec![],
            alert_cmd: None,
            notify: false,
            check_alerts: false,
            alert_interval_secs: 300,
            remotes: true,
            remote_interval_secs: 0,
            sync_only: false,
            json: false,
        };
        assert!(validate_watch_options(&base).is_err());

        let conflict_check = WatchOptions {
            remote_interval_secs: 900,
            sync_only: true,
            check_alerts: true,
            ..base
        };
        assert!(validate_watch_options(&conflict_check).is_err());

        let conflict_follow = WatchOptions {
            follow: Some("/tmp/x.log"),
            check_alerts: false,
            ..conflict_check
        };
        assert!(validate_watch_options(&conflict_follow).is_err());

        let valid_daemon = WatchOptions {
            follow: None,
            ..conflict_follow
        };
        assert!(validate_watch_options(&valid_daemon).is_ok());
    }
}
