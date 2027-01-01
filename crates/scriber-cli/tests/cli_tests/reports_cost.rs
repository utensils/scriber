//! End-to-end tests: invoke the compiled `scriber` binary as a subprocess
//! against a fixture `$HOME` so every `commands::*::run` path is exercised.
//!
//! `cargo llvm-cov` instruments subprocesses, so these contribute to coverage
//! on the command modules. Tests deliberately set `HOME`, `NO_COLOR`, and
//! `SCRIBER_NO_INDEX_DEFAULT` to keep output stable and avoid drawing spinners.

use super::common::*;

#[test]
fn provider_timeline_budget_and_activity_reports_emit_json() {
    let home = fixture_home_with_codex();
    let synced = run(home.path(), &["sync"]);
    assert!(synced.status.success(), "stderr: {}", stderr_of(&synced));

    let providers = run(home.path(), &["sync", "--status", "--json"]);
    assert!(
        providers.status.success(),
        "stderr: {}",
        stderr_of(&providers)
    );
    let status_doc = json_of(&providers);
    let providers_json = status_doc["providers"].as_array().unwrap().clone();
    assert!(providers_json.iter().any(|r| r["provider"] == "codex"));
    assert!(providers_json.iter().all(|r| r["parse_failures"].is_null()));

    let providers_since = run(
        home.path(),
        &[
            "sync",
            "--status",
            "--provider",
            "codex",
            "--since",
            "2026-05-01",
            "--json",
        ],
    );
    assert!(
        providers_since.status.success(),
        "stderr: {}",
        stderr_of(&providers_since)
    );
    let providers_since_json = json_of(&providers_since)["providers"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(providers_since_json.len(), 1);
    assert_eq!(providers_since_json[0]["provider"], "codex");
    assert_eq!(providers_since_json[0]["indexed_sessions"], 1);

    let timeline = run(
        home.path(),
        &["stats", "--timeline", "--json", "--limit", "2"],
    );
    assert!(
        timeline.status.success(),
        "stderr: {}",
        stderr_of(&timeline)
    );
    let timeline_json = json_of(&timeline).as_array().unwrap().clone();
    assert!(timeline_json.iter().any(|r| r.get("bucket").is_some()));

    let budget = run(home.path(), &["cost", "--budget", "250", "--json"]);
    assert!(budget.status.success(), "stderr: {}", stderr_of(&budget));
    let budget_json = json_of(&budget);
    assert_eq!(budget_json["monthly_budget_usd"], 250.0);
    assert!(budget_json.get("projected_month_end_usd").is_some());

    let scoped_budget = run(
        home.path(),
        &[
            "cost",
            "--budget",
            "250",
            "--since",
            "2026-05-01",
            "--until",
            "2026-05-31",
            "--json",
        ],
    );
    assert!(
        scoped_budget.status.success(),
        "stderr: {}",
        stderr_of(&scoped_budget)
    );
    let scoped_budget_json = json_of(&scoped_budget);
    assert_eq!(scoped_budget_json["period_start"], "2026-05-01");
    assert_eq!(scoped_budget_json["period_end"], "2026-05-31");
    assert_eq!(scoped_budget_json["days_elapsed"], 31);
    assert_eq!(scoped_budget_json["days_in_month"], 31);
    assert_eq!(
        scoped_budget_json["spent_usd"],
        scoped_budget_json["projected_month_end_usd"]
    );

    let activity = run(
        home.path(),
        &["stats", "--activity", "--json", "--limit", "2"],
    );
    assert!(
        activity.status.success(),
        "stderr: {}",
        stderr_of(&activity)
    );
    let activity_json = json_of(&activity);
    assert!(activity_json.get("summary").is_some());
    assert!(activity_json.get("recent_sessions").is_some());
}

#[test]
fn provider_timeline_budget_and_activity_reports_render_text() {
    let home = fixture_home_with_codex();

    let providers = run(home.path(), &["sync", "--status", "--deep"]);
    assert!(
        providers.status.success(),
        "stderr: {}",
        stderr_of(&providers)
    );
    let provider_text = stdout_of(&providers);
    assert!(
        provider_text.contains("Provider"),
        "missing header: {provider_text}"
    );
    assert!(
        provider_text.contains("Parse Failures"),
        "missing deep column: {provider_text}"
    );
    assert!(
        provider_text.contains("codex"),
        "missing codex row: {provider_text}"
    );

    let timeline = run(
        home.path(),
        &["stats", "--timeline", "--weekly", "--limit", "4"],
    );
    assert!(
        timeline.status.success(),
        "stderr: {}",
        stderr_of(&timeline)
    );
    let timeline_text = stdout_of(&timeline);
    assert!(
        timeline_text.contains("Week"),
        "missing weekly column: {timeline_text}"
    );
    assert!(
        timeline_text.contains("Sessions"),
        "missing sessions column: {timeline_text}"
    );
    assert!(
        timeline_text.contains("Cost"),
        "missing cost column: {timeline_text}"
    );

    let budget = run(
        home.path(),
        &[
            "cost",
            "--budget",
            "250",
            "--since",
            "2026-05-01",
            "--until",
            "2026-05-31",
        ],
    );
    assert!(budget.status.success(), "stderr: {}", stderr_of(&budget));
    let budget_text = stdout_of(&budget);
    assert!(
        budget_text.contains("Budget"),
        "missing budget table: {budget_text}"
    );
    assert!(
        budget_text.contains("Projected"),
        "missing projected column: {budget_text}"
    );

    let invalid_budget = run(home.path(), &["cost", "--budget", "0"]);
    assert!(
        !invalid_budget.status.success(),
        "zero monthly budget should fail"
    );
    assert!(
        stderr_of(&invalid_budget).contains("--budget must be greater than 0"),
        "missing validation message: {}",
        stderr_of(&invalid_budget)
    );

    let activity = run(home.path(), &["stats", "--activity", "--limit", "3"]);
    assert!(
        activity.status.success(),
        "stderr: {}",
        stderr_of(&activity)
    );
    let activity_text = stdout_of(&activity);
    for label in [
        "Sessions",
        "Cost",
        "Tokens",
        "Recent Sessions",
        "Recent PRs",
        "Hot Files",
        "Slow Projects",
    ] {
        assert!(
            activity_text.contains(label),
            "missing {label}: {activity_text}"
        );
    }
}

// --- sessions ---

#[test]
fn sessions_json_returns_expected_fields() {
    let home = fixture_home();
    let out = run(home.path(), &["sessions", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let v = json_of(&out);
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    for row in arr {
        assert!(row.get("project").is_some());
        assert!(row.get("session_id").is_some());
        assert!(row.get("file_path").is_some());
        assert!(row.get("message_count").is_some());
    }
}

#[test]
fn sessions_project_filter() {
    let home = fixture_home();
    let out = run(home.path(), &["sessions", "--json", "--project", "alpha"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1);
    assert!(
        arr[0]
            .get("project")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("alpha")
    );
}

#[test]
fn sessions_text_output_lists_projects() {
    let home = fixture_home();
    let out = run(home.path(), &["sessions", "--limit", "10"]);
    assert!(out.status.success());
    let s = stdout_of(&out);
    assert!(s.contains("alpha"), "got: {s}");
    assert!(s.contains("beta"), "got: {s}");
}

#[test]
fn sessions_no_index_fallback_matches_indexed_count() {
    let home = fixture_home();
    let indexed = run(home.path(), &["sessions", "--json"]);
    let scanned = run(home.path(), &["sessions", "--json", "--no-index"]);
    assert_eq!(
        json_of(&indexed).as_array().unwrap().len(),
        json_of(&scanned).as_array().unwrap().len()
    );
}

#[test]
fn sessions_file_filter_returns_matching_session() {
    let home = fixture_home();
    let out = run(home.path(), &["sessions", "--json", "--file", "src/a.rs"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["session_id"].as_str(), Some("sess-a1"));
}

// --- cost ---

#[test]
fn cost_by_project_json() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert_eq!(arr.len(), 2);
    assert!(arr.iter().all(|r| r.get("cost_usd").is_some()));
}

#[test]
fn cost_per_session_json() {
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--by", "session", "--json"]);
    assert!(out.status.success());
    let arr = json_of(&out).as_array().unwrap().clone();
    assert!(!arr.is_empty());
    assert!(arr.iter().all(|r| r.get("session_id").is_some()));
    assert!(arr.iter().all(|r| r.get("models").is_some()));
}

#[test]
fn cost_text_output_has_total_row() {
    let home = fixture_home();
    let out = run(home.path(), &["cost"]);
    assert!(out.status.success());
    assert!(stdout_of(&out).contains("TOTAL"));
}

#[test]
fn cost_no_index_matches_indexed() {
    let home = fixture_home();
    let indexed = run(home.path(), &["cost", "--json"]);
    let scanned = run(home.path(), &["cost", "--json", "--no-index"]);
    assert_eq!(
        json_of(&indexed).as_array().unwrap().len(),
        json_of(&scanned).as_array().unwrap().len()
    );
}

/// The `$X,XXX.XX` figure from a table's `TOTAL` line (last `$`-prefixed token).
fn total_cost_figure(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains("TOTAL"))
        .expect("a TOTAL line");
    let dollar = line.rfind('$').expect("a $ figure in the TOTAL line");
    line[dollar..].trim().to_string()
}

#[test]
fn cost_total_matches_models_and_is_limit_invariant() {
    let home = fixture_home();

    let models = run(home.path(), &["cost", "--by", "model"]);
    let cost_full = run(home.path(), &["cost"]);
    let cost_limited = run(home.path(), &["cost", "--limit", "1"]);
    assert!(models.status.success() && cost_full.status.success() && cost_limited.status.success());

    let models_total = total_cost_figure(&stdout_of(&models));
    let cost_total = total_cost_figure(&stdout_of(&cost_full));
    let cost_limited_total = total_cost_figure(&stdout_of(&cost_limited));

    // The headline fix: cost's TOTAL equals models' total, and a smaller
    // `--limit` does not shrink it (it's the grand total, not a page subtotal).
    assert_eq!(
        cost_total, models_total,
        "cost TOTAL must equal models total"
    );
    assert_eq!(
        cost_limited_total, cost_total,
        "TOTAL must be limit-invariant"
    );

    // Truncation caption appears on stderr when piped (keeping stdout pure tabular data).
    let limited_err = stderr_of(&cost_limited);
    assert!(
        limited_err.contains("Showing top 1 of 2 projects"),
        "expected truncation caption on stderr, got:\n{limited_err}"
    );
    assert!(!stdout_of(&cost_limited).contains("Showing top"));
    assert!(!stderr_of(&cost_full).contains("Showing top"));
}

#[test]
fn cost_per_session_total_matches_by_project() {
    let home = fixture_home();
    let by_project = run(home.path(), &["cost"]);
    let per_session = run(home.path(), &["cost", "--by", "session"]);
    assert!(by_project.status.success() && per_session.status.success());

    let ps_out = stdout_of(&per_session);
    assert!(
        ps_out.contains("TOTAL"),
        "per-session should carry a TOTAL row"
    );
    assert_eq!(
        total_cost_figure(&ps_out),
        total_cost_figure(&stdout_of(&by_project)),
    );
}

#[test]
fn cost_caption_counts_zero_usage_projects_in_the_population() {
    // Regression: a zero-usage project still shows as a $0 row in the
    // by-project view (LEFT JOIN), so the truncation caption must count it.
    let home = fixture_home();
    let projects = home.path().join(".claude").join("projects");
    write_session(
        &projects,
        "-Users-test-Projects-gamma",
        "sess-g1",
        // A user message only — no assistant/token usage.
        &[
            r#"{"type":"user","sessionId":"sess-g1","timestamp":"2026-04-13T00:00:00Z","message":{"content":"ping"}}"#,
        ],
    );

    // Three projects (alpha, beta paid + gamma at $0); `--limit 2` hides one.
    let out = run(home.path(), &["cost", "--limit", "2"]);
    assert!(out.status.success());
    let text = stderr_of(&out);
    assert!(
        text.contains("Showing top 2 of 3 projects"),
        "zero-usage project must be counted in the caption population on stderr:\n{text}"
    );
}

#[test]
fn cost_json_has_no_totals_object() {
    // The fix is human-table only; JSON stays a flat per-row array.
    let home = fixture_home();
    let out = run(home.path(), &["cost", "--limit", "1", "--json"]);
    let arr = json_of(&out);
    assert!(arr.is_array(), "cost --json must remain a bare array");
    assert!(
        arr.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("project").is_some()),
        "every element is a per-project row (no totals object)"
    );
}

// --- clean, scoped CLI error rendering ---

#[test]
fn sync_repair_rollups_fixes_drift_non_destructively_via_cli() {
    let home = fixture_home();
    // Initial sync populates the v15 index.
    let init = run(home.path(), &["sync", "--local-only"]);
    assert!(init.status.success());

    let db_path = home.path().join(".scriber/index.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    // Mark one session off-disk (retained) and corrupt its materialized cost.
    conn.execute(
        "UPDATE sessions SET present_on_disk = 0, archived_at = 1700000000, total_cost_usd = 99999.0
         WHERE id = (SELECT MIN(id) FROM sessions)",
        [],
    )
    .unwrap();
    drop(conn);

    // `--status --deep --json` must report the 1 drifted session and recommend `--repair-rollups`.
    let deep = run(home.path(), &["sync", "--status", "--deep", "--json"]);
    assert!(deep.status.success());
    let deep_json = json_of(&deep);
    assert_eq!(deep_json["rollup_drift_sessions"].as_u64(), Some(1));

    // `--repair-rollups` must repair the drift while preserving retained rows.
    let repair = run(home.path(), &["sync", "--repair-rollups"]);
    assert!(repair.status.success());
    let repair_out = stdout_of(&repair);
    assert!(
        repair_out.contains("1 drifted session repaired"),
        "expected repair count in output:\n{repair_out}"
    );

    let after = run(home.path(), &["sync", "--status", "--deep", "--json"]);
    assert!(after.status.success());
    let after_json = json_of(&after);
    assert_eq!(after_json["rollup_drift_sessions"].as_u64(), Some(0));
    assert_eq!(
        after_json["retention"]["retained_sessions"].as_u64(),
        Some(1)
    );
}

#[test]
fn tied_projects_and_cost_no_index_order_deterministically() {
    let home = tempfile::TempDir::new().unwrap();
    let projects = home.path().join(".claude").join("projects");
    // Four distinct projects + three worktrees sharing the same display label
    // (`foo (worktree)`) with identical $0 cost so raw-key tie-breaking is exercised.
    for dir in [
        "-Users-test-Projects-zeta",
        "-Users-test-Projects-alpha",
        "-Users-test-Projects-mu",
        "-Users-test-Projects-beta",
        "-Users-test-Projects-foo-.claude-worktrees-wt-c",
        "-Users-test-Projects-foo-.claude-worktrees-wt-a",
        "-Users-test-Projects-foo-.claude-worktrees-wt-b",
    ] {
        let sid = format!("sess-{}", dir.trim_start_matches('-'));
        write_session(
            &projects,
            dir,
            &sid,
            &[&format!(
                r#"{{"type":"user","sessionId":"{sid}","timestamp":"2026-04-13T00:00:00Z","message":{{"content":"hi"}}}}"#
            )],
        );
    }
    let first_proj = stdout_of(&run(home.path(), &["projects", "-l", "3", "--json"]));
    let first_cost = stdout_of(&run(
        home.path(),
        &["cost", "--no-index", "-l", "5", "--json"],
    ));
    for _ in 0..8 {
        assert_eq!(
            stdout_of(&run(home.path(), &["projects", "-l", "3", "--json"])),
            first_proj,
            "scriber projects --json must be deterministic across ties"
        );
        assert_eq!(
            stdout_of(&run(
                home.path(),
                &["cost", "--no-index", "-l", "5", "--json"]
            )),
            first_cost,
            "scriber cost --no-index --json must be deterministic across tied worktree labels"
        );
    }
}
