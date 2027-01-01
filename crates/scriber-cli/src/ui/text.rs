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
    // Antigravity external worktree dir (`~/.gemini/antigravity[-cli]/worktrees/<repo>/<wt>`)
    // -> match by lowercase repo basename if we have a full owner/repo elsewhere.
    // Never match arbitrary repo-internal `/worktrees/<branch>/<subpath>` paths.
    if let Some((_, rest)) = trimmed
        .split_once("/.gemini/antigravity/worktrees/")
        .or_else(|| trimmed.split_once("/.gemini/antigravity-cli/worktrees/"))
    {
        let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            return format!("basename:{}", parts[0].to_ascii_lowercase());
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

pub(super) fn has_multiple_distinct<'a, I: IntoIterator<Item = &'a str>>(items: I) -> bool {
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
