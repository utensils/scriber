//! Pure SSH command & POSIX shell-quoting helpers shared by `probe`,
//! `transport`, and `sync` (acyclic base layer).

use std::process::Command;

use super::config::RemoteTarget;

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

pub(super) fn build_ssh_command(target: &RemoteTarget) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(SSH_BASE_OPTIONS);
    cmd.args(&target.ssh_options);
    cmd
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
