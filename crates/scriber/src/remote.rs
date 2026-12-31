//! Multi-host configuration (`remotes.json`) and SSH/rsync remote transcript
//! synchronization.
//!
//! Remote configuration lives in a dedicated `<scriber_dir>/remotes.json` file
//! (separate from `config.json`, which uses `#[serde(deny_unknown_fields)]`) so
//! older `scriber` binaries never fail to read `config.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::filter::ProviderKind;
use crate::index::{IndexStore, MergeReport};
use crate::providers::{
    AntigravityProvider, ClaudeProvider, ClineProvider, CodexProvider, CopilotProvider,
    CopilotVscodeProvider, CrushProvider, CursorProvider, DroidProvider, GeminiProvider,
    GooseProvider, KiloProvider, KiroProvider, OmpProvider, OpenClawProvider, OpenCodeProvider,
    OpenHandsProvider, PiProvider, Provider, RooProvider, VibeProvider, ZedProvider,
};
use crate::store::SessionStore;

const PROBE_BEGIN: &str = "___SCRIBER_PROBE_BEGIN___";
const PROBE_END: &str = "___SCRIBER_PROBE_END___";
const MANIFEST_BEGIN: &str = "___SCRIBER_MANIFEST_BEGIN___";
const MANIFEST_END: &str = "___SCRIBER_MANIFEST_END___";

const SSH_BASE_OPTIONS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Transport strategy for pulling sessions from a remote host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteSyncMode {
    /// Mirror narrow transcript files over SSH/rsync into `<scriber_dir>/remotes/<host>/`
    /// and parse locally with the current `scriber` parsers & rate card. Requires
    /// zero software installation on the remote host.
    #[default]
    Transcripts,
    /// Pull and merge the remote host's `~/.scriber/index.db` (useful when the
    /// remote runs `scriber` and holds retained off-disk history).
    Index,
}

impl RemoteSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transcripts => "transcripts",
            Self::Index => "index",
        }
    }
}

/// Top-level `<scriber_dir>/remotes.json` configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemotesConfig {
    /// Optional display host label for this local machine (e.g. `"halcyon"`).
    /// Local sessions always store `host = ''` in SQLite so changing this label
    /// never triggers re-parsing or splits local history.
    #[serde(default)]
    pub local_host: Option<String>,
    /// Named remote hosts keyed by canonical host label (e.g. `"hal9000"`, `"plato"`).
    #[serde(default)]
    pub remotes: BTreeMap<String, RemoteHostConfig>,
}

/// Configuration for one remote host in `remotes.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteHostConfig {
    /// SSH destination (e.g. `"hal9000"`, `"james@hal9000"`). Defaults to the map key.
    #[serde(default)]
    pub ssh: Option<String>,
    /// Optional subset of providers to sync from this remote. Empty means every
    /// detected provider.
    #[serde(default)]
    pub providers: Vec<ProviderKind>,
    /// Optional allowlisted SSH flags (e.g. `["-p", "2222", "-i", "~/.ssh/key"]`).
    #[serde(default)]
    pub ssh_options: Vec<String>,
    /// Extra remote transcript directories relative to remote `$HOME`, keyed by
    /// provider id (e.g. `{"omp": [".omp/custom/sessions"]}`).
    #[serde(default)]
    pub extra_dirs: BTreeMap<String, Vec<String>>,
    /// Sync transport mode (`transcripts` default, or `index`).
    #[serde(default)]
    pub mode: RemoteSyncMode,
    /// Include this host automatically on bare `scriber sync` (default: `true`).
    #[serde(default = "default_auto_sync")]
    pub auto_sync: bool,
    /// Optional remote `scriber` binary path when using `mode = "index"`.
    #[serde(default)]
    pub remote_scriber_bin: Option<String>,
}

impl Default for RemoteHostConfig {
    fn default() -> Self {
        Self {
            ssh: None,
            providers: Vec::new(),
            ssh_options: Vec::new(),
            extra_dirs: BTreeMap::new(),
            mode: RemoteSyncMode::Transcripts,
            auto_sync: true,
            remote_scriber_bin: None,
        }
    }
}

fn default_auto_sync() -> bool {
    true
}

static CLI_REMOTES_CONFIG: OnceLock<RemotesConfig> = OnceLock::new();

impl RemotesConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading remotes configuration {}", path.display()))?;
        let mut cfg: Self = serde_json::from_str(&text)
            .with_context(|| format!("parsing remotes configuration {}", path.display()))?;
        cfg.validate_and_normalize()?;
        Ok(cfg)
    }

    pub fn validate_and_normalize(&mut self) -> Result<()> {
        if let Some(ref lh) = self.local_host {
            let norm = crate::normalize_host_name(lh)?;
            if norm == "all" {
                bail!("local_host cannot be 'all'");
            }
            self.local_host = Some(norm);
        }

        let mut normalized = BTreeMap::new();
        for (raw_name, mut entry) in std::mem::take(&mut self.remotes) {
            let name = normalize_remote_host_label(&raw_name)?;
            let ssh_target = entry.ssh.as_deref().unwrap_or(&name);
            validate_ssh_target(ssh_target)?;
            validate_ssh_options(&entry.ssh_options)?;
            if let Some(ref bin) = entry.remote_scriber_bin {
                validate_remote_binary_path(bin)?;
            }
            for (prov_id, dirs) in &mut entry.extra_dirs {
                if !ProviderKind::ALL.iter().any(|k| k.id() == prov_id) {
                    bail!("unknown provider {prov_id:?} in remotes.{name}.extra_dirs");
                }
                for dir in dirs.iter_mut() {
                    *dir = validate_remote_rel_path(dir)?;
                }
                dirs.sort();
                dirs.dedup();
            }
            if normalized.insert(name.clone(), entry).is_some() {
                bail!("duplicate remote host label {name:?} after normalization");
            }
        }
        self.remotes = normalized;
        Ok(())
    }

    /// Resolve a CLI/API remote selector (`"hal9000"` or `"user@host"`) against
    /// this config, falling back to an ad-hoc `RemoteTarget`.
    pub fn resolve_target(&self, name_or_ssh: &str) -> Result<RemoteTarget> {
        let trimmed = name_or_ssh.trim();
        if trimmed.is_empty() {
            bail!("remote host must not be empty");
        }
        if let Ok(norm) = crate::normalize_host_name(trimmed)
            && let Some(entry) = self.remotes.get(&norm)
        {
            return Ok(RemoteTarget::from_config(&norm, entry));
        }
        // Also check matching by ssh target string.
        if let Some((name, entry)) = self
            .remotes
            .iter()
            .find(|(_, e)| e.ssh.as_deref() == Some(trimmed))
        {
            return Ok(RemoteTarget::from_config(name, entry));
        }

        validate_ssh_target(trimmed)?;
        let derived_host = derive_host_label_from_ssh_target(trimmed)?;
        Ok(RemoteTarget {
            host: Some(derived_host),
            ssh_target: trimmed.to_string(),
            providers: Vec::new(),
            ssh_options: Vec::new(),
            extra_dirs: BTreeMap::new(),
            mode: RemoteSyncMode::Transcripts,
            remote_scriber_bin: None,
            mirror_dir_override: None,
        })
    }

    /// All configured remotes whose `auto_sync` is `true`.
    pub fn auto_sync_targets(&self) -> Vec<RemoteTarget> {
        self.remotes
            .iter()
            .filter(|(_, cfg)| cfg.auto_sync)
            .map(|(name, cfg)| RemoteTarget::from_config(name, cfg))
            .collect()
    }

    /// All configured remotes regardless of `auto_sync`.
    pub fn all_targets(&self) -> Vec<RemoteTarget> {
        self.remotes
            .iter()
            .map(|(name, cfg)| RemoteTarget::from_config(name, cfg))
            .collect()
    }
}

/// Initialize immutable CLI remotes configuration before running a command.
pub fn configure_cli_remotes(path: Option<&Path>) -> Result<()> {
    let cfg = load_selected_remotes(path)?;
    CLI_REMOTES_CONFIG
        .set(cfg)
        .map_err(|_| anyhow::anyhow!("CLI remotes configuration already initialized"))
}

/// Load the active remotes configuration (`SCRIBER_REMOTES_CONFIG` or
/// `<scriber_dir>/remotes.json`). Missing default file returns empty config;
/// explicitly selected missing file returns an error.
pub fn remotes_config() -> Result<RemotesConfig> {
    if let Some(cfg) = CLI_REMOTES_CONFIG.get() {
        return Ok(cfg.clone());
    }
    load_selected_remotes(None)
}

fn load_selected_remotes(path: Option<&Path>) -> Result<RemotesConfig> {
    if let Some(path) = path {
        return RemotesConfig::load(path);
    }
    if let Some(path) = std::env::var_os("SCRIBER_REMOTES_CONFIG")
        && !path.is_empty()
    {
        return RemotesConfig::load(Path::new(&path));
    }
    let path = crate::scriber_dir()?.join("remotes.json");
    if path.exists() {
        RemotesConfig::load(&path)
    } else {
        Ok(RemotesConfig::default())
    }
}

/// Programmatic specification for syncing a remote host (usable from both the
/// library API without `remotes.json` and the CLI).
#[derive(Debug, Clone)]
pub struct RemoteTarget {
    /// Canonical host label stored in `sessions.host`. When `None`, derived from
    /// the remote's reported hostname or `ssh_target`.
    pub host: Option<String>,
    /// SSH destination passed to `ssh` / `rsync` (e.g. `"hal9000"`, `"user@host"`).
    pub ssh_target: String,
    /// Optional provider subset; empty means all detected providers on the remote.
    pub providers: Vec<ProviderKind>,
    /// Allowlisted SSH flags (e.g. `["-p", "2222"]`).
    pub ssh_options: Vec<String>,
    /// Extra remote directories relative to remote `$HOME`, keyed by provider id.
    pub extra_dirs: BTreeMap<String, Vec<String>>,
    /// Transport mode (`Transcripts` default, or `Index`).
    pub mode: RemoteSyncMode,
    /// Optional remote `scriber` binary path when `mode == RemoteSyncMode::Index`.
    pub remote_scriber_bin: Option<String>,
    /// Optional local mirror root override (defaults to `<scriber_dir>/remotes/<host>`).
    pub mirror_dir_override: Option<PathBuf>,
}

impl RemoteTarget {
    pub fn new(ssh_target: impl Into<String>) -> Self {
        Self {
            host: None,
            ssh_target: ssh_target.into(),
            providers: Vec::new(),
            ssh_options: Vec::new(),
            extra_dirs: BTreeMap::new(),
            mode: RemoteSyncMode::Transcripts,
            remote_scriber_bin: None,
            mirror_dir_override: None,
        }
    }

    pub fn from_config(name: &str, cfg: &RemoteHostConfig) -> Self {
        Self {
            host: Some(name.to_string()),
            ssh_target: cfg.ssh.clone().unwrap_or_else(|| name.to_string()),
            providers: cfg.providers.clone(),
            ssh_options: cfg.ssh_options.clone(),
            extra_dirs: cfg.extra_dirs.clone(),
            mode: cfg.mode,
            remote_scriber_bin: cfg.remote_scriber_bin.clone(),
            mirror_dir_override: None,
        }
    }
}

/// Summary returned after syncing one remote host.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteSyncReport {
    pub host: String,
    pub ssh_target: String,
    pub mode: RemoteSyncMode,
    pub providers_synced: Vec<String>,
    pub updated_sessions: usize,
    pub merge: Option<MergeReport>,
    pub mirror_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// Per-remote outcome when syncing multiple remotes (allows continuing past
/// an unreachable host during bare `scriber sync`).
#[derive(Debug, Clone, Serialize)]
pub struct RemoteSyncOutcome {
    pub host: String,
    pub ssh_target: String,
    pub report: Option<RemoteSyncReport>,
    pub error: Option<String>,
}

/// Combined result of [`crate::api::Scriber::sync_all`].
#[derive(Debug, Clone, Serialize)]
pub struct SyncAllReport {
    pub local_updated_sessions: usize,
    pub remotes: Vec<RemoteSyncOutcome>,
}

/// Remote operating system detected by the SSH probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOs {
    Linux,
    MacOs,
    Other,
}

impl RemoteOs {
    fn from_uname(raw: &str) -> Self {
        match raw.trim() {
            "Linux" => Self::Linux,
            "Darwin" => Self::MacOs,
            _ => Self::Other,
        }
    }
}

/// Parsed result of the single-RTT SSH probe.
#[derive(Debug, Clone)]
pub struct RemoteProbe {
    pub os: RemoteOs,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub home: String,
    pub machine_id: Option<String>,
    pub has_rsync: bool,
    pub has_sqlite3: bool,
    pub remote_scriber_bin: Option<String>,
    /// Validated relative file paths grouped by provider id.
    pub files_by_provider: BTreeMap<String, Vec<String>>,
    /// Providers whose remote `find` returned non-zero (soft-deletes skipped).
    pub errored_providers: BTreeSet<String>,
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

/// Authoritative remote root specifications covering all 21 harnesses.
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
        linux_roots: &[".config/Cursor/User"],
        macos_roots: &["Library/Application Support/Cursor/User"],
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
        linux_roots: &[".kiro/sessions/cli", ".local/share/kiro-cli"],
        macos_roots: &[".kiro/sessions/cli", "Library/Application Support/kiro-cli"],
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
];

pub fn normalize_remote_host_label(raw: &str) -> Result<String> {
    let norm = crate::normalize_host_name(raw)?;
    if matches!(norm.as_str(), "local" | "all") {
        bail!("remote host label cannot be {norm:?}");
    }
    Ok(norm)
}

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

fn validate_remote_binary_path(bin: &str) -> Result<()> {
    if bin.is_empty()
        || bin.starts_with('-')
        || bin.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(
                    b,
                    b';' | b'|' | b'&' | b'`' | b'$' | b'\'' | b'"' | b'\\' | b'(' | b')'
                )
        })
    {
        bail!("invalid remote_scriber_bin {bin:?}");
    }
    Ok(())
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
    Ok(parts.join("/"))
}

fn is_sqlite_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".db")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".vscdb")
}

fn is_sqlite_sidecar(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with("-wal") || lower.ends_with("-shm") || lower.ends_with("-journal")
}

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

fn sync_remote_transcripts(
    idx: &mut IndexStore,
    target: &RemoteTarget,
    probe: &RemoteProbe,
    host: &str,
    mirror_dir: &Path,
    rebuild_host: bool,
) -> Result<RemoteSyncReport> {
    let mut warnings = Vec::new();
    let mut regular_files: Vec<String> = Vec::new();
    let mut sqlite_files: Vec<(String, String)> = Vec::new(); // (provider_id, rel_path)
    let mut sqlite_wal_files: Vec<(String, String)> = Vec::new(); // (provider_id, rel_path)
    let mut active_manifest: HashSet<String> = HashSet::new();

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
            if is_sqlite_file(rel) {
                sqlite_files.push((prov_id.clone(), rel.clone()));
                active_manifest.insert(rel.clone());
            } else if is_sqlite_sidecar(rel) {
                // Only transfer -wal when remote lacks sqlite3 (never -shm),
                // and ALWAYS AFTER its parent .db file (M4).
                if !probe.has_sqlite3 && rel.to_ascii_lowercase().ends_with("-wal") {
                    sqlite_wal_files.push((prov_id.clone(), rel.clone()));
                    active_manifest.insert(rel.clone());
                }
            } else {
                regular_files.push(rel.clone());
                active_manifest.insert(rel.clone());
            }
        }
    }
    regular_files.sort();
    regular_files.dedup();

    // M11: Detect case-only path collisions (e.g. Linux `App/` vs `app/` on
    // case-insensitive macOS APFS) and skip pruning affected providers so
    // neither file deletes the other.
    let mut case_colliding_providers: HashSet<String> = HashSet::new();
    {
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
                "case-only path collision detected in provider {prov:?} from {}; skipping mirror pruning for it",
                target.ssh_target
            ));
        }
    }

    // 1. Transfer regular transcript files.
    let mut allow_soft_delete = true;
    if !regular_files.is_empty() {
        let transfer = transfer_files(
            target,
            &probe.home,
            probe.has_rsync,
            &regular_files,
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
    let mut unhealthy_sqlite_providers: HashSet<String> = HashSet::new();
    let mut sqlite_partial = false;
    if !sqlite_files.is_empty() {
        let db_paths: Vec<String> = sqlite_files.iter().map(|(_, p)| p.clone()).collect();
        if probe.has_sqlite3 {
            match transfer_sqlite_snapshots(target, &probe.home, &db_paths, mirror_dir) {
                Ok(failed_paths) => {
                    for failed in failed_paths {
                        for (prov, rel) in &sqlite_files {
                            if *rel == failed {
                                warnings.push(format!(
                                    "remote sqlite3 .backup failed for {failed}; skipping provider {prov:?} this run"
                                ));
                                unhealthy_sqlite_providers.insert(prov.clone());
                            }
                        }
                    }
                }
                Err(err) => {
                    warnings.push(format!(
                        "SQLite snapshot transfer failed from {}: {err:#}; skipping SQLite providers this run",
                        target.ssh_target
                    ));
                    for (prov, _) in &sqlite_files {
                        unhealthy_sqlite_providers.insert(prov.clone());
                    }
                }
            }
        } else {
            // Remote lacks sqlite3 CLI: copy .db files first, THEN -wal files,
            // and capture `partial` (M4).
            match transfer_files(target, &probe.home, probe.has_rsync, &db_paths, mirror_dir) {
                Ok(res) => {
                    if res.partial {
                        sqlite_partial = true;
                        allow_soft_delete = false;
                    }
                }
                Err(err) => {
                    warnings.push(format!(
                        "SQLite DB transfer failed from {}: {err:#}; skipping SQLite providers this run",
                        target.ssh_target
                    ));
                    for (prov, _) in &sqlite_files {
                        unhealthy_sqlite_providers.insert(prov.clone());
                    }
                }
            }
            if !sqlite_wal_files.is_empty() {
                let wal_paths: Vec<String> =
                    sqlite_wal_files.iter().map(|(_, p)| p.clone()).collect();
                match transfer_files(target, &probe.home, probe.has_rsync, &wal_paths, mirror_dir) {
                    Ok(res) => {
                        if res.partial {
                            sqlite_partial = true;
                            allow_soft_delete = false;
                        }
                    }
                    Err(err) => {
                        warnings.push(format!(
                            "SQLite WAL transfer failed from {}: {err:#}; skipping SQLite providers this run",
                            target.ssh_target
                        ));
                        for (prov, _) in &sqlite_wal_files {
                            unhealthy_sqlite_providers.insert(prov.clone());
                        }
                    }
                }
            }
        }

        // M3: Remove any stale local `-wal`/`-shm` sidecars NOT in
        // `active_manifest` BEFORE running `PRAGMA quick_check` so an old WAL
        // from a prior sync is never replayed against a newer DB.
        for (_, rel) in &sqlite_files {
            let local_db = mirror_dir.join(rel);
            let wal_rel = format!("{rel}-wal");
            if !active_manifest.contains(&wal_rel) {
                let _ = std::fs::remove_file(format!("{}-wal", local_db.display()));
            }
            let _ = std::fs::remove_file(format!("{}-shm", local_db.display()));
        }

        // Verify local mirror integrity for every transferred SQLite DB.
        for (prov, rel) in &sqlite_files {
            if unhealthy_sqlite_providers.contains(prov) {
                continue;
            }
            let local_db = mirror_dir.join(rel);
            if local_db.is_file() && !sqlite_quick_check_ok(&local_db) {
                warnings.push(format!(
                    "mirrored SQLite database {} failed PRAGMA quick_check; skipping provider {prov:?} this run",
                    rel
                ));
                unhealthy_sqlite_providers.insert(prov.clone());
            }
        }
        if sqlite_partial {
            warnings.push(format!(
                "partial SQLite transfer from {}; skipping soft-deletes this run",
                target.ssh_target
            ));
        }
    }

    // Post-transfer security invariant: strip any symlink that might somehow exist
    // inside the mirror before invoking providers.
    remove_symlinks_under(mirror_dir)?;

    // 3. Remove stale files from mirror ONLY when transfer was 100% clean, so
    //    deleted remote sessions cleanly transition to retained (`present_on_disk=0`).
    let mut skip_prune: HashSet<String> = unhealthy_sqlite_providers.clone();
    skip_prune.extend(probe.errored_providers.iter().cloned());
    skip_prune.extend(case_colliding_providers.iter().cloned());
    if allow_soft_delete {
        let managed_roots = managed_relative_roots(probe.os, &target.providers, &target.extra_dirs);
        prune_stale_mirror_files(
            mirror_dir,
            &managed_roots,
            &active_manifest,
            &skip_prune,
            probe.os,
        )?;
    }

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
        let mut cmd = build_ssh_command(target);
        cmd.arg("--")
            .arg(&target.ssh_target)
            .arg(format!("{bin} sync --local-only"));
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
                .arg(format!("{bin} sync"));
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

fn build_ssh_command(target: &RemoteTarget) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(SSH_BASE_OPTIONS);
    cmd.args(&target.ssh_options);
    cmd
}

/// Build the `-e` shell command string passed to `rsync`. All elements are
/// strictly validated (no whitespace/quotes/shell metacharacters) so rsync's
/// word-splitting is safe and unambiguous.
fn build_rsync_ssh_rsh(target: &RemoteTarget) -> String {
    let mut parts: Vec<&str> = vec!["ssh"];
    parts.extend(SSH_BASE_OPTIONS.iter().copied());
    for opt in &target.ssh_options {
        parts.push(opt.as_str());
    }
    parts.join(" ")
}

/// Run a single-RTT POSIX `sh` probe over SSH to collect remote OS, hostname,
/// machine ID, `$HOME`, tool availability, and the exact NUL-delimited file
/// manifest for every enabled provider.
pub fn probe_remote(target: &RemoteTarget) -> Result<RemoteProbe> {
    let script = build_probe_script(&target.providers, &target.extra_dirs)?;

    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg("sh -s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning ssh probe to {}", target.ssh_target))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes())?;
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("waiting for ssh probe on {}", target.ssh_target))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ssh probe to {} failed ({}): {}",
            target.ssh_target,
            output.status,
            stderr.trim()
        );
    }

    parse_probe_output(&output.stdout, &target.providers, &target.extra_dirs)
}

/// Build the static POSIX `sh` probe script fed to `sh -s` over stdin.
fn build_probe_script(
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
) -> Result<String> {
    let mut s = String::from("set +e\n");
    s.push_str(&format!("printf '%s\\n' '{PROBE_BEGIN}'\n"));
    s.push_str("OS_NAME=$(uname -s 2>/dev/null || echo Unknown)\n");
    s.push_str("printf 'OS=%s\\n' \"$OS_NAME\"\n");
    s.push_str("HOST_NAME=$(hostname -s 2>/dev/null || hostname 2>/dev/null || true)\n");
    s.push_str("printf 'HOSTNAME=%s\\n' \"$HOST_NAME\"\n");
    s.push_str("USER_NAME=$(id -un 2>/dev/null || printf '%s' \"$USER\")\n");
    s.push_str("printf 'USER=%s\\n' \"$USER_NAME\"\n");
    s.push_str("printf 'HOME=%s\\n' \"$HOME\"\n");
    s.push_str(
        r#"MID=""
if [ -r /etc/machine-id ]; then
  MID=$(tr -d '[:space:]' < /etc/machine-id 2>/dev/null)
elif [ -r /var/lib/dbus/machine-id ]; then
  MID=$(tr -d '[:space:]' < /var/lib/dbus/machine-id 2>/dev/null)
elif [ "$OS_NAME" = "Darwin" ] && command -v ioreg >/dev/null 2>&1; then
  MID=$(ioreg -rd1 -c IOPlatformExpertDevice 2>/dev/null | awk -F'"' '/IOPlatformUUID/{print $4; exit}')
fi
printf 'MACHINE_ID=%s\n' "$MID"
PATH="$HOME/.local/bin:$HOME/.nix-profile/bin:$HOME/.cargo/bin:/run/current-system/sw/bin:/etc/profiles/per-user/$USER/bin:$PATH"
if command -v rsync >/dev/null 2>&1; then printf 'HAS_RSYNC=1\n'; else printf 'HAS_RSYNC=0\n'; fi
if command -v sqlite3 >/dev/null 2>&1; then printf 'HAS_SQLITE3=1\n'; else printf 'HAS_SQLITE3=0\n'; fi
SCRIBER_BIN=$(command -v scriber 2>/dev/null || true)
printf 'SCRIBER_BIN=%s\n' "$SCRIBER_BIN"
"#,
    );
    s.push_str(&format!("printf '%s\\n' '{MANIFEST_BEGIN}'\n"));
    s.push_str("cd \"$HOME\" 2>/dev/null || exit 0\n");

    // Helper function emitting `provider\trel_path\0` for files matching a find
    // predicate, plus `ROOT_ERR\tprovider\0` when `find` encounters errors (M12).
    s.push_str(
        r#"emit_find() {
  prov="$1"
  root="$2"
  shift 2
  [ -d "$root" ] || return 0
  tmp_out=$(mktemp)
  find "$root" -type f "$@" -print >"$tmp_out" 2>/dev/null
  rc=$?
  while IFS= read -r f; do
    f="${f#./}"
    printf '%s\t%s\0' "$prov" "$f"
  done <"$tmp_out"
  rm -f "$tmp_out"
  if [ "$rc" -ne 0 ]; then
    printf 'ROOT_ERR\t%s\0' "$prov"
  fi
}
emit_file() {
  prov="$1"
  f="$2"
  [ -f "$f" ] && printf '%s\t%s\0' "$prov" "$f"
}
"#,
    );

    let want = |k: ProviderKind| filter_providers.is_empty() || filter_providers.contains(&k);

    if want(ProviderKind::Claude) {
        s.push_str("emit_find claude '.claude/projects' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Codex) {
        s.push_str(
            "emit_find codex '.codex/sessions' '(' -name '*.jsonl' -o -name '*.jsonl.zst' ')'\n",
        );
        s.push_str("emit_find codex '.codex/archived_sessions' '(' -name '*.jsonl' -o -name '*.jsonl.zst' ')'\n");
    }
    if want(ProviderKind::Copilot) {
        s.push_str("emit_find copilot '.copilot/session-state' '(' -name 'events.jsonl' -o -name 'workspace.yaml' ')'\n");
    }
    if want(ProviderKind::CopilotVscode) {
        s.push_str(
            r#"for base in '.config/Code/User' '.config/Code - Insiders/User' 'Library/Application Support/Code/User' 'Library/Application Support/Code - Insiders/User'; do
  emit_find copilot-vscode "$base/workspaceStorage" '(' -name 'workspace.json' -o -path '*/chatSessions/*.json' -o -path '*/chatSessions/*.jsonl' ')'
  emit_find copilot-vscode "$base/globalStorage/emptyWindowChatSessions" '(' -name '*.json' -o -name '*.jsonl' ')'
done
"#,
        );
    }
    if want(ProviderKind::OpenClaw) {
        s.push_str("emit_find openclaw '.openclaw/agents' '(' -name '*.jsonl' -o -name 'sessions.json' ')'\n");
    }
    if want(ProviderKind::Pi) {
        s.push_str("emit_find pi '.pi/agent/sessions' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Omp) {
        s.push_str("emit_find omp '.omp/agent/sessions' -name '*.jsonl'\n");
        s.push_str("emit_find omp '.local/share/omp/sessions' -name '*.jsonl'\n");
        s.push_str("emit_find omp 'Library/Application Support/omp/sessions' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Gemini) {
        s.push_str("emit_find gemini '.gemini/tmp' '(' -path '*/chats/*.json' -o -path '*/chats/*.jsonl' -o -name '.project_root' ')'\n");
    }
    if want(ProviderKind::OpenCode) {
        s.push_str("emit_file opencode '.local/share/opencode/opencode.db'\n");
        s.push_str("emit_file opencode '.local/share/opencode/opencode.db-wal'\n");
        s.push_str("emit_find opencode '.local/share/opencode/storage' -name '*.json'\n");
    }
    if want(ProviderKind::Cline) {
        s.push_str("emit_find cline '.cline/data/sessions' -name '*.json'\n");
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/saoudrizwan.claude-dev' '.config/Cursor/User/globalStorage/saoudrizwan.claude-dev' 'Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev' 'Library/Application Support/Cursor/User/globalStorage/saoudrizwan.claude-dev'; do
  emit_find cline "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Roo) {
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/rooveterinaryinc.roo-cline' '.config/Cursor/User/globalStorage/rooveterinaryinc.roo-cline' 'Library/Application Support/Code/User/globalStorage/rooveterinaryinc.roo-cline' 'Library/Application Support/Cursor/User/globalStorage/rooveterinaryinc.roo-cline'; do
  emit_find roo "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Antigravity) {
        s.push_str(
            r#"for base in '.gemini/antigravity-cli' '.gemini/antigravity'; do
  emit_file antigravity "$base/conversation_summaries.db"
  emit_file antigravity "$base/conversation_summaries.db-wal"
  emit_find antigravity "$base/brain" -path '*/.system_generated/logs/transcript.jsonl'
done
"#,
        );
    }
    if want(ProviderKind::Cursor) {
        s.push_str(
            r#"for base in '.config/Cursor/User' 'Library/Application Support/Cursor/User'; do
  emit_file cursor "$base/globalStorage/state.vscdb"
  emit_file cursor "$base/globalStorage/state.vscdb-wal"
  emit_find cursor "$base/workspaceStorage" '(' -name 'workspace.json' -o -name 'state.vscdb' -o -name 'state.vscdb-wal' ')'
done
"#,
        );
    }
    if want(ProviderKind::Goose) {
        s.push_str("emit_find goose '.local/share/goose/sessions' '(' -name '*.db' -o -name '*.db-wal' -o -name '*.jsonl' ')'\n");
    }
    if want(ProviderKind::Zed) {
        s.push_str(
            "emit_find zed '.local/share/zed/threads' '(' -name '*.db' -o -name '*.db-wal' ')'\n",
        );
        s.push_str("emit_find zed 'Library/Application Support/Zed/threads' '(' -name '*.db' -o -name '*.db-wal' ')'\n");
    }
    if want(ProviderKind::Kilo) {
        s.push_str("emit_file kilo '.local/share/kilo/kilo.db'\n");
        s.push_str("emit_file kilo '.local/share/kilo/kilo.db-wal'\n");
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/kilocode.kilo-code' '.config/Cursor/User/globalStorage/kilocode.kilo-code' 'Library/Application Support/Code/User/globalStorage/kilocode.kilo-code' 'Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code'; do
  emit_find kilo "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Droid) {
        s.push_str("emit_find droid '.factory/sessions' '(' -name '*.jsonl' -o -name '*.settings.json' ')'\n");
    }
    if want(ProviderKind::Kiro) {
        s.push_str("emit_find kiro '.kiro/sessions/cli' -name '*.jsonl'\n");
        s.push_str("emit_file kiro '.local/share/kiro-cli/data.sqlite3'\n");
        s.push_str("emit_file kiro '.local/share/kiro-cli/data.sqlite3-wal'\n");
        s.push_str("emit_file kiro 'Library/Application Support/kiro-cli/data.sqlite3'\n");
        s.push_str("emit_file kiro 'Library/Application Support/kiro-cli/data.sqlite3-wal'\n");
    }
    if want(ProviderKind::Vibe) {
        s.push_str("emit_find vibe '.vibe/logs/session' '(' -name 'messages.jsonl' -o -name 'meta.json' ')'\n");
    }
    if want(ProviderKind::Crush) {
        s.push_str("emit_file crush '.local/share/crush/crush.db'\n");
        s.push_str("emit_file crush '.local/share/crush/crush.db-wal'\n");
    }
    if want(ProviderKind::OpenHands) {
        s.push_str("emit_find openhands '.openhands/conversations' '(' -name 'base_state.json' -o -path '*/events/*.json' ')'\n");
        s.push_str("emit_find openhands '.openhands/agent-canvas/dev_conversations' '(' -name 'base_state.json' -o -path '*/events/*.json' ')'\n");
    }

    // Extra user-configured directories relative to remote `$HOME`.
    for (prov_id, dirs) in extra_dirs {
        let Some(kind) = ProviderKind::ALL
            .iter()
            .copied()
            .find(|k| k.id() == prov_id)
        else {
            bail!("unknown provider {prov_id:?} in extra_dirs");
        };
        if !want(kind) {
            continue;
        }
        for dir in dirs {
            let clean = validate_remote_rel_path(dir)?;
            let escaped = sh_single_quote(&clean);
            s.push_str(&format!(
                "emit_find {prov_id} {escaped} '(' -name '*.jsonl' -o -name '*.jsonl.zst' -o -name '*.json' -o -name '*.db' -o -name '*.db-wal' ')'\n"
            ));
        }
    }

    s.push_str(&format!("printf '\\n%s\\n' '{MANIFEST_END}'\n"));
    s.push_str(&format!("printf '%s\\n' '{PROBE_END}'\n"));
    Ok(s)
}

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Parse the sentinel-delimited probe stdout into a validated [`RemoteProbe`].
pub fn parse_probe_output(
    stdout: &[u8],
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
) -> Result<RemoteProbe> {
    let begin_marker = format!("{PROBE_BEGIN}\n");
    let end_marker = PROBE_END;
    let manifest_begin = format!("{MANIFEST_BEGIN}\n");
    let manifest_end = format!("\n{MANIFEST_END}");

    let start = find_bytes(stdout, begin_marker.as_bytes()).context(
        "remote probe output missing start sentinel (check SSH connectivity or remote shell)",
    )? + begin_marker.len();
    let end = find_bytes(&stdout[start..], end_marker.as_bytes())
        .map(|off| start + off)
        .context("remote probe output truncated (missing end sentinel)")?;
    let body = &stdout[start..end];

    let m_start_rel = find_bytes(body, manifest_begin.as_bytes())
        .context("remote probe output missing manifest start sentinel")?;
    let header_bytes = &body[..m_start_rel];
    let manifest_payload_start = m_start_rel + manifest_begin.len();
    let m_end_rel = find_bytes(&body[manifest_payload_start..], manifest_end.as_bytes())
        .map(|off| manifest_payload_start + off)
        .context("remote probe output missing manifest end sentinel")?;
    let manifest_bytes = &body[manifest_payload_start..m_end_rel];

    let mut os = RemoteOs::Other;
    let mut hostname = None;
    let mut user = None;
    let mut home = String::new();
    let mut machine_id = None;
    let mut has_rsync = false;
    let mut has_sqlite3 = false;
    let mut remote_scriber_bin = None;

    for line in String::from_utf8_lossy(header_bytes).lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "OS" => os = RemoteOs::from_uname(v),
            "HOSTNAME" if !v.is_empty() => hostname = Some(v.to_string()),
            "USER" if !v.is_empty() => user = Some(v.to_string()),
            "HOME" => home = v.to_string(),
            "MACHINE_ID" if !v.is_empty() => machine_id = Some(v.to_ascii_lowercase()),
            "HAS_RSYNC" => has_rsync = v == "1",
            "HAS_SQLITE3" => has_sqlite3 = v == "1",
            "SCRIBER_BIN" if !v.is_empty() => remote_scriber_bin = Some(v.to_string()),
            _ => {}
        }
    }

    if home.is_empty() || !home.starts_with('/') {
        bail!("remote probe reported invalid $HOME: {home:?}");
    }

    // Build allowlist of relative root prefixes per provider.
    let mut allowed_roots: HashMap<&str, Vec<String>> = HashMap::new();
    for spec in REMOTE_PROVIDER_SPECS {
        if !filter_providers.is_empty() && !filter_providers.contains(&spec.kind) {
            continue;
        }
        let mut roots: Vec<String> = spec
            .roots_for(os)
            .iter()
            .map(|r| (*r).to_string())
            .collect();
        if let Some(extras) = extra_dirs.get(spec.kind.id()) {
            for e in extras {
                if let Ok(clean) = validate_remote_rel_path(e) {
                    roots.push(clean);
                }
            }
        }
        allowed_roots.insert(spec.kind.id(), roots);
    }

    let mut files_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut errored_providers: BTreeSet<String> = BTreeSet::new();
    for entry in manifest_bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((prov, raw_rel)) = text.split_once('\t') else {
            continue;
        };
        if prov == "ROOT_ERR" {
            if allowed_roots.contains_key(raw_rel) {
                errored_providers.insert(raw_rel.to_string());
            }
            continue;
        }
        let Some(roots) = allowed_roots.get(prov) else {
            continue;
        };
        let Ok(rel) = validate_remote_rel_path(raw_rel) else {
            continue;
        };
        let under_allowed = roots
            .iter()
            .any(|root| rel == *root || rel.starts_with(&format!("{root}/")));
        if !under_allowed {
            continue;
        }
        files_by_provider
            .entry(prov.to_string())
            .or_default()
            .push(rel);
    }
    for files in files_by_provider.values_mut() {
        files.sort();
        files.dedup();
    }

    Ok(RemoteProbe {
        os,
        hostname,
        user,
        home,
        machine_id,
        has_rsync,
        has_sqlite3,
        remote_scriber_bin,
        files_by_provider,
        errored_providers,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct TransferResult {
    partial: bool,
    exit_code: Option<i32>,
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

/// Transfer a validated list of relative file paths from `remote_home` on
/// `target` into `mirror_dir`. Uses `rsync -tz --files-from=- -0` when both
/// sides have `rsync`, falling back to a pure-Rust length-prefixed SSH stream.
fn transfer_files(
    target: &RemoteTarget,
    remote_home: &str,
    remote_has_rsync: bool,
    rel_paths: &[String],
    mirror_dir: &Path,
) -> Result<TransferResult> {
    if rel_paths.is_empty() {
        return Ok(TransferResult {
            partial: false,
            exit_code: Some(0),
        });
    }
    for rel in rel_paths {
        validate_remote_rel_path(rel)?;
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
            remote_home.trim_end_matches('/')
        );
        let mut child = Command::new("rsync")
            .arg("-tz")
            .arg("--files-from=-")
            .arg("-0")
            .arg("-e")
            .arg(build_rsync_ssh_rsh(target))
            .arg("--")
            .arg(&remote_spec)
            .arg(mirror_dir)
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
        let partial = transfer_files_ssh_stream(target, remote_home, rel_paths, mirror_dir)?;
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

    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg("sh -s")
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
fn transfer_sqlite_snapshots(
    target: &RemoteTarget,
    remote_home: &str,
    db_rel_paths: &[String],
    mirror_dir: &Path,
) -> Result<Vec<String>> {
    if db_rel_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut script = String::new();
    script.push_str("set +e\n");
    script.push_str(
        "PATH=\"$HOME/.local/bin:$HOME/.nix-profile/bin:/run/current-system/sw/bin:$PATH\"\n",
    );
    script.push_str(&format!("cd {} || exit 1\n", sh_single_quote(remote_home)));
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

    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg("sh -s")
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
                let dest = mirror_dir.join(&rel);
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

fn sqlite_quick_check_ok(path: &Path) -> bool {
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

fn remove_symlinks_under(dir: &Path) -> Result<()> {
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

fn managed_relative_roots(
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
                if let Ok(clean) = validate_remote_rel_path(e) {
                    roots.push((spec.kind.id().to_string(), clean));
                }
            }
        }
    }
    roots
}

fn prune_stale_mirror_files(
    mirror_dir: &Path,
    managed_roots: &[(String, String)],
    active_manifest: &HashSet<String>,
    skip_providers: &HashSet<String>,
    _os: RemoteOs,
) -> Result<()> {
    for (prov_id, rel_root) in managed_roots {
        if skip_providers.contains(prov_id) {
            continue;
        }
        let abs_root = mirror_dir.join(rel_root);
        if !abs_root.exists() {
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
                    }
                }
            }
        }
    }
    Ok(())
}

/// Build `Vec<Provider>` rooted at a local mirror directory for a remote host.
/// Also usable directly in tests and library callers with pre-mirrored roots.
pub fn build_mirror_providers(
    mirror_dir: &Path,
    os: RemoteOs,
    extra_dirs: &BTreeMap<String, Vec<String>>,
    filter_providers: &[ProviderKind],
) -> Result<Vec<Provider>> {
    let want = |k: ProviderKind| filter_providers.is_empty() || filter_providers.contains(&k);
    let mut out = Vec::new();

    let attach_extras = |provider: Provider, id: &str| -> Provider {
        let dirs: Vec<PathBuf> = extra_dirs
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|rel| validate_remote_rel_path(rel).ok())
            .map(|rel| mirror_dir.join(rel))
            .filter(|p| p.exists())
            .collect();
        provider.with_session_dirs(dirs)
    };

    if want(ProviderKind::Claude) {
        let root = mirror_dir.join(".claude/projects");
        let p = attach_extras(
            Provider::Claude(ClaudeProvider::at(SessionStore::at(root))),
            "claude",
        );
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Codex) {
        let root = mirror_dir.join(".codex");
        let p = attach_extras(Provider::Codex(CodexProvider::at(root)), "codex");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Copilot) {
        let root = mirror_dir.join(".copilot");
        let p = attach_extras(Provider::Copilot(CopilotProvider::at(root)), "copilot");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::CopilotVscode) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::CopilotVscode)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::CopilotVscode(CopilotVscodeProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "copilot-vscode");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::OpenClaw) {
        let root = mirror_dir.join(".openclaw");
        let p = attach_extras(Provider::OpenClaw(OpenClawProvider::at(root)), "openclaw");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Pi) {
        let root = mirror_dir.join(".pi/agent");
        let p = attach_extras(Provider::Pi(PiProvider::at(root)), "pi");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Omp) {
        let primary = mirror_dir.join(".omp/agent/sessions");
        let alt = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/omp/sessions"),
            _ => mirror_dir.join(".local/share/omp/sessions"),
        };
        let mut p = Provider::Omp(OmpProvider::sessions_at(primary));
        if alt.exists() {
            p = p.with_session_dirs(vec![alt]);
        }
        p = attach_extras(p, "omp");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Gemini) {
        let root = mirror_dir.join(".gemini");
        let p = attach_extras(Provider::Gemini(GeminiProvider::at(root)), "gemini");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::OpenCode) {
        let root = mirror_dir.join(".local/share/opencode");
        let p = attach_extras(Provider::OpenCode(OpenCodeProvider::at(root)), "opencode");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Cline) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Cline)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Cline(ClineProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "cline");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Roo) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Roo)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Roo(RooProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "roo");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Antigravity) {
        let cli_root = mirror_dir.join(".gemini/antigravity-cli");
        let app_root = mirror_dir.join(".gemini/antigravity");
        let mut existing = Vec::new();
        if cli_root.exists() {
            existing.push(cli_root);
        }
        if app_root.exists() {
            existing.push(app_root);
        }
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Antigravity(AntigravityProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "antigravity");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Cursor) {
        let root = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/Cursor/User"),
            _ => mirror_dir.join(".config/Cursor/User"),
        };
        let p = attach_extras(Provider::Cursor(CursorProvider::at(root)), "cursor");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Goose) {
        let root = mirror_dir.join(".local/share/goose/sessions");
        let p = attach_extras(Provider::Goose(GooseProvider::at(root)), "goose");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Zed) {
        let root = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/Zed/threads"),
            _ => mirror_dir.join(".local/share/zed/threads"),
        };
        let p = attach_extras(Provider::Zed(ZedProvider::at(root)), "zed");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Kilo) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Kilo)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Kilo(KiloProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "kilo");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Droid) {
        let root = mirror_dir.join(".factory/sessions");
        let p = attach_extras(Provider::Droid(DroidProvider::at(root)), "droid");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Kiro) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Kiro)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Kiro(KiroProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "kiro");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Vibe) {
        let root = mirror_dir.join(".vibe/logs/session");
        let p = attach_extras(Provider::Vibe(VibeProvider::at(root)), "vibe");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Crush) {
        let root = mirror_dir.join(".local/share/crush");
        let p = attach_extras(Provider::Crush(CrushProvider::at(root)), "crush");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::OpenHands) {
        let primary = mirror_dir.join(".openhands/conversations");
        let alt = mirror_dir.join(".openhands/agent-canvas/dev_conversations");
        let mut p = Provider::OpenHands(OpenHandsProvider::at(primary));
        if alt.exists() {
            p = p.with_session_dirs(vec![alt]);
        }
        p = attach_extras(p, "openhands");
        if p.enabled() {
            out.push(p);
        }
    }

    Ok(out)
}

struct MirrorLockGuard {
    file: std::fs::File,
}

impl Drop for MirrorLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_mirror_lock(mirror_dir: &Path) -> Result<MirrorLockGuard> {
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

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_21_providers_have_remote_specs() {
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
}
