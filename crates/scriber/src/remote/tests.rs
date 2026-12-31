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
