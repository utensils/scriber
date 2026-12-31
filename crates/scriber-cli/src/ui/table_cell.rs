use super::Style;
use super::format::{fmt_cost, fmt_count, fmt_list, fmt_tokens};
use super::text::char_width;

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

    pub(super) fn min_width(&self) -> usize {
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

    pub(super) fn max_cap(&self) -> Option<usize> {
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

    pub(super) fn is_flex(&self) -> bool {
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

    pub(super) fn natural_width(&self, unlimited: bool) -> usize {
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

    pub(super) fn is_empty_cell(&self) -> bool {
        self.pre_styled.is_none()
            && self.list_items.is_none()
            && self.prefix.is_empty()
            && self.text.is_empty()
    }
}
