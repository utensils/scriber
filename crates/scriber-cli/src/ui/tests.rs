use super::format::group_thousands_u64;
use super::table::render_list_fit;
use super::text::has_multiple_distinct;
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
