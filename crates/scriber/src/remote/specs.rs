use std::path::{Component, Path};

use anyhow::{Context, Result, bail};

use crate::filter::ProviderKind;

/// Remote operating system detected by the SSH probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOs {
    Linux,
    MacOs,
    Other,
}

impl RemoteOs {
    pub(super) fn from_uname(raw: &str) -> Self {
        match raw.trim() {
            "Linux" => Self::Linux,
            "Darwin" => Self::MacOs,
            _ => Self::Other,
        }
    }
}

/// Descriptor for discovering one provider's transcript files on a remote host.
#[derive(Debug, Clone)]
pub struct RemoteProviderSpec {
    pub kind: ProviderKind,
    /// Candidate root directories relative to remote `$HOME` for Linux.
    pub linux_roots: &'static [&'static str],
    /// Candidate root directories relative to remote `$HOME` for macOS.
    pub macos_roots: &'static [&'static str],
    /// Whether this provider reads SQLite databases that need WAL-safe handling.
    pub has_sqlite: bool,
}

impl RemoteProviderSpec {
    pub fn roots_for(&self, os: RemoteOs) -> &'static [&'static str] {
        match os {
            RemoteOs::MacOs => self.macos_roots,
            RemoteOs::Linux | RemoteOs::Other => self.linux_roots,
        }
    }
}

/// Authoritative remote root specifications covering all 24 harnesses.
/// Tested to stay 1:1 with `ProviderKind::ALL`.
pub const REMOTE_PROVIDER_SPECS: &[RemoteProviderSpec] = &[
    RemoteProviderSpec {
        kind: ProviderKind::Claude,
        linux_roots: &[".claude/projects"],
        macos_roots: &[".claude/projects"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Codex,
        linux_roots: &[".codex/sessions", ".codex/archived_sessions"],
        macos_roots: &[".codex/sessions", ".codex/archived_sessions"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Copilot,
        linux_roots: &[".copilot/session-state"],
        macos_roots: &[".copilot/session-state"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::CopilotVscode,
        linux_roots: &[".config/Code/User", ".config/Code - Insiders/User"],
        macos_roots: &[
            "Library/Application Support/Code/User",
            "Library/Application Support/Code - Insiders/User",
        ],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::OpenClaw,
        linux_roots: &[".openclaw/agents"],
        macos_roots: &[".openclaw/agents"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Pi,
        linux_roots: &[".pi/agent/sessions"],
        macos_roots: &[".pi/agent/sessions"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Omp,
        linux_roots: &[".omp/agent/sessions", ".local/share/omp/sessions"],
        macos_roots: &[
            ".omp/agent/sessions",
            "Library/Application Support/omp/sessions",
        ],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Gemini,
        linux_roots: &[".gemini/tmp"],
        macos_roots: &[".gemini/tmp"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::OpenCode,
        linux_roots: &[".local/share/opencode"],
        macos_roots: &[".local/share/opencode"],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Cline,
        linux_roots: &[
            ".cline/data/sessions",
            ".config/Code/User/globalStorage/saoudrizwan.claude-dev",
            ".config/Cursor/User/globalStorage/saoudrizwan.claude-dev",
        ],
        macos_roots: &[
            ".cline/data/sessions",
            "Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev",
            "Library/Application Support/Cursor/User/globalStorage/saoudrizwan.claude-dev",
        ],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Roo,
        linux_roots: &[
            ".config/Code/User/globalStorage/rooveterinaryinc.roo-cline",
            ".config/Cursor/User/globalStorage/rooveterinaryinc.roo-cline",
        ],
        macos_roots: &[
            "Library/Application Support/Code/User/globalStorage/rooveterinaryinc.roo-cline",
            "Library/Application Support/Cursor/User/globalStorage/rooveterinaryinc.roo-cline",
        ],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Antigravity,
        linux_roots: &[".gemini/antigravity-cli", ".gemini/antigravity"],
        macos_roots: &[".gemini/antigravity-cli", ".gemini/antigravity"],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Cursor,
        linux_roots: &[".config/Cursor/User", ".cursor/projects"],
        macos_roots: &[
            "Library/Application Support/Cursor/User",
            ".cursor/projects",
        ],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Goose,
        linux_roots: &[".local/share/goose/sessions"],
        macos_roots: &[".local/share/goose/sessions"],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Zed,
        linux_roots: &[".local/share/zed/threads"],
        macos_roots: &["Library/Application Support/Zed/threads"],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Kilo,
        linux_roots: &[
            ".local/share/kilo",
            ".config/Code/User/globalStorage/kilocode.kilo-code",
            ".config/Cursor/User/globalStorage/kilocode.kilo-code",
        ],
        macos_roots: &[
            ".local/share/kilo",
            "Library/Application Support/Code/User/globalStorage/kilocode.kilo-code",
            "Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code",
        ],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Droid,
        linux_roots: &[".factory/sessions"],
        macos_roots: &[".factory/sessions"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Kiro,
        linux_roots: &[
            ".kiro/sessions/cli",
            ".local/share/kiro-cli",
            ".aws/amazonq",
            ".local/share/amazon-q",
        ],
        macos_roots: &[
            ".kiro/sessions/cli",
            "Library/Application Support/kiro-cli",
            ".aws/amazonq",
            "Library/Application Support/amazon-q",
        ],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Vibe,
        linux_roots: &[".vibe/logs/session"],
        macos_roots: &[".vibe/logs/session"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Crush,
        linux_roots: &[".local/share/crush"],
        macos_roots: &[".local/share/crush"],
        has_sqlite: true,
    },
    RemoteProviderSpec {
        kind: ProviderKind::OpenHands,
        linux_roots: &[
            ".openhands/conversations",
            ".openhands/agent-canvas/dev_conversations",
        ],
        macos_roots: &[
            ".openhands/conversations",
            ".openhands/agent-canvas/dev_conversations",
        ],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Qwen,
        linux_roots: &[".qwen/projects", ".qwen/tmp"],
        macos_roots: &[".qwen/projects", ".qwen/tmp"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Continue,
        linux_roots: &[".continue/sessions"],
        macos_roots: &[".continue/sessions"],
        has_sqlite: false,
    },
    RemoteProviderSpec {
        kind: ProviderKind::Aider,
        linux_roots: &[".aider.chat.history.md"],
        macos_roots: &[".aider.chat.history.md"],
        has_sqlite: false,
    },
];

pub use crate::normalize_remote_host_label;

pub fn derive_host_label_from_ssh_target(ssh_target: &str) -> Result<String> {
    let without_user = ssh_target
        .rsplit_once('@')
        .map_or(ssh_target, |(_, host)| host);
    let without_port = without_user
        .strip_prefix('[')
        .and_then(|s| s.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| {
            without_user
                .split_once(':')
                .map_or(without_user, |(h, _)| h)
        });
    normalize_remote_host_label(without_port)
}

pub fn validate_ssh_target(target: &str) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed != target {
        bail!("invalid SSH target {target:?}: must be non-empty without surrounding whitespace");
    }
    if trimmed.starts_with('-') {
        bail!("invalid SSH target {target:?}: must not start with '-'");
    }
    if trimmed.bytes().any(|b| {
        b.is_ascii_control()
            || b.is_ascii_whitespace()
            || matches!(
                b,
                b';' | b'|' | b'&' | b'$' | b'`' | b'(' | b')' | b'<' | b'>' | b'"' | b'\'' | b'\\'
            )
    }) {
        bail!("invalid SSH target {target:?}: contains forbidden whitespace or shell characters");
    }
    Ok(())
}

const ALLOWED_SSH_O_KEYS: &[&str] = &[
    "connecttimeout",
    "identityfile",
    "identitiesonly",
    "user",
    "port",
    "stricthostkeychecking",
    "userknownhostsfile",
    "proxyjump",
    "serveraliveinterval",
    "serveralivecountmax",
    "compression",
    "hostname",
    "forwardagent",
];

pub fn validate_ssh_options(opts: &[String]) -> Result<()> {
    let mut i = 0usize;
    while i < opts.len() {
        let opt = &opts[i];
        if opt.bytes().any(|b| b.is_ascii_control()) {
            bail!("invalid ssh_option {opt:?}: contains control characters");
        }
        match opt.as_str() {
            "-4" | "-6" => {
                i += 1;
            }
            "-p" | "-i" | "-l" | "-J" => {
                let val = opts
                    .get(i + 1)
                    .with_context(|| format!("ssh_option {opt:?} requires a value"))?;
                validate_ssh_option_value(opt, val)?;
                i += 2;
            }
            "-o" => {
                let kv = opts
                    .get(i + 1)
                    .context("ssh_option '-o' requires KEY=VALUE")?;
                validate_ssh_o_pair(kv)?;
                i += 2;
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                validate_ssh_o_pair(&s[2..])?;
                i += 1;
            }
            other => {
                bail!(
                    "disallowed ssh_option {other:?}; allowed flags are -4, -6, -p, -i, -l, -J, and allowlisted -o KEY=VALUE"
                );
            }
        }
    }
    Ok(())
}

fn validate_ssh_option_value(flag: &str, val: &str) -> Result<()> {
    if val.is_empty()
        || val.starts_with('-')
        || val.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b';' | b'|' | b'&' | b'`' | b'$' | b'\'' | b'"')
        })
    {
        bail!("invalid value {val:?} for ssh_option {flag:?}");
    }
    Ok(())
}

fn validate_ssh_o_pair(kv: &str) -> Result<()> {
    let (key, val) = kv
        .split_once('=')
        .with_context(|| format!("invalid ssh -o option {kv:?}: expected KEY=VALUE"))?;
    let key_lower = key.trim().to_ascii_lowercase();
    if !ALLOWED_SSH_O_KEYS.contains(&key_lower.as_str()) {
        bail!(
            "disallowed ssh -o key {key:?} (e.g. ProxyCommand/LocalCommand are blocked for safety)"
        );
    }
    if val.is_empty()
        || val.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b';' | b'|' | b'&' | b'`' | b'$' | b'\'' | b'"')
        })
    {
        bail!("invalid value {val:?} for ssh -o {key:?}");
    }
    if key_lower == "forwardagent" && !val.eq_ignore_ascii_case("no") {
        bail!("ssh -o ForwardAgent may only be set to 'no'");
    }
    Ok(())
}

pub(super) fn validate_remote_binary_path(bin: &str) -> Result<()> {
    if bin.is_empty()
        || bin.starts_with('-')
        || bin.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(
                    b,
                    b';' | b'|'
                        | b'&'
                        | b'`'
                        | b'$'
                        | b'\''
                        | b'"'
                        | b'\\'
                        | b'('
                        | b')'
                        | b'<'
                        | b'>'
                        | b'*'
                        | b'#'
                )
        })
    {
        bail!("invalid remote_scriber_bin {bin:?}");
    }
    Ok(())
}

/// Validate a POSIX username passed to `sudo -n -u <user>`.
pub fn validate_remote_username(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        bail!("invalid sudo_user {raw:?}: must be non-empty without surrounding whitespace");
    }
    if trimmed.len() > 32 {
        bail!("invalid sudo_user {raw:?}: exceeds 32 characters");
    }
    let bytes = trimmed.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0] == b'_') {
        bail!("invalid sudo_user {raw:?}: must start with a lowercase letter or '_'");
    }
    if trimmed.ends_with('-') || trimmed.contains("..") {
        bail!("invalid sudo_user {raw:?}: invalid username syntax");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("invalid sudo_user {raw:?}: contains disallowed characters");
    }
    Ok(trimmed.to_string())
}

/// Validate a remote `$HOME` override (strict: no whitespace, shell
/// metacharacters, or rsync glob characters since `remote_home` is passed in
/// `rsync host:<home>/`).
pub fn validate_remote_home_path(raw: &str) -> Result<String> {
    let clean = validate_remote_abs_path(raw)?;
    if clean.bytes().any(|b| {
        b.is_ascii_whitespace()
            || matches!(
                b,
                b';' | b'|'
                    | b'&'
                    | b'`'
                    | b'$'
                    | b'\''
                    | b'"'
                    | b'('
                    | b')'
                    | b'<'
                    | b'>'
                    | b'*'
                    | b'?'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'~'
                    | b'#'
            )
    }) {
        bail!("remote_home {raw:?} contains forbidden whitespace, glob, or shell characters");
    }
    Ok(clean)
}

/// Validate a clean remote absolute path (starts with `/`, non-root, no `..`,
/// no control characters or backslashes). Allows spaces and normal punctuation
/// in directory/file names (paths are always transferred NUL-delimited via
/// `rsync --files-from=- -0` or single-quoted in `sh`).
pub fn validate_remote_abs_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        bail!("remote absolute path {raw:?} must be a non-root path starting with '/'");
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() || b == b'\\') {
        bail!("remote absolute path {raw:?} contains forbidden characters");
    }
    let mut parts = Vec::new();
    for (idx, comp) in Path::new(trimmed).components().enumerate() {
        match (idx, comp) {
            (0, Component::RootDir) => {}
            (_, Component::Normal(s)) => {
                let s = s.to_str().context("non-UTF-8 remote path")?;
                if s == "." || s == ".." {
                    bail!("remote absolute path {raw:?} must not contain traversal segments");
                }
                parts.push(s);
            }
            _ => bail!("remote absolute path {raw:?} must be a clean absolute path"),
        }
    }
    if parts.is_empty() {
        bail!("remote absolute path {raw:?} must not be filesystem root '/'");
    }
    Ok(format!("/{}", parts.join("/")))
}

/// Validate that a remote relative path contains only normal components (no
/// leading `/`, no `~`, no `..`, no control chars).
pub fn validate_remote_rel_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("remote path must not be empty");
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') {
        bail!("remote path {raw:?} must be relative to remote $HOME");
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() || b == b'\\') {
        bail!("remote path {raw:?} contains forbidden characters");
    }
    let path = Path::new(trimmed);
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(s) => {
                let s = s.to_str().context("non-UTF-8 remote path")?;
                if s == "." || s == ".." {
                    bail!("remote path {raw:?} must not contain traversal segments");
                }
                parts.push(s);
            }
            _ => bail!("remote path {raw:?} must be a clean relative path"),
        }
    }
    if parts.is_empty() {
        bail!("remote path {raw:?} must not be empty");
    }
    if parts[0].eq_ignore_ascii_case(".scriber-abs") {
        bail!("remote relative path {raw:?} uses reserved prefix '.scriber-abs'");
    }
    Ok(parts.join("/"))
}

/// Validate a configured `extra_dirs` entry: accepts `$HOME`-relative paths,
/// `~/...` paths (normalized to `$HOME`-relative), or clean absolute paths
/// (e.g. `/var/lib/omp-factory/.omp/agent/sessions-factory`).
pub fn validate_remote_extra_dir(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return validate_remote_rel_path(rest);
    }
    if trimmed == "~" {
        bail!("remote extra_dir '~' must specify a subdirectory");
    }
    if trimmed.starts_with('/') {
        return validate_remote_abs_path(trimmed);
    }
    validate_remote_rel_path(trimmed)
}

/// Validate a remote path emitted by probe or configured in `extra_dirs`,
/// accepting either a clean `$HOME`-relative path or a clean absolute path.
pub(super) fn validate_remote_any_path(raw: &str) -> Result<String> {
    if raw.trim().starts_with('/') {
        validate_remote_abs_path(raw)
    } else {
        validate_remote_rel_path(raw)
    }
}

/// Map a validated remote path (either `$HOME`-relative or absolute `/...`) to
/// its safe relative path inside the local mirror directory. Absolute remote
/// paths live under `.scriber-abs/<path>` so they can never escape or collide
/// with `$HOME`-relative mirrors.
pub(super) fn remote_path_to_mirror_rel(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        let abs = validate_remote_abs_path(trimmed)?;
        Ok(format!(".scriber-abs/{}", abs.trim_start_matches('/')))
    } else {
        validate_remote_extra_dir(trimmed)
    }
}

pub(super) fn is_sqlite_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".db")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".vscdb")
}

pub(super) fn is_sqlite_sidecar(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with("-wal") || lower.ends_with("-shm") || lower.ends_with("-journal")
}
