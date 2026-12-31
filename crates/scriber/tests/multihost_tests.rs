use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusqlite::{Connection, params};
use scriber::api::{Filter, Scriber, ScriberConfig};
use scriber::filter::ResolvedFilter;
use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, CodexProvider, OmpProvider, Provider};
use scriber::remote::{RemoteOs, RemotesConfig, build_mirror_providers};
use scriber::store::SessionStore;
use tempfile::TempDir;

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct HomeGuard {
    prev: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl HomeGuard {
    fn set(path: &Path) -> Self {
        let lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", path);
        }
        Self { prev, _lock: lock }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

fn write_claude_jsonl(dir: &Path, project_key: &str, sid: &str, cwd: &str, text: &str) {
    let pdir = dir.join(project_key);
    fs::create_dir_all(&pdir).unwrap();
    let content = [
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"{cwd}","timestamp":"2026-12-01T10:00:00Z","message":{{"content":"{text}"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"2026-12-01T10:00:05Z","message":{{"model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"ok {text}"}}],"usage":{{"input_tokens":10000,"output_tokens":2000}}}}}}"#
        ),
    ]
    .join("\n")
        + "\n";
    fs::write(pdir.join(format!("{sid}.jsonl")), content).unwrap();
}

fn write_codex_rollout(path: &Path, uuid: &str, cwd: &str, input_tokens: u64, compressed: bool) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let content = [
        format!(
            r#"{{"timestamp":"2026-03-15T10:00:00Z","type":"session_meta","payload":{{"id":"{uuid}","cwd":"{cwd}","cli_version":"0.1.0"}}}}"#
        ),
        r#"{"timestamp":"2026-03-15T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4"}}"#.to_string(),
        r#"{"timestamp":"2026-03-15T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"hello from remote"}}"#.to_string(),
        format!(
            r#"{{"timestamp":"2026-03-15T10:00:05Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input_tokens},"output_tokens":1000,"cached_input_tokens":0}}}}}}}}"#
        ),
    ]
    .join("\n")
        + "\n";
    if compressed {
        let compressed_bytes = zstd::bulk::compress(content.as_bytes(), 3).unwrap();
        fs::write(path, compressed_bytes).unwrap();
    } else {
        fs::write(path, content).unwrap();
    }
}

#[test]
fn forward_schema_version_guard_refuses_newer_db() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");
    {
        let _idx = IndexStore::open_at(&db_path).unwrap();
    }
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '99')",
            [],
        )
        .unwrap();
    }
    let err = IndexStore::open_at(&db_path)
        .err()
        .expect("opening newer schema must fail");
    assert!(
        err.to_string().contains("v99"),
        "expected clear schema version error, got: {err}"
    );
    // Verify schema_version was NOT downgraded.
    let conn = Connection::open(&db_path).unwrap();
    let ver: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ver, "99");
}

#[test]
fn per_host_isolation_reassign_and_zero_double_counting_on_zst_move() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");

    let uuid_overlap = "019bc435-c6f8-7ea0-9b53-63687376a66e";
    let uuid_deleted_on_remote = "019bc435-c701-7672-a2fa-e4751cf4769a";
    let uuid_new_on_remote = "019d3bdd-cd36-7bb0-b199-73bfbad222e2";
    let uuid_local = "019aaaa1-1111-7000-8000-000000000001";

    // Local .codex + legacy imported sources/hal9000-codex + sibling sources/hal9000-codex2
    let local_codex = dir.path().join("local-codex");
    write_codex_rollout(
        &local_codex
            .join("sessions/2026/03/20")
            .join(format!("rollout-2026-03-20T10-00-00-{uuid_local}.jsonl")),
        uuid_local,
        "/Users/me/Projects/app",
        5_000,
        false,
    );

    let legacy_hal = dir.path().join("sources/hal9000-codex");
    write_codex_rollout(
        &legacy_hal.join(format!("rollout-2026-01-15T17-30-17-{uuid_overlap}.jsonl")),
        uuid_overlap,
        "/home/me/Projects/app",
        8_000,
        false,
    );
    write_codex_rollout(
        &legacy_hal.join(format!(
            "rollout-2026-01-15T17-30-17-{uuid_deleted_on_remote}.jsonl"
        )),
        uuid_deleted_on_remote,
        "/home/me/Projects/app",
        6_000,
        false,
    );

    // Sibling path with matching prefix characters (must NOT be touched by prefix reassign!)
    let sibling_dir = dir.path().join("sources/hal9000-codex2");
    let uuid_sibling = "019aaaa2-2222-7000-8000-000000000002";
    write_codex_rollout(
        &sibling_dir.join(format!("rollout-2026-01-16T10-00-00-{uuid_sibling}.jsonl")),
        uuid_sibling,
        "/Users/me/Projects/other",
        4_000,
        false,
    );

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    let initial_provider = Provider::Codex(CodexProvider::at(local_codex.clone()))
        .with_session_dirs(vec![legacy_hal.clone(), sibling_dir.clone()]);
    idx.sync_now(&[initial_provider]).unwrap();

    // Reassign ONLY sources/hal9000-codex -> hal9000.
    let reassigned = idx
        .reassign_host_by_path_prefix(&legacy_hal.to_string_lossy(), "hal9000")
        .unwrap();
    assert_eq!(reassigned, 2, "must reassign exact 2 legacy hal9000 rows");

    // Verify sibling hal9000-codex2 stayed local (not matched by boundary check).
    let conn = Connection::open(&db_path).unwrap();
    let sibling_host: String = conn
        .query_row(
            "SELECT host FROM sessions WHERE session_id = ?",
            params![uuid_sibling],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sibling_host, "", "sibling directory must remain local");

    // Now simulate remote mirror for hal9000:
    // - uuid_overlap moved & compressed to .codex/sessions/2026/01/15/...jsonl.zst (with more tokens!)
    // - uuid_deleted_on_remote is gone from hal9000 (must be retained under hal9000!)
    // - uuid_new_on_remote is new on hal9000
    let hal_mirror = dir.path().join("remotes/hal9000");
    write_codex_rollout(
        &hal_mirror.join(".codex/sessions/2026/01/15").join(format!(
            "rollout-2026-01-15T17-30-17-{uuid_overlap}.jsonl.zst"
        )),
        uuid_overlap,
        "/home/me/Projects/app",
        12_000,
        true,
    );
    write_codex_rollout(
        &hal_mirror.join(".codex/sessions/2026/03/29").join(format!(
            "rollout-2026-03-29T16-11-24-{uuid_new_on_remote}.jsonl.zst"
        )),
        uuid_new_on_remote,
        "/home/me/Projects/app",
        9_000,
        true,
    );

    let hal_providers =
        build_mirror_providers(&hal_mirror, RemoteOs::Linux, &BTreeMap::new(), &[]).unwrap();
    assert_eq!(hal_providers.len(), 1);
    assert_eq!(hal_providers[0].id(), "codex");

    let updated1 = idx
        .sync_providers_for_host(&hal_providers, "hal9000")
        .unwrap();
    assert_eq!(updated1, 2);

    // Second sync of unchanged mirror must be a complete no-op (0 updated, 0 duplicates).
    let updated2 = idx
        .sync_providers_for_host(&hal_providers, "hal9000")
        .unwrap();
    assert_eq!(updated2, 0);

    // Local sync (without legacy_hal, only local_codex + sibling_dir) must NOT soft-delete hal9000 rows!
    let local_only_provider =
        Provider::Codex(CodexProvider::at(local_codex)).with_session_dirs(vec![sibling_dir]);
    idx.sync_now(&[local_only_provider]).unwrap();

    // Hard duplicate invariant: 0 duplicate active Codex session_ids across the entire DB.
    let dup_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM (
                SELECT session_id FROM sessions
                WHERE provider = 'codex' AND superseded_by IS NULL
                GROUP BY session_id HAVING COUNT(*) > 1
            )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dup_count, 0, "must have zero duplicate active sessions");

    // Verify all 3 hal9000 sessions exist under host='hal9000':
    // 2 live (overlap + new), 1 retained (deleted_on_remote).
    let hal_filter = ResolvedFilter {
        hosts: vec!["hal9000".to_string()],
        ..Default::default()
    };
    let hal_sessions = idx.query_sessions(None, None, &hal_filter, 20).unwrap();
    assert_eq!(hal_sessions.len(), 3);
    assert!(hal_sessions.iter().all(|s| s.host == "hal9000"));
    let live_hal = hal_sessions.iter().filter(|s| s.present_on_disk).count();
    let retained_hal = hal_sessions.iter().filter(|s| !s.present_on_disk).count();
    assert_eq!(live_hal, 2);
    assert_eq!(retained_hal, 1);

    // Verify host_status and query_cost_by_host report both local and hal9000.
    let host_costs = idx
        .query_cost_by_host(None, &ResolvedFilter::default())
        .unwrap();
    assert_eq!(host_costs.len(), 2);
    let hal_cost = host_costs.iter().find(|r| r.host == "hal9000").unwrap();
    assert_eq!(hal_cost.session_count, 3);
    assert!(!hal_cost.is_local);

    let local_cost = host_costs.iter().find(|r| r.is_local).unwrap();
    assert_eq!(local_cost.session_count, 2);
}

#[test]
fn scoped_rebuild_preserves_other_hosts_and_partial_transfer_skips_soft_delete() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index.db");
    let local_claude = dir.path().join("local-claude");
    let plato_mirror = dir.path().join("remotes/plato");
    let hal_mirror = dir.path().join("remotes/hal9000");

    write_claude_jsonl(
        &local_claude,
        "-Users-me-p1",
        "local-s1",
        "/Users/me/p1",
        "local msg",
    );
    write_claude_jsonl(
        &plato_mirror.join(".claude/projects"),
        "-home-me-p1",
        "plato-s1",
        "/home/me/p1",
        "plato msg",
    );
    write_claude_jsonl(
        &hal_mirror.join(".claude/projects"),
        "-home-me-p2",
        "hal-s1",
        "/home/me/p2",
        "hal msg",
    );

    let mut idx = IndexStore::open_at(&db_path).unwrap();
    let local_p = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        local_claude,
    )))];
    let plato_p =
        build_mirror_providers(&plato_mirror, RemoteOs::Linux, &BTreeMap::new(), &[]).unwrap();
    let hal_p =
        build_mirror_providers(&hal_mirror, RemoteOs::Linux, &BTreeMap::new(), &[]).unwrap();

    idx.sync_now(&local_p).unwrap();
    idx.sync_providers_for_host(&plato_p, "plato").unwrap();
    idx.sync_providers_for_host(&hal_p, "hal9000").unwrap();

    // Plain force_rebuild must rebuild ONLY local host, leaving plato and hal9000 intact!
    idx.force_rebuild(&local_p).unwrap();
    let hosts = idx.known_hosts().unwrap();
    assert!(hosts.contains(&"plato".to_string()));
    assert!(hosts.contains(&"hal9000".to_string()));
    assert_eq!(
        idx.query_sessions(None, None, &ResolvedFilter::default(), 20)
            .unwrap()
            .len(),
        3
    );

    // force_rebuild_host("plato") must preserve local and hal9000.
    idx.force_rebuild_host(&plato_p, "plato").unwrap();
    assert_eq!(
        idx.query_sessions(None, None, &ResolvedFilter::default(), 20)
            .unwrap()
            .len(),
        3
    );

    // Partial transfer (`allow_soft_delete = false`) must NOT archive missing files!
    fs::remove_file(hal_mirror.join(".claude/projects/-home-me-p2/hal-s1.jsonl")).unwrap();
    idx.sync_providers_for_host_with_options(&hal_p, "hal9000", false)
        .unwrap();
    let hal_rows = idx
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                hosts: vec!["hal9000".to_string()],
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(hal_rows.len(), 1);
    assert!(
        hal_rows[0].present_on_disk,
        "partial transfer must not soft-delete missing remote files"
    );

    // force_rebuild_all_hosts wipes every host and rebuilds only local.
    idx.force_rebuild_all_hosts(&local_p).unwrap();
    let remaining = idx
        .query_sessions(None, None, &ResolvedFilter::default(), 20)
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_id.as_deref(), Some("local-s1"));
}

#[test]
fn merge_from_host_preserves_remote_hosts_and_keeps_generic_changes_jsonl_distinct() {
    let dir = TempDir::new().unwrap();
    let dst_db = dir.path().join("dst.db");
    let src_db = dir.path().join("src.db");

    // Source DB has:
    // - 2 distinct OMP `changes.jsonl` files (session_id falls back to "changes")
    // - 1 local Claude session
    // - 1 remote Claude session already tagged with host='plato'
    let src_omp = dir.path().join("src-omp");
    for sub in ["run-1", "run-2"] {
        let p = src_omp.join(sub);
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("changes.jsonl"),
            format!(
                r#"{{"type":"session","id":"","cwd":"/home/me/{sub}","timestamp":"2026-10-01T10:00:00Z"}}
{{"type":"message","timestamp":"2026-10-01T10:00:01Z","message":{{"role":"user","content":"work in {sub}"}}}}
{{"type":"message","timestamp":"2026-10-01T10:00:05Z","message":{{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"done {sub}"}}],"usage":{{"input":1000,"output":200,"cost":{{"total":0.05}}}}}}}}
"#
            ),
        )
        .unwrap();
    }
    let src_plato = dir.path().join("src-plato");
    write_claude_jsonl(
        &src_plato,
        "-home-plato-repo",
        "plato-sess-1",
        "/home/plato/repo",
        "from plato",
    );

    let mut src_idx = IndexStore::open_at(&src_db).unwrap();
    src_idx
        .sync_now(&[Provider::Omp(OmpProvider::sessions_at(src_omp))])
        .unwrap();
    src_idx
        .sync_providers_for_host(
            &[Provider::Claude(ClaudeProvider::at(SessionStore::at(
                src_plato,
            )))],
            "plato",
        )
        .unwrap();

    let mut dst_idx = IndexStore::open_at(&dst_db).unwrap();
    let rep = dst_idx.merge_from_host(&src_db, Some("hal9000")).unwrap();
    assert_eq!(
        rep.inserted, 3,
        "both changes.jsonl + plato session must insert without collapsing"
    );

    let hal_rows = dst_idx
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                hosts: vec!["hal9000".into()],
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(
        hal_rows.len(),
        2,
        "source local OMP rows stamped with hal9000"
    );

    let plato_rows = dst_idx
        .query_sessions(
            None,
            None,
            &ResolvedFilter {
                hosts: vec!["plato".into()],
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(
        plato_rows.len(),
        1,
        "pre-existing remote host='plato' in source DB must be preserved (M4)"
    );
}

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
