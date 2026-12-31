//! Presentation layer — one place owns the palette, responsive table layout,
//! compact unit formatting, terminal width, color detection, and progress
//! indicators. Commands call semantic helpers rather than raw styling crates
//! so the entire CLI shares one cohesive visual language.

use std::fmt;
use std::io::IsTerminal;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, Utc};
use clap::ValueEnum;
use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;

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

fn style_text(text: &str, style: &Style) -> String {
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

fn style_provider(id: &str, text: &str) -> String {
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

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlexKind {
    /// Never truncated, never wrapped (numbers, currency, IDs, dates, durations).
    Fixed,
    /// Truncates from the right with `…`.
    End { min: usize, max: Option<usize> },
    /// Middle-elides with `…` (projects, compound identifiers).
    Middle { min: usize, max: Option<usize> },
    /// Left-elides with `…` so trailing filename stays visible (file paths).
    Start { min: usize, max: Option<usize> },
    /// Project-aware truncation: shortens `owner/` prefix first so the repo
    /// name stays intact (`j…/burnrate`, `q…/nyc-real-estate-rust`).
    Project { min: usize, max: Option<usize> },
    /// Model-aware truncation: compacts verbose vendor/effort tags before
    /// middle-eliding so the model variant stays readable at 80 cols.
    Model { min: usize, max: Option<usize> },
    /// Width-aware item list (`item1, item2 +N`) that drops whole items instead
    /// of truncating mid-word or cutting `+N`.
    List { min: usize, max: Option<usize> },
}

#[derive(Clone, Debug)]
pub struct Col {
    pub header: &'static str,
    pub align: Align,
    /// Lower priority number = more important. `0` is never dropped.
    pub priority: u8,
    pub flex: FlexKind,
}

impl Col {
    pub fn fixed(header: &'static str) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::Fixed,
        }
    }

    pub fn fixed_right(header: &'static str) -> Self {
        Self {
            header,
            align: Align::Right,
            priority: 0,
            flex: FlexKind::Fixed,
        }
    }

    pub fn flex_end(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::End { min, max: None },
        }
    }

    pub fn flex_middle(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::Middle { min, max: None },
        }
    }

    pub fn flex_start(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::Start { min, max: None },
        }
    }

    pub fn flex_project(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::Project { min, max: None },
        }
    }

    pub fn flex_model(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::Model { min, max: None },
        }
    }

    pub fn flex_list(header: &'static str, min: usize) -> Self {
        Self {
            header,
            align: Align::Left,
            priority: 0,
            flex: FlexKind::List { min, max: None },
        }
    }

    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    pub fn max_width(mut self, max: usize) -> Self {
        self.flex = match self.flex {
            FlexKind::Fixed => FlexKind::Fixed,
            FlexKind::End { min, .. } => FlexKind::End {
                min,
                max: Some(max),
            },
            FlexKind::Middle { min, .. } => FlexKind::Middle {
                min,
                max: Some(max),
            },
            FlexKind::Start { min, .. } => FlexKind::Start {
                min,
                max: Some(max),
            },
            FlexKind::Project { min, .. } => FlexKind::Project {
                min,
                max: Some(max),
            },
            FlexKind::Model { min, .. } => FlexKind::Model {
                min,
                max: Some(max),
            },
            FlexKind::List { min, .. } => FlexKind::List {
                min,
                max: Some(max),
            },
        };
        self
    }

    pub fn align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }

    fn min_width(&self) -> usize {
        let h = char_width(self.header);
        match self.flex {
            FlexKind::Fixed => h,
            FlexKind::End { min, .. }
            | FlexKind::Middle { min, .. }
            | FlexKind::Start { min, .. }
            | FlexKind::Project { min, .. }
            | FlexKind::Model { min, .. }
            | FlexKind::List { min, .. } => h.max(min),
        }
    }

    fn max_cap(&self) -> Option<usize> {
        match self.flex {
            FlexKind::Fixed => None,
            FlexKind::End { max, .. }
            | FlexKind::Middle { max, .. }
            | FlexKind::Start { max, .. }
            | FlexKind::Project { max, .. }
            | FlexKind::Model { max, .. }
            | FlexKind::List { max, .. } => max,
        }
    }

    fn is_flex(&self) -> bool {
        !matches!(self.flex, FlexKind::Fixed)
    }
}

#[derive(Clone, Debug)]
pub enum ListItems {
    Providers(Vec<String>),
    Models(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct SmartCell {
    /// Non-truncatable leading prefix (e.g. `"  ├─ "` for tree rows).
    pub prefix: String,
    pub text: String,
    pub style: Style,
    pub prefix_style: Style,
    /// Optional OSC 8 hyperlink URL (emitted only when `color_on()` is true).
    pub href: Option<String>,
    /// Pre-styled raw string (e.g. inline bar meters) with explicit display width.
    pub pre_styled: Option<(String, usize)>,
    /// Width-aware list items (never chops mid-item or cuts `+N`).
    pub list_items: Option<ListItems>,
}

impl SmartCell {
    pub fn plain(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Plain)
    }

    pub fn bold(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Bold)
    }

    pub fn dim(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Dim)
    }

    pub fn project(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Project)
    }

    pub fn host(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Host)
    }

    pub fn provider(id: &str) -> Self {
        Self::styled(id, Style::Provider(id.to_string()))
    }

    pub fn model(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Model)
    }

    pub fn tool(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Tool)
    }

    pub fn session_id(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Plain)
    }

    pub fn cost(usd: f64) -> Self {
        if usd.abs() < 1e-9 {
            Self::styled(fmt_cost(0.0), Style::Dim)
        } else {
            Self::styled(fmt_cost(usd), Style::Cost)
        }
    }

    pub fn cost_bold(usd: f64) -> Self {
        if usd.abs() < 1e-9 {
            Self::styled(fmt_cost(0.0), Style::Dim)
        } else {
            Self::styled(fmt_cost(usd), Style::CostBold)
        }
    }

    pub fn cost_signed(usd: f64) -> Self {
        if usd < -1e-9 {
            Self::styled(fmt_cost(usd), Style::BadBold)
        } else if usd > 1e-9 {
            Self::styled(fmt_cost(usd), Style::Good)
        } else {
            Self::styled(fmt_cost(0.0), Style::Dim)
        }
    }

    pub fn count(n: u64) -> Self {
        if n == 0 {
            Self::styled("0", Style::Dim)
        } else {
            Self::styled(fmt_count(n), Style::Plain)
        }
    }

    pub fn tokens(n: u64) -> Self {
        if n == 0 {
            Self::styled("0", Style::Dim)
        } else {
            Self::styled(fmt_tokens(n), Style::Plain)
        }
    }

    pub fn good(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Good)
    }

    pub fn warn(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Warn)
    }

    pub fn bad(s: impl Into<String>) -> Self {
        Self::styled(s, Style::Bad)
    }

    pub fn tree_child(prefix: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            text: label.into(),
            style: Style::Dim,
            prefix_style: Style::Dim,
            href: None,
            pre_styled: None,
            list_items: None,
        }
    }

    pub fn provider_list(items: Vec<String>) -> Self {
        let fallback = fmt_list(&items, 2);
        Self {
            prefix: String::new(),
            text: fallback,
            style: Style::Plain,
            prefix_style: Style::Dim,
            href: None,
            pre_styled: None,
            list_items: Some(ListItems::Providers(items)),
        }
    }

    pub fn model_list(items: Vec<String>) -> Self {
        let fallback = fmt_list(&items, 2);
        Self {
            prefix: String::new(),
            text: fallback,
            style: Style::Model,
            prefix_style: Style::Dim,
            href: None,
            pre_styled: None,
            list_items: Some(ListItems::Models(items)),
        }
    }

    pub fn pre_styled(rendered: String, display_width: usize) -> Self {
        Self {
            prefix: String::new(),
            text: String::new(),
            style: Style::Plain,
            prefix_style: Style::Plain,
            href: None,
            pre_styled: Some((rendered, display_width)),
            list_items: None,
        }
    }

    pub fn styled(s: impl Into<String>, style: Style) -> Self {
        Self {
            prefix: String::new(),
            text: s.into(),
            style,
            prefix_style: Style::Dim,
            href: None,
            pre_styled: None,
            list_items: None,
        }
    }

    pub fn with_href(mut self, url: impl Into<String>) -> Self {
        let u = url.into();
        if !u.is_empty() {
            self.href = Some(u);
        }
        self
    }

    fn natural_width(&self, unlimited: bool) -> usize {
        if let Some((_, w)) = self.pre_styled {
            return w;
        }
        if let Some(ref list) = self.list_items {
            let items = match list {
                ListItems::Providers(v) | ListItems::Models(v) => v,
            };
            if unlimited {
                return if items.is_empty() {
                    1
                } else {
                    char_width(&items.join(", "))
                };
            }
            // Target up to 3 items naturally so wide terminals show more context.
            return char_width(&fmt_list(items, 3));
        }
        char_width(&self.prefix) + char_width(&self.text)
    }

    fn is_empty_cell(&self) -> bool {
        self.pre_styled.is_none()
            && self.list_items.is_none()
            && self.prefix.is_empty()
            && self.text.is_empty()
    }
}

enum TableRow {
    Cells(Vec<SmartCell>),
    /// Full-width spanning note/hint row (e.g. worktree overflow caption).
    Span(SmartCell),
}

/// A responsive, single-line-per-row table renderer. Numbers, costs, IDs,
/// dates, and headers never split mid-token; low-priority columns drop cleanly
/// on narrow terminals, and variable-width paths/lists elide smoothly with `…`.
pub struct SmartTable {
    cols: Vec<Col>,
    rows: Vec<TableRow>,
    total_row: Option<Vec<SmartCell>>,
    gap: usize,
}

impl SmartTable {
    pub fn new(cols: Vec<Col>) -> Self {
        Self {
            cols,
            rows: Vec::new(),
            total_row: None,
            gap: 2,
        }
    }

    pub fn add_row(&mut self, cells: Vec<SmartCell>) {
        debug_assert_eq!(cells.len(), self.cols.len());
        self.rows.push(TableRow::Cells(cells));
    }

    pub fn add_span_row(&mut self, cell: SmartCell) {
        self.rows.push(TableRow::Span(cell));
    }

    pub fn set_total_row(&mut self, cells: Vec<SmartCell>) {
        debug_assert_eq!(cells.len(), self.cols.len());
        self.total_row = Some(cells);
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn render(&self) -> String {
        self.render_width(table_width_budget())
    }

    /// Return headers of columns that would be hidden at the active terminal
    /// width (empty when piped or when every column fits).
    pub fn hidden_columns(&self) -> Vec<&'static str> {
        let budget = table_width_budget();
        if budget >= 10_000 || self.cols.is_empty() {
            return Vec::new();
        }
        let (active, _) = self.compute_layout(budget);
        self.cols
            .iter()
            .enumerate()
            .filter(|(idx, col)| !col.header.is_empty() && !active.contains(idx))
            .map(|(_, col)| col.header)
            .collect()
    }

    /// Print a concise dim note when narrow terminal width hid substantive
    /// columns so data never disappears silently.
    pub fn print_hidden_hint(&self) {
        let hidden = self.hidden_columns();
        if !hidden.is_empty() {
            print_advisory_note(&format!(
                "Hidden at {} cols: {} (widen or pipe for all).",
                term_width(),
                hidden.join(", "),
            ));
        }
    }

    fn compute_layout(&self, max_width: usize) -> (Vec<usize>, Vec<usize>) {
        let max_width = max_width.max(40);
        let unlimited = max_width >= 10_000;
        let mut active: Vec<usize> = (0..self.cols.len()).collect();
        let mut dropped: Vec<usize> = Vec::new();

        // Compute natural widths for all columns.
        let natural: Vec<usize> = (0..self.cols.len())
            .map(|c| {
                let mut w = char_width(self.cols[c].header);
                for row in &self.rows {
                    if let TableRow::Cells(cells) = row {
                        w = w.max(cells[c].natural_width(unlimited));
                    }
                }
                if let Some(ref tot) = self.total_row {
                    w = w.max(tot[c].natural_width(unlimited));
                }
                if !unlimited && let Some(cap) = self.cols[c].max_cap() {
                    w = w.min(cap.max(char_width(self.cols[c].header)));
                }
                w
            })
            .collect();

        // Helper to test whether a candidate `active` set fits within `max_width`
        // (shrinking flexible columns down to their minimums if needed).
        let fit_active = |cols_idx: &[usize]| -> Option<Vec<usize>> {
            let mut widths: Vec<usize> = cols_idx.iter().map(|&c| natural[c]).collect();
            let gaps = self.gap * cols_idx.len().saturating_sub(1);
            let total: usize = widths.iter().sum::<usize>() + gaps;
            if total <= max_width {
                return Some(widths);
            }
            let mins: Vec<usize> = cols_idx.iter().map(|&c| self.cols[c].min_width()).collect();
            let min_total: usize = cols_idx
                .iter()
                .enumerate()
                .map(|(i, &c)| {
                    if self.cols[c].is_flex() {
                        mins[i].min(widths[i])
                    } else {
                        widths[i]
                    }
                })
                .sum::<usize>()
                + gaps;
            if min_total <= max_width {
                let mut excess = total - max_width;
                while excess > 0 {
                    // Shrink secondary `List` columns (Models, Providers) before
                    // shrinking primary `Project` names so repo names stay readable.
                    let best = cols_idx
                        .iter()
                        .enumerate()
                        .filter(|&(i, &c)| {
                            matches!(self.cols[c].flex, FlexKind::List { .. })
                                && widths[i] > mins[i]
                        })
                        .max_by_key(|&(i, _)| widths[i] - mins[i])
                        .or_else(|| {
                            cols_idx
                                .iter()
                                .enumerate()
                                .filter(|&(i, &c)| self.cols[c].is_flex() && widths[i] > mins[i])
                                .max_by_key(|&(i, _)| widths[i] - mins[i])
                        })
                        .map(|(i, _)| i);
                    match best {
                        Some(idx) => {
                            widths[idx] -= 1;
                            excess -= 1;
                        }
                        None => break,
                    }
                }
                return Some(widths);
            }
            None
        };

        // Determine visible columns + final widths fitting within `max_width`.
        let mut widths = loop {
            if let Some(w) = fit_active(&active) {
                break w;
            }

            // Phase 2: drop the lowest-importance droppable column (highest priority number > 0).
            let drop_pos = active
                .iter()
                .enumerate()
                .filter(|&(_, &c)| self.cols[c].priority > 0)
                .max_by_key(|&(pos, &c)| (self.cols[c].priority, pos))
                .map(|(pos, _)| pos);

            if let Some(pos) = drop_pos {
                dropped.push(active.remove(pos));
                continue;
            }

            // Phase 3: only priority-0 columns remain and terminal is very tight.
            let mut widths: Vec<usize> = active.iter().map(|&c| natural[c]).collect();
            let gaps = self.gap * active.len().saturating_sub(1);
            let total: usize = widths.iter().sum::<usize>() + gaps;
            let mut excess = total.saturating_sub(max_width);
            while excess > 0 {
                let best = active
                    .iter()
                    .enumerate()
                    .filter(|&(i, &c)| {
                        self.cols[c].is_flex() && widths[i] > char_width(self.cols[c].header).max(6)
                    })
                    .max_by_key(|&(i, _)| widths[i])
                    .map(|(i, _)| i);
                match best {
                    Some(idx) => {
                        widths[idx] -= 1;
                        excess -= 1;
                    }
                    None => break,
                }
            }
            break widths;
        };

        // Re-admission pass: if dropping a wider column freed space, restore
        // any previously dropped columns that now fit (most important first).
        if !unlimited && !dropped.is_empty() {
            dropped.sort_by_key(|&c| (self.cols[c].priority, c));
            for c in dropped {
                let mut candidate = active.clone();
                let insert_pos = candidate
                    .iter()
                    .position(|&x| x > c)
                    .unwrap_or(candidate.len());
                candidate.insert(insert_pos, c);
                if let Some(new_w) = fit_active(&candidate) {
                    active = candidate;
                    widths = new_w;
                }
            }
        }

        // Reclaim unused padding in `List` columns (since discrete item fitting
        // often uses fewer columns than its allocated slot) and donate the spare
        // columns to truncated flexible columns (preferring `Project` first).
        if !unlimited {
            let mut spare = 0usize;
            for (i, &c) in active.iter().enumerate() {
                if !matches!(self.cols[c].flex, FlexKind::List { .. }) {
                    continue;
                }
                let mut actual = char_width(self.cols[c].header);
                for row in &self.rows {
                    if let TableRow::Cells(cells) = row {
                        if let Some(ref list) = cells[c].list_items {
                            let (_, w) = render_list_fit(list, widths[i], false);
                            actual = actual.max(w);
                        } else {
                            actual = actual.max(cells[c].natural_width(false).min(widths[i]));
                        }
                    }
                }
                if let Some(ref tot) = self.total_row {
                    actual = actual.max(tot[c].natural_width(false).min(widths[i]));
                }
                if actual < widths[i] {
                    spare += widths[i] - actual;
                    widths[i] = actual;
                }
            }
            let used: usize =
                widths.iter().sum::<usize>() + self.gap * active.len().saturating_sub(1);
            if used < max_width {
                spare = max_width - used;
            }
            while spare > 0 {
                let target = active
                    .iter()
                    .enumerate()
                    .filter(|&(i, &c)| {
                        matches!(self.cols[c].flex, FlexKind::Project { .. })
                            && widths[i] < natural[c]
                    })
                    .max_by_key(|&(i, &c)| natural[c] - widths[i])
                    .or_else(|| {
                        active
                            .iter()
                            .enumerate()
                            .filter(|&(i, &c)| {
                                self.cols[c].is_flex()
                                    && !matches!(self.cols[c].flex, FlexKind::List { .. })
                                    && widths[i] < natural[c]
                            })
                            .max_by_key(|&(i, &c)| natural[c] - widths[i])
                    })
                    .map(|(i, _)| i);
                match target {
                    Some(idx) => {
                        widths[idx] += 1;
                        spare -= 1;
                    }
                    None => break,
                }
            }
        }
        (active, widths)
    }

    pub fn render_width(&self, max_width: usize) -> String {
        if self.cols.is_empty() {
            return String::new();
        }
        let max_width = max_width.max(40);
        let unlimited = max_width >= 10_000;
        let (active, widths) = self.compute_layout(max_width);

        let table_width: usize =
            widths.iter().sum::<usize>() + self.gap * active.len().saturating_sub(1);
        let gap_str = " ".repeat(self.gap);
        let mut lines = Vec::with_capacity(self.rows.len() + 4);

        // Header line
        let mut header_line = String::new();
        for (i, &c) in active.iter().enumerate() {
            if i > 0 {
                header_line.push_str(&gap_str);
            }
            let h = truncate_end(self.cols[c].header, widths[i]);
            let pad = widths[i].saturating_sub(char_width(&h));
            let styled = style_text(&h, &Style::Header);
            match self.cols[c].align {
                Align::Left => {
                    header_line.push_str(&styled);
                    if i + 1 < active.len() {
                        header_line.push_str(&" ".repeat(pad));
                    }
                }
                Align::Right => {
                    header_line.push_str(&" ".repeat(pad));
                    header_line.push_str(&styled);
                }
            }
        }
        lines.push(header_line.trim_end().to_string());

        // Header rule (omitted when piped so `awk`/`grep`/`wc -l` stay clean)
        if !unlimited {
            lines.push(style_text(&"─".repeat(table_width), &Style::Dim));
        }

        // Data rows
        for row in &self.rows {
            match row {
                TableRow::Cells(cells) => {
                    lines.push(self.render_row(cells, &active, &widths, &gap_str, unlimited));
                }
                TableRow::Span(cell) => {
                    let prefix_w = char_width(&cell.prefix);
                    let avail = if unlimited {
                        usize::MAX
                    } else {
                        table_width.saturating_sub(prefix_w)
                    };
                    let fitted = truncate_end(&cell.text, avail);
                    let rendered = format!(
                        "{}{}",
                        style_text(&cell.prefix, &cell.prefix_style),
                        style_text(&fitted, &cell.style),
                    );
                    lines.push(rendered.trim_end().to_string());
                }
            }
        }

        // Optional total row with subtle separator
        if let Some(ref tot) = self.total_row {
            if !unlimited {
                lines.push(style_text(&"─".repeat(table_width), &Style::Dim));
            }
            lines.push(self.render_row(tot, &active, &widths, &gap_str, unlimited));
        }

        lines.join("\n")
    }

    fn render_row(
        &self,
        row: &[SmartCell],
        active: &[usize],
        widths: &[usize],
        gap_str: &str,
        unlimited: bool,
    ) -> String {
        let mut line = String::new();
        // Find last non-empty cell so trailing empty columns emit zero trailing spaces.
        let last_non_empty = active
            .iter()
            .enumerate()
            .rev()
            .find(|&(_, &c)| !row[c].is_empty_cell())
            .map(|(i, _)| i);
        let Some(last_idx) = last_non_empty else {
            return String::new();
        };

        let mut i = 0usize;
        while i <= last_idx {
            let c = active[i];
            if i > 0 {
                line.push_str(gap_str);
            }
            let cell = &row[c];
            let mut span_end = i;
            let mut width = widths[i];
            // Allow indented tree child labels (`  ├─ ...`) to flow cleanly
            // across immediately adjacent empty columns (e.g. blank Worktrees)
            // so long branch names aren't truncated beside empty air.
            if !cell.prefix.is_empty() && self.cols[c].align == Align::Left {
                while span_end < last_idx && row[active[span_end + 1]].is_empty_cell() {
                    span_end += 1;
                    width += self.gap + widths[span_end];
                }
            }
            let is_last = span_end == last_idx;

            if let Some((ref pre, w)) = cell.pre_styled {
                let pad = width.saturating_sub(w);
                match self.cols[c].align {
                    Align::Left => {
                        line.push_str(pre);
                        if !is_last {
                            line.push_str(&" ".repeat(pad));
                        }
                    }
                    Align::Right => {
                        line.push_str(&" ".repeat(pad));
                        line.push_str(pre);
                    }
                }
                i = span_end + 1;
                continue;
            }

            if let Some(ref list) = cell.list_items {
                let (rendered, visible_w) = render_list_fit(list, width, unlimited);
                let pad = width.saturating_sub(visible_w);
                match self.cols[c].align {
                    Align::Left => {
                        line.push_str(&rendered);
                        if !is_last {
                            line.push_str(&" ".repeat(pad));
                        }
                    }
                    Align::Right => {
                        line.push_str(&" ".repeat(pad));
                        line.push_str(&rendered);
                    }
                }
                i = span_end + 1;
                continue;
            }

            let prefix_w = char_width(&cell.prefix);
            let avail = width.saturating_sub(prefix_w);
            let fitted = if unlimited {
                cell.text.clone()
            } else {
                match self.cols[c].flex {
                    FlexKind::Fixed => cell.text.clone(),
                    FlexKind::End { .. } | FlexKind::List { .. } => truncate_end(&cell.text, avail),
                    FlexKind::Middle { .. } => truncate_middle(&cell.text, avail),
                    FlexKind::Start { .. } => truncate_start(&cell.text, avail),
                    FlexKind::Project { .. } => truncate_project(&cell.text, avail),
                    FlexKind::Model { .. } => truncate_model(&cell.text, avail),
                }
            };
            let visible_w = prefix_w + char_width(&fitted);
            let pad = width.saturating_sub(visible_w);

            let mut styled_body = style_text(&fitted, &cell.style);
            if let Some(ref url) = cell.href
                && color_on()
            {
                styled_body = format!("\x1b]8;;{url}\x1b\\{styled_body}\x1b]8;;\x1b\\");
            }
            let styled_prefix = style_text(&cell.prefix, &cell.prefix_style);

            match self.cols[c].align {
                Align::Left => {
                    line.push_str(&styled_prefix);
                    line.push_str(&styled_body);
                    if !is_last {
                        line.push_str(&" ".repeat(pad));
                    }
                }
                Align::Right => {
                    line.push_str(&" ".repeat(pad));
                    line.push_str(&styled_prefix);
                    line.push_str(&styled_body);
                }
            }
            i = span_end + 1;
        }
        line
    }
}

/// Fit as many full list items as possible within `max_width`, always keeping
/// the full ` +N` suffix intact when items are omitted. When `unlimited` (piped
/// stdout), emits every item in full with zero `+N` truncation.
fn render_list_fit(list: &ListItems, max_width: usize, unlimited: bool) -> (String, usize) {
    let (items, is_providers) = match list {
        ListItems::Providers(v) => (v.as_slice(), true),
        ListItems::Models(v) => (v.as_slice(), false),
    };
    if items.is_empty() {
        return (style_text("-", &Style::Dim), 1);
    }
    if unlimited {
        let mut out = String::new();
        let mut total_w = 0usize;
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                out.push_str(&style_text(", ", &Style::Dim));
                total_w += 2;
            }
            total_w += char_width(item);
            if is_providers {
                out.push_str(&style_text(item, &Style::Provider(item.clone())));
            } else {
                out.push_str(&style_text(item, &Style::Model));
            }
        }
        return (out, total_w);
    }

    // Try showing k = items.len(), items.len()-1, ..., 1 items until it fits.
    let max_k = items.len().min(4);
    for k in (1..=max_k).rev() {
        let rem = items.len() - k;
        let suffix = if rem > 0 {
            format!(" +{rem}")
        } else {
            String::new()
        };
        let items_w: usize =
            items[..k].iter().map(|s| char_width(s)).sum::<usize>() + 2 * k.saturating_sub(1);
        let total_w = items_w + char_width(&suffix);
        if total_w <= max_width {
            let mut out = String::new();
            for (idx, item) in items[..k].iter().enumerate() {
                if idx > 0 {
                    out.push_str(&style_text(", ", &Style::Dim));
                }
                if is_providers {
                    out.push_str(&style_text(item, &Style::Provider(item.clone())));
                } else {
                    out.push_str(&style_text(item, &Style::Model));
                }
            }
            if !suffix.is_empty() {
                out.push_str(&style_text(&suffix, &Style::Dim));
            }
            return (out, total_w);
        }
    }

    // Even a single item + ` +N` exceeds max_width: keep `+N` intact and elide item 0.
    let rem = items.len().saturating_sub(1);
    let suffix = if rem > 0 {
        format!(" +{rem}")
    } else {
        String::new()
    };
    let suf_w = char_width(&suffix);
    let avail = max_width.saturating_sub(suf_w).max(2);
    let first = truncate_end(&items[0], avail);
    let first_w = char_width(&first);
    let styled_first = if is_providers {
        style_text(&first, &Style::Provider(items[0].clone()))
    } else {
        style_text(&first, &Style::Model)
    };
    let out = if suffix.is_empty() {
        styled_first
    } else {
        format!("{styled_first}{}", style_text(&suffix, &Style::Dim))
    };
    (out, first_w + suf_w)
}

impl fmt::Display for SmartTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

// --- Width & truncation helpers ---

/// Approximate terminal display width (handles double-width CJK/emoji and
/// zero-width combining marks cleanly).
pub fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if c.is_control()
        || (0x0300..=0x036F).contains(&cp)
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x200B..=0x200F).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
    {
        return 0;
    }
    if (0x1100..=0x115F).contains(&cp)
        || (0x2329..=0x232A).contains(&cp)
        || (0x2E80..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE19).contains(&cp)
        || (0xFE30..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
        || (0x20000..=0x3FFFD).contains(&cp)
        || (0x2600..=0x27BF).contains(&cp)
    {
        return 2;
    }
    1
}

pub fn char_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

pub fn truncate_end(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if char_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let budget = max_cols - 1;
    for c in s.chars() {
        let cw = char_display_width(c);
        if w + cw > budget {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

pub fn truncate_start(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if char_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut rev: Vec<char> = Vec::new();
    let mut w = 0usize;
    for c in s.chars().rev() {
        let cw = char_display_width(c);
        if w + cw > budget {
            break;
        }
        rev.push(c);
        w += cw;
    }
    rev.reverse();
    let mut out = String::with_capacity(rev.len() + 3);
    out.push('…');
    out.extend(rev);
    out
}

pub fn truncate_middle(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if char_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols <= 2 {
        return truncate_end(s, max_cols);
    }
    let keep = max_cols - 1;
    let head_budget = keep.div_ceil(2);
    let tail_budget = keep - head_budget;

    let mut head = String::new();
    let mut hw = 0usize;
    for c in s.chars() {
        let cw = char_display_width(c);
        if hw + cw > head_budget {
            break;
        }
        head.push(c);
        hw += cw;
    }
    let mut tail_rev: Vec<char> = Vec::new();
    let mut tw = 0usize;
    for c in s.chars().rev() {
        let cw = char_display_width(c);
        if tw + cw > tail_budget {
            break;
        }
        tail_rev.push(c);
        tw += cw;
    }
    tail_rev.reverse();
    let mut out = String::with_capacity(head.len() + tail_rev.len() + 3);
    out.push_str(&head);
    out.push('…');
    out.extend(tail_rev);
    out
}

/// Truncate model names by meaning with an explicit `…` whenever shortened:
/// preserves the distinguishing trailing variant/tier segment (e.g.
/// `gemini-4-neon-high` -> `gem…neon-high`, `gpt-6.3-astra` -> `gpt-6…astra`)
/// instead of chopping off the variant name.
pub fn truncate_model(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if char_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols <= 4 {
        return truncate_end(s, max_cols);
    }
    // Prefer preserving the last distinguishing segment(s) after `-`
    // (`astra`, `neon-high`, `opus-5-6`) while keeping the leading family hint.
    let segs: Vec<&str> = s.split('-').collect();
    if segs.len() >= 2 {
        // Try keeping the last 2 segments (e.g. `neon-high`) if room allows a
        // 3+ char leading prefix + `…`; otherwise keep the last 1 segment (`astra`).
        for keep_segs in [2usize, 1usize] {
            if segs.len() <= keep_segs {
                continue;
            }
            let tail = segs[segs.len() - keep_segs..].join("-");
            let tail_w = char_width(&tail);
            // Need at least 3 leading chars + 1 ellipsis + tail_w <= max_cols.
            if tail_w + 4 <= max_cols {
                let head_budget = max_cols - tail_w - 1;
                let mut head = String::new();
                let mut hw = 0usize;
                for c in s.chars() {
                    let cw = char_display_width(c);
                    if hw + cw > head_budget {
                        break;
                    }
                    head.push(c);
                    hw += cw;
                }
                let head_trimmed = head.trim_end_matches('-');
                return format!("{head_trimmed}…{tail}");
            }
        }
    }
    truncate_middle(s, max_cols)
}

/// Truncate an `owner/repo` project slug by meaning without EVER producing
/// double ellipses (`…/…`): shorten `owner/` first while keeping `repo` intact;
/// if `repo` itself exceeds `max_cols - 2`, middle-elide `repo` alone (at most
/// one `…` per cell).
pub fn truncate_project(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if char_width(s) <= max_cols {
        return s.to_string();
    }
    if let Some((owner, repo)) = s.rsplit_once('/')
        && !owner.is_empty()
        && !repo.is_empty()
    {
        let repo_w = char_width(repo);
        // Need `owner_budget + 1 ('/') + repo_w <= max_cols`.
        if repo_w + 2 <= max_cols {
            let owner_budget = max_cols - repo_w - 1;
            if owner_budget == 1 {
                return format!("…/{repo}");
            }
            let keep_owner = owner_budget - 1;
            let mut prefix = String::new();
            let mut pw = 0usize;
            for c in owner.chars() {
                let cw = char_display_width(c);
                if pw + cw > keep_owner {
                    break;
                }
                prefix.push(c);
                pw += cw;
            }
            return format!("{prefix}…/{repo}");
        }
        // Repo itself cannot fit with `…/`: middle-elide `repo` alone so a cell
        // never contains two ellipses (`…/nyc-real…ate-rust`).
        return truncate_middle(repo, max_cols);
    }
    truncate_middle(s, max_cols)
}

/// Lay out two multi-line text blocks side-by-side with `gap` spaces between
/// them, preserving ANSI escapes and emitting zero trailing whitespace.
pub fn render_two_columns(left: &str, right: &str, gap: usize) -> String {
    let left_lines: Vec<&str> = left.lines().collect();
    let right_lines: Vec<&str> = right.lines().collect();
    let left_w = left_lines
        .iter()
        .map(|l| visible_width(l))
        .max()
        .unwrap_or(0);
    let rows = left_lines.len().max(right_lines.len());
    let gap_str = " ".repeat(gap);
    let mut out = Vec::with_capacity(rows);
    for i in 0..rows {
        let l = left_lines.get(i).copied().unwrap_or("");
        let r = right_lines.get(i).copied().unwrap_or("");
        if r.is_empty() {
            out.push(l.trim_end().to_string());
        } else {
            let lw = visible_width(l);
            let pad = left_w.saturating_sub(lw);
            out.push(format!("{l}{}{gap_str}{r}", " ".repeat(pad)));
        }
    }
    out.join("\n")
}

/// Display width of a string that may contain ANSI SGR or OSC 8 escape codes.
pub fn visible_width(s: &str) -> usize {
    let mut w = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                chars.next();
                let mut prev_esc = false;
                for nc in chars.by_ref() {
                    if prev_esc && nc == '\\' {
                        break;
                    }
                    prev_esc = nc == '\x1b';
                }
            }
        } else {
            w += char_display_width(c);
        }
    }
    w
}

/// Word-wrap plain text to `max_width` columns without breaking words unless a
/// single token exceeds `max_width`.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(20);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in text.split_whitespace() {
        let wlen = char_width(word);
        if current_len == 0 {
            if wlen <= max_width {
                current.push_str(word);
                current_len = wlen;
            } else {
                // Hard-split overly long token (e.g. long URL or path).
                let chars: Vec<char> = word.chars().collect();
                for chunk in chars.chunks(max_width) {
                    let piece: String = chunk.iter().collect();
                    if char_width(&piece) == max_width {
                        lines.push(piece);
                    } else {
                        current = piece;
                        current_len = char_width(&current);
                    }
                }
            }
        } else if current_len + 1 + wlen <= max_width {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut current));
            if wlen <= max_width {
                current.push_str(word);
                current_len = wlen;
            } else {
                let chars: Vec<char> = word.chars().collect();
                for chunk in chars.chunks(max_width) {
                    let piece: String = chunk.iter().collect();
                    if char_width(&piece) == max_width {
                        lines.push(piece);
                    } else {
                        current = piece;
                        current_len = char_width(&current);
                    }
                }
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// --- Path, project, list, timestamp & model formatting ---

/// Shorten a leading `$HOME` prefix to `~` for compact human-readable output.
/// JSON outputs keep the full absolute path.
pub fn shorten_home(path: &str) -> String {
    if path.starts_with('~') || (!path.starts_with('/') && !path.contains('\\')) {
        return path.to_string();
    }
    let Some(home) = dirs::home_dir() else {
        return path.to_string();
    };
    let home_str = home.to_string_lossy();
    let home_trimmed = home_str.trim_end_matches(['/', '\\']);
    if home_trimmed.is_empty() {
        return path.to_string();
    }
    if path == home_trimmed {
        return "~".to_string();
    }
    if let Some(rest) = path.strip_prefix(home_trimmed)
        && (rest.starts_with('/') || rest.starts_with('\\'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Produce a clean, human-meaningful project name (`owner/repo`, `repo`, or
/// short `~`-relative path) for tables and headlines.
pub fn smart_project(path: &str, repo_remote: Option<&str>) -> String {
    if let Some(remote) = repo_remote
        && let Some(slug) = slug_from_remote(remote)
    {
        return slug;
    }

    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "-".to_string();
    }

    // Handle remote/local Codex worktree paths like:
    // `/storage/user/codex/worktrees/d674/downrange` or `/home/user/.codex/worktrees/38b0/downrange`
    if let Some(idx) = trimmed
        .find("/.codex/worktrees/")
        .or_else(|| trimmed.find("/codex/worktrees/"))
    {
        let after = &trimmed[idx..];
        let parts: Vec<&str> = after.split('/').filter(|s| !s.is_empty()).collect();
        // ["codex"|".codex", "worktrees", "<hash>", "<repo>", ...]
        if parts.len() >= 4 {
            return format!("{} (wt:{})", parts[3], parts[2]);
        }
    }

    // Strip standard home & workspace roots (`/Users/<u>/Projects/`, `/home/<u>/Projects/`, `~/Projects/`, etc.).
    let short = shorten_home(trimmed);
    let rel_after_home = short
        .strip_prefix("~/")
        .or_else(|| strip_unix_home_prefix(trimmed));

    if let Some(rel) = rel_after_home {
        for root in [
            "Projects/",
            "projects/",
            "Code/",
            "code/",
            "src/",
            "dev/",
            "repos/",
            "workspace/",
        ] {
            if let Some(under) = rel.strip_prefix(root) {
                let segs: Vec<&str> = under.split('/').filter(|s| !s.is_empty()).collect();
                if segs.len() >= 2 {
                    return format!("{}/{}", segs[0], segs[1]);
                } else if segs.len() == 1 {
                    return segs[0].to_string();
                }
            }
        }
        return format!("~/{rel}");
    }

    // Non-home storage / volume mounts like `/Volumes/DownrangeWork/wt-baikonur`
    // or `/storage-fast/qre-worktrees/sale-consumer-pr2`.
    let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 3 && (segs[0].starts_with("storage") || segs[0] == "Volumes") {
        // Handle `/Volumes/ExternalStorage/Projects/<owner>/<repo>`
        if let Some(p_idx) = segs
            .iter()
            .position(|s| s.eq_ignore_ascii_case("Projects") || s.eq_ignore_ascii_case("Code"))
            && segs.len() >= p_idx + 3
        {
            return format!("{}/{}", segs[p_idx + 1], segs[p_idx + 2]);
        }
        return format!("{}/{}", segs[segs.len() - 2], segs[segs.len() - 1]);
    }

    short
}

/// Extract canonical `owner/repo` key for deduplicating cross-host dashboard rows.
pub fn canonical_repo_key(path: &str, repo_remote: Option<&str>) -> String {
    if let Some(remote) = repo_remote
        && let Some(slug) = slug_from_remote(remote)
    {
        return slug.to_ascii_lowercase();
    }
    let trimmed = path.trim_end_matches('/');
    // Codex worktree `<repo>` -> match by lowercase repo basename if we have a full owner/repo elsewhere.
    if let Some(idx) = trimmed
        .find("/.codex/worktrees/")
        .or_else(|| trimmed.find("/codex/worktrees/"))
    {
        let parts: Vec<&str> = trimmed[idx..]
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() >= 4 {
            return format!("basename:{}", parts[3].to_ascii_lowercase());
        }
    }
    smart_project(path, repo_remote).to_ascii_lowercase()
}

fn strip_unix_home_prefix(path: &str) -> Option<&str> {
    for prefix in ["/Users/", "/home/"] {
        if let Some(rest) = path.strip_prefix(prefix)
            && let Some((_, tail)) = rest.split_once('/')
            && !tail.is_empty()
        {
            return Some(tail);
        }
    }
    None
}

fn slug_from_remote(remote: &str) -> Option<String> {
    let clean = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    let parts: Vec<&str> = clean
        .split(['/', ':'])
        .filter(|s| !s.is_empty() && *s != "https" && *s != "http" && *s != "ssh")
        .collect();
    if parts.len() >= 2 {
        let owner = parts[parts.len() - 2];
        let repo = parts[parts.len() - 1];
        if !owner.contains('@') && !owner.contains('.') && !repo.is_empty() {
            return Some(format!("{owner}/{repo}"));
        }
        // Handle `git@github.com:owner/repo` -> owner is second-to-last, not containing `@`
        if parts.len() >= 3 {
            let o = parts[parts.len() - 2];
            let r = parts[parts.len() - 1];
            if !o.is_empty() && !r.is_empty() {
                return Some(format!("{o}/{r}"));
            }
        }
    }
    None
}

/// Shorten `$HOME` to `~` and apply smart project shortening.
pub fn display_project(path: &str) -> String {
    smart_project(path, None)
}

fn has_multiple_distinct<'a, I: IntoIterator<Item = &'a str>>(items: I) -> bool {
    let mut seen: Option<&str> = None;
    for item in items {
        match seen {
            None => seen = Some(item),
            Some(first) if first != item => return true,
            _ => {}
        }
    }
    false
}

/// Whether a result set spans more than one provider.
pub fn spans_providers<'a, I: IntoIterator<Item = &'a str>>(providers: I) -> bool {
    has_multiple_distinct(providers)
}

/// Whether a result set spans more than one host.
pub fn spans_hosts<'a, I: IntoIterator<Item = &'a str>>(hosts: I) -> bool {
    has_multiple_distinct(hosts)
}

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

/// Format a percentage with comma separators for large values (`42.5%`, `25,098%`).
pub fn fmt_percent(pct: f64) -> String {
    if pct.abs() >= 1000.0 {
        format!("{}%", fmt_count(pct.abs().round() as u64))
    } else {
        format!("{pct:.1}%")
    }
}

fn group_thousands_u64(n: u64) -> String {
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
            let hint = "Checked default transcript directories (~/.claude, ~/.codex, ~/.copilot, ~/.gemini, ...). Run 'scriber sync --status --deep' to inspect all 21 providers, or pass '--session-dir <provider>=<path>'.";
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_thousands_edge_cases() {
        assert_eq!(group_thousands_u64(0), "0");
        assert_eq!(group_thousands_u64(999), "999");
        assert_eq!(group_thousands_u64(1_000), "1,000");
        assert_eq!(group_thousands_u64(12_345), "12,345");
        assert_eq!(group_thousands_u64(1_234_567), "1,234,567");
        assert_eq!(group_thousands_u64(1_000_000_000), "1,000,000,000");
    }

    #[test]
    fn fmt_tokens_compact_formats_scales_cleanly() {
        assert_eq!(fmt_tokens_compact(0), "0");
        assert_eq!(fmt_tokens_compact(999), "999");
        assert_eq!(fmt_tokens_compact(1_000), "1.0K");
        assert_eq!(fmt_tokens_compact(207_576), "207.6K");
        assert_eq!(fmt_tokens_compact(1_513_254), "1.5M");
        assert_eq!(fmt_tokens_compact(999_999), "1.0M");
        assert_eq!(fmt_tokens_compact(16_129_701_931), "16.1B");
        assert_eq!(fmt_tokens_compact(935_305_364_072), "935.3B");
        assert_eq!(fmt_tokens_compact(1_250_000_000_000), "1.2T");
    }

    #[test]
    fn fmt_cost_rounds_to_two_decimals() {
        assert_eq!(fmt_cost(12735.6563), "$12,735.66");
        assert_eq!(fmt_cost(0.0), "$0.00");
        assert_eq!(fmt_cost(0.125), "$0.13");
        assert_eq!(fmt_cost(1_234_567.89), "$1,234,567.89");
    }

    #[test]
    fn fmt_cost_preserves_sub_cent_precision() {
        assert_eq!(fmt_cost(0.0040), "$0.0040");
        assert_eq!(fmt_cost(0.0001), "$0.0001");
        assert_eq!(fmt_cost(-0.003), "-$0.0030");
        assert_eq!(fmt_cost(0.005), "$0.01");
    }

    #[test]
    fn fmt_cost_negative_sign_outside_dollar() {
        assert_eq!(fmt_cost(-5.5), "-$5.50");
    }

    #[test]
    fn smart_project_extracts_owner_repo_and_worktrees() {
        assert_eq!(
            smart_project("/Users/jamesbrink/Projects/utensils/scriber", None),
            "utensils/scriber"
        );
        assert_eq!(
            smart_project("/home/jamesbrink/Projects/jamesbrink/downrange", None),
            "jamesbrink/downrange"
        );
        assert_eq!(
            smart_project("/storage/jamesbrink/codex/worktrees/d674/downrange", None),
            "downrange (wt:d674)"
        );
        assert_eq!(
            smart_project(
                "/Users/me/anything",
                Some("https://github.com/utensils/mold.git")
            ),
            "utensils/mold"
        );
    }

    #[test]
    fn fmt_model_with_family_avoids_duplication() {
        assert_eq!(
            fmt_model_with_family("Opus", "claude-opus-5-5"),
            "Opus (5-5)"
        );
        assert_eq!(fmt_model_with_family("Sol", "gpt-5.6-sol"), "Sol (gpt-5.6)");
        assert_eq!(
            fmt_model_with_family("Astra", "gpt-6.3-astra"),
            "Astra (gpt-6.3)"
        );
        assert_eq!(
            fmt_model_with_family("GPT-5", "openai-codex/gpt-5.5"),
            "GPT-5 (gpt-5.5)"
        );
        assert_eq!(fmt_model_with_family("Gemini", "gemini"), "Gemini");
    }

    #[test]
    fn fmt_list_collapses_long_lists() {
        let items: Vec<String> = ["claude", "codex", "omp", "pi"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(fmt_list(&items, 2), "claude, codex +2");
        assert_eq!(fmt_list(&items[..2], 2), "claude, codex");
        assert_eq!(fmt_list(&[], 2), "-");
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') {
                    chars.next();
                    let mut prev_esc = false;
                    for nc in chars.by_ref() {
                        if prev_esc && nc == '\\' {
                            break;
                        }
                        prev_esc = nc == '\x1b';
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn smart_table_never_overflows_80_cols_or_splits_numbers() {
        let mut t = SmartTable::new(vec![
            Col::flex_middle("Project", 14),
            Col::fixed_right("Sessions"),
            Col::fixed_right("Input"),
            Col::fixed_right("Output"),
            Col::fixed_right("C.Write").priority(1),
            Col::fixed_right("C.Read").priority(1),
            Col::flex_end("Models", 12).priority(3),
            Col::fixed_right("Cost"),
        ]);
        t.add_row(vec![
            SmartCell::project("quantierra/nyc-real-estate-rust"),
            SmartCell::count(27_130),
            SmartCell::tokens(8_907_039_493),
            SmartCell::tokens(2_423_108_101),
            SmartCell::tokens(16_129_701_931),
            SmartCell::tokens(907_845_514_547),
            SmartCell::model("Opus, Sonnet +12"),
            SmartCell::cost(501_085.85),
        ]);
        t.set_total_row(vec![
            SmartCell::bold("TOTAL"),
            SmartCell::bold("27,130"),
            SmartCell::bold("8.9B"),
            SmartCell::bold("2.4B"),
            SmartCell::bold("16.1B"),
            SmartCell::bold("907.8B"),
            SmartCell::plain(""),
            SmartCell::bold("$501,085.85"),
        ]);

        for width in [80, 100, 120] {
            let rendered = strip_ansi(&t.render_width(width));
            let lines: Vec<&str> = rendered.lines().collect();
            assert_eq!(lines.len(), 5, "strict 1-line rows at {width}:\n{rendered}");
            for line in &lines {
                assert!(
                    char_width(line) <= width,
                    "line exceeded {width} cols ({}): {line}",
                    char_width(line)
                );
            }
            assert!(rendered.contains("$501,085.85"));
            assert!(rendered.contains("907.8B"));
        }
    }

    #[test]
    fn tree_child_preserves_indent_prefix_on_truncation() {
        let mut t = SmartTable::new(vec![Col::flex_end("Project", 14), Col::fixed_right("Cost")]);
        t.add_row(vec![
            SmartCell::tree_child("  ├─ ", "fix-issue-667-crexi-live-deals-stuck-hero"),
            SmartCell::cost(98.65),
        ]);
        let rendered = strip_ansi(&t.render_width(40));
        let row_line = rendered.lines().nth(2).unwrap();
        assert!(
            row_line.starts_with("  ├─ "),
            "lost tree prefix: {row_line}"
        );
        assert!(row_line.contains('…'), "expected ellipsis: {row_line}");
        assert!(char_width(row_line) <= 40);
    }

    #[test]
    fn spans_providers_and_hosts_detect_single_vs_multiple() {
        assert!(!has_multiple_distinct(std::iter::empty()));
        assert!(!has_multiple_distinct(["claude", "claude"]));
        assert!(has_multiple_distinct(["claude", "antigravity"]));
        assert!(!has_multiple_distinct(["halcyon", "halcyon"]));
        assert!(has_multiple_distinct(["halcyon", "hal9000"]));
    }

    #[test]
    fn truncate_model_marks_shortening_with_ellipsis() {
        assert_eq!(
            truncate_model("gemini-4-neon-high", 18),
            "gemini-4-neon-high"
        );
        assert_eq!(truncate_model("gemini-4-neon-high", 13), "gem…neon-high");
        assert_eq!(truncate_model("gpt-6.3-astra", 11), "gpt-6…astra");
        assert_eq!(truncate_model("opus-5-6", 12), "opus-5-6");
    }

    #[test]
    fn list_fit_never_cuts_plus_n_count() {
        let items: Vec<String> = [
            "antigravity",
            "claude",
            "codex",
            "copilot",
            "cursor",
            "omp",
            "pi",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let list = ListItems::Providers(items);
        for width in [14, 18, 22, 26, 34] {
            let (rendered, w) = render_list_fit(&list, width, false);
            let plain = strip_ansi(&rendered);
            assert!(
                w <= width && char_width(&plain) <= width,
                "width {width} exceeded: {plain:?}"
            );
            assert!(
                plain.contains("+") || plain.contains("pi"),
                "must preserve +N count at width {width}: {plain:?}"
            );
            assert!(
                !plain.ends_with("+…"),
                "must never chop +N into +… at width {width}: {plain:?}"
            );
        }
    }

    #[test]
    fn truncate_project_preserves_repo_name() {
        assert_eq!(
            truncate_project("jamesbrink/burnrate", 15),
            "james…/burnrate"
        );
        assert_eq!(
            truncate_project("jamesbrink/downrange", 14),
            "jam…/downrange"
        );
        assert_eq!(
            truncate_project("quantierra/nyc-real-estate-rust", 25),
            "qua…/nyc-real-estate-rust"
        );
        assert_eq!(
            truncate_project("DownrangeWork/wt-cape-waterway", 18),
            "…/wt-cape-waterway"
        );
    }

    #[test]
    fn render_two_columns_aligns_side_by_side() {
        let left = "A\nlonger";
        let right = "R1\nR2\nR3";
        let combined = render_two_columns(left, right, 3);
        let lines: Vec<&str> = combined.lines().collect();
        assert_eq!(lines, vec!["A        R1", "longer   R2", "         R3"]);
    }

    #[test]
    fn spinner_is_no_op_when_stderr_is_not_tty() {
        let s = Spinner::start("syncing...");
        s.finish();
    }
}
