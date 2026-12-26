// src-tauri/src/bin/sign_release.rs
// Cryptographic Ed25519 release-signing CLI for p2pstud GitHub Releases (AUDIT-22).
//
// Signature payload format (must stay in lockstep with `backup_cmds::verify_release_signature`):
//   p2pstud-release-v1:{asset_name}:{blake3_hex}
//
// Each signed asset `<path>` produces a sibling `<path>.sig` containing the 128-char
// lowercase hex-encoded 64-byte Ed25519 signature.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use iroh::{PublicKey, SecretKey, Signature};

const SIGNING_DOMAIN: &str = "p2pstud-release-v1";
const ENV_SECRET_KEY: &str = "P2PSTUD_RELEASE_SIGNING_KEY";
const ENV_PUBLIC_KEY: &str = "P2PSTUD_RELEASE_SIGNING_PUBKEY";
const MAX_SIG_FILE_BYTES: u64 = 1024;
const MAX_ASSET_NAME_LEN: usize = 128;

#[derive(Parser, Debug)]
#[command(
    name = "sign-release",
    about = "Generate Ed25519 release-signing keys and sign/verify p2pstud release assets"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Generate a fresh Ed25519 release-signing keypair for GitHub Actions Secrets/Variables.
    Keygen,
    /// Sign one or more release asset files using P2PSTUD_RELEASE_SIGNING_KEY from the environment.
    Sign {
        /// Paths to release asset files to sign (writes `<file>.sig` beside each asset).
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Verify one or more release asset files against their `<file>.sig` files.
    Verify {
        /// Pinned Ed25519 public key (defaults to P2PSTUD_RELEASE_SIGNING_PUBKEY env var).
        #[arg(long)]
        pubkey: Option<String>,
        /// Paths to release asset files to verify.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, mutable reference within `buf`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// RAII wrapper that scrubs sensitive UTF-8 string bytes on drop (even on early error return).
struct ZeroizingString(String);

impl ZeroizingString {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        // SAFETY: Setting every byte to 0x00 leaves valid UTF-8 before `String`'s destructor frees it.
        unsafe { zeroize_bytes(self.0.as_bytes_mut()) };
    }
}

fn parse_secret_key_hex(raw: &str) -> Result<SecretKey> {
    let mut bytes = hex::decode(raw.trim()).context("secret key must be valid hex")?;
    if bytes.len() != 32 {
        zeroize_bytes(&mut bytes);
        bail!(
            "secret key must be 32 bytes (64 hex chars), got {} bytes",
            bytes.len()
        );
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    zeroize_bytes(&mut bytes);
    let key = SecretKey::from_bytes(&arr);
    zeroize_bytes(&mut arr);
    Ok(key)
}

fn ensure_regular_non_symlink(path: &Path, label: &str) -> Result<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {label} '{}'", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("{label} '{}' must not be a symlink", path.display());
    }
    if !meta.file_type().is_file() {
        bail!("{label} '{}' is not a regular file", path.display());
    }
    Ok(meta)
}

fn hash_file_blake3(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("opening release asset '{}'", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading release asset '{}'", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Strictly validate asset basename in lockstep with `backup_cmds::sanitize_update_asset_name`.
fn asset_file_name(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("asset path '{}' has no valid UTF-8 filename", path.display()))?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > MAX_ASSET_NAME_LEN
        || name.ends_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!(
            "asset filename '{name}' violates release allowlist ([A-Za-z0-9._-], <= {MAX_ASSET_NAME_LEN} chars, no trailing dot)"
        );
    }
    if name.ends_with(".sig") {
        bail!("refusing to sign/verify signature file '{name}' as a release asset");
    }
    Ok(name.to_string())
}

fn signing_payload(asset_name: &str, blake3_hex: &str) -> String {
    format!("{SIGNING_DOMAIN}:{asset_name}:{blake3_hex}")
}

fn sig_path_for(asset_path: &Path) -> PathBuf {
    let mut os = asset_path.as_os_str().to_os_string();
    os.push(".sig");
    PathBuf::from(os)
}

fn sign_file(asset_path: &Path, secret_key: &SecretKey) -> Result<PathBuf> {
    ensure_regular_non_symlink(asset_path, "release asset")?;
    let name = asset_file_name(asset_path)?;
    let blake3_hex = hash_file_blake3(asset_path)?;
    let payload = signing_payload(&name, &blake3_hex);
    let sig = secret_key.sign(payload.as_bytes());
    let sig_hex = hex::encode(sig.to_bytes());
    let sig_path = sig_path_for(asset_path);

    if let Ok(existing) = std::fs::symlink_metadata(&sig_path) {
        if existing.file_type().is_symlink() {
            bail!(
                "refusing to overwrite symlink at signature path '{}'",
                sig_path.display()
            );
        }
    }

    let parent = sig_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".sign_release.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| format!("creating temp signature file in '{}'", parent.display()))?;
    tmp.write_all(format!("{sig_hex}\n").as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .with_context(|| format!("writing temp signature file for '{}'", sig_path.display()))?;
    tmp.persist(&sig_path)
        .map_err(|e| e.error)
        .with_context(|| format!("persisting signature file '{}'", sig_path.display()))?;
    Ok(sig_path)
}

fn verify_file(asset_path: &Path, pubkey: &PublicKey) -> Result<()> {
    ensure_regular_non_symlink(asset_path, "release asset")?;
    let name = asset_file_name(asset_path)?;
    let sig_path = sig_path_for(asset_path);
    let sig_meta = ensure_regular_non_symlink(&sig_path, "signature file")?;
    if sig_meta.len() > MAX_SIG_FILE_BYTES {
        bail!(
            "signature file '{}' exceeds maximum allowed size ({MAX_SIG_FILE_BYTES} bytes)",
            sig_path.display()
        );
    }

    let mut sig_buf = Vec::new();
    let sig_file = File::open(&sig_path)
        .with_context(|| format!("opening signature file '{}'", sig_path.display()))?;
    sig_file
        .take(MAX_SIG_FILE_BYTES + 1)
        .read_to_end(&mut sig_buf)
        .with_context(|| format!("reading signature file '{}'", sig_path.display()))?;
    if sig_buf.len() as u64 > MAX_SIG_FILE_BYTES {
        bail!(
            "signature file '{}' exceeds maximum allowed size ({MAX_SIG_FILE_BYTES} bytes)",
            sig_path.display()
        );
    }
    let sig_text = String::from_utf8(sig_buf)
        .with_context(|| format!("signature file '{}' is not valid UTF-8", sig_path.display()))?;
    let sig_bytes = hex::decode(sig_text.trim())
        .with_context(|| format!("signature in '{}' is not valid hex", sig_path.display()))?;
    if sig_bytes.len() != 64 {
        bail!(
            "signature in '{}' must be 64 bytes (128 hex chars), got {} bytes",
            sig_path.display(),
            sig_bytes.len()
        );
    }
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&sig_bytes);
    let sig = Signature::from_bytes(&arr);
    let blake3_hex = hash_file_blake3(asset_path)?;
    let payload = signing_payload(&name, &blake3_hex);
    pubkey.verify(payload.as_bytes(), &sig).with_context(|| {
        format!(
            "Ed25519 signature verification failed for '{}'",
            asset_path.display()
        )
    })?;
    Ok(())
}

fn validate_secret_matches_expected_pubkey(
    secret_key: &SecretKey,
    expected_pub: Option<&str>,
) -> Result<()> {
    if let Some(expected) = expected_pub.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed_expected: PublicKey = expected
            .parse()
            .with_context(|| format!("invalid {ENV_PUBLIC_KEY} value"))?;
        let derived_pubkey = secret_key.public();
        if parsed_expected != derived_pubkey {
            bail!(
                "{ENV_SECRET_KEY} does not match {ENV_PUBLIC_KEY} (derived {derived_pubkey}, expected {parsed_expected})"
            );
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Keygen => {
            let secret_key = SecretKey::generate();
            let mut raw = secret_key.to_bytes();
            let secret_hex = ZeroizingString(hex::encode(raw));
            zeroize_bytes(&mut raw);
            let pubkey_str = secret_key.public().to_string();

            println!("# Add to GitHub -> Settings -> Secrets and variables -> Actions:");
            println!("#   Repository Secret:   {ENV_SECRET_KEY}");
            println!("#   Repository Variable: {ENV_PUBLIC_KEY}");
            println!();
            println!("{ENV_SECRET_KEY}={}", secret_hex.as_str());
            println!("{ENV_PUBLIC_KEY}={pubkey_str}");
            Ok(())
        }
        Command::Sign { files } => {
            let secret_raw = ZeroizingString(
                std::env::var(ENV_SECRET_KEY)
                    .with_context(|| format!("{ENV_SECRET_KEY} environment variable is not set"))?,
            );
            let secret_key = parse_secret_key_hex(secret_raw.as_str())?;
            let expected_pub = std::env::var(ENV_PUBLIC_KEY).ok();
            validate_secret_matches_expected_pubkey(&secret_key, expected_pub.as_deref())?;

            for file in &files {
                let sig_path = sign_file(file, &secret_key)?;
                println!("Signed {} -> {}", file.display(), sig_path.display());
            }
            Ok(())
        }
        Command::Verify { pubkey, files } => {
            let pubkey_str = match pubkey {
                Some(p) if !p.trim().is_empty() => p,
                _ => std::env::var(ENV_PUBLIC_KEY).with_context(|| {
                    format!("pass --pubkey or set {ENV_PUBLIC_KEY} in the environment")
                })?,
            };
            let parsed_pubkey: PublicKey = pubkey_str
                .trim()
                .parse()
                .context("invalid Ed25519 release-signing public key")?;

            for file in &files {
                verify_file(file, &parsed_pubkey)?;
                println!("Verified {}", file.display());
            }
            Ok(())
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    run(cli)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_roundtrip_and_exact_payload_vector() {
        let dir = tempfile::tempdir().unwrap();
        let asset = dir.path().join("p2pstud_0.3.0_x64-setup.exe");
        let payload_bytes = b"fake installer payload bytes";
        std::fs::write(&asset, payload_bytes).unwrap();

        let key = SecretKey::generate();
        let pubkey = key.public();

        let sig_path = sign_file(&asset, &key).unwrap();
        assert_eq!(
            sig_path.file_name().unwrap().to_str().unwrap(),
            "p2pstud_0.3.0_x64-setup.exe.sig"
        );
        verify_file(&asset, &pubkey).unwrap();

        // Explicit vector check matching backup_cmds::verify_release_signature
        let expected_b3 = blake3::hash(payload_bytes).to_hex().to_string();
        let expected_msg = format!("p2pstud-release-v1:p2pstud_0.3.0_x64-setup.exe:{expected_b3}");
        let sig_hex = std::fs::read_to_string(&sig_path).unwrap();
        let sig_bytes = hex::decode(sig_hex.trim()).unwrap();
        let mut arr = [0u8; 64];
        arr.copy_from_slice(&sig_bytes);
        pubkey
            .verify(expected_msg.as_bytes(), &Signature::from_bytes(&arr))
            .unwrap();
    }

    #[test]
    fn verify_rejects_tampered_asset() {
        let dir = tempfile::tempdir().unwrap();
        let asset = dir.path().join("p2pstud_0.3.0_amd64.AppImage");
        std::fs::write(&asset, b"original bytes").unwrap();

        let key = SecretKey::generate();
        sign_file(&asset, &key).unwrap();

        std::fs::write(&asset, b"tampered bytes").unwrap();
        assert!(verify_file(&asset, &key.public()).is_err());
    }

    #[test]
    fn verify_rejects_renamed_asset() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("p2pstud_0.3.0_x64-setup.exe");
        let renamed = dir.path().join("p2pstud_0.3.1_x64-setup.exe");
        std::fs::write(&orig, b"installer bytes").unwrap();

        let key = SecretKey::generate();
        let orig_sig = sign_file(&orig, &key).unwrap();

        std::fs::rename(&orig, &renamed).unwrap();
        std::fs::rename(&orig_sig, sig_path_for(&renamed)).unwrap();
        assert!(verify_file(&renamed, &key.public()).is_err());
    }

    #[test]
    fn verify_rejects_wrong_public_key_and_malformed_or_oversized_sig() {
        let dir = tempfile::tempdir().unwrap();
        let asset = dir.path().join("p2pstud_0.3.0_aarch64.dmg");
        std::fs::write(&asset, b"dmg bytes").unwrap();

        let signer = SecretKey::generate();
        let other = SecretKey::generate();
        let sig_path = sign_file(&asset, &signer).unwrap();

        assert!(verify_file(&asset, &other.public()).is_err());

        // Malformed hex
        std::fs::write(&sig_path, "not-valid-hex\n").unwrap();
        assert!(verify_file(&asset, &signer.public()).is_err());

        // Wrong length
        std::fs::write(&sig_path, "deadbeef\n").unwrap();
        assert!(verify_file(&asset, &signer.public()).is_err());

        // Oversized .sig
        std::fs::write(&sig_path, "a".repeat(2048)).unwrap();
        assert!(verify_file(&asset, &signer.public()).is_err());

        // Missing .sig
        std::fs::remove_file(&sig_path).unwrap();
        assert!(verify_file(&asset, &signer.public()).is_err());
    }

    #[test]
    fn rejects_sig_input_directories_and_invalid_asset_names() {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::generate();

        // Reject directory
        assert!(sign_file(dir.path(), &key).is_err());

        // Reject .sig as asset
        let sig_input = dir.path().join("foo.exe.sig");
        std::fs::write(&sig_input, b"abc").unwrap();
        assert!(sign_file(&sig_input, &key).is_err());

        // Reject spaces / colons / trailing dot in asset name
        assert!(asset_file_name(Path::new("bad name.exe")).is_err());
        assert!(asset_file_name(Path::new("bad:name.exe")).is_err());
        assert!(asset_file_name(Path::new("trailingdot.")).is_err());
        assert!(asset_file_name(Path::new(&"a".repeat(129))).is_err());
    }

    #[test]
    fn secret_pubkey_mismatch_and_hex_validation() {
        let key = SecretKey::generate();
        let other = SecretKey::generate();
        let hex_str = hex::encode(key.to_bytes());
        let parsed = parse_secret_key_hex(&hex_str).unwrap();
        assert_eq!(parsed.public(), key.public());

        assert!(validate_secret_matches_expected_pubkey(&key, Some(&key.public().to_string())).is_ok());
        assert!(validate_secret_matches_expected_pubkey(&key, Some(&other.public().to_string())).is_err());
        assert!(parse_secret_key_hex("not-hex").is_err());
        assert!(parse_secret_key_hex("deadbeef").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_assets_and_symlink_sig_targets() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("p2pstud_0.3.0_amd64.deb");
        let link = dir.path().join("p2pstud_link.deb");
        std::fs::write(&real, b"deb bytes").unwrap();
        symlink(&real, &link).unwrap();

        let key = SecretKey::generate();
        assert!(sign_file(&link, &key).is_err());

        let poison_target = dir.path().join("victim.txt");
        std::fs::write(&poison_target, b"untouched").unwrap();
        symlink(&poison_target, sig_path_for(&real)).unwrap();
        assert!(sign_file(&real, &key).is_err());
        assert_eq!(std::fs::read(&poison_target).unwrap(), b"untouched");
    }
}
