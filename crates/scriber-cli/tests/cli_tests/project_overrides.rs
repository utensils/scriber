use crate::common::{fixture_home, run, stderr_of, write_session};

fn mk_user_line(sid: &str, cwd: &str) -> String {
    serde_json::json!({
        "type": "user",
        "sessionId": sid,
        "cwd": cwd,
        "timestamp": "2026-04-13T00:00:00Z",
        "message": {"content": "hello"}
    })
    .to_string()
}

fn fetch_session_project(
    db_path: &std::path::Path,
    sid: &str,
) -> (String, Option<String>, Option<String>, Option<String>) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT project_name, base_project_name, worktree_name, repo_remote
         FROM sessions WHERE session_id = ?1",
        [sid],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

fn init_test_git_repo(repo: &std::path::Path, origin: &str) -> String {
    let git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", origin]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    scriber::project::clean_path_str(&std::fs::canonicalize(repo).unwrap().to_string_lossy())
}

fn downgrade_to_v14(db_path: &std::path::Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "ALTER TABLE sessions DROP COLUMN base_project_name;
         UPDATE meta SET value = '14' WHERE key = 'schema_version';
         DELETE FROM meta WHERE key = 'project_overrides_fp';",
    )
    .unwrap();
    conn
}

#[test]
fn project_override_add_and_remove_preserves_unrelated_worktrees_and_restores_original() {
    let home = fixture_home();
    let prime = run(home.path(), &["sync"]);
    assert!(prime.status.success(), "stderr: {}", stderr_of(&prime));

    let db_path = home.path().join(".scriber/index.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
            file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
            message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
            host, logical_session_key)
         VALUES
         ('/srv/unrelated', '/srv/unrelated-wt', 'wt-keep', NULL, '/srv/u1.jsonl', 10, 10,
            'aaaa0001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'aaaa0001-2222-3333-4444-555555555555'),
         ('/srv/app', '/srv/app-feat', 'feat', NULL, '/srv/a1.jsonl', 10, 10,
            'bbbb0001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'bbbb0001-2222-3333-4444-555555555555'),
         ('/old/tool-x', '/old/tool-x', 'feat-auth', 'github.com/acme/tool', '/old/t1.jsonl', 10, 10,
            'cccc0001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'cccc0001-2222-3333-4444-555555555555'),
         ('/old/plain', '/old/plain', NULL, 'github.com/acme/plain', '/old/p1.jsonl', 10, 10,
            'dddd0001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
            'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || 'dddd0001-2222-3333-4444-555555555555')",
        [],
    )
    .unwrap();
    drop(conn);

    // 1. Add overrides via config.json and open via `scriber sync --status`.
    let cfg_path = home.path().join(".scriber/config.json");
    std::fs::write(
        &cfg_path,
        r#"{"projects":{"/old/tool-x":"/new/tool","/old/plain":"/new/plain","/srv/app":"/srv/B"}}"#,
    )
    .unwrap();
    let out1 = run(home.path(), &["sync", "--status"]);
    assert!(out1.status.success(), "stderr: {}", stderr_of(&out1));

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let query_row = |fp: &str| -> (String, Option<String>, Option<String>) {
        conn.query_row(
            "SELECT project_name, worktree_name, repo_remote FROM sessions WHERE file_path = ?1",
            [fp],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(
        query_row("/srv/u1.jsonl"),
        ("/srv/unrelated".into(), Some("wt-keep".into()), None),
        "unrelated deleted worktree must stay untouched"
    );
    assert_eq!(
        query_row("/srv/a1.jsonl"),
        ("/srv/B".into(), Some("feat".into()), None),
        "worktree matching project_name override must remap without detaching raw_cwd"
    );
    assert_eq!(
        query_row("/old/t1.jsonl"),
        (
            "/new/tool".into(),
            Some("feat-auth".into()),
            Some("github.com/acme/tool".into())
        ),
        "overridden row must keep stored worktree_name and repo_remote"
    );
    assert_eq!(
        query_row("/old/p1.jsonl"),
        (
            "/new/plain".into(),
            None,
            Some("github.com/acme/plain".into())
        ),
        "ordinary non-worktree row with remote must map cleanly"
    );
    drop(conn);

    // 2. Retarget `/srv/app` from `/srv/B` to `/srv/C`: deleted worktree must follow!
    std::fs::write(
        &cfg_path,
        r#"{"projects":{"/old/tool-x":"/new/tool","/old/plain":"/new/plain","/srv/app":"/srv/C"}}"#,
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "bbbb0001-2222-3333-4444-555555555555"),
        (
            "/srv/C".into(),
            Some("/srv/app".into()),
            Some("feat".into()),
            None
        )
    );

    // 3. Remove ALL overrides and re-open: EVERY overridden row restores cleanly.
    std::fs::write(&cfg_path, r#"{}"#).unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "cccc0001-2222-3333-4444-555555555555"),
        (
            "/old/tool-x".into(),
            None,
            Some("feat-auth".into()),
            Some("github.com/acme/tool".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "dddd0001-2222-3333-4444-555555555555"),
        (
            "/old/plain".into(),
            None,
            None,
            Some("github.com/acme/plain".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "bbbb0001-2222-3333-4444-555555555555"),
        ("/srv/app".into(), None, Some("feat".into()), None)
    );
}

#[test]
fn project_overrides_sync_git_repo_and_worktree_preserve_remote_and_restore() {
    let home = tempfile::TempDir::new().unwrap();
    let repo_a = home.path().join("repo-a");
    let sub_a = repo_a.join("packages/core");
    let wt_a = home.path().join("wt-a");
    std::fs::create_dir_all(&sub_a).unwrap();

    let git = |cwd: &std::path::Path, args: &[&str]| {
        let st = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git(&repo_a, &["init", "-q"]);
    git(
        &repo_a,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo-a.git",
        ],
    );
    std::fs::write(repo_a.join("README.md"), "hi\n").unwrap();
    git(&repo_a, &["add", "."]);
    git(&repo_a, &["commit", "-q", "-m", "init"]);
    git(
        &repo_a,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat-x",
            wt_a.to_str().unwrap(),
        ],
    );

    let repo_a_canon = scriber::project::clean_path_str(
        &std::fs::canonicalize(&repo_a).unwrap().to_string_lossy(),
    );
    let cfg_dir = home.path().join(".scriber");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    std::fs::write(
        &cfg_path,
        serde_json::json!({ "projects": { &repo_a_canon: "/srv/B" } }).to_string(),
    )
    .unwrap();

    let projects = home.path().join(".claude/projects");
    let s1 = "11111111-2222-3333-4444-555555555551";
    let s2 = "11111111-2222-3333-4444-555555555552";
    write_session(
        &projects,
        "-sub",
        s1,
        &[&mk_user_line(s1, &sub_a.to_string_lossy())],
    );
    write_session(
        &projects,
        "-wt",
        s2,
        &[&mk_user_line(s2, &wt_a.to_string_lossy())],
    );

    assert!(run(home.path(), &["sync", "--local-only"]).status.success());
    let db_path = cfg_dir.join("index.db");
    assert_eq!(
        fetch_session_project(&db_path, s1),
        (
            "/srv/B".into(),
            Some(repo_a_canon.clone()),
            None,
            Some("github.com/acme/repo-a".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, s2),
        (
            "/srv/B".into(),
            Some(repo_a_canon.clone()),
            Some("wt-a".into()),
            Some("github.com/acme/repo-a".into())
        )
    );

    // Retarget override to /srv/C, then remove override -> both restore to canonical repo_a.
    std::fs::write(
        &cfg_path,
        serde_json::json!({ "projects": { &repo_a_canon: "/srv/C" } }).to_string(),
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(fetch_session_project(&db_path, s2).0, "/srv/C");

    std::fs::write(&cfg_path, "{}").unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, s1),
        (
            repo_a_canon.clone(),
            None,
            None,
            Some("github.com/acme/repo-a".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, s2),
        (
            repo_a_canon,
            None,
            Some("wt-a".into()),
            Some("github.com/acme/repo-a".into())
        )
    );
}

#[test]
fn project_overrides_survive_rebuild_and_row_id_reuse_without_corruption() {
    let home = tempfile::TempDir::new().unwrap();
    let cfg_dir = home.path().join(".scriber");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    let db_path = cfg_dir.join("index.db");
    let projects = home.path().join(".claude/projects");

    std::fs::write(&cfg_path, r#"{"projects":{"/gone/a":"/srv/mapped"}}"#).unwrap();
    let s1 = "22222222-2222-3333-4444-555555555551";
    write_session(&projects, "-gone-a", s1, &[&mk_user_line(s1, "/gone/a")]);
    assert!(run(home.path(), &["sync", "--rebuild"]).status.success());
    assert_eq!(fetch_session_project(&db_path, s1).0, "/srv/mapped");

    // Delete transcript for `/gone/a`, add unrelated `/gone/unrelated`, rebuild (reusing row id 1),
    // then remove the override: `/gone/unrelated` must never inherit `/gone/a`.
    std::fs::remove_dir_all(&projects).unwrap();
    let s2 = "22222222-2222-3333-4444-555555555552";
    write_session(
        &projects,
        "-gone-u",
        s2,
        &[&mk_user_line(s2, "/gone/unrelated")],
    );
    assert!(run(home.path(), &["sync", "--rebuild"]).status.success());
    std::fs::write(&cfg_path, "{}").unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, s2),
        ("/gone/unrelated".into(), None, None, None)
    );
}

#[test]
fn v14_upgrade_with_active_overrides_restores_retargets_and_seeds_cleanly() {
    let home = tempfile::TempDir::new().unwrap();
    let repo_a = home.path().join("repo-a");
    let sub_a = repo_a.join("sub");
    std::fs::create_dir_all(&sub_a).unwrap();
    let repo_a_canon = init_test_git_repo(&repo_a, "https://github.com/acme/repo-a.git");
    let sub_a_str = sub_a.to_string_lossy().to_string();

    // Seed a v15 DB, then downgrade its schema/columns to simulate an origin/main
    // v14 DB that ALREADY had overrides applied (no `base_project_name` column).
    let cfg_dir = home.path().join(".scriber");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    let db_path = cfg_dir.join("index.db");
    assert!(run(home.path(), &["sync", "--local-only"]).status.success());
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN base_project_name;
             UPDATE meta SET value = '14' WHERE key = 'schema_version';
             DELETE FROM meta WHERE key = 'project_overrides_fp';",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
                file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
                message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
                host, logical_session_key)
             VALUES
             ('/srv/mapped', '/gone/a', NULL, NULL, '/gone/a.jsonl', 10, 10,
                '33330001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '33330001-2222-3333-4444-555555555555'),
             ('/srv/repo-target', ?1, NULL, 'github.com/acme/repo-a', '/gone/r1.jsonl', 10, 10,
                '33330002-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '33330002-2222-3333-4444-555555555555'),
             ('/srv/wt-target', '/Users/me/worktrees/standalone-clone', NULL, NULL, '/gone/w1.jsonl', 10, 10,
                '33330003-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '33330003-2222-3333-4444-555555555555')",
            [&sub_a_str],
        )
        .unwrap();
    }

    // Upgrade v14 -> v15 with active overrides present.
    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "projects": {
                "/gone/a": "/srv/mapped",
                &repo_a_canon: "/srv/repo-target",
                "/Users/me/worktrees/standalone-clone": "/srv/wt-target"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "33330001-2222-3333-4444-555555555555"),
        ("/srv/mapped".into(), Some("/gone/a".into()), None, None)
    );
    assert_eq!(
        fetch_session_project(&db_path, "33330002-2222-3333-4444-555555555555"),
        (
            "/srv/repo-target".into(),
            Some(repo_a_canon.clone()),
            None,
            Some("github.com/acme/repo-a".into())
        )
    );

    // Retarget `/gone/a` -> `/srv/retargeted`: base must stay `/gone/a` (not `/srv/mapped`).
    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "projects": {
                "/gone/a": "/srv/retargeted",
                &repo_a_canon: "/srv/repo-target",
                "/Users/me/worktrees/standalone-clone": "/srv/wt-target"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "33330001-2222-3333-4444-555555555555"),
        ("/srv/retargeted".into(), Some("/gone/a".into()), None, None)
    );

    // Remove all overrides: every row restores cleanly, including clearing the
    // synthesized worktree label on the standalone clone under `/worktrees/`.
    std::fs::write(&cfg_path, "{}").unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "33330001-2222-3333-4444-555555555555"),
        ("/gone/a".into(), None, None, None)
    );
    assert_eq!(
        fetch_session_project(&db_path, "33330002-2222-3333-4444-555555555555"),
        (
            repo_a_canon.clone(),
            None,
            None,
            Some("github.com/acme/repo-a".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "33330003-2222-3333-4444-555555555555"),
        (
            "/Users/me/worktrees/standalone-clone".into(),
            None,
            None,
            None
        )
    );

    // Syncing a brand-new session in `repo_a` resolves to `repo_a_canon`, never `/srv/repo-target`.
    let projects = home.path().join(".claude/projects");
    let s_new = "33330004-2222-3333-4444-555555555555";
    write_session(
        &projects,
        "-repo-new",
        s_new,
        &[&mk_user_line(s_new, &sub_a_str)],
    );
    assert!(run(home.path(), &["sync", "--local-only"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, s_new),
        (
            repo_a_canon,
            None,
            None,
            Some("github.com/acme/repo-a".into())
        )
    );
}

#[test]
fn v14_upgrade_with_real_repo_target_preserves_worktrees_remotes_and_true_base() {
    let home = tempfile::TempDir::new().unwrap();
    let real_app = home.path().join("real-app");
    std::fs::create_dir_all(&real_app).unwrap();
    let real_app_canon = init_test_git_repo(&real_app, "https://github.com/acme/real-app.git");

    let cfg_dir = home.path().join(".scriber");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    let db_path = cfg_dir.join("index.db");
    assert!(run(home.path(), &["sync", "--local-only"]).status.success());

    // Simulate a v14 DB where `/old/app -> real_app_canon` was active:
    // - row 1 (lowest ID!): dead overridden path `/old/app` carrying the SAME remote R
    // - row 2: dead overridden path `/old/app-noremote` with NO remote
    // - row 3: genuine local row in `real_app_canon` with remote R
    // - row 4: deleted worktree of `real_app_canon` with NO remote
    // - row 5: remote-host row (`hal9000`, `/home/me/app`) unified to `real_app_canon` via R
    let deleted_wt = format!("{real_app_canon}-feat");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN base_project_name;
             UPDATE meta SET value = '14' WHERE key = 'schema_version';
             DELETE FROM meta WHERE key = 'project_overrides_fp';",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
                file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
                message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
                host, logical_session_key)
             VALUES
             (?1, '/old/app', NULL, 'github.com/acme/real-app', '/gone/dead-r.jsonl', 10, 10,
                '44440001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '44440001-2222-3333-4444-555555555555'),
             (?1, '/old/app-nr', NULL, NULL, '/gone/dead-nr.jsonl', 10, 10,
                '44440002-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '44440002-2222-3333-4444-555555555555'),
             (?1, ?1, NULL, 'github.com/acme/real-app', '/gone/real.jsonl', 10, 10,
                '44440003-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '44440003-2222-3333-4444-555555555555'),
             (?1, ?2, 'feat', NULL, '/gone/wt.jsonl', 10, 10,
                '44440004-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '44440004-2222-3333-4444-555555555555'),
             (?1, '/home/me/app', NULL, 'github.com/acme/real-app', '/gone/hal.jsonl', 10, 10,
                '44440005-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, 'hal9000', 'claude' || char(31) || '44440005-2222-3333-4444-555555555555')",
            rusqlite::params![&real_app_canon, &deleted_wt],
        )
        .unwrap();
    }

    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "projects": {
                "/old/app": &real_app_canon,
                "/old/app-nr": &real_app_canon
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());

    // Dead `/old/app` sharing remote R unifies cleanly into `real_app_canon`;
    // genuine local row, deleted worktree, and remote host row MUST stay on `real_app_canon`
    // with `base_project_name = None`; dead `/old/app-nr` records `base = /old/app-nr`.
    assert_eq!(
        fetch_session_project(&db_path, "44440001-2222-3333-4444-555555555555"),
        (
            real_app_canon.clone(),
            None,
            None,
            Some("github.com/acme/real-app".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440002-2222-3333-4444-555555555555"),
        (
            real_app_canon.clone(),
            Some("/old/app-nr".into()),
            None,
            None
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440003-2222-3333-4444-555555555555"),
        (
            real_app_canon.clone(),
            None,
            None,
            Some("github.com/acme/real-app".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440004-2222-3333-4444-555555555555"),
        (real_app_canon.clone(), None, Some("feat".into()), None)
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440005-2222-3333-4444-555555555555"),
        (
            real_app_canon.clone(),
            None,
            None,
            Some("github.com/acme/real-app".into())
        )
    );

    // Removing overrides restores `/old/app-nr` while keeping genuine/wt/remote rows intact.
    std::fs::write(&cfg_path, "{}").unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "44440002-2222-3333-4444-555555555555").0,
        "/old/app-nr"
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440003-2222-3333-4444-555555555555").0,
        real_app_canon
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440004-2222-3333-4444-555555555555"),
        (real_app_canon.clone(), None, Some("feat".into()), None)
    );
    assert_eq!(
        fetch_session_project(&db_path, "44440005-2222-3333-4444-555555555555").0,
        real_app_canon
    );
}

#[test]
fn v14_upgrade_parent_target_majority_overridden_and_sibling_repo() {
    let home = tempfile::TempDir::new().unwrap();
    let client_a = home.path().join("client/a");
    let client_b = home.path().join("client/b");
    let no_origin_repo = home.path().join("live-no-origin");
    std::fs::create_dir_all(&client_a).unwrap();
    std::fs::create_dir_all(&client_b).unwrap();
    std::fs::create_dir_all(&no_origin_repo).unwrap();
    let client_a_canon = init_test_git_repo(&client_a, "https://github.com/acme/client-a.git");
    let client_b_canon = init_test_git_repo(&client_b, "https://github.com/acme/client-b.git");
    let client_parent = std::path::Path::new(&client_a_canon)
        .parent()
        .unwrap()
        .to_string_lossy()
        .to_string();
    // Live `.git` repo with NO `origin` remote.
    assert!(
        std::process::Command::new("git")
            .current_dir(&no_origin_repo)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    let no_origin_canon = scriber::project::clean_path_str(
        &std::fs::canonicalize(&no_origin_repo)
            .unwrap()
            .to_string_lossy(),
    );

    let cfg_dir = home.path().join(".scriber");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    let db_path = cfg_dir.join("index.db");
    assert!(run(home.path(), &["sync", "--local-only"]).status.success());

    {
        let conn = downgrade_to_v14(&db_path);
        conn.execute(
            "INSERT INTO sessions (project_name, raw_cwd, worktree_name, repo_remote, file_path,
                file_size, file_mtime, session_id, first_timestamp, last_timestamp, duration_ms,
                message_count, model, indexed_at, provider, present_on_disk, archived_at, last_seen,
                host, logical_session_key)
             VALUES
             -- Case 1: parent target `client/a -> client` AND sibling live repo `client/b` also an override target
             (?1, ?2, NULL, 'github.com/acme/client-a', '/gone/ca.jsonl', 10, 10,
                '55550001-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550001-2222-3333-4444-555555555555'),
             (?4, ?4, NULL, 'github.com/acme/client-b', '/gone/cb.jsonl', 10, 10,
                '55550008-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550008-2222-3333-4444-555555555555'),
             -- Case 2: off-disk target `/srv/new` with 1 genuine row + 2 overridden rows carrying remote R_old
             ('/srv/new', '/srv/new', NULL, NULL, '/gone/sn0.jsonl', 10, 10,
                '55550002-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550002-2222-3333-4444-555555555555'),
             ('/srv/new', '/gone/old', NULL, 'github.com/acme/old', '/gone/old1.jsonl', 10, 10,
                '55550003-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550003-2222-3333-4444-555555555555'),
             ('/srv/new', '/gone/old', NULL, 'github.com/acme/old', '/gone/old2.jsonl', 10, 10,
                '55550004-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550004-2222-3333-4444-555555555555'),
             -- Case 3: live `.git` target with NO `origin` + overridden row carrying remote
             (?3, '/gone/no-orig-src', NULL, 'github.com/acme/src', '/gone/no1.jsonl', 10, 10,
                '55550005-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550005-2222-3333-4444-555555555555'),
             -- Pass-8 MINOR 1: deleted sibling worktree with no remote moves on SAME open
             ('/src/app', '/src/app-feat', 'feat', NULL, '/gone/sibwt.jsonl', 10, 10,
                '55550006-2222-3333-4444-555555555555', 1795082400000, 1795082405000, 5000, 2,
                'claude-sonnet-4-6', 10, 'claude', 0, 10, 10, '', 'claude' || char(31) || '55550006-2222-3333-4444-555555555555')",
            rusqlite::params![&client_parent, &client_a_canon, &no_origin_canon, &client_b_canon],
        )
        .unwrap();
    }

    // Upgrade v14 -> v15 with active overrides: all 3 cases + sibling repo `client/b` + same-open sibling worktree remap.
    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "projects": {
                &client_a_canon: &client_parent,
                "/old/b": &client_b_canon,
                "/gone/old": "/srv/new",
                "/gone/no-orig-src": &no_origin_canon,
                "/src/app": "/srv/B"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    assert_eq!(
        fetch_session_project(&db_path, "55550001-2222-3333-4444-555555555555").1,
        Some(client_a_canon.clone())
    );
    assert_eq!(
        fetch_session_project(&db_path, "55550008-2222-3333-4444-555555555555"),
        (
            client_b_canon.clone(),
            None,
            None,
            Some("github.com/acme/client-b".into())
        )
    );
    assert_eq!(
        fetch_session_project(&db_path, "55550002-2222-3333-4444-555555555555").1,
        None
    );
    assert_eq!(
        fetch_session_project(&db_path, "55550003-2222-3333-4444-555555555555").1,
        Some("/gone/old".into())
    );
    assert_eq!(
        fetch_session_project(&db_path, "55550005-2222-3333-4444-555555555555").1,
        Some("/gone/no-orig-src".into())
    );
    assert_eq!(
        fetch_session_project(&db_path, "55550006-2222-3333-4444-555555555555"),
        (
            "/srv/B".into(),
            Some("/src/app".into()),
            Some("feat".into()),
            None
        )
    );

    // Removing all overrides restores every overridden row cleanly; new session in client/a files under client/a.
    std::fs::write(&cfg_path, "{}").unwrap();
    assert!(run(home.path(), &["sync", "--status"]).status.success());
    for (sid, expected) in [
        (
            "55550001-2222-3333-4444-555555555555",
            client_a_canon.as_str(),
        ),
        (
            "55550008-2222-3333-4444-555555555555",
            client_b_canon.as_str(),
        ),
        ("55550002-2222-3333-4444-555555555555", "/srv/new"),
        ("55550003-2222-3333-4444-555555555555", "/gone/old"),
        ("55550005-2222-3333-4444-555555555555", "/gone/no-orig-src"),
        ("55550006-2222-3333-4444-555555555555", "/src/app"),
    ] {
        assert_eq!(
            fetch_session_project(&db_path, sid).0,
            expected,
            "sid={sid}"
        );
    }

    let projects = home.path().join(".claude/projects");
    let s_new = "55550007-2222-3333-4444-555555555555";
    write_session(
        &projects,
        "-ca-new",
        s_new,
        &[&mk_user_line(s_new, &client_a_canon)],
    );
    assert!(run(home.path(), &["sync", "--local-only"]).status.success());
    assert_eq!(fetch_session_project(&db_path, s_new).0, client_a_canon);
}
