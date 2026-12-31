use std::fmt;

use super::table_cell::{Align, Col, FlexKind, ListItems, SmartCell};
use super::text::{
    char_width, truncate_end, truncate_middle, truncate_model, truncate_project, truncate_start,
};
use super::widgets::print_advisory_note;
use super::{Style, color_on, style_text, table_width_budget, term_width};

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
pub(super) fn render_list_fit(
    list: &ListItems,
    max_width: usize,
    unlimited: bool,
) -> (String, usize) {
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
