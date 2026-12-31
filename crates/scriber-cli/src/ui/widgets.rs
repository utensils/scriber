use std::io::IsTerminal;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;

use super::format::{fmt_cost, fmt_count, fmt_date_local};
use super::text::{char_width, shorten_home, smart_project, wrap_text};
use super::{Style, color_on, is_piped, style_text, term_width};

/// Render a Unicode progress bar (`████░░░░`) of exact display width `width`.
pub fn progress_bar(ratio: f64, width: usize, fill_style: Style) -> String {
    let clamped = ratio.clamp(0.0, 1.0);
    let filled = (clamped * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    let filled_str = "█".repeat(filled);
    let empty_str = "░".repeat(empty);
    format!(
        "{}{}",
        style_text(&filled_str, &fill_style),
        style_text(&empty_str, &Style::Dim)
    )
}

/// Render a sub-block proportional bar (`████▌`) relative to `max_value` using
/// Unicode eighth-blocks (`▏▎▍▌▋▊▉█`). Intentionally omits a `░` background
/// track so relative-to-max bars beside percentage columns (e.g. `18.9%`) are
/// never misread as 100%-full progress meters; use `progress_bar` for true
/// 0–100% progress meters.
pub fn proportion_bar(value: f64, max_value: f64, width: usize) -> String {
    const EIGHTHS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let ratio = if max_value > 0.0 {
        (value / max_value).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let total_eighths = if value > 0.0 {
        let raw_eighths = (ratio * (width * 8) as f64).round() as usize;
        if raw_eighths == 0 && ratio < 0.005 {
            0
        } else {
            raw_eighths.clamp(1, width * 8)
        }
    } else {
        0
    };
    let full = total_eighths / 8;
    let rem = total_eighths % 8;
    let mut filled_str = "█".repeat(full);
    if rem > 0 {
        filled_str.push(EIGHTHS[rem]);
    }
    let used = full + usize::from(rem > 0);
    let pad = width.saturating_sub(used);
    if used == 0 {
        " ".repeat(width)
    } else {
        format!(
            "{}{}",
            style_text(&filled_str, &Style::Project),
            " ".repeat(pad),
        )
    }
}

/// Unified section heading used across `dashboard`, `stats`, `show`,
/// `stats --activity`, and `sync --status`.
pub fn section_title(s: &str) -> String {
    style_text(s, &Style::Bold)
}

/// Unified section heading used across EVERY command (bold title, clean spacing,
/// zero jagged underlines). Pass `first = true` for the very first section so
/// output starts cleanly without a leading blank line.
pub fn print_section_header(title: &str, first: bool) {
    if !first {
        println!();
    }
    println!("{}", style_text(title, &Style::Bold));
}

/// Print a cleanly aligned key-value row. Pads the PLAIN label *before* applying
/// ANSI dim styling so color-on and color-off outputs align identically.
pub fn print_kv(label: &str, label_width: usize, value: &str) {
    let pad = label_width.saturating_sub(char_width(label));
    println!(
        "  {}{}{value}",
        style_text(label, &Style::Dim),
        " ".repeat(pad)
    );
}

/// Print a dim note wrapped cleanly to the current terminal width.
pub fn print_note_wrapped(text: &str) {
    for line in wrap_text(text, term_width()) {
        println!("{}", note(&line));
    }
}

/// Print a unified, friendly empty state with an optional actionable hint.
/// Writes to stderr when stdout is piped so `| wc -l` returns 0 on empty views.
pub fn print_empty(what: &str, hint: Option<&str>) {
    if is_piped() {
        eprintln!("No {what} found.");
        if let Some(h) = hint {
            eprintln!("{h}");
        }
        return;
    }
    println!("{}", style_text(&format!("No {what} found."), &Style::Dim));
    if let Some(h) = hint {
        print_note_wrapped(h);
    }
}

/// Print a unified, filter-aware empty state naming the active filters (with
/// resolved date values) and distinguishing an empty index from a populated
/// index with no matching subset.
pub fn print_empty_filtered(
    what: &str,
    project: Option<&str>,
    file: Option<&str>,
    filter: &scriber::filter::ResolvedFilter,
) {
    print_empty_filtered_with_index(what, project, file, filter, false);
}

pub fn print_empty_filtered_with_index(
    what: &str,
    project: Option<&str>,
    file: Option<&str>,
    filter: &scriber::filter::ResolvedFilter,
    index_has_sessions: bool,
) {
    let mut active = Vec::new();
    if let Some(p) = project {
        active.push(format!("--project {p:?}"));
    }
    if let Some(f) = file {
        active.push(format!("--file {f:?}"));
    }
    if !filter.providers.is_empty() {
        active.push(format!("--provider {}", filter.providers.join(",")));
    }
    if !filter.hosts.is_empty() {
        active.push(format!("--host {}", filter.hosts.join(",")));
    }
    if let Some(ref m) = filter.model {
        active.push(format!("--model {m:?}"));
    }
    if let Some(ms) = filter.since_ms {
        active.push(format!("--since {}", fmt_date_local(ms)));
    }
    if let Some(ms) = filter.until_ms {
        active.push(format!("--until {}", fmt_date_local(ms)));
    }
    if filter.on_disk_only {
        active.push("--on-disk-only".to_string());
    }

    if active.is_empty() {
        if index_has_sessions {
            let msg = format!("No {what} recorded in indexed sessions.");
            if is_piped() {
                eprintln!("{msg}");
            } else {
                println!("{}", style_text(&msg, &Style::Dim));
            }
        } else {
            let head = format!("No {what} indexed yet.");
            let hint = "Checked default transcript directories (~/.claude, ~/.codex, ~/.copilot, ~/.gemini, ...). Run 'scriber sync --status --deep' to inspect all 24 providers, or pass '--session-dir <provider>=<path>'.";
            if is_piped() {
                eprintln!("{head}");
                eprintln!("{hint}");
            } else {
                println!("{}", style_text(&head, &Style::Dim));
                print_note_wrapped(hint);
            }
        }
    } else {
        let filter_summary = active.join(", ");
        let msg = format!("No {what} found matching {filter_summary}.");
        let next = if project.is_some() {
            "Try loosening --project or run 'scriber projects' to list available projects."
                .to_string()
        } else {
            format!("Try broadening or removing {}.", active.join(" / "))
        };
        if is_piped() {
            eprintln!("{msg}");
            eprintln!("{next}");
        } else {
            for line in wrap_text(&msg, term_width()) {
                println!("{}", style_text(&line, &Style::Dim));
            }
            print_note_wrapped(&next);
        }
    }
}

/// Print a dim advisory note: writes to stdout on interactive TTYs, or stderr
/// when stdout is piped so `awk`/`grep`/`wc -l` receive pure tabular rows.
pub fn print_advisory_note(text: &str) {
    if is_piped() {
        eprintln!("{text}");
    } else {
        print_note_wrapped(text);
    }
}

/// Print a clean count footer when a ranked list was truncated by `--limit`.
pub fn print_limit_footer(shown: usize, unit_plural: &str, more_available: bool) {
    if more_available {
        let unit = singular_if_one(shown, unit_plural);
        print_advisory_note(&format!(
            "Showing top {} {unit} · pass -l {} for more.",
            fmt_count(shown as u64),
            shown.saturating_mul(2).max(20),
        ));
    }
}

/// Print a clean count footer for ranked lists when total count is known.
pub fn print_top_count_footer(shown: usize, total: usize, unit_plural: &str) {
    if total > shown {
        print_advisory_note(&format!(
            "Showing top {} of {} {unit_plural} · pass -l {} for more.",
            fmt_count(shown as u64),
            fmt_count(total as u64),
            shown.saturating_mul(2).max(20),
        ));
    }
}

/// Print a clean count footer when a chronologically ordered list was truncated.
pub fn print_recent_footer(shown: usize, unit_plural: &str, more_available: bool) {
    if more_available {
        let unit = singular_if_one(shown, unit_plural);
        print_advisory_note(&format!(
            "Showing latest {} {unit} · pass -l {} for more.",
            fmt_count(shown as u64),
            shown.saturating_mul(2).max(20),
        ));
    }
}

/// Print a clean count footer for chronologically ordered lists with known total.
pub fn print_recent_count_footer(shown: usize, total: usize, unit_plural: &str) {
    if total > shown {
        print_advisory_note(&format!(
            "Showing latest {} of {} {unit_plural} · pass -l {} for more.",
            fmt_count(shown as u64),
            fmt_count(total as u64),
            shown.saturating_mul(2).max(20),
        ));
    }
}

fn singular_if_one(n: usize, plural: &str) -> &str {
    if n == 1 {
        plural.strip_suffix('s').unwrap_or(plural)
    } else {
        plural
    }
}

/// Print a unified truncation footer reconciling visible rows with full totals.
/// Writes to stderr when stdout is piped so piped data stays pure; never splits
/// `-l <N>` across lines on interactive TTYs.
pub fn print_truncation_note(shown: usize, total: usize, unit: &str) {
    if total > shown {
        let next = shown.saturating_mul(2).max(20);
        let full = format!(
            "Showing top {} of {} {unit} · TOTAL is all · pass -l {next} for more.",
            fmt_count(shown as u64),
            fmt_count(total as u64),
        );
        if is_piped() {
            eprintln!("{full}");
        } else if char_width(&full) <= term_width() {
            println!("{}", note(&full));
        } else {
            let line1 = format!(
                "Showing top {} of {} {unit} · TOTAL is all.",
                fmt_count(shown as u64),
                fmt_count(total as u64),
            );
            let line2 = format!("Pass -l {next} for more.");
            println!("{}", note(&line1));
            println!("{}", note(&line2));
        }
    }
}

/// Print a clean count footer for non-TOTAL lists (`sessions`, etc.).
pub fn print_count_footer(shown: usize, total: usize, unit: &str) {
    if total > shown {
        print_advisory_note(&format!(
            "Showing {} of {} {unit} · pass -l {} for more.",
            fmt_count(shown as u64),
            fmt_count(total as u64),
            shown.saturating_mul(2).max(20),
        ));
    }
}

pub fn project(s: &str) -> String {
    style_text(&smart_project(s, None), &Style::Project)
}

pub fn project_raw(s: &str) -> String {
    style_text(&shorten_home(s), &Style::Project)
}

pub fn project_headline(s: &str) -> String {
    style_text(s, &Style::ProjectBold)
}

pub fn provider(id: &str) -> String {
    style_text(id, &Style::Provider(id.to_string()))
}

pub fn host(s: &str) -> String {
    style_text(s, &Style::Host)
}

pub fn session_id(s: &str) -> String {
    style_text(s, &Style::Plain)
}

pub fn timestamp(s: &str) -> String {
    style_text(s, &Style::Dim)
}

pub fn tool_name(s: &str) -> String {
    style_text(s, &Style::Tool)
}

pub fn model_name(s: &str) -> String {
    style_text(s, &Style::Model)
}

pub fn role(s: &str) -> String {
    style_text(s, &Style::Role)
}

pub fn emphasis(s: &str) -> String {
    style_text(s, &Style::Bold)
}

pub fn match_highlight(s: &str) -> String {
    if color_on() {
        s.magenta().bold().underline().to_string()
    } else {
        s.to_string()
    }
}

pub fn banner(s: &str) -> String {
    style_text(s, &Style::WarnBold)
}

pub fn note(s: &str) -> String {
    style_text(s, &Style::Dim)
}

pub fn cost(usd: f64) -> String {
    style_text(&fmt_cost(usd), &Style::Cost)
}

pub fn cost_bold(usd: f64) -> String {
    style_text(&fmt_cost(usd), &Style::CostBold)
}

pub fn good(s: &str) -> String {
    style_text(s, &Style::Good)
}

pub fn good_bold(s: &str) -> String {
    style_text(s, &Style::GoodBold)
}

pub fn warn(s: &str) -> String {
    style_text(s, &Style::Warn)
}

pub fn warn_bold(s: &str) -> String {
    style_text(s, &Style::WarnBold)
}

pub fn bad(s: &str) -> String {
    style_text(s, &Style::Bad)
}

pub fn bad_bold(s: &str) -> String {
    style_text(s, &Style::BadBold)
}

pub fn count(n: u64) -> String {
    fmt_count(n)
}

pub fn rule(width: usize) -> String {
    style_text(&"─".repeat(width), &Style::Dim)
}

// Log-level helpers used by `watch`.

pub fn level_error(s: &str) -> String {
    style_text(s, &Style::BadBold)
}

pub fn level_warn(s: &str) -> String {
    style_text(s, &Style::Warn)
}

pub fn level_debug(s: &str) -> String {
    style_text(s, &Style::Dim)
}

/// Color a session-record `type` string — green for user, blue for assistant,
/// dimmed for system, yellow for other.
pub fn record_type(ty: &str) -> String {
    if !color_on() {
        return ty.to_string();
    }
    match ty {
        "user" => ty.bright_green().bold().to_string(),
        "assistant" => ty.bright_blue().bold().to_string(),
        "system" => ty.dimmed().to_string(),
        _ => ty.bright_yellow().to_string(),
    }
}

/// Color a plain text log line based on keywords it contains (fallback for
/// non-JSON `watch` lines).
pub fn classify_text_line(line: &str) -> String {
    if !color_on() {
        return line.to_string();
    }
    let lower = line.to_lowercase();
    if lower.contains("error") || lower.contains("fatal") {
        line.red().to_string()
    } else if lower.contains("warn") {
        line.yellow().to_string()
    } else if lower.contains("tool_call") || lower.contains("tool_use") {
        line.cyan().to_string()
    } else if lower.contains("debug") || lower.contains("trace") {
        line.dimmed().to_string()
    } else {
        line.to_string()
    }
}

// --- Progress spinner ---
//
// TTY-gated: when stderr isn't a terminal (CI, pipes), construction returns a
// no-op guard so output stays clean. Spinner draws to stderr so `--json` on
// stdout is never contaminated.

pub struct Spinner(Option<ProgressBar>);

impl Spinner {
    pub fn start(message: impl Into<String>) -> Self {
        if !std::io::stderr().is_terminal() {
            return Self(None);
        }
        let pb = ProgressBar::new_spinner();
        pb.set_style(
            ProgressStyle::with_template("{spinner} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        pb.set_message(message.into());
        pb.enable_steady_tick(Duration::from_millis(100));
        Self(Some(pb))
    }

    pub fn finish(self) {
        if let Some(pb) = self.0 {
            pb.finish_and_clear();
        }
    }
}
