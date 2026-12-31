use super::*;
use std::io::Write as _;

// Version parsing / comparison

#[test]
fn parse_version_valid() {
    assert_eq!(parse_version("0.6.1"), Some((0, 6, 1)));
    assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
    assert_eq!(parse_version("10.20.30"), Some((10, 20, 30)));
}

#[test]
fn parse_version_invalid() {
    assert_eq!(parse_version(""), None);
    assert_eq!(parse_version("1.2"), None);
    assert_eq!(parse_version("1.2.3.4"), None);
    assert_eq!(parse_version("abc"), None);
    assert_eq!(parse_version("1.2.x"), None);
}

#[test]
fn is_newer_basic() {
    assert!(is_newer("0.2.0", "0.3.0"));
    assert!(is_newer("0.2.1", "0.2.2"));
    assert!(!is_newer("0.2.1", "0.2.1"));
    assert!(!is_newer("1.0.0", "0.9.9"));
}

#[test]
fn is_newer_tolerates_v_prefix() {
    assert!(is_newer("0.2.0", "v0.3.0"));
    assert!(is_newer("v0.2.0", "0.3.0"));
    assert!(!is_newer("v0.3.0", "v0.2.0"));
}

// Install-source detection

#[test]
fn install_kind_nix() {
    let p = Path::new("/nix/store/abc123-scriber/bin/scriber");
    assert_eq!(detect_install_kind(p), InstallKind::Nix);
}

#[test]
fn install_kind_cargo() {
    let p = Path::new("/Users/alice/.cargo/bin/scriber");
    assert_eq!(detect_install_kind(p), InstallKind::Cargo);
}

#[test]
fn install_kind_homebrew_silicon() {
    let p = Path::new("/opt/homebrew/bin/scriber");
    assert_eq!(detect_install_kind(p), InstallKind::Homebrew);
}

#[test]
fn install_kind_homebrew_intel() {
    let p = Path::new("/usr/local/Cellar/scriber/0.2.0/bin/scriber");
    assert_eq!(detect_install_kind(p), InstallKind::Homebrew);
}

#[test]
fn install_kind_managed_local_bin() {
    assert_eq!(
        detect_install_kind(Path::new("/Users/alice/.local/bin/scriber")),
        InstallKind::Managed,
    );
}

#[test]
fn install_kind_managed_usr_local() {
    // /usr/local/bin is the conventional install.sh override target —
    // never auto-classified as a package-managed path.
    assert_eq!(
        detect_install_kind(Path::new("/usr/local/bin/scriber")),
        InstallKind::Managed,
    );
}

#[test]
#[cfg(target_os = "linux")]
fn install_kind_pacman_usr_bin() {
    assert_eq!(
        detect_install_kind(Path::new("/usr/bin/scriber")),
        InstallKind::Pacman,
    );
}

#[test]
#[cfg(target_os = "linux")]
fn install_kind_pacman_usr_sbin() {
    // Arch's usrmerge symlinks /usr/sbin → /usr/bin.
    assert_eq!(
        detect_install_kind(Path::new("/usr/sbin/scriber")),
        InstallKind::Pacman,
    );
}

#[test]
#[cfg(not(target_os = "linux"))]
fn install_kind_usr_bin_is_managed_off_linux() {
    // On macOS /usr/bin is system territory but pacman doesn't exist
    // there; classify as Managed so `update` doesn't print Linux hints
    // to a Darwin user.
    assert_eq!(
        detect_install_kind(Path::new("/usr/bin/scriber")),
        InstallKind::Managed,
    );
}

#[test]
fn upgrade_hint_per_kind() {
    assert!(
        upgrade_hint(InstallKind::Nix, "v1.2.3")
            .unwrap()
            .contains("nix")
    );
    let cargo = upgrade_hint(InstallKind::Cargo, "v1.2.3").unwrap();
    assert!(cargo.contains("cargo install"));
    assert!(cargo.contains("--version 1.2.3"));
    assert!(
        upgrade_hint(InstallKind::Homebrew, "v1.2.3")
            .unwrap()
            .contains("brew")
    );
    let pacman = upgrade_hint(InstallKind::Pacman, "v1.2.3").unwrap();
    assert!(pacman.contains("paru"));
    assert!(pacman.contains("scriber-bin"));
    assert_eq!(upgrade_hint(InstallKind::Managed, "v1.2.3"), None);
}

// Platform asset detection — existence, not value (varies per host).

#[test]
fn asset_name_is_valid_for_current_platform() {
    let name = detect_asset_name();
    assert!(name.is_ok(), "detect_asset_name failed: {name:?}");
    let name = name.unwrap();
    assert!(name.starts_with("scriber-"));
    assert!(name.ends_with(".tar.gz"));
}

// Checksum verification

#[test]
fn verify_checksum_matches() {
    let data = b"hello world";
    let mut h = Sha256::new();
    h.update(data);
    let hash = format!("{:x}", h.finalize());
    let sums = format!("{hash}  test.tar.gz\n");
    assert!(verify_checksum(&sums, "test.tar.gz", data).is_ok());
}

#[test]
fn verify_checksum_mismatch() {
    let sums = "0000000000000000000000000000000000000000000000000000000000000000  test.tar.gz\n";
    let err = verify_checksum(sums, "test.tar.gz", b"data").unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"));
}

#[test]
fn verify_checksum_missing_asset() {
    let sums = "abcdef1234567890  other.tar.gz\n";
    let err = verify_checksum(sums, "missing.tar.gz", b"data").unwrap_err();
    assert!(err.to_string().contains("not found"));
}

#[test]
fn verify_checksum_multi_line() {
    let a = b"file-a";
    let b = b"file-b";
    let mut ha = Sha256::new();
    ha.update(a);
    let mut hb = Sha256::new();
    hb.update(b);
    let sums = format!(
        "{ha:x}  a.tar.gz\n{hb:x}  b.tar.gz\n",
        ha = ha.finalize(),
        hb = hb.finalize(),
    );
    assert!(verify_checksum(&sums, "a.tar.gz", a).is_ok());
    assert!(verify_checksum(&sums, "b.tar.gz", b).is_ok());
}

// Tarball extraction

fn make_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, name, *data).unwrap();
    }
    let tar_bytes = builder.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar_bytes).unwrap();
    gz.finish().unwrap()
}

#[test]
fn extract_finds_scriber_binary() {
    let expected = b"fake-scriber-bytes";
    let archive = make_tarball(&[("scriber", expected)]);
    assert_eq!(extract_binary_from_tarball(&archive).unwrap(), expected);
}

#[test]
fn extract_skips_sibling_files() {
    let expected = b"the-real-scriber";
    let archive = make_tarball(&[
        ("README.md", b"docs"),
        ("scriber", expected),
        ("LICENSE", b"license"),
    ]);
    assert_eq!(extract_binary_from_tarball(&archive).unwrap(), expected);
}

#[test]
fn extract_errors_when_binary_missing() {
    let archive = make_tarball(&[("not-scriber", b"oops")]);
    let err = extract_binary_from_tarball(&archive).unwrap_err();
    assert!(err.to_string().contains("not found in release archive"));
}

// Binary replacement

#[test]
fn replace_binary_swaps_and_preserves_perms() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("scriber");
    std::fs::write(&exe, b"old").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

    replace_binary(b"new-v2", &exe).unwrap();

    assert_eq!(std::fs::read(&exe).unwrap(), b"new-v2");
    let mode = std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    assert!(!exe.with_extension("old").exists());
}

#[test]
fn replace_binary_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("scriber");
    std::fs::write(&exe, b"orig").unwrap();

    replace_binary(b"next", &exe).unwrap();

    let stragglers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with(".scriber-update-") || s.ends_with(".old")
        })
        .collect();
    assert!(stragglers.is_empty(), "leftovers: {stragglers:?}");
}

// Redirect parsing

#[test]
fn tag_from_redirect_strips_to_tag() {
    assert_eq!(
        tag_from_redirect("https://github.com/utensils/scriber/releases/tag/v0.2.0"),
        Some("v0.2.0".to_string()),
    );
}

#[test]
fn tag_from_redirect_trims_whitespace_and_trailing_slash() {
    assert_eq!(
        tag_from_redirect("  https://github.com/utensils/scriber/releases/tag/v1.2.3/\n"),
        Some("v1.2.3".to_string()),
    );
}

#[test]
fn tag_from_redirect_rejects_non_version_suffix() {
    assert_eq!(tag_from_redirect("https://example.com/not-a-release"), None,);
    // Looks like a tag but doesn't parse as three numeric components.
    assert_eq!(
        tag_from_redirect("https://github.com/u/r/releases/tag/vdev"),
        None,
    );
}
