use chrono::{DateTime, Datelike, Local, Utc};

use super::text::truncate_end;
use super::{exact_numbers, is_piped};

/// Collapse long string lists cleanly (`"claude, codex +11"`).
pub fn fmt_list(items: &[String], max_shown: usize) -> String {
    if items.is_empty() {
        return "-".to_string();
    }
    let show = max_shown.max(1).min(items.len());
    let head = items[..show].join(", ");
    let rem = items.len() - show;
    if rem > 0 {
        format!("{head} +{rem}")
    } else {
        head
    }
}

pub fn fmt_short_id(id: Option<&str>) -> String {
    match id {
        Some(s) if !s.is_empty() => s.chars().take(8).collect(),
        _ => "-".to_string(),
    }
}

pub fn fmt_pr(number: i64) -> String {
    format!("#{number}")
}

/// Strip redundant vendor prefixes (`claude-`, `anthropic/`, `openai-codex/`,
/// `openai/`, `google/`) consistently across all views so model names stay
/// compact and pasteable into `--model`.
pub fn fmt_model_short(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    let no_vendor = trimmed
        .strip_prefix("anthropic/")
        .or_else(|| trimmed.strip_prefix("openai-codex/"))
        .or_else(|| trimmed.strip_prefix("openai/"))
        .or_else(|| trimmed.strip_prefix("google/"))
        .unwrap_or(trimmed);
    no_vendor
        .strip_prefix("claude-")
        .unwrap_or(no_vendor)
        .to_string()
}

/// Clean non-redundant model display for `cost --by model`:
/// `"Opus"` + `"claude-opus-5-5"` -> `"Opus (5-5)"`
/// `"Sol"` + `"gpt-5.6-sol"` -> `"Sol (gpt-5.6)"`
/// `"GPT-5"` + `"openai-codex/gpt-5.5"` -> `"GPT-5 (gpt-5.5)"`
pub fn fmt_model_with_family(family: &str, raw: &str) -> String {
    if raw.is_empty() {
        return family.to_string();
    }
    let short = fmt_model_short(raw);
    let fam_lower = family.to_ascii_lowercase();
    let short_lower = short.to_ascii_lowercase();

    // Strip redundant leading `<family>-` (e.g. `opus-5-5` -> `5-5`, `fable-5` -> `5`)
    if let Some(rest) = short_lower.strip_prefix(&format!("{fam_lower}-"))
        && !rest.is_empty()
    {
        let orig_rest = &short[fam_lower.len() + 1..];
        return format!("{family} ({orig_rest})");
    }
    // Strip redundant trailing `-<family>` (e.g. `gpt-5.6-sol` -> `gpt-5.6`, `gpt-6.3-astra` -> `gpt-6.3`)
    if let Some(rest) = short_lower.strip_suffix(&format!("-{fam_lower}"))
        && !rest.is_empty()
    {
        let orig_rest = &short[..short.len() - fam_lower.len() - 1];
        return format!("{family} ({orig_rest})");
    }
    if short_lower == fam_lower {
        return family.to_string();
    }
    format!("{family} ({short})")
}

/// Format a millisecond UTC timestamp cleanly in local time without wrapping:
/// - When stdout is piped or width `>= 105` cols: stable ISO `2026-12-31 04:28`
/// - On narrow TTYs: `Dec 31 04:28` (current year) or `2025-08-13` (older year)
pub fn fmt_timestamp_compact(ms: i64, width: usize) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(ms) else {
        return "-".to_string();
    };
    let local = utc.with_timezone(&Local);
    if is_piped() || width >= 105 {
        return local.format("%Y-%m-%d %H:%M").to_string();
    }
    let now_year = Local::now().year();
    if local.year() == now_year {
        local.format("%b %d %H:%M").to_string()
    } else {
        local.format("%Y-%m-%d").to_string()
    }
}

/// Format a millisecond UTC timestamp as a concise relative age (`just now`,
/// `4m ago`, `3h ago`, `7d ago`, `Dec 07`, `2025-08`).
pub fn fmt_relative_age(ms: i64) -> String {
    let Some(ts) = DateTime::from_timestamp_millis(ms) else {
        return "-".to_string();
    };
    let now = Utc::now();
    let delta = now.signed_duration_since(ts);
    let secs = delta.num_seconds();
    if secs < 0 {
        return ts.with_timezone(&Local).format("%b %d").to_string();
    }
    if secs < 60 {
        return "just now".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d ago");
    }
    let local = ts.with_timezone(&Local);
    if local.year() == Local::now().year() {
        local.format("%b %d").to_string()
    } else {
        local.format("%Y-%m").to_string()
    }
}

/// Format a millisecond UTC timestamp as a local calendar date (`2026-12-30`).
pub fn fmt_date_local(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// Format a millisecond UTC timestamp as local `YYYY-MM-DD HH:MM`.
pub fn fmt_datetime_local(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// Format an RFC3339 timestamp string cleanly for tables (`Dec 31 04:26` or `2026-12-31 04:26`).
pub fn fmt_rfc3339_compact(raw: &str, width: usize) -> String {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return fmt_timestamp_compact(dt.timestamp_millis(), width);
    }
    truncate_end(raw, 16)
}

// --- Number formatting ---

/// Format a token count compactly (`935.3B`, `16.1B`, `421.9M`, `207.6K`, `983`),
/// or with exact thousands separators when `--exact` is active.
pub fn fmt_tokens(n: u64) -> String {
    if exact_numbers() {
        return fmt_count(n);
    }
    fmt_tokens_compact(n)
}

/// Always format a token count compactly (`935.3B`, `421.9M`, `207.6K`, `983`).
pub fn fmt_tokens_compact(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    const UNITS: &[(f64, &str)] = &[(1e3, "K"), (1e6, "M"), (1e9, "B"), (1e12, "T")];
    let v = n as f64;
    for &(scale, suffix) in UNITS {
        let scaled = v / scale;
        if scaled < 999.95 {
            return format!("{scaled:.1}{suffix}");
        }
    }
    format!("{:.1}T", v / 1e12)
}

/// Format a cost as `$12,345.67` — two decimals, thousands separator. Negative
/// values render as `-$5.00`, not `$-5.00`. Sub-cent non-zero amounts preserve
/// four decimals (`$0.0040`).
pub fn fmt_cost(usd: f64) -> String {
    let sign = if usd < 0.0 { "-" } else { "" };
    let abs = usd.abs();
    if abs > 0.0 && abs < 0.005 {
        let sub = (abs * 10_000.0).round() as u64;
        let whole = sub / 10_000;
        let frac = sub % 10_000;
        return format!("{sign}${}.{:04}", group_thousands_u64(whole), frac);
    }
    let total_cents = (abs * 100.0).round() as u64;
    let whole = total_cents / 100;
    let cents = total_cents % 100;
    format!("{sign}${}.{:02}", group_thousands_u64(whole), cents)
}

/// Format an integer with comma thousands separators: `12,345`.
pub fn fmt_count(n: u64) -> String {
    group_thousands_u64(n)
}

/// Singular/plural noun helper (`1 session` vs `27,132 sessions`).
pub fn plural<'a>(n: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 { singular } else { plural }
}

/// Human-friendly duration with day units for long intervals (`4d20h`, `14h39m`, `5m14s`, `45s`).
pub fn fmt_duration(ms: u64) -> String {
    if ms == 0 {
        return "-".to_string();
    }
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// Format a byte count into a concise human-readable file size (`0 B`, `512 B`,
/// `32 KB`, `142 MB`, `1.2 GB`).
pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        if b >= 100.0 * MB {
            format!("{:.0} MB", b / MB)
        } else {
            format!("{:.1} MB", b / MB)
        }
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a percentage with comma separators for large values (`42.5%`, `25,098%`).
pub fn fmt_percent(pct: f64) -> String {
    if pct.abs() >= 1000.0 {
        format!("{}%", fmt_count(pct.abs().round() as u64))
    } else {
        format!("{pct:.1}%")
    }
}

pub(super) fn group_thousands_u64(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let first = bytes.len() % 3;
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && i >= first && (i - first).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

// --- Visual meters, section headers, empty states & prose palette ---
