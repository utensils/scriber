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

#[test]
fn collect_watch_banners_warns_on_missing_budget_and_empty_remotes() {
    let opts = WatchOptions {
        raw: false,
        follow: None,
        budget: None,
        alert_thresholds: vec![],
        alert_cmd: None,
        notify: true,
        check_alerts: false,
        alert_interval_secs: 300,
        remotes: true,
        remote_interval_secs: 900,
        sync_only: true,
        json: false,
    };
    let alerts = ResolvedAlertConfig {
        budget_usd: None,
        thresholds: vec![75.0, 90.0, 100.0],
        alert_cmd: None,
        notify: true,
        alerts_active: true,
    };
    let lines = collect_watch_banners(
        &opts,
        &alerts,
        Duration::from_secs(900),
        "/custom/remotes.json",
        Ok(0),
    );
    let joined = lines.join("\n");
    assert!(
        joined.contains("without a budget"),
        "expected missing budget warning: {joined}"
    );
    assert!(
        joined.contains("/custom/remotes.json") && joined.contains("no hosts with auto_sync"),
        "expected custom remotes path warning: {joined}"
    );

    let with_hosts = collect_watch_banners(
        &opts,
        &alerts,
        Duration::from_secs(900),
        "/custom/remotes.json",
        Ok(2),
    );
    assert!(
        with_hosts
            .iter()
            .any(|l| l.contains("2 host(s) from /custom/remotes.json")),
        "expected host count + custom path: {with_hosts:?}"
    );
}
