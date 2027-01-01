use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use super::config::RemoteTarget;
use super::specs::{
    REMOTE_PROVIDER_SPECS, RemoteOs, remote_path_to_mirror_rel, validate_remote_abs_path,
    validate_remote_rel_path,
};
use super::ssh::{
    REMOTE_PROBE_PATH_LINE, build_remote_shell_arg, build_rsync_path_arg, build_rsync_ssh_rsh,
    build_ssh_command, sh_single_quote,
};
use crate::filter::ProviderKind;

pub(super) struct TransferResult {
    pub(super) partial: bool,
    pub(super) exit_code: Option<i32>,
}

fn local_has_rsync() -> bool {
    Command::new("rsync")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Partition a mixed list of `$HOME`-relative and absolute remote paths into
/// `(home_rel_paths, abs_without_leading_slash_paths)`.
fn partition_remote_paths(paths: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    let mut rel_paths = Vec::new();
    let mut abs_rel_paths = Vec::new();
    for p in paths {
        if p.starts_with('/') {
            let clean = validate_remote_abs_path(p)?;
            abs_rel_paths.push(clean.trim_start_matches('/').to_string());
        } else {
            rel_paths.push(validate_remote_rel_path(p)?);
        }
    }
    Ok((rel_paths, abs_rel_paths))
}

/// Transfer a validated list of remote file paths (`$HOME`-relative and/or
/// absolute `/...`) from `target` into `mirror_dir` (absolute paths land under
/// `mirror_dir/.scriber-abs/...`). Uses `rsync -tz --files-from=- -0` when both
/// sides have `rsync`, falling back to a pure-Rust length-prefixed SSH stream.
pub(super) fn transfer_files(
    target: &RemoteTarget,
    remote_home: &str,
    remote_has_rsync: bool,
    paths: &[String],
    mirror_dir: &Path,
) -> Result<TransferResult> {
    let (rel_paths, abs_rel_paths) = partition_remote_paths(paths)?;
    let mut partial = false;
    let mut exit_code = Some(0);

    if !rel_paths.is_empty() {
        let res = transfer_files_batch(
            target,
            remote_home,
            remote_has_rsync,
            &rel_paths,
            mirror_dir,
        )?;
        if res.partial {
            partial = true;
            exit_code = res.exit_code;
        }
    }
    if !abs_rel_paths.is_empty() {
        let abs_dest = mirror_dir.join(".scriber-abs");
        std::fs::create_dir_all(&abs_dest)?;
        let res = transfer_files_batch(target, "/", remote_has_rsync, &abs_rel_paths, &abs_dest)?;
        if res.partial {
            partial = true;
            exit_code = res.exit_code;
        }
    }
    Ok(TransferResult { partial, exit_code })
}

fn transfer_files_batch(
    target: &RemoteTarget,
    remote_base: &str,
    remote_has_rsync: bool,
    rel_paths: &[String],
    dest_dir: &Path,
) -> Result<TransferResult> {
    if rel_paths.is_empty() {
        return Ok(TransferResult {
            partial: false,
            exit_code: Some(0),
        });
    }

    if remote_has_rsync && local_has_rsync() {
        let mut payload = Vec::new();
        for rel in rel_paths {
            payload.extend_from_slice(rel.as_bytes());
            payload.push(0);
        }
        let remote_spec = format!(
            "{}:{}/",
            target.ssh_target,
            remote_base.trim_end_matches('/')
        );
        let mut cmd = Command::new("rsync");
        cmd.arg("-tz")
            .arg("--files-from=-")
            .arg("-0")
            .arg("-e")
            .arg(build_rsync_ssh_rsh(target));
        if let Some(rpath) = build_rsync_path_arg(target)? {
            cmd.arg("--rsync-path").arg(rpath);
        }
        let mut child = cmd
            .arg("--")
            .arg(&remote_spec)
            .arg(dest_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawning rsync from {}", target.ssh_target))?;
        let stdin_writer = child.stdin.take();
        let stderr_reader = child.stderr.take();
        let (write_res, stderr_bytes) = std::thread::scope(|s| {
            let w = s.spawn(move || -> std::io::Result<()> {
                if let Some(mut stdin) = stdin_writer {
                    stdin.write_all(&payload)?;
                }
                Ok(())
            });
            let e = s.spawn(move || -> Vec<u8> {
                let mut buf = Vec::new();
                if let Some(mut err) = stderr_reader {
                    let _ = err.read_to_end(&mut buf);
                }
                buf
            });
            (w.join(), e.join())
        });
        let stderr_raw = stderr_bytes.unwrap_or_default();
        let status = child.wait()?;
        if let Ok(Err(err)) = write_res {
            if !status.success() {
                let stderr = String::from_utf8_lossy(&stderr_raw);
                bail!(
                    "rsync from {} failed (exit {:?}): {}",
                    target.ssh_target,
                    status.code(),
                    stderr.trim()
                );
            }
            return Err(err.into());
        }
        let code = status.code();
        match code {
            Some(0) => Ok(TransferResult {
                partial: false,
                exit_code: Some(0),
            }),
            // 23 = partial transfer due to error (e.g. one unreadable file)
            // 24 = vanished source files during transfer
            Some(23) | Some(24) => Ok(TransferResult {
                partial: true,
                exit_code: code,
            }),
            _ => {
                let stderr = String::from_utf8_lossy(&stderr_raw);
                bail!(
                    "rsync from {} failed (exit {:?}): {}",
                    target.ssh_target,
                    code,
                    stderr.trim()
                );
            }
        }
    } else {
        let partial = transfer_files_ssh_stream(target, remote_base, rel_paths, dest_dir)?;
        Ok(TransferResult {
            partial,
            exit_code: Some(if partial { 23 } else { 0 }),
        })
    }
}

/// Pure-Rust fallback transfer when `rsync` is unavailable:
/// - Writes script to stdin and drains stderr on background threads so large
///   file lists never deadlock pipe buffers (H4).
/// - Snapshots each file to a per-file temp copy before measuring size so
///   concurrently-growing transcripts never desync framing (H5).
/// - Emits and restores remote mtimes via `File::set_modified` so unchanged
///   files are not re-parsed on every sync (M6).
///
/// Returns `true` when any file was skipped/unreadable (`partial = true`).
fn transfer_files_ssh_stream(
    target: &RemoteTarget,
    remote_home: &str,
    rel_paths: &[String],
    mirror_dir: &Path,
) -> Result<bool> {
    let mut script = String::new();
    script.push_str(&format!("cd {} || exit 1\n", sh_single_quote(remote_home)));
    script.push_str("TMPF=$(mktemp)\n");
    script.push_str("trap 'rm -f \"$TMPF\"' EXIT\n");
    script.push_str(
        r#"send_one() {
  if [ ! -f "$1" ] || [ ! -r "$1" ]; then
    printf 'SKIP %s\n' "$1"
    return 0
  fi
  if ! cp -p "$1" "$TMPF" 2>/dev/null; then
    printf 'SKIP %s\n' "$1"
    return 0
  fi
  sz=$(wc -c < "$TMPF" 2>/dev/null | tr -d '[:space:]')
  mt=$(stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null || echo 0)
  if [ -z "$sz" ]; then
    printf 'SKIP %s\n' "$1"
    return 0
  fi
  printf 'FILE %s %s %s\n' "$sz" "$mt" "$1"
  cat "$TMPF"
}
"#,
    );
    for rel in rel_paths {
        let clean = validate_remote_rel_path(rel)?;
        script.push_str(&format!("send_one {}\n", sh_single_quote(&clean)));
    }
    script.push_str("printf 'END\\n'\n");

    let shell_arg = build_remote_shell_arg(target)?;
    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg(&shell_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning ssh stream transfer from {}", target.ssh_target))?;
    let stdin_pipe = child.stdin.take();
    let stderr_pipe = child.stderr.take();
    let stdout = child
        .stdout
        .take()
        .context("missing stdout from ssh stream transfer")?;

    let allowed: HashSet<&str> = rel_paths.iter().map(String::as_str).collect();
    let mut partial = false;
    let script_bytes = script.into_bytes();

    let (read_res, stderr_bytes) = std::thread::scope(|s| {
        let _writer = s.spawn(move || {
            if let Some(mut stdin) = stdin_pipe {
                let _ = stdin.write_all(&script_bytes);
            }
        });
        let err_handle = s.spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(mut err) = stderr_pipe {
                let _ = err.read_to_end(&mut buf);
            }
            buf
        });

        let read_outcome: Result<()> = (|| {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    bail!(
                        "unexpected EOF in ssh stream transfer from {}",
                        target.ssh_target
                    );
                }
                let trimmed = line.trim_end_matches('\n');
                if trimmed == "END" {
                    break;
                }
                if trimmed.starts_with("SKIP ") {
                    partial = true;
                    continue;
                }
                let Some(rest) = trimmed.strip_prefix("FILE ") else {
                    continue;
                };
                let Some((sz_str, rest2)) = rest.split_once(' ') else {
                    bail!("malformed stream header from {}", target.ssh_target);
                };
                let Some((mt_str, raw_path)) = rest2.split_once(' ') else {
                    bail!("malformed stream header from {}", target.ssh_target);
                };
                let size: u64 = sz_str
                    .parse()
                    .with_context(|| format!("invalid byte size {sz_str:?} in stream"))?;
                let mtime_secs: u64 = mt_str.parse().unwrap_or(0);
                let rel = validate_remote_rel_path(raw_path)?;
                if !allowed.contains(rel.as_str()) {
                    bail!("remote sent unexpected path {rel:?} not in manifest");
                }
                let dest = mirror_dir.join(&rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let tmp = dest.with_extension("scriber-tmp");
                {
                    let mut out = std::fs::File::create(&tmp)?;
                    let mut limited = reader.by_ref().take(size);
                    let copied = std::io::copy(&mut limited, &mut out)?;
                    if copied != size {
                        let _ = std::fs::remove_file(&tmp);
                        bail!(
                            "truncated file {rel:?} in ssh stream (expected {size} bytes, got {copied})"
                        );
                    }
                    if mtime_secs > 0 {
                        let ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs);
                        let _ = out.set_modified(ts);
                    }
                }
                std::fs::rename(&tmp, &dest)?;
            }
            Ok(())
        })();

        (read_outcome, err_handle.join().unwrap_or_default())
    });

    let status = child.wait()?;
    read_res?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        bail!(
            "ssh stream transfer from {} failed ({}): {}",
            target.ssh_target,
            status,
            stderr.trim()
        );
    }
    Ok(partial)
}

/// Snapshot remote SQLite databases cleanly via `sqlite3 .backup` into a remote
/// temporary directory, stream each snapshot with mtime preserved, remove each
/// remote snapshot immediately after sending, and report any failed DB paths
/// explicitly via `FAIL <path>` (H4, M5, M6).
pub(super) fn transfer_sqlite_snapshots(
    target: &RemoteTarget,
    remote_home: &str,
    db_paths: &[String],
    mirror_dir: &Path,
) -> Result<Vec<String>> {
    let (rel_paths, abs_rel_paths) = partition_remote_paths(db_paths)?;
    let mut failed = Vec::new();
    if !rel_paths.is_empty() {
        failed.extend(transfer_sqlite_snapshots_batch(
            target,
            remote_home,
            &rel_paths,
            mirror_dir,
        )?);
    }
    if !abs_rel_paths.is_empty() {
        let abs_dest = mirror_dir.join(".scriber-abs");
        std::fs::create_dir_all(&abs_dest)?;
        for f in transfer_sqlite_snapshots_batch(target, "/", &abs_rel_paths, &abs_dest)? {
            failed.push(format!("/{f}"));
        }
    }
    Ok(failed)
}

fn transfer_sqlite_snapshots_batch(
    target: &RemoteTarget,
    remote_base: &str,
    db_rel_paths: &[String],
    dest_dir: &Path,
) -> Result<Vec<String>> {
    if db_rel_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut script = String::new();
    script.push_str("set +e\n");
    if let Some(ref custom_home) = target.remote_home {
        let clean_home = super::specs::validate_remote_home_path(custom_home)?;
        script.push_str(&format!(
            "HOME={}; export HOME\n",
            sh_single_quote(&clean_home)
        ));
    }
    script.push_str(REMOTE_PROBE_PATH_LINE);
    script.push_str(&format!("cd {} || exit 1\n", sh_single_quote(remote_base)));
    script.push_str("TMPDIR_SNAP=$(mktemp -d)\n");
    script.push_str("trap 'rm -rf \"$TMPDIR_SNAP\"' EXIT\n");
    script.push_str(
        r#"snap_one() {
  if [ ! -f "$1" ]; then
    printf 'FAIL %s\n' "$1"
    return 0
  fi
  snap="$TMPDIR_SNAP/cur.db"
  rm -f "$snap"
  if ! sqlite3 "$1" ".timeout 5000" ".backup '$snap'" >/dev/null 2>&1; then
    printf 'FAIL %s\n' "$1"
    return 0
  fi
  sz=$(wc -c < "$snap" | tr -d '[:space:]')
  mt=$(stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null || echo 0)
  printf 'FILE %s %s %s\n' "$sz" "$mt" "$1"
  cat "$snap"
  rm -f "$snap"
}
"#,
    );
    for rel in db_rel_paths {
        let clean = validate_remote_rel_path(rel)?;
        script.push_str(&format!("snap_one {}\n", sh_single_quote(&clean)));
    }
    script.push_str("printf 'END\\n'\n");

    let shell_arg = build_remote_shell_arg(target)?;
    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg(&shell_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning sqlite3 snapshot on {}", target.ssh_target))?;
    let stdin_pipe = child.stdin.take();
    let stderr_pipe = child.stderr.take();
    let stdout = child
        .stdout
        .take()
        .context("missing stdout from sqlite3 snapshot")?;

    let allowed: HashSet<&str> = db_rel_paths.iter().map(String::as_str).collect();
    let mut failed_paths: Vec<String> = Vec::new();
    let script_bytes = script.into_bytes();

    let (read_res, stderr_bytes) = std::thread::scope(|s| {
        let _writer = s.spawn(move || {
            if let Some(mut stdin) = stdin_pipe {
                let _ = stdin.write_all(&script_bytes);
            }
        });
        let err_handle = s.spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(mut err) = stderr_pipe {
                let _ = err.read_to_end(&mut buf);
            }
            buf
        });

        let read_outcome: Result<()> = (|| {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    bail!(
                        "unexpected EOF in sqlite3 snapshot stream from {}",
                        target.ssh_target
                    );
                }
                let trimmed = line.trim_end_matches('\n');
                if trimmed == "END" {
                    break;
                }
                if let Some(raw_failed) = trimmed.strip_prefix("FAIL ") {
                    if let Ok(rel) = validate_remote_rel_path(raw_failed) {
                        failed_paths.push(rel);
                    }
                    continue;
                }
                let Some(rest) = trimmed.strip_prefix("FILE ") else {
                    continue;
                };
                let Some((sz_str, rest2)) = rest.split_once(' ') else {
                    bail!("malformed sqlite3 snapshot header");
                };
                let Some((mt_str, raw_path)) = rest2.split_once(' ') else {
                    bail!("malformed sqlite3 snapshot header");
                };
                let size: u64 = sz_str.parse()?;
                let mtime_secs: u64 = mt_str.parse().unwrap_or(0);
                let rel = validate_remote_rel_path(raw_path)?;
                if !allowed.contains(rel.as_str()) {
                    bail!("remote sent unexpected sqlite path {rel:?}");
                }
                let dest = dest_dir.join(&rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Remove any stale -wal/-shm sidecars beside the clean snapshot.
                let _ = std::fs::remove_file(format!("{}-wal", dest.display()));
                let _ = std::fs::remove_file(format!("{}-shm", dest.display()));

                let tmp = dest.with_extension("scriber-tmp");
                {
                    let mut out = std::fs::File::create(&tmp)?;
                    let mut limited = reader.by_ref().take(size);
                    let copied = std::io::copy(&mut limited, &mut out)?;
                    if copied != size {
                        let _ = std::fs::remove_file(&tmp);
                        bail!("truncated sqlite snapshot {rel:?}");
                    }
                    if mtime_secs > 0 {
                        let ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs);
                        let _ = out.set_modified(ts);
                    }
                }
                std::fs::rename(&tmp, &dest)?;
            }
            Ok(())
        })();

        (read_outcome, err_handle.join().unwrap_or_default())
    });

    let status = child.wait()?;
    read_res?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        bail!(
            "remote sqlite3 snapshot on {} failed ({}): {}",
            target.ssh_target,
            status,
            stderr.trim()
        );
    }
    Ok(failed_paths)
}

pub(super) fn sqlite_quick_check_ok(path: &Path) -> bool {
    let Ok(conn) = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    conn.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))
        .map(|res| res.eq_ignore_ascii_case("ok"))
        .unwrap_or(false)
}

pub(super) fn remove_symlinks_under(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur)? {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                let _ = std::fs::remove_file(&path);
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

pub(super) fn managed_relative_roots(
    os: RemoteOs,
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
) -> Vec<(String, String)> {
    let mut roots = Vec::new();
    for spec in REMOTE_PROVIDER_SPECS {
        if !filter_providers.is_empty() && !filter_providers.contains(&spec.kind) {
            continue;
        }
        for r in spec.roots_for(os) {
            roots.push((spec.kind.id().to_string(), (*r).to_string()));
        }
        if let Some(extras) = extra_dirs.get(spec.kind.id()) {
            for e in extras {
                if let Ok(clean) = remote_path_to_mirror_rel(e) {
                    roots.push((spec.kind.id().to_string(), clean));
                }
            }
        }
    }
    roots
}

pub(super) fn prune_stale_mirror_files(
    mirror_dir: &Path,
    managed_roots: &[(String, String)],
    active_manifest: &HashSet<String>,
    skip_providers: &HashSet<String>,
    _os: RemoteOs,
) -> Result<HashSet<String>> {
    let mut pruned_providers = HashSet::new();
    for (prov_id, rel_root) in managed_roots {
        if skip_providers.contains(prov_id) {
            continue;
        }
        let abs_root = mirror_dir.join(rel_root);
        let Ok(root_meta) = std::fs::symlink_metadata(&abs_root) else {
            continue;
        };
        if root_meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&abs_root);
            pruned_providers.insert(prov_id.clone());
            continue;
        }
        if !root_meta.is_dir() {
            if let Ok(rel) = abs_root.strip_prefix(mirror_dir) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !active_manifest.contains(&rel_str) {
                    let _ = std::fs::remove_file(&abs_root);
                    pruned_providers.insert(prov_id.clone());
                }
            }
            continue;
        }
        let mut stack = vec![abs_root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(mirror_dir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if !active_manifest.contains(&rel_str) {
                        let _ = std::fs::remove_file(&path);
                        pruned_providers.insert(prov_id.clone());
                    }
                }
            }
        }
    }
    Ok(pruned_providers)
}

pub(super) struct MirrorLockGuard {
    file: std::fs::File,
}

impl Drop for MirrorLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(super) fn acquire_mirror_lock(mirror_dir: &Path) -> Result<MirrorLockGuard> {
    let lock_path = mirror_dir.join(".sync.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening mirror lock {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("locking mirror {}", lock_path.display()))?;
    Ok(MirrorLockGuard { file })
}
