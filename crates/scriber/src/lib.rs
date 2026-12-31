use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

pub mod api;
pub mod config;
pub mod filter;
pub mod index;
pub mod parser;
pub mod plan;
pub mod project;
pub mod providers;
pub mod remote;
pub mod stats;
pub mod store;
pub mod time_utils;
pub mod types;

/// Normalize and validate a host label (e.g. `"Halcyon.local"` -> `"halcyon"`).
///
/// Host labels are used in SQLite queries and as local mirror directory names
/// under `<scriber_dir>/remotes/<host>/`, so path separators, traversal
/// segments, whitespace, and leading `-`/`.` are rejected.
pub fn normalize_host_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("host name must not be empty");
    }
    let lower = trimmed.to_ascii_lowercase();
    let stripped = lower.strip_suffix(".local").unwrap_or(&lower);
    if stripped.is_empty() || stripped.len() > 128 {
        bail!("invalid host name {raw:?}");
    }
    if stripped.starts_with('-')
        || stripped.starts_with('.')
        || stripped.contains("..")
        || !stripped.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
    {
        bail!(
            "invalid host name {raw:?}: expected ASCII letters, digits, '-', '_', or '.' (no path separators or leading '-' / '.')"
        );
    }
    Ok(stripped.to_string())
}

/// Normalize and validate a remote host label, rejecting reserved aliases
/// (`"local"` and `"all"`). Lives in the crate root so `index` and `remote`
/// stay acyclic.
pub fn normalize_remote_host_label(raw: &str) -> anyhow::Result<String> {
    let norm = normalize_host_name(raw)?;
    if matches!(norm.as_str(), "local" | "all") {
        anyhow::bail!("remote host label cannot be {norm:?}");
    }
    Ok(norm)
}

/// Best-effort local OS hostname, cached for the process lifetime.
pub fn detect_os_hostname() -> String {
    static DETECTED: OnceLock<String> = OnceLock::new();
    DETECTED
        .get_or_init(|| {
            for args in [&["-s"][..], &[][..]] {
                if let Ok(output) = std::process::Command::new("hostname").args(args).output()
                    && output.status.success()
                {
                    let raw = String::from_utf8_lossy(&output.stdout);
                    if let Ok(norm) = normalize_host_name(raw.trim()) {
                        return norm;
                    }
                }
            }
            for var in ["HOSTNAME", "COMPUTERNAME"] {
                if let Ok(val) = std::env::var(var)
                    && let Ok(norm) = normalize_host_name(&val)
                {
                    return norm;
                }
            }
            "local".to_string()
        })
        .clone()
}

static CLI_LOCAL_HOST_OVERRIDE: OnceLock<Option<String>> = OnceLock::new();

/// Record the validated `local_host` from a `--remotes-config` file loaded by
/// the CLI so `local_host_name()` honors it while keeping `index` → crate root
/// → `remote` strictly acyclic.
pub(crate) fn set_cli_local_host_override(local_host: Option<String>) {
    let _ = CLI_LOCAL_HOST_OVERRIDE.set(local_host);
}

/// Read only the optional `local_host` field from `remotes.json` without
/// depending on `crate::remote`. Rejects unknown top-level keys and reserved
/// `"all"` (full per-remote validation runs when `remote::remotes_config()`
/// loads the file).
fn configured_local_host_from_remotes_file() -> Option<String> {
    if let Some(cli_override) = CLI_LOCAL_HOST_OVERRIDE.get() {
        return cli_override
            .as_deref()
            .and_then(|raw| normalize_host_name(raw).ok())
            .filter(|h| h != "all");
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RemotesHeaderOnly {
        #[serde(default)]
        local_host: Option<String>,
        #[serde(default)]
        remotes: Option<serde_json::Value>,
    }
    let path = std::env::var_os("SCRIBER_REMOTES_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| scriber_dir().ok().map(|d| d.join("remotes.json")))?;
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: RemotesHeaderOnly = serde_json::from_str(&text).ok()?;
    let _ = parsed.remotes;
    let raw = parsed.local_host?;
    let norm = normalize_host_name(&raw).ok()?;
    (norm != "all").then_some(norm)
}

/// Resolve the display label for the local machine.
///
/// Priority: `SCRIBER_HOST` env var -> `remotes.json` `local_host` -> OS hostname.
/// Note that local rows in SQLite store the empty sentinel `host = ''` so
/// changing this display label never triggers re-parsing or splits history.
pub fn local_host_name() -> String {
    if let Some(val) = std::env::var_os("SCRIBER_HOST")
        && let Some(s) = val.to_str()
        && let Ok(norm) = normalize_host_name(s)
    {
        return norm;
    }
    if let Some(host) = configured_local_host_from_remotes_file() {
        return host;
    }
    detect_os_hostname()
}

/// Best-effort stable hardware/OS machine identifier for the local host,
/// used to prevent accidentally syncing localhost as a remote host.
pub fn local_machine_id() -> Option<String> {
    static MACHINE_ID: OnceLock<Option<String>> = OnceLock::new();
    MACHINE_ID
        .get_or_init(|| {
            for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
                if let Ok(text) = std::fs::read_to_string(path) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_ascii_lowercase());
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                if let Ok(output) = std::process::Command::new("ioreg")
                    .args(["-rd1", "-c", "IOPlatformExpertDevice"])
                    .output()
                    && output.status.success()
                {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    for line in stdout.lines() {
                        if let Some(pos) = line.find("IOPlatformUUID") {
                            let tail = &line[pos..];
                            if let Some((_, rhs)) = tail.split_once('=') {
                                let cleaned = rhs.trim().trim_matches('"').trim();
                                if !cleaned.is_empty() {
                                    return Some(cleaned.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                }
            }
            None
        })
        .clone()
}

/// Returns the scriber state directory, creating it if missing.
///
/// Defaults to `~/.scriber`. Override with `SCRIBER_DIR` (or the legacy
/// `CLAUDEX_DIR` fallback) — useful for sandboxed CI, read-only `$HOME`, or
/// parallel databases during development.
///
/// If neither override is set, `~/.scriber` does not exist yet, and a legacy
/// `~/.claudex` directory exists, `scriber_dir` atomically renames
/// `~/.claudex` → `~/.scriber` and leaves a `~/.claudex -> .scriber` symlink
/// so retained session history and `config.json` migrate with zero data loss.
pub fn scriber_dir() -> Result<PathBuf> {
    let dir = if let Some(val) = std::env::var_os("SCRIBER_DIR")
        && !val.is_empty()
    {
        PathBuf::from(val)
    } else if let Some(val) = std::env::var_os("CLAUDEX_DIR")
        && !val.is_empty()
    {
        PathBuf::from(val)
    } else {
        let home = dirs::home_dir().context("could not find home directory")?;
        migrate_legacy_state_dir(&home)
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

fn migrate_legacy_state_dir(home: &std::path::Path) -> PathBuf {
    let target = home.join(".scriber");
    if target.exists() {
        return target;
    }
    let legacy = home.join(".claudex");
    let Ok(meta) = std::fs::symlink_metadata(&legacy) else {
        return target;
    };
    if meta.file_type().is_symlink() {
        // Skip dangling post-migration `.claudex -> .scriber` links, but preserve
        // user-managed symlinks (e.g. dotfiles/external volume) by pointing
        // `~/.scriber` at the same destination.
        if let Ok(dest) = std::fs::read_link(&legacy)
            && dest != std::path::Path::new(".scriber")
            && legacy.is_dir()
        {
            #[cfg(unix)]
            {
                if std::os::unix::fs::symlink(&dest, &target).is_ok() {
                    return target;
                }
            }
            return legacy;
        }
        return target;
    }
    if !meta.is_dir() {
        return target;
    }
    match std::fs::rename(&legacy, &target) {
        Ok(()) => {
            #[cfg(unix)]
            {
                let _ = std::os::unix::fs::symlink(".scriber", &legacy);
            }
            target
        }
        Err(_) => {
            // Another concurrent scriber process may have completed the rename.
            if target.exists() { target } else { legacy }
        }
    }
}

// Env-var override tests live in tests/cli_tests.rs — they spawn a subprocess
// with `SCRIBER_DIR` set, which avoids racing with other lib-level tests that
// call `scriber_dir()` in the same process.
