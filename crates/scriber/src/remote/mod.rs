//! Multi-host configuration (`remotes.json`) and SSH/rsync remote transcript
//! synchronization.
//!
//! Remote configuration lives in a dedicated `<scriber_dir>/remotes.json` file
//! (separate from `config.json`, which uses `#[serde(deny_unknown_fields)]`) so
//! older `scriber` binaries never fail to read `config.json`.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::index::IndexStore;

mod config;
mod mirror;
mod probe;
mod specs;
mod sync;
#[cfg(test)]
mod tests;
mod transport;

pub use config::{
    RemoteHostConfig, RemoteOs, RemoteProbe, RemoteSyncMode, RemoteSyncOutcome, RemoteSyncReport,
    RemoteTarget, RemotesConfig, SyncAllReport, configure_cli_remotes, remotes_config,
};
pub use mirror::build_mirror_providers;
pub use probe::{parse_probe_output, probe_remote};
pub use specs::{
    REMOTE_PROVIDER_SPECS, RemoteProviderSpec, derive_host_label_from_ssh_target,
    normalize_remote_host_label, validate_remote_rel_path, validate_ssh_options,
    validate_ssh_target,
};
pub use sync::sync_remote;

pub(super) const PROBE_BEGIN: &str = "___SCRIBER_PROBE_BEGIN___";
pub(super) const PROBE_END: &str = "___SCRIBER_PROBE_END___";
pub(super) const MANIFEST_BEGIN: &str = "___SCRIBER_MANIFEST_BEGIN___";
pub(super) const MANIFEST_END: &str = "___SCRIBER_MANIFEST_END___";

pub(super) const SSH_BASE_OPTIONS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Sync all given targets sequentially, collecting per-host outcomes so one
/// unreachable host does not abort the rest (used by bare `scriber sync`).
pub fn sync_remote_targets_best_effort(
    idx: &mut IndexStore,
    targets: &[RemoteTarget],
) -> Vec<RemoteSyncOutcome> {
    let mut outcomes = Vec::with_capacity(targets.len());
    for target in targets {
        let label = target
            .host
            .clone()
            .unwrap_or_else(|| target.ssh_target.clone());
        match sync_remote(idx, target, false) {
            Ok(report) => outcomes.push(RemoteSyncOutcome {
                host: report.host.clone(),
                ssh_target: target.ssh_target.clone(),
                report: Some(report),
                error: None,
            }),
            Err(err) => outcomes.push(RemoteSyncOutcome {
                host: label,
                ssh_target: target.ssh_target.clone(),
                report: None,
                error: Some(format!("{err:#}")),
            }),
        }
    }
    outcomes
}

/// Deduplicated list of all provider ids declared in `REMOTE_PROVIDER_SPECS`.
pub fn all_remote_provider_ids() -> BTreeSet<&'static str> {
    REMOTE_PROVIDER_SPECS.iter().map(|s| s.kind.id()).collect()
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
