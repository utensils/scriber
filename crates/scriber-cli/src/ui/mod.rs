//! Presentation layer — one place owns the palette, responsive table layout,
//! compact unit formatting, terminal width, color detection, and progress
//! indicators. Commands call semantic helpers rather than raw styling crates
//! so the entire CLI shares one cohesive visual language.

use std::io::IsTerminal;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::ValueEnum;
use owo_colors::OwoColorize;

mod format;
mod table;
mod table_cell;
#[cfg(test)]
mod tests;
mod text;
mod widgets;

pub use format::{
    fmt_bytes, fmt_cost, fmt_count, fmt_date_local, fmt_datetime_local, fmt_duration, fmt_list,
    fmt_model_short, fmt_model_with_family, fmt_percent, fmt_pr, fmt_relative_age,
    fmt_rfc3339_compact, fmt_short_id, fmt_timestamp_compact, fmt_tokens, fmt_tokens_compact,
    plural,
};
pub use table::SmartTable;
pub use table_cell::{Align, Col, FlexKind, ListItems, SmartCell};
pub use text::{
    canonical_repo_key, char_display_width, char_width, display_project, render_two_columns,
    shorten_home, smart_project, spans_hosts, spans_providers, truncate_end, truncate_middle,
    truncate_model, truncate_project, truncate_start, visible_width, wrap_text,
};
pub use widgets::{
    Spinner, bad, bad_bold, banner, classify_text_line, cost, cost_bold, count, emphasis, good,
    good_bold, host, level_debug, level_error, level_warn, match_highlight, model_name, note,
    print_advisory_note, print_count_footer, print_empty, print_empty_filtered,
    print_empty_filtered_with_index, print_kv, print_limit_footer, print_note_wrapped,
    print_recent_count_footer, print_recent_footer, print_section_header, print_top_count_footer,
    print_truncation_note, progress_bar, project, project_headline, project_raw, proportion_bar,
    provider, record_type, role, rule, section_title, session_id, timestamp, tool_name, warn,
    warn_bold,
};

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum ColorChoice {
    /// Colorize when stdout is a TTY and NO_COLOR is unset (default)
    Auto,
    /// Always emit ANSI color escapes
    Always,
    /// Never emit ANSI color escapes
    Never,
}

static COLOR_ON: OnceLock<bool> = OnceLock::new();
static STDERR_COLOR_ON: OnceLock<bool> = OnceLock::new();
static EXACT_NUMBERS: AtomicBool = AtomicBool::new(false);

pub fn apply_color_choice(choice: ColorChoice) {
    let stdout_on = match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
        }
    };
    let stderr_on = match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal()
        }
    };
    let _ = COLOR_ON.set(stdout_on);
    let _ = STDERR_COLOR_ON.set(stderr_on);
}

pub fn color_on() -> bool {
    *COLOR_ON
        .get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal())
}

pub fn stderr_color_on() -> bool {
    *STDERR_COLOR_ON
        .get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal())
}

pub fn set_exact_numbers(exact: bool) {
    EXACT_NUMBERS.store(exact, Ordering::Relaxed);
}

pub fn exact_numbers() -> bool {
    EXACT_NUMBERS.load(Ordering::Relaxed)
}

/// Whether stdout is piped or redirected (not an interactive TTY).
pub fn is_piped() -> bool {
    !std::io::stdout().is_terminal()
}

/// Active terminal width in columns for prose/error wrapping. Checks stdout
/// first, then stderr, then `$COLUMNS`, falling back to 100 columns.
pub fn term_width() -> usize {
    if std::io::stdout().is_terminal()
        && let Some((w, _)) = terminal_size::terminal_size_of(std::io::stdout())
        && w.0 >= 40
    {
        return w.0 as usize;
    }
    if let Some((w, _)) = terminal_size::terminal_size()
        && w.0 >= 40
    {
        return w.0 as usize;
    }
    if let Ok(cols) = std::env::var("COLUMNS")
        && let Ok(n) = cols.parse::<usize>()
        && n >= 40
    {
        return n;
    }
    100
}

/// Width budget for tabular rendering: emits full untruncated values whenever
/// stdout is not a TTY (e.g. `scriber sessions | grep ...` or `| cat`), even if
/// stderr is still attached to a terminal (matches `gh` and `git`).
pub fn table_width_budget() -> usize {
    if !std::io::stdout().is_terminal() {
        return usize::MAX;
    }
    if let Some((w, _)) = terminal_size::terminal_size_of(std::io::stdout())
        && w.0 >= 40
    {
        return w.0 as usize;
    }
    if let Ok(cols) = std::env::var("COLUMNS")
        && let Ok(n) = cols.parse::<usize>()
        && n >= 40
    {
        return n;
    }
    100
}

// --- Unified semantic styling ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Header,
    Dim,
    Project,
    ProjectBold,
    Host,
    Model,
    Tool,
    Role,
    Cost,
    CostBold,
    Good,
    GoodBold,
    Warn,
    WarnBold,
    Bad,
    BadBold,
    Provider(String),
}

pub(super) fn style_text(text: &str, style: &Style) -> String {
    if !color_on() || text.is_empty() {
        return text.to_string();
    }
    // Use terminal-native ANSI-16 semantic colors (matching `gh`, `cargo`,
    // `uv`, and `ripgrep`) so every user's dark or light terminal theme
    // (One Dark, Dracula, Solarized, GitHub Light) renders at high contrast.
    match style {
        Style::Plain | Style::Cost => text.to_string(),
        Style::Bold | Style::CostBold | Style::Header => text.bold().to_string(),
        Style::Dim => text.dimmed().to_string(),
        Style::Project => text.cyan().to_string(),
        Style::ProjectBold => text.cyan().bold().to_string(),
        Style::Host => text.blue().to_string(),
        Style::Model => text.magenta().to_string(),
        Style::Tool => text.yellow().to_string(),
        Style::Role => text.bright_blue().to_string(),
        Style::Good => text.green().to_string(),
        Style::GoodBold => text.green().bold().to_string(),
        Style::Warn => text.yellow().to_string(),
        Style::WarnBold => text.yellow().bold().to_string(),
        Style::Bad => text.red().to_string(),
        Style::BadBold => text.red().bold().to_string(),
        Style::Provider(id) => style_provider(id, text),
    }
}

pub(super) fn style_provider(id: &str, text: &str) -> String {
    // Spread across terminal-native ANSI-16 hues (never red, which is reserved
    // for errors and over-budget states).
    match id {
        "claude" => text.yellow().to_string(),
        "codex" => text.green().to_string(),
        "antigravity" => text.blue().to_string(),
        "copilot" | "copilot-vscode" | "cursor" | "kiro" => text.cyan().to_string(),
        "pi" | "omp" | "roo" | "zed" | "vibe" | "crush" => text.magenta().to_string(),
        "openclaw" | "cline" | "kilo" => text.yellow().to_string(),
        "gemini" | "openhands" => text.blue().to_string(),
        "opencode" | "goose" | "droid" => text.green().to_string(),
        _ => text.to_string(),
    }
}

// --- Responsive single-line table engine ---
