//! Pure SSH command & POSIX shell-quoting helpers shared by `probe`,
//! `transport`, and `sync` (acyclic base layer).

use std::process::Command;

use anyhow::Result;

use super::config::RemoteTarget;
use super::specs::validate_remote_username;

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

/// Extended `PATH` shared by the remote probe and SQLite snapshot scripts so
/// `sqlite3` / `scriber` discovered during probing are always found during
/// execution (including NixOS per-user profiles and `~/.cargo/bin`).
pub(super) const REMOTE_PROBE_PATH_LINE: &str = "PATH=\"$HOME/.local/bin:$HOME/.nix-profile/bin:$HOME/.cargo/bin:/run/current-system/sw/bin:/etc/profiles/per-user/$USER/bin:$PATH\"\n";

pub(super) fn build_ssh_command(target: &RemoteTarget) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(SSH_BASE_OPTIONS);
    cmd.args(&target.ssh_options);
    cmd
}

/// Remote shell invocation passed as the SSH command argument. Uses
/// non-interactive `sudo -n -u <user> -H sh -s` when `target.sudo_user` is set.
pub(super) fn build_remote_shell_arg(target: &RemoteTarget) -> Result<String> {
    if let Some(ref user) = target.sudo_user {
        let user = validate_remote_username(user)?;
        Ok(format!("sudo -n -u {user} -H sh -s"))
    } else {
        Ok("sh -s".to_string())
    }
}

/// Optional `--rsync-path` value for invoking `rsync` as `target.sudo_user`.
pub(super) fn build_rsync_path_arg(target: &RemoteTarget) -> Result<Option<String>> {
    if let Some(ref user) = target.sudo_user {
        let user = validate_remote_username(user)?;
        Ok(Some(format!("sudo -n -u {user} -H rsync")))
    } else {
        Ok(None)
    }
}

/// Build the `-e` shell command string passed to `rsync`. All elements are
/// strictly validated (no whitespace/quotes/shell metacharacters) so rsync's
/// word-splitting is safe and unambiguous.
pub(super) fn build_rsync_ssh_rsh(target: &RemoteTarget) -> String {
    let mut parts: Vec<&str> = vec!["ssh"];
    parts.extend(SSH_BASE_OPTIONS.iter().copied());
    for opt in &target.ssh_options {
        parts.push(opt.as_str());
    }
    parts.join(" ")
}

pub(super) fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
