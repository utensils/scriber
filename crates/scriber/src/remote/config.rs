use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::specs::{
    RemoteOs, derive_host_label_from_ssh_target, normalize_remote_host_label,
    validate_remote_binary_path, validate_remote_extra_dir, validate_remote_home_path,
    validate_remote_username, validate_ssh_options, validate_ssh_target,
};
use crate::filter::ProviderKind;
use crate::index::MergeReport;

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
    /// Extra remote transcript directories (`$HOME`-relative, `~/...`, or
    /// absolute `/...`), keyed by provider id (e.g. `{"omp": [".omp/agent/sessions-factory"]}`).
    #[serde(default)]
    pub extra_dirs: BTreeMap<String, Vec<String>>,
    /// Optional remote service user to run probe/rsync/sqlite commands as via
    /// non-interactive `sudo -n -u <user> -H` (e.g. `"omp-factory"`).
    #[serde(default)]
    pub sudo_user: Option<String>,
    /// Optional explicit absolute remote `$HOME` override (e.g. `"/var/lib/omp-factory"`).
    #[serde(default)]
    pub remote_home: Option<String>,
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
            sudo_user: None,
            remote_home: None,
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
static CLI_REMOTES_PATH: OnceLock<PathBuf> = OnceLock::new();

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
            if let Some(ref user) = entry.sudo_user {
                entry.sudo_user = Some(validate_remote_username(user)?);
            }
            if let Some(ref home) = entry.remote_home {
                entry.remote_home = Some(validate_remote_home_path(home)?);
            }
            for (prov_id, dirs) in &mut entry.extra_dirs {
                if !ProviderKind::ALL.iter().any(|k| k.id() == prov_id) {
                    bail!("unknown provider {prov_id:?} in remotes.{name}.extra_dirs");
                }
                for dir in dirs.iter_mut() {
                    *dir = validate_remote_extra_dir(dir)?;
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
            sudo_user: None,
            remote_home: None,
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
    if let Some(p) = path {
        let _ = CLI_REMOTES_PATH.set(p.to_path_buf());
    }
    let cfg = load_selected_remotes(path)?;
    crate::set_cli_local_host_override(cfg.local_host.clone());
    CLI_REMOTES_CONFIG
        .set(cfg)
        .map_err(|_| anyhow::anyhow!("CLI remotes configuration already initialized"))
}

/// Resolve the active `remotes.json` path (honoring `--remotes-config`,
/// `SCRIBER_REMOTES_CONFIG`, or `<scriber_dir>/remotes.json`).
pub fn remotes_config_path() -> Result<PathBuf> {
    if let Some(path) = CLI_REMOTES_PATH.get() {
        return Ok(path.clone());
    }
    if let Some(path) = std::env::var_os("SCRIBER_REMOTES_CONFIG")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    Ok(crate::scriber_dir()?.join("remotes.json"))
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
    /// Extra remote directories (`$HOME`-relative, `~/...`, or absolute `/...`),
    /// keyed by provider id.
    pub extra_dirs: BTreeMap<String, Vec<String>>,
    /// Optional remote user for non-interactive `sudo -n -u <user> -H`.
    pub sudo_user: Option<String>,
    /// Optional explicit absolute remote `$HOME` override.
    pub remote_home: Option<String>,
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
            sudo_user: None,
            remote_home: None,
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
            sudo_user: cfg.sudo_user.clone(),
            remote_home: cfg.remote_home.clone(),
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
