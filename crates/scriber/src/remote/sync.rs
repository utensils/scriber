use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, bail};

use super::config::{RemoteProbe, RemoteSyncMode, RemoteSyncReport, RemoteTarget};
use super::mirror::build_mirror_providers;
use super::probe::probe_remote;
use super::specs::{
    derive_host_label_from_ssh_target, is_sqlite_file, is_sqlite_sidecar,
    normalize_remote_host_label, remote_path_to_mirror_rel, validate_remote_binary_path,
    validate_remote_home_path, validate_remote_username, validate_ssh_options, validate_ssh_target,
};
use super::ssh::build_ssh_command;
use super::transport::{
    acquire_mirror_lock, managed_relative_roots, prune_stale_mirror_files, remove_symlinks_under,
    sqlite_quick_check_ok, transfer_files, transfer_sqlite_snapshots,
};
use crate::index::IndexStore;
use crate::time_utils::now_unix_secs;

/// Sync a remote host into `idx` (handles probe, machine-id collision guard,
/// transport outside the DB write lock, mirror locking, and per-host indexing).
pub fn sync_remote(
    idx: &mut IndexStore,
    target: &RemoteTarget,
    rebuild_host: bool,
) -> Result<RemoteSyncReport> {
    validate_ssh_target(&target.ssh_target)?;
    validate_ssh_options(&target.ssh_options)?;
    if let Some(ref bin) = target.remote_scriber_bin {
        validate_remote_binary_path(bin)?;
    }
    if let Some(ref user) = target.sudo_user {
        validate_remote_username(user)?;
    }
    if let Some(ref home) = target.remote_home {
        validate_remote_home_path(home)?;
    }

    let probe = probe_remote(target)?;
    let host = match target.host.as_deref() {
        Some(h) => normalize_remote_host_label(h)?,
        None => match probe.hostname.as_deref() {
            Some(h) => normalize_remote_host_label(h)?,
            None => derive_host_label_from_ssh_target(&target.ssh_target)?,
        },
    };

    // C5 + H7: Prevent syncing local host/home, colliding two different
    // remote accounts/machines onto the same host label, or aliasing the same
    // remote (machine_id + home) under two different host labels.
    let local_host = idx.local_host().to_string();
    if host == local_host {
        bail!(
            "remote host label {host:?} matches local host {local_host:?}; refusing to sync local machine as a remote"
        );
    }
    let local_home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
    if let (Some(local_mid), Some(remote_mid)) =
        (crate::local_machine_id(), probe.machine_id.as_deref())
        && local_mid == remote_mid
        && local_home.as_deref() == Some(probe.home.as_str())
    {
        bail!(
            "remote {} reports the same machine ID and $HOME as this local machine ({local_host}); refusing to self-sync",
            target.ssh_target
        );
    }

    let remote_identity = format!(
        "{}|{}|{}",
        probe.machine_id.as_deref().unwrap_or(""),
        probe.user.as_deref().unwrap_or(""),
        probe.home
    );
    if let Some(prev_identity) = idx.meta_get_value(&format!("remote_identity:{host}"))
        && prev_identity != remote_identity
    {
        bail!(
            "remote host label {host:?} was previously synced from identity {prev_identity:?}, but {} reported {remote_identity:?}; use distinct host labels for different accounts or machines to avoid archiving each other",
            target.ssh_target
        );
    }
    if probe.machine_id.is_some()
        && let Some(existing_host) = idx.find_remote_host_by_identity(&remote_identity)?
        && existing_host != host
    {
        bail!(
            "remote {host:?} ({}) has the same machine ID and $HOME as already-synced remote {existing_host:?}; use one canonical host name to avoid double-counting",
            target.ssh_target
        );
    }

    // L4: Derive default mirror root from the IndexStore's own state dir so
    // custom `ScriberConfig::state_dir` instances never share mirrors.
    let mirror_dir = match &target.mirror_dir_override {
        Some(dir) => {
            ensure_safe_mirror_override_dir(dir)?;
            dir.clone()
        }
        None => {
            let base = match idx.state_dir() {
                Some(dir) => dir.to_path_buf(),
                None => crate::scriber_dir()?,
            };
            base.join("remotes").join(&host)
        }
    };
    std::fs::create_dir_all(&mirror_dir)
        .with_context(|| format!("creating remote mirror {}", mirror_dir.display()))?;
    let marker = mirror_dir.join(".scriber-mirror");
    if !marker.exists() {
        let _ = std::fs::write(&marker, format!("host={host}\n"));
    }

    // Separate per-host mirror lock (H8): never hold the DB write lock during
    // SSH/rsync network transfers.
    let _mirror_lock = acquire_mirror_lock(&mirror_dir)?;

    let report = match target.mode {
        RemoteSyncMode::Transcripts => {
            sync_remote_transcripts(idx, target, &probe, &host, &mirror_dir, rebuild_host)?
        }
        RemoteSyncMode::Index => {
            sync_remote_index(idx, target, &probe, &host, &mirror_dir, rebuild_host)?
        }
    };

    // Persist remote metadata (identity, machine ID, ssh target, mirror path, timestamp).
    idx.meta_set_value(&format!("remote_identity:{host}"), &remote_identity)?;
    if let Some(remote_mid) = probe.machine_id.as_deref() {
        idx.meta_set_value(&format!("remote_machine_id:{host}"), remote_mid)?;
    }
    idx.meta_set_value(&format!("remote_ssh:{host}"), &target.ssh_target)?;
    idx.meta_set_value(
        &format!("remote_mirror:{host}"),
        &mirror_dir.to_string_lossy(),
    )?;
    idx.meta_set_value(
        &format!("remote_last_sync:{host}"),
        &now_unix_secs().to_string(),
    )?;

    Ok(report)
}

/// M13: Refuse to destructively prune or strip symlinks inside a user-supplied
/// `mirror_dir_override` unless it does not exist yet, is empty, or already
/// carries our `.scriber-mirror` marker.
fn ensure_safe_mirror_override_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    if !dir.is_dir() {
        bail!("mirror_dir_override {} is not a directory", dir.display());
    }
    if dir.join(".scriber-mirror").is_file() {
        return Ok(());
    }
    let is_empty = std::fs::read_dir(dir)?.next().is_none();
    if !is_empty {
        bail!(
            "refusing to use non-empty mirror_dir_override {} without a .scriber-mirror marker",
            dir.display()
        );
    }
    Ok(())
}

struct ClassifiedRemoteFiles {
    regular_files: Vec<String>,
    sqlite_files: Vec<(String, String)>, // (provider_id, rel_path)
    sqlite_wal_files: Vec<(String, String)>, // (provider_id, rel_path)
    active_manifest: HashSet<String>,
    case_colliding_providers: HashSet<String>,
}

fn classify_remote_files(
    probe: &RemoteProbe,
    ssh_target: &str,
    warnings: &mut Vec<String>,
) -> ClassifiedRemoteFiles {
    let mut regular_files = Vec::new();
    let mut sqlite_files = Vec::new();
    let mut sqlite_wal_files = Vec::new();
    let mut active_manifest = HashSet::new();

    for err_prov in &probe.errored_providers {
        warnings.push(format!(
            "remote probe encountered read errors under provider {err_prov:?}; skipping soft-deletes for it this run"
        ));
    }

    for (prov_id, files) in &probe.files_by_provider {
        for rel in files {
            if rel.to_ascii_lowercase().ends_with("-shm") {
                continue;
            }
            let Ok(mirror_rel) = remote_path_to_mirror_rel(rel) else {
                continue;
            };
            if is_sqlite_file(rel) {
                sqlite_files.push((prov_id.clone(), rel.clone()));
                active_manifest.insert(mirror_rel);
            } else if is_sqlite_sidecar(rel) {
                // Only transfer -wal when remote lacks sqlite3 (never -shm),
                // and ALWAYS AFTER its parent .db file (M4).
                if !probe.has_sqlite3 && rel.to_ascii_lowercase().ends_with("-wal") {
                    sqlite_wal_files.push((prov_id.clone(), rel.clone()));
                    active_manifest.insert(mirror_rel);
                }
            } else {
                regular_files.push(rel.clone());
                active_manifest.insert(mirror_rel);
            }
        }
    }
    regular_files.sort();
    regular_files.dedup();

    // M11: Detect case-only path collisions (e.g. Linux `App/` vs `app/` on
    // case-insensitive macOS APFS) and skip pruning affected providers so
    // neither file deletes the other.
    let mut case_colliding_providers = HashSet::new();
    let mut seen_folded: HashMap<String, String> = HashMap::new();
    for (prov_id, files) in &probe.files_by_provider {
        for rel in files {
            let folded = rel.to_ascii_lowercase();
            if let Some(prev) = seen_folded.insert(folded, rel.clone())
                && prev != *rel
            {
                case_colliding_providers.insert(prov_id.clone());
            }
        }
    }
    for prov in &case_colliding_providers {
        warnings.push(format!(
            "case-only path collision detected in provider {prov:?} from {ssh_target}; skipping mirror pruning for it"
        ));
    }

    ClassifiedRemoteFiles {
        regular_files,
        sqlite_files,
        sqlite_wal_files,
        active_manifest,
        case_colliding_providers,
    }
}

fn transfer_remote_sqlite_files(
    target: &RemoteTarget,
    probe: &RemoteProbe,
    classified: &ClassifiedRemoteFiles,
    mirror_dir: &Path,
    warnings: &mut Vec<String>,
) -> (HashSet<String>, bool) {
    let mut unhealthy: HashSet<String> = HashSet::new();
    let mut sqlite_partial = false;
    if classified.sqlite_files.is_empty() {
        return (unhealthy, false);
    }

    let db_paths: Vec<String> = classified
        .sqlite_files
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    if probe.has_sqlite3 {
        transfer_sqlite_via_backup(
            target,
            &probe.home,
            &classified.sqlite_files,
            &db_paths,
            mirror_dir,
            &mut unhealthy,
            warnings,
        );
    } else {
        sqlite_partial = transfer_sqlite_raw(
            target,
            probe,
            classified,
            &db_paths,
            mirror_dir,
            &mut unhealthy,
            warnings,
        );
    }

    // M3: Remove any stale local `-wal`/`-shm` sidecars NOT in
    // `active_manifest` BEFORE running `PRAGMA quick_check` so an old WAL
    // from a prior sync is never replayed against a newer DB.
    for (_, rel) in &classified.sqlite_files {
        let Ok(mirror_rel) = remote_path_to_mirror_rel(rel) else {
            continue;
        };
        let local_db = mirror_dir.join(&mirror_rel);
        let wal_mirror_rel = format!("{mirror_rel}-wal");
        if !classified.active_manifest.contains(&wal_mirror_rel) {
            let _ = std::fs::remove_file(format!("{}-wal", local_db.display()));
        }
        let _ = std::fs::remove_file(format!("{}-shm", local_db.display()));
    }

    // Verify local mirror integrity for every transferred SQLite DB.
    for (prov, rel) in &classified.sqlite_files {
        if unhealthy.contains(prov) {
            continue;
        }
        let Ok(mirror_rel) = remote_path_to_mirror_rel(rel) else {
            continue;
        };
        let local_db = mirror_dir.join(mirror_rel);
        if local_db.is_file() && !sqlite_quick_check_ok(&local_db) {
            warnings.push(format!(
                "mirrored SQLite database {rel} failed PRAGMA quick_check; skipping provider {prov:?} this run"
            ));
            unhealthy.insert(prov.clone());
        }
    }
    if sqlite_partial {
        warnings.push(format!(
            "partial SQLite transfer from {}; skipping soft-deletes this run",
            target.ssh_target
        ));
    }
    (unhealthy, sqlite_partial)
}

fn transfer_sqlite_via_backup(
    target: &RemoteTarget,
    remote_home: &str,
    sqlite_files: &[(String, String)],
    db_paths: &[String],
    mirror_dir: &Path,
    unhealthy: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) {
    match transfer_sqlite_snapshots(target, remote_home, db_paths, mirror_dir) {
        Ok(failed_paths) => {
            for failed in failed_paths {
                for (prov, rel) in sqlite_files {
                    if *rel == failed {
                        warnings.push(format!(
                            "remote sqlite3 .backup failed for {failed}; skipping provider {prov:?} this run"
                        ));
                        unhealthy.insert(prov.clone());
                    }
                }
            }
        }
        Err(err) => {
            warnings.push(format!(
                "SQLite snapshot transfer failed from {}: {err:#}; skipping SQLite providers this run",
                target.ssh_target
            ));
            for (prov, _) in sqlite_files {
                unhealthy.insert(prov.clone());
            }
        }
    }
}

fn transfer_sqlite_raw(
    target: &RemoteTarget,
    probe: &RemoteProbe,
    classified: &ClassifiedRemoteFiles,
    db_paths: &[String],
    mirror_dir: &Path,
    unhealthy: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) -> bool {
    let mut sqlite_partial = false;
    // Remote lacks sqlite3 CLI: copy .db files first, THEN -wal files,
    // and capture `partial` (M4).
    match transfer_files(target, &probe.home, probe.has_rsync, db_paths, mirror_dir) {
        Ok(res) if res.partial => sqlite_partial = true,
        Ok(_) => {}
        Err(err) => {
            warnings.push(format!(
                "SQLite DB transfer failed from {}: {err:#}; skipping SQLite providers this run",
                target.ssh_target
            ));
            for (prov, _) in &classified.sqlite_files {
                unhealthy.insert(prov.clone());
            }
        }
    }
    if !classified.sqlite_wal_files.is_empty() {
        let wal_paths: Vec<String> = classified
            .sqlite_wal_files
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        match transfer_files(target, &probe.home, probe.has_rsync, &wal_paths, mirror_dir) {
            Ok(res) if res.partial => sqlite_partial = true,
            Ok(_) => {}
            Err(err) => {
                warnings.push(format!(
                    "SQLite WAL transfer failed from {}: {err:#}; skipping SQLite providers this run",
                    target.ssh_target
                ));
                for (prov, _) in &classified.sqlite_wal_files {
                    unhealthy.insert(prov.clone());
                }
            }
        }
    }
    sqlite_partial
}

fn sync_remote_transcripts(
    idx: &mut IndexStore,
    target: &RemoteTarget,
    probe: &RemoteProbe,
    host: &str,
    mirror_dir: &Path,
    rebuild_host: bool,
) -> Result<RemoteSyncReport> {
    let mut warnings = Vec::new();
    let classified = classify_remote_files(probe, &target.ssh_target, &mut warnings);

    // 1. Transfer regular transcript files.
    let mut allow_soft_delete = true;
    if !classified.regular_files.is_empty() {
        let transfer = transfer_files(
            target,
            &probe.home,
            probe.has_rsync,
            &classified.regular_files,
            mirror_dir,
        )?;
        if transfer.partial {
            allow_soft_delete = false;
            warnings.push(format!(
                "partial transfer from {} (exit {}); skipping soft-deletes this run",
                target.ssh_target,
                transfer.exit_code.unwrap_or(23)
            ));
        }
    }

    // 2. Transfer SQLite databases safely (H6, M3, M4, M5).
    let (unhealthy_sqlite_providers, sqlite_partial) =
        transfer_remote_sqlite_files(target, probe, &classified, mirror_dir, &mut warnings);
    if sqlite_partial {
        allow_soft_delete = false;
    }

    // Post-transfer security invariant: strip any symlink that might somehow exist
    // inside the mirror before invoking providers.
    remove_symlinks_under(mirror_dir)?;

    // 3. Remove stale files from mirror ONLY when transfer was 100% clean, so
    //    deleted remote sessions cleanly transition to retained (`present_on_disk=0`).
    let mut skip_prune: HashSet<String> = unhealthy_sqlite_providers.clone();
    skip_prune.extend(probe.errored_providers.iter().cloned());
    skip_prune.extend(classified.case_colliding_providers.iter().cloned());
    let pruned_providers = if allow_soft_delete {
        let managed_roots = managed_relative_roots(probe.os, &target.providers, &target.extra_dirs);
        prune_stale_mirror_files(
            mirror_dir,
            &managed_roots,
            &classified.active_manifest,
            &skip_prune,
            probe.os,
        )?
    } else {
        HashSet::new()
    };

    // 4. Construct local mirror providers and index under `host`.
    let mut providers =
        build_mirror_providers(mirror_dir, probe.os, &target.extra_dirs, &target.providers)?;
    providers.retain(|p| !unhealthy_sqlite_providers.contains(p.id()));

    // C1: Refuse `--rebuild` if the transfer was partial, had errored roots,
    // dropped unhealthy SQLite providers, or discovered zero providers.
    if rebuild_host {
        if !allow_soft_delete
            || !unhealthy_sqlite_providers.is_empty()
            || !probe.errored_providers.is_empty()
        {
            bail!(
                "refusing to rebuild remote host {host:?} after a partial or unhealthy transfer (warnings: {})",
                warnings.join("; ")
            );
        }
        if providers.is_empty() {
            bail!(
                "refusing to rebuild remote host {host:?}: no matching providers were discovered on {}",
                target.ssh_target
            );
        }
    }

    let providers_synced: Vec<String> = providers.iter().map(|p| p.id().to_string()).collect();

    let updated = if rebuild_host {
        idx.force_rebuild_host(&providers, host)?
    } else {
        let mut total = 0usize;
        for provider in &providers {
            let prov_allow_soft =
                allow_soft_delete && !probe.errored_providers.contains(provider.id());
            total += idx.sync_providers_for_host_with_options(
                std::slice::from_ref(provider),
                host,
                prov_allow_soft,
            )?;
        }
        // Soft-delete any provider whose entire remote root was pruned from the
        // mirror so `present_on_disk` stays accurate (e.g. deleted `~/.aider.chat.history.md`).
        if allow_soft_delete {
            for prov_id in &pruned_providers {
                if !providers_synced.iter().any(|p| p == prov_id)
                    && !probe.errored_providers.contains(prov_id)
                    && !unhealthy_sqlite_providers.contains(prov_id)
                {
                    let _ = idx.soft_delete_host_provider(host, prov_id)?;
                }
            }
        }
        total
    };

    Ok(RemoteSyncReport {
        host: host.to_string(),
        ssh_target: target.ssh_target.clone(),
        mode: RemoteSyncMode::Transcripts,
        providers_synced,
        updated_sessions: updated,
        merge: None,
        mirror_dir: Some(mirror_dir.to_path_buf()),
        warnings,
    })
}

fn sync_remote_index(
    idx: &mut IndexStore,
    target: &RemoteTarget,
    probe: &RemoteProbe,
    host: &str,
    mirror_dir: &Path,
    rebuild_host: bool,
) -> Result<RemoteSyncReport> {
    let mut warnings = Vec::new();
    let scriber_bin = target
        .remote_scriber_bin
        .as_deref()
        .or(probe.remote_scriber_bin.as_deref());

    // M10: Try `sync --local-only` first; if an older remote binary (e.g.
    // v0.19.0) rejects `--local-only`, fall back to plain `sync`.
    if let Some(bin) = scriber_bin {
        validate_remote_binary_path(bin)?;
        let env_prefix = match target.remote_home.as_deref() {
            Some(rh) => {
                let rh = validate_remote_home_path(rh)?;
                format!("env HOME={} ", super::ssh::sh_single_quote(&rh))
            }
            None => String::new(),
        };
        let sudo_prefix = match target.sudo_user.as_deref() {
            Some(user) => format!("sudo -n -u {} -H -- ", validate_remote_username(user)?),
            None => String::new(),
        };
        let mut cmd = build_ssh_command(target);
        cmd.arg("--")
            .arg(&target.ssh_target)
            .arg(format!("{sudo_prefix}{env_prefix}{bin} sync --local-only"));
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("running remote '{bin} sync' on {}", target.ssh_target))?;
        if !status.status.success() {
            let mut fallback = build_ssh_command(target);
            fallback
                .arg("--")
                .arg(&target.ssh_target)
                .arg(format!("{sudo_prefix}{env_prefix}{bin} sync"));
            let fb = fallback
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .with_context(|| format!("running remote '{bin} sync' on {}", target.ssh_target))?;
            if !fb.status.success() {
                let err = String::from_utf8_lossy(&fb.stderr);
                warnings.push(format!(
                    "remote '{bin} sync' returned non-zero ({}): {}",
                    fb.status,
                    err.trim()
                ));
            }
        }
    }

    let snapshot_dir = mirror_dir.join(".index-pull");
    std::fs::create_dir_all(&snapshot_dir)?;
    let local_db = snapshot_dir.join("index.db");
    let _ = std::fs::remove_file(&local_db);
    let _ = std::fs::remove_file(snapshot_dir.join("index.db-wal"));
    let _ = std::fs::remove_file(snapshot_dir.join("index.db-shm"));

    if probe.has_sqlite3 {
        let failed = transfer_sqlite_snapshots(
            target,
            &probe.home,
            &[".scriber/index.db".to_string()],
            &snapshot_dir,
        )?;
        if !failed.is_empty() {
            bail!(
                "remote sqlite3 .backup failed for ~/.scriber/index.db on {}",
                target.ssh_target
            );
        }
        let pulled = snapshot_dir.join(".scriber/index.db");
        if pulled.is_file() {
            std::fs::rename(&pulled, &local_db)?;
        }
    } else {
        let _ = transfer_files(
            target,
            &probe.home,
            probe.has_rsync,
            &[".scriber/index.db".to_string()],
            &snapshot_dir,
        )?;
        let _ = transfer_files(
            target,
            &probe.home,
            probe.has_rsync,
            &[".scriber/index.db-wal".to_string()],
            &snapshot_dir,
        );
        let pulled = snapshot_dir.join(".scriber/index.db");
        if pulled.is_file() {
            std::fs::rename(&pulled, &local_db)?;
        }
        let pulled_wal = snapshot_dir.join(".scriber/index.db-wal");
        if pulled_wal.is_file() {
            let _ = std::fs::rename(&pulled_wal, snapshot_dir.join("index.db-wal"));
        }
    }

    if !local_db.is_file() {
        bail!(
            "remote {} does not have ~/.scriber/index.db (use default 'transcripts' mode when scriber is not installed remotely)",
            target.ssh_target
        );
    }
    if !sqlite_quick_check_ok(&local_db) {
        bail!(
            "downloaded remote index.db from {} failed SQLite PRAGMA quick_check",
            target.ssh_target
        );
    }

    // C1: Transactional replace+merge so a failed merge rolls back cleanly.
    let merge = if rebuild_host {
        idx.merge_from_host_replacing(&local_db, host)?
    } else {
        idx.merge_from_host(&local_db, Some(host))?
    };
    let updated_sessions = merge.inserted + merge.updated;

    // Clean up temporary pull snapshot.
    let _ = std::fs::remove_dir_all(&snapshot_dir);

    Ok(RemoteSyncReport {
        host: host.to_string(),
        ssh_target: target.ssh_target.clone(),
        mode: RemoteSyncMode::Index,
        providers_synced: Vec::new(),
        updated_sessions,
        merge: Some(merge),
        mirror_dir: None,
        warnings,
    })
}
