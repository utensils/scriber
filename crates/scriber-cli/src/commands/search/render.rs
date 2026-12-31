use crate::ui;

pub(super) fn clean_snippet_text(raw: &str) -> String {
    let mut tokens = Vec::new();
    for tok in raw.split_whitespace() {
        // Strip raw Markdown heading markers (`#`, `##`, `###`, `####`) that leak
        // when newlines are flattened into single-line snippets.
        if tok.chars().all(|c| c == '#') && tok.len() <= 6 {
            continue;
        }
        // Normalize ASCII `...` ellipses to single-glyph `…` consistently.
        let cleaned = tok.replace("...", "…");
        tokens.push(cleaned);
    }
    let joined = tokens.join(" ");
    // Strip noisy shell-tool wrapper prefixes (`Completed At: ... Command exited
    // with code 0. Command output:`) when actual matched content follows.
    if let Some(pos) = joined.find("Command output:") {
        let after = joined[pos + "Command output:".len()..].trim();
        if !after.is_empty() && after.contains("[[") {
            return format!("…{after}");
        }
    }
    joined
}

fn parse_snippet_highlights(compact: &str) -> (String, Vec<(usize, usize)>) {
    let mut plain = String::with_capacity(compact.len());
    let mut highlights: Vec<(usize, usize)> = Vec::new();
    let mut rest = compact;
    while let Some(start) = rest.find("[[") {
        let (before, after_start) = rest.split_at(start);
        plain.push_str(before);
        let after_start = &after_start[2..];
        if let Some(end) = after_start.find("]]") {
            let (matched, after_end) = after_start.split_at(end);
            let h_start = plain.chars().count();
            plain.push_str(matched);
            let h_end = plain.chars().count();
            highlights.push((h_start, h_end));
            rest = &after_end[2..];
        } else {
            plain.push_str(after_start);
            rest = "";
        }
    }
    plain.push_str(rest);
    (plain, highlights)
}

fn compute_snippet_window(
    chars: &[char],
    highlights: &[(usize, usize)],
    max_chars: usize,
) -> (usize, usize) {
    let total = chars.len();
    if total <= max_chars {
        return (0, total);
    }
    let Some(&(h_start, h_end)) = highlights.first() else {
        return (0, max_chars);
    };
    let center = (h_start + h_end) / 2;
    let half = max_chars / 2;
    let mut s = center.saturating_sub(half);
    let mut e = (s + max_chars).min(total);
    if e - s < max_chars {
        s = e.saturating_sub(max_chars);
    }
    // Snap to word boundaries where possible.
    if s > 0
        && let Some(rel) = chars[s..e].iter().position(|&c| c == ' ')
        && rel < 16
    {
        s += rel + 1;
    }
    if e < total
        && let Some(rel) = chars[s..e].iter().rposition(|&c| c == ' ')
        && (e - s) - rel < 16
    {
        e = s + rel;
    }
    (s, e)
}

fn append_highlighted_span(
    chars: &[char],
    highlights: &[(usize, usize)],
    start: usize,
    end: usize,
    out: &mut String,
    out_len: &mut usize,
) {
    let is_highlighted =
        |idx: usize| -> bool { highlights.iter().any(|&(hs, he)| idx >= hs && idx < he) };
    let mut k = start;
    while k < end {
        let hl = is_highlighted(k);
        let run_start = k;
        while k < end && is_highlighted(k) == hl {
            k += 1;
        }
        let run: String = chars[run_start..k].iter().collect();
        if hl {
            out.push_str(&ui::match_highlight(&run));
        } else {
            out.push_str(&run);
        }
        *out_len += k - run_start;
    }
}

fn collect_tagged_words(
    chars: &[char],
    highlights: &[(usize, usize)],
    win_start: usize,
    win_end: usize,
    body_width: usize,
) -> Vec<(String, usize)> {
    let total = chars.len();
    let prefix = if win_start > 0 { "…" } else { "" };
    let suffix = if win_end < total { "…" } else { "" };

    let mut tagged_words: Vec<(String, usize)> = Vec::new();
    let mut cur_styled = String::new();
    let mut cur_len = 0usize;
    if !prefix.is_empty() {
        cur_styled.push_str(&ui::note(prefix));
        cur_len += 1;
    }

    let mut i = win_start;
    while i < win_end {
        if chars[i] == ' ' {
            if cur_len > 0 {
                tagged_words.push((std::mem::take(&mut cur_styled), cur_len));
                cur_len = 0;
            }
            i += 1;
            continue;
        }
        // Collect a whole whitespace-delimited token so long filenames/paths
        // never split mid-extension (e.g. `...publications.` / `sql`) across lines.
        let tok_start = i;
        while i < win_end && chars[i] != ' ' {
            i += 1;
        }
        let tok_len = i - tok_start;
        if cur_len + tok_len <= body_width {
            append_highlighted_span(
                chars,
                highlights,
                tok_start,
                i,
                &mut cur_styled,
                &mut cur_len,
            );
        } else {
            // Single token exceeds line width: middle-elide cleanly preserving
            // both the start and file extension, and highlight ONLY matched
            // characters (never the entire file path).
            let budget = body_width.saturating_sub(cur_len).max(16);
            let keep = budget.saturating_sub(1);
            let head_n = keep.div_ceil(2);
            let tail_n = keep - head_n;
            let head_end = (tok_start + head_n).min(i);
            let tail_start = i.saturating_sub(tail_n).max(head_end);

            append_highlighted_span(
                chars,
                highlights,
                tok_start,
                head_end,
                &mut cur_styled,
                &mut cur_len,
            );
            cur_styled.push('…');
            cur_len += 1;
            append_highlighted_span(
                chars,
                highlights,
                tail_start,
                i,
                &mut cur_styled,
                &mut cur_len,
            );
        }
    }
    if !suffix.is_empty() {
        cur_styled.push_str(&ui::note(suffix));
        cur_len += 1;
    }
    if cur_len > 0 {
        tagged_words.push((cur_styled, cur_len));
    }
    tagged_words
}

fn wrap_tagged_words(
    tagged_words: Vec<(String, usize)>,
    body_width: usize,
    max_lines: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_len = 0usize;
    for (word, wlen) in tagged_words {
        if line_len == 0 {
            line.push_str(&word);
            line_len = wlen;
        } else if line_len + 1 + wlen <= body_width {
            line.push(' ');
            line.push_str(&word);
            line_len += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut line));
            if lines.len() >= max_lines {
                // Append ellipsis to last line if truncated early.
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                {
                    last.push_str(&ui::note("…"));
                }
                return lines;
            }
            line.push_str(&word);
            line_len = wlen;
        }
    }
    if !line.is_empty() && lines.len() < max_lines {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Center a snippet around the first `[[match]]` marker, wrap it cleanly to
/// `max_width` columns, cap at `max_lines` lines, and apply match highlighting
/// without distorting line lengths.
pub(super) fn render_wrapped_indexed_snippet(
    snippet: &str,
    max_width: usize,
    max_lines: usize,
) -> Vec<String> {
    let body_width = max_width.saturating_sub(11).max(30);
    let max_chars = body_width * max_lines;

    let compact = clean_snippet_text(snippet);
    let (plain, highlights) = parse_snippet_highlights(&compact);
    if ui::is_piped() {
        return vec![plain];
    }

    let chars: Vec<char> = plain.chars().collect();
    let (win_start, win_end) = compute_snippet_window(&chars, &highlights, max_chars);
    let tagged_words = collect_tagged_words(&chars, &highlights, win_start, win_end, body_width);
    wrap_tagged_words(tagged_words, body_width, max_lines)
}

pub(super) fn build_file_scan_snippet(line: &str, query: &str, case_sensitive: bool) -> String {
    const CONTEXT: usize = 80;
    let haystack = if case_sensitive {
        line.to_string()
    } else {
        line.to_lowercase()
    };
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let Some(pos) = haystack.find(&needle) else {
        return line.to_string();
    };
    let match_end = pos + needle.len();

    let mut window_start = pos.saturating_sub(CONTEXT);
    while window_start > 0 && !line.is_char_boundary(window_start) {
        window_start -= 1;
    }
    let mut window_end = (match_end + CONTEXT).min(line.len());
    while window_end < line.len() && !line.is_char_boundary(window_end) {
        window_end += 1;
    }
    let prefix = if window_start > 0 { "…" } else { "" };
    let suffix = if window_end < line.len() { "…" } else { "" };

    if line.is_char_boundary(pos) && line.is_char_boundary(match_end) {
        format!(
            "{prefix}{}[[{}]]{}{suffix}",
            &line[window_start..pos],
            &line[pos..match_end],
            &line[match_end..window_end],
        )
    } else {
        format!("{prefix}{}{suffix}", &line[window_start..window_end])
    }
}
