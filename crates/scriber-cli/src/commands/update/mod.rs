//! Self-update command.
//!
//! Downloads the latest scriber release from GitHub, verifies its SHA-256
//! checksum against `SHA256SUMS`, and atomically swaps the running binary —
//! but only when the binary was installed somewhere we can write. If it came
//! from Nix, cargo, or Homebrew, we print the correct upgrade recipe for that
//! channel instead of clobbering a store path.
//!
//! The tag of the latest release is resolved by following the redirect on
//! `/releases/latest` with `curl -sLI`, so we never hit `api.github.com` and
//! therefore never trip its unauthenticated rate limit — same trick
//! `install.sh` uses.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

const GITHUB_REPO: &str = "utensils/scriber";

// ── Version comparison ──────────────────────────────────────────────────────

/// Parse `0.6.1` or `v0.6.1` into `(major, minor, patch)`.
fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let v = v.strip_prefix('v').unwrap_or(v);
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

/// True iff `remote` parses as strictly newer than `current`.
fn is_newer(current: &str, remote: &str) -> bool {
    match (parse_version(current), parse_version(remote)) {
        (Some(c), Some(r)) => r > c,
        _ => false,
    }
}

// ── Install-source detection ────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum InstallKind {
    /// `/nix/store/...` — immutable, user upgrades via their flake.
    Nix,
    /// `~/.cargo/bin/scriber` — installed with `cargo install`.
    Cargo,
    /// `/opt/homebrew/...` or `/usr/local/Cellar/...`.
    Homebrew,
    /// `/usr/bin/scriber` on Linux — installed by a system package manager
    /// (Arch's `pacman`, e.g. via the AUR `scriber-bin` / `scriber` /
    /// `scriber-git` packages). Self-update must not touch this path:
    /// without sudo it would fail with EACCES; with sudo it would silently
    /// overwrite a pacman-owned file outside the package database.
    Pacman,
    /// Anything else — assumed to be installed by `install.sh` (or copied by
    /// hand) and therefore safe to replace in place.
    Managed,
}

impl InstallKind {
    fn label(self) -> &'static str {
        match self {
            Self::Nix => "Nix",
            Self::Cargo => "cargo",
            Self::Homebrew => "Homebrew",
            Self::Pacman => "pacman (AUR)",
            Self::Managed => "install.sh",
        }
    }
}

pub fn detect_install_kind(exe_path: &Path) -> InstallKind {
    let p = exe_path.to_string_lossy();
    if p.contains("/nix/store/") {
        InstallKind::Nix
    } else if p.contains("/Cellar/") || p.contains("/homebrew/") {
        InstallKind::Homebrew
    } else if p.contains("/.cargo/bin/") || p.contains("/cargo/bin/") {
        InstallKind::Cargo
    } else if cfg!(target_os = "linux")
        && (p.starts_with("/usr/bin/") || p.starts_with("/usr/sbin/"))
    {
        // Arch's usrmerge symlinks /usr/sbin → /usr/bin, so `which scriber`
        // on an AUR install can resolve to either path. /usr/local/bin is
        // intentionally excluded — that's the conventional install.sh
        // override target and unowned by any package manager.
        InstallKind::Pacman
    } else {
        InstallKind::Managed
    }
}

/// Recommended upgrade command for each non-self-updatable install source.
/// Returns `None` for [`InstallKind::Managed`] — that path proceeds to
/// download-and-swap.
fn upgrade_hint(kind: InstallKind, target_tag: &str) -> Option<String> {
    match kind {
        InstallKind::Nix => Some(
            "  nix profile upgrade scriber\n  \
             or, if scriber is a flake input:\n    \
             nix flake update scriber"
                .to_string(),
        ),
        InstallKind::Cargo => Some(format!(
            "  cargo install scriber-cli --version {} --force",
            target_tag.trim_start_matches('v')
        )),
        InstallKind::Homebrew => Some("  brew upgrade scriber".to_string()),
        InstallKind::Pacman => Some(
            "  paru -Syu scriber-bin   # or scriber / scriber-git, depending on which AUR package you installed\n  \
             or with any other AUR helper / vanilla pacman:\n    \
             yay -Syu scriber-bin\n    \
             sudo pacman -Syu       # if upstream syncs the package"
                .to_string(),
        ),
        InstallKind::Managed => None,
    }
}

// ── Platform asset detection ────────────────────────────────────────────────

/// The release asset name for the current target triple. Kept in sync with
/// `install.sh` and `release.yml`.
fn detect_asset_name() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("scriber-aarch64-apple-darwin.tar.gz"),
        ("macos", "x86_64") => Ok("scriber-x86_64-apple-darwin.tar.gz"),
        ("linux", "x86_64") => Ok("scriber-x86_64-unknown-linux-gnu.tar.gz"),
        ("linux", "aarch64") => Ok("scriber-aarch64-unknown-linux-gnu.tar.gz"),
        (os, arch) => bail!("unsupported platform for self-update: {os}/{arch}"),
    }
}

// ── SHA-256 verification ────────────────────────────────────────────────────

/// Parse a `SHA256SUMS` file (`{hash}  {filename}` per line) and compare
/// against the SHA-256 of `data`. Accepts single or multiple spaces and
/// case-insensitive hex digests.
fn verify_checksum(sums: &str, asset: &str, data: &[u8]) -> Result<()> {
    let expected = sums
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?;
            let name = name.strip_prefix('*').unwrap_or(name);
            (name == asset).then(|| hash.to_ascii_lowercase())
        })
        .with_context(|| format!("asset {asset} not found in SHA256SUMS"))?;

    let mut hasher = Sha256::new();
    hasher.update(data);
    let actual = format!("{:x}", hasher.finalize());

    if actual != expected {
        bail!(
            "SHA-256 checksum mismatch for {asset}\n  expected: {expected}\n  actual:   {actual}"
        );
    }
    Ok(())
}

// ── Tarball extraction ──────────────────────────────────────────────────────

/// Pull the `scriber` binary out of a `.tar.gz` archive regardless of its
/// position in the archive.
fn extract_binary_from_tarball(data: &[u8]) -> Result<Vec<u8>> {
    let decoder = flate2::read::GzDecoder::new(data);
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        if path.file_name().map(|n| n == "scriber").unwrap_or(false) {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    bail!("'scriber' binary not found in release archive")
}

// ── Binary self-replacement ─────────────────────────────────────────────────

/// Atomically replace (or create) the binary at `exe_path` with `new_binary`.
/// Writes to a PID-qualified temp file in the same directory, sets mode 0755,
/// clears any macOS quarantine attribute, and atomically renames over `exe_path`.
fn replace_binary(new_binary: &[u8], exe_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let exe_dir = exe_path
        .parent()
        .context("cannot determine binary directory")?;
    let pid = std::process::id();
    let tmp_path = exe_dir.join(format!(".scriber-update-{pid}"));

    std::fs::write(&tmp_path, new_binary).context("failed to write new binary to temp file")?;
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))
        .context("failed to set permissions on new binary")?;

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(&tmp_path)
            .output();
    }

    if let Err(e) = std::fs::rename(&tmp_path, exe_path) {
        let _ = std::fs::remove_file(&tmp_path);
        bail!("failed to install new binary: {e}");
    }

    Ok(())
}

/// Atomically replace `legacy_path` (e.g. `~/.local/bin/claudex`) with a
/// relative symlink pointing to `scriber`.
#[cfg(unix)]
fn link_legacy_claudex(legacy_path: &Path) -> Result<()> {
    let dir = legacy_path
        .parent()
        .context("cannot determine legacy binary directory")?;
    let tmp_link = dir.join(format!(".claudex-link-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_link);
    std::os::unix::fs::symlink("scriber", &tmp_link)
        .context("failed to create temporary claudex -> scriber symlink")?;
    if let Err(e) = std::fs::rename(&tmp_link, legacy_path) {
        let _ = std::fs::remove_file(&tmp_link);
        bail!(
            "failed to replace {} with symlink: {e}",
            legacy_path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn link_legacy_claudex(_legacy_path: &Path) -> Result<()> {
    Ok(())
}

/// If this binary was invoked as `claudex` from a standalone managed binary
/// (for example right after an older `claudex update` downloaded our
/// compatibility `claudex-<target>.tar.gz` tarball), seamlessly install the
/// sibling `scriber` binary and replace `claudex` with a `claudex -> scriber`
/// symlink so `scriber` is immediately available on `PATH`.
///
/// Returns the installed `scriber` path when a migration occurred so
/// subsequent `update::run` calls on Linux do not hit `/proc/self/exe (deleted)`.
pub fn maybe_migrate_legacy_invocation() -> Option<std::path::PathBuf> {
    let invoked_name = std::env::args_os()
        .next()
        .and_then(|a| Path::new(&a).file_name().map(|n| n.to_os_string()));
    if invoked_name.as_deref() != Some(std::ffi::OsStr::new("claudex")) {
        return None;
    }
    let Ok(exe_path) = std::env::current_exe() else {
        return None;
    };
    migrate_legacy_binary_at(&exe_path).ok().flatten()
}

/// Core implementation of [`maybe_migrate_legacy_invocation`], factored out so
/// tests can exercise it on temporary directories without mutating the test
/// runner binary.
pub fn migrate_legacy_binary_at(exe_path: &Path) -> Result<Option<std::path::PathBuf>> {
    if exe_path.file_name() != Some(std::ffi::OsStr::new("claudex")) {
        return Ok(None);
    }
    let Ok(meta) = std::fs::symlink_metadata(exe_path) else {
        return Ok(None);
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    if detect_install_kind(exe_path) != InstallKind::Managed {
        return Ok(None);
    }
    let Some(exe_dir) = exe_path.parent() else {
        return Ok(None);
    };
    let target = exe_dir.join("scriber");
    // Always materialize `scriber` if absent, if `scriber` is a symlink (e.g.
    // a manual `scriber -> claudex` symlink that would otherwise form an ELOOP
    // cycle), or if it already points back to `exe_path`.
    let target_needs_write = match std::fs::symlink_metadata(&target) {
        Err(_) => true,
        Ok(tmeta) if tmeta.file_type().is_symlink() => true,
        Ok(_) => target
            .canonicalize()
            .ok()
            .zip(exe_path.canonicalize().ok())
            .is_some_and(|(a, b)| a == b),
    };
    if target_needs_write {
        let bytes = std::fs::read(exe_path)?;
        replace_binary(&bytes, &target)?;
    }
    link_legacy_claudex(exe_path)?;
    eprintln!(
        "claudex has been renamed to scriber; installed {} and linked claudex -> scriber.",
        target.display()
    );
    Ok(Some(target))
}

// ── Network (via curl) ──────────────────────────────────────────────────────

fn ensure_curl() -> Result<()> {
    let ok = Command::new("curl")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("`curl` is required for `scriber update` but was not found in PATH");
    }
    Ok(())
}

/// Extract the tag segment (`vX.Y.Z`) from the final URL that `/releases/latest`
/// redirects to: `https://github.com/<owner>/<repo>/releases/tag/vX.Y.Z`.
fn tag_from_redirect(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let tag = trimmed.rsplit('/').next()?;
    if tag.starts_with('v') && parse_version(tag).is_some() {
        Some(tag.to_string())
    } else {
        None
    }
}

/// HEAD `/releases/latest`, follow redirects, read the final URL. No API call.
fn fetch_latest_tag() -> Result<String> {
    let url = format!("https://github.com/{GITHUB_REPO}/releases/latest");
    let out = Command::new("curl")
        .args(["-sLI", "-o", "/dev/null", "-w", "%{url_effective}", &url])
        .output()
        .context("failed to invoke curl")?;
    if !out.status.success() {
        bail!(
            "curl failed while resolving latest release (exit {:?})",
            out.status.code()
        );
    }
    let final_url = String::from_utf8_lossy(&out.stdout);
    tag_from_redirect(&final_url)
        .ok_or_else(|| anyhow!("unexpected redirect target: {}", final_url.trim()))
}

fn fetch_url(url: &str) -> Result<Vec<u8>> {
    let out = Command::new("curl")
        .args(["-fsSL", url])
        .output()
        .context("failed to invoke curl")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("curl failed to fetch {url}:\n  {}", stderr.trim());
    }
    Ok(out.stdout)
}

// ── Main command ────────────────────────────────────────────────────────────

pub fn run(
    check: bool,
    force: bool,
    version: Option<String>,
    json: bool,
    migrated_exe: Option<std::path::PathBuf>,
) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    if !json {
        eprintln!("Current version: {current}");
    }

    ensure_curl()?;

    let target_tag = match version.as_deref() {
        Some(v) => {
            if v.starts_with('v') {
                v.to_string()
            } else {
                format!("v{v}")
            }
        }
        None => {
            if !json {
                eprintln!("Checking for updates...");
            }
            fetch_latest_tag()?
        }
    };
    let remote = target_tag.strip_prefix('v').unwrap_or(&target_tag);

    // --check: report and exit without touching disk.
    if check {
        let exe_path = migrated_exe
            .as_deref()
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_exe().ok())
            .and_then(|p| p.canonicalize().ok().or(Some(p)));
        let kind = exe_path
            .as_deref()
            .map(detect_install_kind)
            .unwrap_or(InstallKind::Managed);
        let update_available = is_newer(current, remote);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current_version": current,
                    "latest_version": remote,
                    "latest_tag": target_tag,
                    "update_available": update_available,
                    "install_kind": kind.label(),
                    "upgrade_hint": upgrade_hint(kind, &target_tag),
                }))?
            );
            return Ok(());
        }
        if update_available {
            eprintln!("→ New version available: {remote} (current: {current})");
        } else if remote == current {
            eprintln!("✓ Up to date ({current})");
        } else {
            eprintln!("→ Version {remote} is available (current: {current})");
        }
        return Ok(());
    }

    // Short-circuit: already on the requested version, no --force.
    if !force && remote == current && version.is_none() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current_version": current,
                    "latest_version": remote,
                    "updated": false,
                    "status": "up_to_date",
                }))?
            );
        } else {
            eprintln!("✓ Already up to date ({current})");
        }
        return Ok(());
    }

    let action = if is_newer(current, remote) {
        "Updating"
    } else if remote == current {
        "Reinstalling"
    } else {
        "Downgrading"
    };

    // From here on we write to disk — validate the install location.
    let exe_path = match migrated_exe {
        Some(p) => p.canonicalize().unwrap_or(p),
        None => std::env::current_exe()?.canonicalize()?,
    };
    let kind = detect_install_kind(&exe_path);
    if let Some(hint) = upgrade_hint(kind, &target_tag) {
        eprintln!(
            "scriber was installed via {} at {}.",
            kind.label(),
            exe_path.display()
        );
        eprintln!("In-place self-update isn't supported for this install source.");
        eprintln!("To upgrade to {target_tag}, run:");
        eprintln!("{hint}");
        std::process::exit(1);
    }

    if let Some(exe_dir) = exe_path.parent() {
        let probe = exe_dir.join(format!(".scriber-update-test-{}", std::process::id()));
        match std::fs::write(&probe, b"") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
            }
            Err(_) => bail!(
                "no write permission to {}. Re-run with sudo or reinstall with \
                 SCRIBER_INSTALL_DIR pointing at a user-writable directory.",
                exe_dir.display()
            ),
        }
    }

    eprintln!("{action}: {current} → {remote}");

    let asset_name = detect_asset_name()?;
    let asset_url =
        format!("https://github.com/{GITHUB_REPO}/releases/download/{target_tag}/{asset_name}");
    let sums_url =
        format!("https://github.com/{GITHUB_REPO}/releases/download/{target_tag}/SHA256SUMS");

    let archive = fetch_url(&asset_url)?;
    let sums =
        String::from_utf8(fetch_url(&sums_url)?).context("SHA256SUMS contained non-UTF-8 data")?;

    verify_checksum(&sums, asset_name, &archive)?;
    eprintln!("Checksum verified (SHA-256).");

    let binary = extract_binary_from_tarball(&archive)?;
    let (install_path, legacy_path) = if exe_path.file_name()
        == Some(std::ffi::OsStr::new("claudex"))
        && let Some(dir) = exe_path.parent()
    {
        (dir.join("scriber"), Some(exe_path.clone()))
    } else {
        (exe_path.clone(), None)
    };
    replace_binary(&binary, &install_path)?;
    if let Some(legacy) = legacy_path {
        link_legacy_claudex(&legacy)?;
        eprintln!(
            "✓ {action} complete: migrated claudex → scriber {remote} ({})",
            install_path.display()
        );
    } else {
        eprintln!(
            "✓ {action} complete: scriber {remote} ({})",
            install_path.display()
        );
    }
    Ok(())
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
