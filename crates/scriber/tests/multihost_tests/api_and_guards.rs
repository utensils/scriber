use std::collections::BTreeMap;
use std::fs;

use rusqlite::{Connection, params};
use scriber::api::{Filter, Scriber, ScriberConfig};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, Provider};
use scriber::remote::{RemoteOs, RemotesConfig, build_mirror_providers};
use scriber::store::SessionStore;
use tempfile::TempDir;

use super::common::*;

#[test]
fn scriber_api_exposes_multihost_queries_and_remotes_config() {
    let dir = TempDir::new().unwrap();
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();

    // Point `HOME` at an empty temp dir while constructing `Scriber` so
    // `ensure_fresh` never scans the developer's real `$HOME`, serialized via
    // `HomeGuard` so parallel tests never race on `HOME`.
    let _home = HomeGuard::set(dir.path());
    let result = (|| -> anyhow::Result<()> {
        let mut cx = Scriber::with_config(ScriberConfig {
            state_dir: Some(state_dir.clone()),
            providers: Vec::new(),
            pricing_overrides: BTreeMap::new(),
        })?;

        let plato_mirror = dir.path().join("plato-mirror");
        write_claude_jsonl(
            &plato_mirror.join(".claude/projects"),
            "-home-me-repo",
            "api-plato-1",
            "/home/me/repo",
            "hello api",
        );
        let plato_provs =
            build_mirror_providers(&plato_mirror, RemoteOs::Linux, &BTreeMap::new(), &[])?;
        cx.index_mut()
            .sync_providers_for_host(&plato_provs, "plato")?;

        let hosts = cx.hosts()?;
        assert!(hosts.contains(&"plato".to_string()));

        let costs = cx.costs_by_host(
            None,
            Filter {
                hosts: vec!["plato".to_string()],
                ..Default::default()
            },
        )?;
        assert_eq!(costs.len(), 1);
        assert_eq!(costs[0].host, "plato");
        assert_eq!(costs[0].session_count, 1);

        let status = cx.host_status(Filter::default())?;
        assert!(
            status
                .iter()
                .any(|h| h.host == "plato" && h.live_sessions == 1)
        );

        // Validate remotes.json parsing & auto_sync defaults.
        let remotes_path = state_dir.join("remotes.json");
        fs::write(
            &remotes_path,
            r#"{
              "local_host": "halcyon",
              "remotes": {
                "hal9000": { "ssh": "hal9000" },
                "plato":   { "ssh": "james@plato", "auto_sync": true },
                "offline": { "ssh": "offline.box", "auto_sync": false }
              }
            }"#,
        )?;
        let cfg = RemotesConfig::load(&remotes_path)?;
        assert_eq!(cfg.local_host.as_deref(), Some("halcyon"));
        assert_eq!(cfg.all_targets().len(), 3);
        assert_eq!(cfg.auto_sync_targets().len(), 2);

        // C1 regression check: `.claudex/` twin whose `.scriber/` copy exists
        // must be superseded (never deleted) on open so cost is never doubled.
        let twin_db = dir.path().join("twins.db");
        {
            let _init = IndexStore::open_at(&twin_db)?;
        }
        let legacy_path = format!("{}/.claudex/sources/bak/s1.jsonl", dir.path().display());
        let modern_path = format!("{}/.scriber/sources/bak/s1.jsonl", dir.path().display());
        {
            let conn = Connection::open(&twin_db)?;
            conn.execute(
                "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, present_on_disk)
                 VALUES ('/p', ?, 100, 100, 's1', 100, 'claude', 0)",
                params![legacy_path],
            )?;
            let id1 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
                 VALUES (?, 'claude-sonnet-4-6', 1000, 500, 10.0)",
                params![id1],
            )?;
            conn.execute(
                "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, present_on_disk)
                 VALUES ('/p', ?, 100, 100, 's1', 100, 'claude', 1)",
                params![modern_path],
            )?;
            let id2 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
                 VALUES (?, 'claude-sonnet-4-6', 1000, 500, 10.0)",
                params![id2],
            )?;
            conn.execute(
                "DELETE FROM meta WHERE key = 'claudex_twin_dedup_revision'",
                [],
            )?;
        }
        let idx_twins = IndexStore::open_at(&twin_db)?;
        let summary = idx_twins.query_cost_summary(None, &ResolvedFilter::default())?;
        assert_eq!(
            summary.session_count, 1,
            "legacy .claudex twin must be superseded"
        );
        assert!((summary.cost_usd - 10.0).abs() < 1e-6);
        let conn = Connection::open(&twin_db)?;
        let total_physical: i64 =
            conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        assert_eq!(
            total_physical, 2,
            "legacy twin must be superseded, not deleted"
        );

        Ok(())
    })();
    drop(_home);
    result.unwrap();
}

#[test]
fn non_codex_reassign_and_resync_does_not_double_count_and_rebuild_is_provider_scoped() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");

    // H1: Claude session initially imported from a manual backup dir, then
    // reassigned to hal9000, then synced from hal9000's mirror at a different path.
    let manual_claude = dir.path().join("manual-claude");
    write_claude_jsonl(
        &manual_claude,
        "-home-me-repo",
        "claude-reloc-1",
        "/home/me/repo",
        "from manual backup",
    );
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    idx.sync_now(&[Provider::Claude(ClaudeProvider::at(SessionStore::at(
        manual_claude.clone(),
    )))])
    .unwrap();
    let reassigned = idx
        .reassign_host_by_path_prefix(&manual_claude.to_string_lossy(), "hal9000")
        .unwrap();
    assert_eq!(reassigned, 1);

    let hal_mirror = dir.path().join("remotes/hal9000");
    write_claude_jsonl(
        &hal_mirror.join(".claude/projects"),
        "-home-me-repo",
        "claude-reloc-1",
        "/home/me/repo",
        "from manual backup",
    );
    write_codex_rollout(
        &hal_mirror.join(".codex/sessions/2026/04/01/rollout-2026-04-01T10-00-00-019d3bdd-cd36-7bb0-b199-73bfbad222e2.jsonl"),
        "019d3bdd-cd36-7bb0-b199-73bfbad222e2",
        "/home/me/repo",
        7_000,
        false,
    );

    let hal_provs =
        build_mirror_providers(&hal_mirror, RemoteOs::Linux, &BTreeMap::new(), &[]).unwrap();
    idx.sync_providers_for_host(&hal_provs, "hal9000").unwrap();

    // H1 assertion: Claude input tokens must stay 10,000 (NOT doubled to 20,000!).
    let claude_cost = idx
        .query_cost_summary(
            None,
            &ResolvedFilter {
                providers: vec!["claude".into()],
                hosts: vec!["hal9000".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(claude_cost.session_count, 1);
    assert_eq!(claude_cost.input_tokens, 10_000);

    // C1 assertion: `force_rebuild_host` with ONLY Codex must preserve Claude on hal9000!
    let codex_only = build_mirror_providers(
        &hal_mirror,
        RemoteOs::Linux,
        &BTreeMap::new(),
        &[scriber::filter::ProviderKind::Codex],
    )
    .unwrap();
    idx.force_rebuild_host(&codex_only, "hal9000").unwrap();
    let after_codex_rebuild = idx
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                hosts: vec!["hal9000".into()],
                ..Default::default()
            },
            20,
        )
        .unwrap();
    assert_eq!(
        after_codex_rebuild.len(),
        2,
        "rebuilding codex on hal9000 must preserve hal9000's claude session (C1)"
    );
}

#[test]
fn merge_dedup_handles_path_embedded_source_keys_and_cross_host_generic_stems() {
    let dir = TempDir::new().unwrap();
    let dst_db = dir.path().join("dst.db");
    let src_db = dir.path().join("src.db");

    {
        let _d = IndexStore::open_at(&dst_db).unwrap();
        let _s = IndexStore::open_at(&src_db).unwrap();
    }

    // Seed identical path `/home/me/.omp/run/changes.jsonl` on host A (dst) and host B (src),
    // PLUS an OpenCode-style session with different path-embedded `source_key`s and the SAME `session_id` (H2).
    {
        let conn = Connection::open(&dst_db).unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, message_count, indexed_at, provider, present_on_disk, host)
             VALUES ('/home/me/a', '/home/me/.omp/run/changes.jsonl', 100, 100, 'changes', 2, 100, 'omp', 1, 'host-a')",
            [],
        )
        .unwrap();
        let id_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
             VALUES (?, 'claude-sonnet-4-6', 1000, 200, 1.0)",
            params![id_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, source_key, message_count, indexed_at, provider, present_on_disk, host)
             VALUES ('/p', '/path/a/opencode.db/ses-12345', 100, 100, 'ses-12345', '/path/a/opencode.db#ses-12345', 2, 100, 'opencode', 1, '')",
            [],
        )
        .unwrap();
    }
    {
        let conn = Connection::open(&src_db).unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, message_count, indexed_at, provider, present_on_disk, host)
             VALUES ('/home/me/b', '/home/me/.omp/run/changes.jsonl', 200, 200, 'changes', 5, 200, 'omp', 1, '')",
            [],
        )
        .unwrap();
        let id_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO token_usage (session_id, model, input_tokens, output_tokens, cost_usd)
             VALUES (?, 'claude-sonnet-4-6', 5000, 1000, 5.0)",
            params![id_b],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, source_key, message_count, indexed_at, provider, present_on_disk, host)
             VALUES ('/p', '/path/b/opencode.db/ses-12345', 100, 100, 'ses-12345', '/path/b/opencode.db#ses-12345', 2, 100, 'opencode', 1, '')",
            [],
        )
        .unwrap();
    }

    let mut dst = IndexStore::open_at(&dst_db).unwrap();
    let rep = dst.merge_from_host(&src_db, Some("host-b")).unwrap();
    // H3: host-b's changes.jsonl MUST insert as its own row (not overwrite host-a).
    // H2: OpenCode ses-12345 with different path-embedded source_key MUST deduplicate (skip).
    assert_eq!(rep.inserted, 1, "only host-b changes.jsonl should insert");
    assert_eq!(
        rep.skipped, 1,
        "OpenCode session should deduplicate by session_id"
    );

    // M2: Remote row merged via index mode must preserve `present_on_disk = 1`.
    let host_b_rows = dst
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                hosts: vec!["host-b".into()],
                on_disk_only: true,
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(host_b_rows.len(), 1);
    assert!(host_b_rows[0].present_on_disk);
}

#[test]
fn ssh_option_whitespace_injection_and_claudex_cycle_and_remotes_reassign_guards() {
    // H6: whitespace injection in option values and -F must be rejected.
    assert!(
        scriber::remote::validate_ssh_options(&["-i".into(), "x -oProxyCommand=/tmp/evil".into()])
            .is_err()
    );
    assert!(
        scriber::remote::validate_ssh_options(&["-F".into(), "/tmp/ssh_config".into()]).is_err()
    );

    // M1: Reassigning managed `<state_dir>/remotes/...` back to local must be rejected.
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");
    let mut idx = IndexStore::open_at(&db_path).unwrap();
    let mirror = dir.path().join("remotes/hal9000");
    fs::create_dir_all(&mirror).unwrap();
    assert!(
        idx.reassign_host_by_path_prefix(&mirror.to_string_lossy(), "local")
            .is_err()
    );

    // H9: If `.scriber/` row was previously superseded by its `.claudex/` twin,
    // dedup_legacy_claudex_twins must promote `.scriber/` and supersede `.claudex/`
    // without creating a mutual cycle.
    let _home = HomeGuard::set(dir.path());
    let cycle_check = (|| -> anyhow::Result<()> {
        let cyc_db = dir.path().join("cycle.db");
        {
            let _ = IndexStore::open_at(&cyc_db)?;
        }
        let legacy = format!("{}/.claudex/sources/x/s1.jsonl", dir.path().display());
        let modern = format!("{}/.scriber/sources/x/s1.jsonl", dir.path().display());
        {
            let conn = Connection::open(&cyc_db)?;
            conn.execute(
                "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, present_on_disk)
                 VALUES ('/p', ?, 100, 100, 's1', 100, 'claude', 0)",
                params![legacy],
            )?;
            let legacy_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO sessions (project_name, file_path, file_size, file_mtime, session_id, indexed_at, provider, present_on_disk, superseded_by)
                 VALUES ('/p', ?, 100, 100, 's1', 100, 'claude', 1, ?)",
                params![modern, legacy_id],
            )?;
            conn.execute(
                "DELETE FROM meta WHERE key = 'claudex_twin_dedup_revision'",
                [],
            )?;
        }
        let idx = IndexStore::open_at(&cyc_db)?;
        let active = idx.query_sessions(None, None, &ResolvedFilter::default(), 10)?;
        assert_eq!(
            active.len(),
            1,
            "must keep exactly 1 active session (no H9 cycle)"
        );
        assert_eq!(active[0].file_path, modern);
        Ok(())
    })();
    drop(_home);
    cycle_check.unwrap();
}

#[test]
fn merge_applies_active_project_overrides_and_restores_cleanly() {
    let dir = TempDir::new().unwrap();
    let _home = HomeGuard::set(dir.path());
    let run_test = (|| -> anyhow::Result<()> {
        let cfg_dir = dir.path().join(".scriber");
        fs::create_dir_all(&cfg_dir)?;
        let cfg_path = cfg_dir.join("config.json");

        // Source DB on remote host with a row that already has repo_remote + worktree_name.
        let src_db = dir.path().join("src.db");
        {
            let _s = IndexStore::open_at(&src_db)?;
            let conn = Connection::open(&src_db)?;
            conn.execute(
                "INSERT INTO sessions (project_name, base_project_name, raw_cwd, worktree_name, repo_remote,
                    file_path, file_size, file_mtime, session_id, indexed_at, provider, present_on_disk)
                 VALUES
                 ('/remote/repo-a', NULL, '/remote/wt/feat-1', 'feat-1', 'github.com/acme/repo-a',
                  '/remote/s1.jsonl', 100, 100, 'aaaa1111-2222-3333-4444-555555555555',
                  100, 'claude', 1),
                 ('/src-only-override', '/remote/true-base', '/remote/true-base', NULL, 'github.com/acme/true-base',
                  '/remote/s2.jsonl', 100, 100, 'aaaa2222-2222-3333-4444-555555555555',
                  100, 'claude', 1),
                 ('/src-wt-override', '/Users/src/worktrees/real-clone', '/Users/src/worktrees/real-clone', 'real-clone', NULL,
                  '/remote/s3.jsonl', 100, 100, 'aaaa3333-2222-3333-4444-555555555555',
                  100, 'claude', 1)",
                [],
            )?;
        }

        // Destination DB opens with an active override matching `/remote/repo-a`.
        fs::write(
            &cfg_path,
            r#"{"projects":{"/remote/repo-a":"/local/canonical-a"}}"#,
        )?;
        let dst_db = cfg_dir.join("index.db");
        let mut dst = IndexStore::open_at(&dst_db)?;
        dst.merge_from_host(&src_db, Some("remote-box"))?;
        drop(dst);

        let fetch = |sid: &str| -> (String, Option<String>, Option<String>, Option<String>) {
            let conn = Connection::open(&dst_db).unwrap();
            conn.query_row(
                "SELECT project_name, base_project_name, worktree_name, repo_remote FROM sessions
                 WHERE session_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        assert_eq!(
            fetch("aaaa1111-2222-3333-4444-555555555555"),
            (
                "/local/canonical-a".into(),
                Some("/remote/repo-a".into()),
                Some("feat-1".into()),
                Some("github.com/acme/repo-a".into()),
            ),
            "merge must apply active override while preserving base_project_name, worktree_name, and repo_remote"
        );
        assert_eq!(
            fetch("aaaa2222-2222-3333-4444-555555555555"),
            (
                "/remote/true-base".into(),
                None,
                None,
                Some("github.com/acme/true-base".into()),
            ),
            "merge must read source base_project_name so source overrides never leak into destination"
        );
        assert_eq!(
            fetch("aaaa3333-2222-3333-4444-555555555555"),
            ("/Users/src/worktrees/real-clone".into(), None, None, None,),
            "merge must clear override-synthesized worktree label when destination has no matching override"
        );

        // Removing the override must restore the merged row to `/remote/repo-a`.
        fs::write(&cfg_path, "{}")?;
        let _reopened = IndexStore::open_at(&dst_db)?;
        assert_eq!(
            fetch("aaaa1111-2222-3333-4444-555555555555"),
            (
                "/remote/repo-a".into(),
                None,
                Some("feat-1".into()),
                Some("github.com/acme/repo-a".into()),
            )
        );
        Ok(())
    })();
    drop(_home);
    run_test.unwrap();
}

#[test]
fn v14_upgrade_retries_base_backfill_after_unreadable_config() {
    let dir = TempDir::new().unwrap();
    let _home = HomeGuard::set(dir.path());
    let run_test = (|| -> anyhow::Result<()> {
        let cfg_dir = dir.path().join(".scriber");
        fs::create_dir_all(&cfg_dir)?;
        let cfg_path = cfg_dir.join("config.json");
        let db_path = cfg_dir.join("index.db");
        {
            let _ = IndexStore::open_at(&db_path)?;
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "ALTER TABLE sessions DROP COLUMN base_project_name;
                 UPDATE meta SET value = '14' WHERE key = 'schema_version';
                 DELETE FROM meta WHERE key = 'project_overrides_fp';",
            )?;
            conn.execute(
                "INSERT INTO sessions (project_name, raw_cwd, file_path, file_size, file_mtime,
                    session_id, indexed_at, provider, present_on_disk)
                 VALUES ('/srv/mapped', '/gone/a', '/gone/a.jsonl', 100, 100,
                         'bbbb1111-2222-3333-4444-555555555555', 100, 'claude', 0)",
                [],
            )?;
        }

        // First open with malformed config: records pending marker rather than dropping backfill.
        fs::write(&cfg_path, "{ invalid json")?;
        drop(IndexStore::open_at(&db_path)?);
        {
            let conn = Connection::open(&db_path)?;
            let pending: String = conn.query_row(
                "SELECT value FROM meta WHERE key = 'v15_base_backfill_pending'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(pending, "1");
        }
        assert!(IndexStore::needs_upgrade_at(&db_path));

        // Repair config: next open completes backfill and clears pending marker.
        fs::write(&cfg_path, r#"{"projects":{"/gone/a":"/srv/mapped"}}"#)?;
        drop(IndexStore::open_at(&db_path)?);
        assert!(!IndexStore::needs_upgrade_at(&db_path));
        {
            let conn = Connection::open(&db_path)?;
            let base: Option<String> = conn.query_row(
                "SELECT base_project_name FROM sessions WHERE session_id = 'bbbb1111-2222-3333-4444-555555555555'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(base.as_deref(), Some("/gone/a"));
        }
        Ok(())
    })();
    drop(_home);
    run_test.unwrap();
}
