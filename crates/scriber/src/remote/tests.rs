use std::collections::BTreeMap;

use super::probe::{MANIFEST_BEGIN, MANIFEST_END, PROBE_BEGIN, PROBE_END};
use super::*;
use crate::filter::ProviderKind;

#[test]
fn all_24_providers_have_remote_specs() {
    let spec_ids = all_remote_provider_ids();
    assert_eq!(spec_ids.len(), ProviderKind::ALL.len());
    for kind in ProviderKind::ALL {
        assert!(
            spec_ids.contains(kind.id()),
            "missing RemoteProviderSpec for {}",
            kind.id()
        );
    }
}

#[test]
fn validate_ssh_target_blocks_injection() {
    assert!(validate_ssh_target("hal9000").is_ok());
    assert!(validate_ssh_target("james@hal9000.tail.ts.net").is_ok());
    assert!(validate_ssh_target("-oProxyCommand=id").is_err());
    assert!(validate_ssh_target("host;rm -rf /").is_err());
    assert!(validate_ssh_target("host name").is_err());
    assert!(validate_ssh_target("").is_err());
}

#[test]
fn validate_ssh_options_blocks_dangerous_keys() {
    assert!(validate_ssh_options(&["-p".into(), "2222".into(), "-4".into()]).is_ok());
    assert!(validate_ssh_options(&["-o".into(), "ConnectTimeout=5".into()]).is_ok());
    assert!(validate_ssh_options(&["-o".into(), "ProxyCommand=sh".into()]).is_err());
    assert!(validate_ssh_options(&["-o".into(), "LocalCommand=id".into()]).is_err());
    assert!(validate_ssh_options(&["-o".into(), "ForwardAgent=yes".into()]).is_err());
    assert!(validate_ssh_options(&["-o".into(), "ForwardAgent=no".into()]).is_ok());
}

#[test]
fn validate_remote_rel_path_blocks_traversal_and_absolute() {
    assert_eq!(
        validate_remote_rel_path("./.codex/sessions/").unwrap(),
        ".codex/sessions"
    );
    assert!(validate_remote_rel_path("/etc/passwd").is_err());
    assert!(validate_remote_rel_path("~/.codex").is_err());
    assert!(validate_remote_rel_path(".codex/../../etc/passwd").is_err());
    assert!(validate_remote_rel_path("").is_err());
}

#[test]
fn parse_probe_output_ignores_motd_and_filters_disallowed_paths() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"Welcome to Ubuntu MOTD noise!\n");
    raw.extend_from_slice(format!("{PROBE_BEGIN}\n").as_bytes());
    raw.extend_from_slice(b"OS=Linux\nHOSTNAME=hal9000\nHOME=/home/james\nMACHINE_ID=abc123\nHAS_RSYNC=1\nHAS_SQLITE3=0\nSCRIBER_BIN=\n");
    raw.extend_from_slice(format!("{MANIFEST_BEGIN}\n").as_bytes());
    raw.extend_from_slice(b"codex\t.codex/sessions/2026/a.jsonl.zst\0");
    raw.extend_from_slice(b"codex\t.ssh/id_ed25519\0");
    raw.extend_from_slice(b"codex\t.codex/sessions/../../etc/passwd\0");
    raw.extend_from_slice(b"claude\t.claude/projects/p1/s1.jsonl\0");
    raw.extend_from_slice(format!("\n{MANIFEST_END}\n{PROBE_END}\n").as_bytes());

    let probe = parse_probe_output(&raw, &[], &BTreeMap::new()).unwrap();
    assert_eq!(probe.os, RemoteOs::Linux);
    assert_eq!(probe.hostname.as_deref(), Some("hal9000"));
    assert_eq!(probe.machine_id.as_deref(), Some("abc123"));
    assert!(probe.has_rsync);
    assert!(!probe.has_sqlite3);
    assert_eq!(
        probe.files_by_provider.get("codex").unwrap(),
        &vec![".codex/sessions/2026/a.jsonl.zst".to_string()]
    );
    assert_eq!(
        probe.files_by_provider.get("claude").unwrap(),
        &vec![".claude/projects/p1/s1.jsonl".to_string()]
    );
}

#[test]
fn derive_host_label_strips_user_port_and_local_suffix() {
    assert_eq!(
        derive_host_label_from_ssh_target("james@Hal9000.local").unwrap(),
        "hal9000"
    );
    assert_eq!(derive_host_label_from_ssh_target("plato").unwrap(), "plato");
    assert!(normalize_remote_host_label("all").is_err());
    assert!(normalize_remote_host_label("local").is_err());
}

#[test]
fn prune_stale_mirror_files_handles_single_file_aider_root() {
    use std::collections::HashSet;

    let tmp = tempfile::TempDir::new().unwrap();
    let hist = tmp.path().join(".aider.chat.history.md");
    std::fs::write(&hist, "# aider chat started at 2026-12-30 10:00:00\n").unwrap();

    let managed = vec![("aider".to_string(), ".aider.chat.history.md".to_string())];
    let skip = HashSet::new();

    // When active in manifest, file root is preserved without ENOTDIR.
    let active: HashSet<String> = [".aider.chat.history.md".to_string()].into_iter().collect();
    super::transport::prune_stale_mirror_files(
        tmp.path(),
        &managed,
        &active,
        &skip,
        RemoteOs::Linux,
    )
    .unwrap();
    assert!(hist.is_file(), "active file root must remain");

    // When removed from remote manifest, stale file root is deleted cleanly and
    // `"aider"` is reported in `pruned_providers` so remote sync archives it (m4).
    let empty = HashSet::new();
    let pruned = super::transport::prune_stale_mirror_files(
        tmp.path(),
        &managed,
        &empty,
        &skip,
        RemoteOs::Linux,
    )
    .unwrap();
    assert!(!hist.exists(), "stale file root must be pruned");
    assert!(pruned.contains("aider"));
}

#[test]
fn mirror_builder_indexes_mirrored_cursor_cli_and_qwen_projects() {
    let tmp = tempfile::TempDir::new().unwrap();

    // Remote Cursor CLI transcripts mirrored under `.cursor/projects/...` (no IDE state.vscdb).
    let cli_dir = tmp
        .path()
        .join(".cursor/projects/Users-dev-repo/agent-transcripts");
    std::fs::create_dir_all(&cli_dir).unwrap();
    std::fs::write(
        cli_dir.join("cli-remote-1.jsonl"),
        r#"{"role":"user","timestamp":"2026-12-30T10:00:00Z","content":"hi"}
{"role":"assistant","timestamp":"2026-12-30T10:00:02Z","content":"hello"}"#,
    )
    .unwrap();

    // Remote Qwen Code current layout under `.qwen/projects/<encoded>/chats/`.
    let qwen_dir = tmp.path().join(".qwen/projects/-Users-dev-qwen-app/chats");
    std::fs::create_dir_all(&qwen_dir).unwrap();
    std::fs::write(
        qwen_dir.join("sess-1.jsonl"),
        r#"{"type":"user","sessionId":"sess-1","cwd":"/Users/dev/qwen-app","timestamp":"2026-12-30T10:00:00Z","message":{"parts":[{"text":"hi"}]}}"#,
    )
    .unwrap();

    let providers =
        build_mirror_providers(tmp.path(), RemoteOs::Linux, &BTreeMap::new(), &[]).unwrap();
    let cursor = providers.iter().find(|p| p.id() == "cursor").unwrap();
    let cursor_files = cursor.enumerate().unwrap();
    assert_eq!(cursor_files.len(), 1);
    assert!(cursor_files[0].path.ends_with("cli-remote-1.jsonl"));

    let qwen = providers.iter().find(|p| p.id() == "qwen").unwrap();
    let qwen_files = qwen.enumerate().unwrap();
    assert_eq!(qwen_files.len(), 1);
}

#[test]
fn probe_script_executes_end_to_end_for_multiple_aider_repos_and_omp() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();

    // Two Aider repos + one ignored node_modules history + one OMP extra dir.
    let repo_a = home.join("Projects/repo-a");
    let repo_b = home.join("Projects/repo-b");
    let ignored = home.join("Projects/repo-a/node_modules/pkg");
    let omp_dir = home.join("extra-omp");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();
    std::fs::create_dir_all(&ignored).unwrap();
    std::fs::create_dir_all(&omp_dir).unwrap();
    std::fs::write(
        repo_a.join(".aider.chat.history.md"),
        "# aider chat started at 2026-12-30 10:00:00\n#### hi a\nhello a\n",
    )
    .unwrap();
    std::fs::write(
        repo_b.join(".aider.chat.history.md"),
        "# aider chat started at 2026-12-30 11:00:00\n#### hi b\nhello b\n",
    )
    .unwrap();
    std::fs::write(ignored.join(".aider.chat.history.md"), "ignored").unwrap();
    std::fs::write(repo_a.join("package.json"), "{}").unwrap();
    std::fs::write(omp_dir.join("s1.jsonl"), "{}\n").unwrap();

    // Also verify an Aider extra_dir named `build` is NOT pruned at root (m5).
    let build_root = home.join("build");
    std::fs::create_dir_all(&build_root).unwrap();
    std::fs::write(
        build_root.join(".aider.chat.history.md"),
        "# aider chat started at 2026-12-30 12:00:00\n#### hi build\nok\n",
    )
    .unwrap();

    let mut extras = BTreeMap::new();
    extras.insert(
        "aider".to_string(),
        vec!["Projects".to_string(), "build".to_string()],
    );
    extras.insert("omp".to_string(), vec!["extra-omp".to_string()]);

    let script = probe::build_probe_script(&[], &extras, None).unwrap();
    assert!(script.contains(".aws/amazonq/data.sqlite3-wal"));
    assert!(script.contains(".local/share/amazon-q/data.sqlite3-wal"));
    assert!(script.contains("Library/Application Support/amazon-q/data.sqlite3-wal"));

    // Run the actual generated POSIX shell probe against the temp HOME and feed
    // its stdout directly into `parse_probe_output` (end-to-end NUL framing check).
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&script)
        .env("HOME", home)
        .output()
        .unwrap();
    assert!(out.status.success(), "probe script failed: {:?}", out);
    let parsed = parse_probe_output(&out.stdout, &[], &extras).unwrap();

    let mut aider_files = parsed
        .files_by_provider
        .get("aider")
        .cloned()
        .unwrap_or_default();
    aider_files.sort();
    assert_eq!(
        aider_files,
        vec![
            "Projects/repo-a/.aider.chat.history.md".to_string(),
            "Projects/repo-b/.aider.chat.history.md".to_string(),
            "build/.aider.chat.history.md".to_string(),
        ],
        "both aider repos and build/ root must survive NUL framing without swallowing package.json or node_modules"
    );
    assert_eq!(
        parsed.files_by_provider.get("omp").unwrap(),
        &vec!["extra-omp/s1.jsonl".to_string()],
        "omp extra_dir must not be swallowed by preceding aider records"
    );

    // Mirrored Aider provider must strip mirror_dir prefix (`~/Projects/repo-a`, not local mirror path).
    let providers = build_mirror_providers(home, RemoteOs::Linux, &extras, &[]).unwrap();
    let aider = providers.iter().find(|p| p.id() == "aider").unwrap();
    let discovered = aider.enumerate().unwrap();
    assert_eq!(discovered.len(), 3);
    let projects: Vec<&str> = discovered
        .iter()
        .map(|d| d.project_display.as_str())
        .collect();
    assert!(projects.contains(&"~/Projects/repo-a"), "{projects:?}");
    assert!(projects.contains(&"~/Projects/repo-b"), "{projects:?}");
    assert!(projects.contains(&"~/build"), "{projects:?}");
}

#[test]
fn validate_remote_username_blocks_injection() {
    assert_eq!(
        validate_remote_username("omp-factory").unwrap(),
        "omp-factory"
    );
    assert_eq!(validate_remote_username("_svc.1").unwrap(), "_svc.1");
    assert!(validate_remote_username("").is_err());
    assert!(validate_remote_username("-root").is_err());
    assert!(validate_remote_username("omp-").is_err());
    assert!(validate_remote_username("root;id").is_err());
    assert!(validate_remote_username("user name").is_err());
    assert!(validate_remote_username("a..b").is_err());
    assert!(validate_remote_username("Upper").is_err());
    assert!(validate_remote_username(&"a".repeat(33)).is_err());
}

#[test]
fn validate_remote_extra_dir_supports_relative_tilde_and_absolute() {
    assert_eq!(
        validate_remote_extra_dir("./.omp/agent/sessions-factory/").unwrap(),
        ".omp/agent/sessions-factory"
    );
    assert_eq!(
        validate_remote_extra_dir("~/.omp/agent/sessions-factory/").unwrap(),
        ".omp/agent/sessions-factory"
    );
    assert_eq!(
        validate_remote_extra_dir("/var/lib/omp-factory/.omp/agent/sessions-factory/").unwrap(),
        "/var/lib/omp-factory/.omp/agent/sessions-factory"
    );
    assert!(validate_remote_extra_dir("/").is_err());
    assert!(validate_remote_extra_dir("~").is_err());
    assert!(validate_remote_extra_dir("/var/lib/../etc").is_err());
    assert!(validate_remote_extra_dir(".scriber-abs/foo").is_err());
    assert!(validate_remote_extra_dir(".Scriber-Abs/foo").is_err());
    // Absolute extra_dirs / discovered files allow spaces (transferred via NUL-delimited files-from / single quotes).
    assert_eq!(
        validate_remote_abs_path("/srv/omp/--My Project--/a.jsonl").unwrap(),
        "/srv/omp/--My Project--/a.jsonl"
    );
    // `remote_home` is strictly validated against whitespace and shell metacharacters.
    assert!(validate_remote_home_path("/var/lib/omp factory").is_err());
    assert!(validate_remote_home_path("/var/lib/$(id)").is_err());
    assert!(validate_remote_home_path("/var/lib/a;id").is_err());
    assert_eq!(
        validate_remote_home_path("/var/lib/omp-factory/").unwrap(),
        "/var/lib/omp-factory"
    );
}

#[test]
fn parse_probe_output_rejects_malicious_scriber_bin_and_dedups_overlapping_abs_paths() {
    let mut raw = Vec::new();
    raw.extend_from_slice(format!("{PROBE_BEGIN}\n").as_bytes());
    raw.extend_from_slice(
        b"OS=Linux\nHOSTNAME=loader-dev\nUSER=omp-factory\nHOME=/var/lib/omp-factory\nMACHINE_ID=abc123\nHAS_RSYNC=1\nHAS_SQLITE3=1\nSCRIBER_BIN=/usr/bin/scriber;rm -rf /\n",
    );
    raw.extend_from_slice(format!("{MANIFEST_BEGIN}\n").as_bytes());
    raw.extend_from_slice(b"omp\t.omp/agent/sessions/s1.jsonl\0");
    raw.extend_from_slice(b"omp\t/var/lib/omp-factory/.omp/agent/sessions/s1.jsonl\0");
    raw.extend_from_slice(format!("\n{MANIFEST_END}\n{PROBE_END}\n").as_bytes());

    let mut extras = BTreeMap::new();
    extras.insert(
        "omp".to_string(),
        vec!["/var/lib/omp-factory/.omp/agent/sessions".to_string()],
    );
    let parsed = parse_probe_output(&raw, &[], &extras).unwrap();
    assert!(
        parsed.remote_scriber_bin.is_none(),
        "malicious SCRIBER_BIN from remote probe must be discarded"
    );
    assert_eq!(
        parsed.files_by_provider.get("omp").unwrap(),
        &vec![".omp/agent/sessions/s1.jsonl".to_string()],
        "overlapping absolute extra_dir path under $HOME must not be mirrored twice"
    );
}

#[test]
fn remotes_config_validates_sudo_user_remote_home_and_extra_dirs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg_path = tmp.path().join("remotes.json");
    std::fs::write(
        &cfg_path,
        r#"{
          "local_host": "halcyon",
          "remotes": {
            "loader-dev": {
              "ssh": "loader-dev",
              "sudo_user": "omp-factory",
              "remote_home": "/var/lib/omp-factory/",
              "extra_dirs": {
                "omp": ["~/.omp/agent/sessions-factory/", "/srv/extra-omp/"],
                "antigravity": [".omp/antigravity-cli/gemini/hash/antigravity-cli"]
              },
              "auto_sync": true
            }
          }
        }"#,
    )
    .unwrap();
    let cfg = RemotesConfig::load(&cfg_path).unwrap();
    let host = cfg.remotes.get("loader-dev").unwrap();
    assert_eq!(host.sudo_user.as_deref(), Some("omp-factory"));
    assert_eq!(host.remote_home.as_deref(), Some("/var/lib/omp-factory"));
    assert_eq!(
        host.extra_dirs.get("omp").unwrap(),
        &vec![
            ".omp/agent/sessions-factory".to_string(),
            "/srv/extra-omp".to_string()
        ]
    );
    let target = cfg.resolve_target("loader-dev").unwrap();
    assert_eq!(target.sudo_user.as_deref(), Some("omp-factory"));
    assert_eq!(target.remote_home.as_deref(), Some("/var/lib/omp-factory"));
    assert_eq!(
        ssh::build_remote_shell_arg(&target).unwrap(),
        "sudo -n -u omp-factory -H sh -s"
    );
    assert_eq!(
        ssh::build_rsync_path_arg(&target).unwrap().as_deref(),
        Some("sudo -n -u omp-factory -H rsync")
    );
}

#[test]
fn probe_and_mirror_support_remote_home_absolute_extra_dirs_and_custom_antigravity() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake_home = tmp.path().join("service-home");
    let abs_omp = tmp.path().join("external-omp");
    let ag_extra = fake_home.join(".omp/antigravity-cli/custom");
    let ag_logs =
        ag_extra.join("brain/11111111-2222-3333-4444-555555555555/.system_generated/logs");
    let ag_cfg = ag_extra.join("config");
    std::fs::create_dir_all(&abs_omp).unwrap();
    std::fs::create_dir_all(&ag_logs).unwrap();
    std::fs::create_dir_all(&ag_cfg).unwrap();
    std::fs::write(abs_omp.join("sess.jsonl"), "{}\n").unwrap();
    let custom_cursor = tmp.path().join("custom-cursor");
    std::fs::create_dir_all(&custom_cursor).unwrap();
    std::fs::write(custom_cursor.join("state.vscdb"), b"sqlite").unwrap();
    std::fs::write(custom_cursor.join("state.vscdb-wal"), b"wal").unwrap();
    std::fs::write(custom_cursor.join("data.sqlite3"), b"sqlite").unwrap();
    std::fs::write(custom_cursor.join("data.sqlite3-wal"), b"wal").unwrap();
    std::fs::write(ag_extra.join("conversation_summaries.db"), b"sqlite").unwrap();
    std::fs::write(ag_logs.join("transcript.jsonl"), "{}\n").unwrap();
    // Must be skipped by the narrow antigravity extra_dir filter:
    std::fs::write(ag_logs.join("transcript_full.jsonl"), "{}\n").unwrap();
    std::fs::write(ag_cfg.join("config.json"), "{}\n").unwrap();

    let abs_omp_str = abs_omp.to_string_lossy().into_owned();
    let custom_cursor_str = custom_cursor.to_string_lossy().into_owned();
    let mut extras = BTreeMap::new();
    extras.insert("omp".to_string(), vec![abs_omp_str.clone()]);
    extras.insert("cursor".to_string(), vec![custom_cursor_str.clone()]);
    extras.insert(
        "antigravity".to_string(),
        vec![".omp/antigravity-cli/custom".to_string()],
    );

    let fake_home_str = fake_home.to_string_lossy().into_owned();
    let script = probe::build_probe_script(&[], &extras, Some(&fake_home_str)).unwrap();
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&script)
        .env("HOME", "/nonexistent-default-home")
        .output()
        .unwrap();
    assert!(out.status.success(), "probe failed: {:?}", out);
    let parsed = parse_probe_output(&out.stdout, &[], &extras).unwrap();
    assert_eq!(parsed.home, fake_home_str);
    assert_eq!(
        parsed.files_by_provider.get("omp").unwrap(),
        &vec![format!("{abs_omp_str}/sess.jsonl")]
    );
    let cursor_files = parsed.files_by_provider.get("cursor").unwrap();
    for suffix in [
        "state.vscdb",
        "state.vscdb-wal",
        "data.sqlite3",
        "data.sqlite3-wal",
    ] {
        assert!(
            cursor_files.iter().any(|p| p.ends_with(suffix)),
            "expected {suffix} in {cursor_files:?}"
        );
    }
    let ag_files = parsed.files_by_provider.get("antigravity").unwrap();
    assert!(
        ag_files
            .iter()
            .any(|p| p.ends_with("conversation_summaries.db")),
        "{ag_files:?}"
    );
    assert!(
        ag_files.iter().any(|p| p.ends_with("transcript.jsonl")),
        "{ag_files:?}"
    );
    assert!(
        !ag_files
            .iter()
            .any(|p| p.ends_with("transcript_full.jsonl") || p.ends_with("config.json")),
        "antigravity extra_dir must ignore transcript_full.jsonl and config.json: {ag_files:?}"
    );

    // Mirror builder must instantiate BOTH omp (from .scriber-abs/...) and
    // antigravity (from extra_dir even when default .gemini/antigravity-cli is absent).
    let mirror = tmp.path().join("mirror");
    let mirrored_abs_omp = mirror
        .join(".scriber-abs")
        .join(abs_omp_str.trim_start_matches('/'));
    std::fs::create_dir_all(&mirrored_abs_omp).unwrap();
    std::fs::write(mirrored_abs_omp.join("sess.jsonl"), "{}\n").unwrap();
    let mirrored_ag = mirror.join(".omp/antigravity-cli/custom/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs");
    std::fs::create_dir_all(&mirrored_ag).unwrap();
    std::fs::write(mirrored_ag.join("transcript.jsonl"), "{}\n").unwrap();

    let providers = build_mirror_providers(&mirror, RemoteOs::Linux, &extras, &[]).unwrap();
    let omp = providers
        .iter()
        .find(|p| p.id() == "omp")
        .expect("omp from absolute extra_dir must be enabled");
    assert_eq!(omp.enumerate().unwrap().len(), 1);
    let ag = providers
        .iter()
        .find(|p| p.id() == "antigravity")
        .expect("antigravity from extra_dir must be enabled even without default root");
    assert_eq!(ag.enumerate().unwrap().len(), 1);
}
