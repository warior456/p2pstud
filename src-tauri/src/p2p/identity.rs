// src-tauri/src/p2p/identity.rs
// Persists the node's Ed25519 SecretKey across restarts.
// File is stored at <data_dir>/iroh_secret.key with owner-only permissions.

use std::path::Path;

use anyhow::{Context, Result};
use iroh::SecretKey;

/// Path within the app data directory where the secret key is stored.
const KEY_FILENAME: &str = "iroh_secret.key";

/// Zeroize sensitive byte slices in memory before dropping (AUDIT-44).
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, mutable reference within `buf`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Load the node's secret key from disk, or generate and persist a new one.
pub fn load_or_create_secret_key(data_dir: &Path) -> Result<SecretKey> {
    let key_path = data_dir.join(KEY_FILENAME);

    if key_path.exists() {
        // AUDIT-44: Audit and tighten permissions on existing secret key files at load time.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&key_path) {
                if (meta.permissions().mode() & 0o077) != 0 {
                    tracing::warn!("Secret key file had overly permissive mode; tightening to 0600");
                    let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        #[cfg(windows)]
        {
            if let Err(e) = restrict_file_to_current_user(&key_path) {
                tracing::warn!("Could not re-verify secret key ACL on load: {e}");
            }
        }

        let mut bytes = std::fs::read(&key_path)
            .with_context(|| format!("reading secret key from {}", key_path.display()))?;

        if bytes.len() != 32 {
            zeroize_bytes(&mut bytes);
            anyhow::bail!("secret key file has wrong length — delete it to regenerate");
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        zeroize_bytes(&mut bytes);
        let key = SecretKey::from_bytes(&arr);
        zeroize_bytes(&mut arr);
        Ok(key)
    } else {
        let key = SecretKey::generate();
        let mut bytes = key.to_bytes();

        // Write atomically via an exclusive randomized temp file with sync_all(), then persist.
        use std::io::Write;
        let mut tmp_file = tempfile::Builder::new()
            .prefix(".iroh_secret.")
            .suffix(".tmp")
            .tempfile_in(data_dir)
            .with_context(|| format!("creating secure temp key file in {}", data_dir.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp_file
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .context("setting 0600 permissions on temp key file")?;
        }

        #[cfg(windows)]
        {
            // AUDIT-44: Restrict ACL BEFORE writing secret bytes to eliminate the TOCTOU window
            // where inherited ACLs expose the key.
            if let Err(e) = restrict_file_to_current_user(tmp_file.path()) {
                zeroize_bytes(&mut bytes);
                return Err(e);
            }
        }

        let write_res = tmp_file
            .as_file_mut()
            .write_all(&bytes)
            .and_then(|_| tmp_file.as_file().sync_all());
        zeroize_bytes(&mut bytes);
        write_res.with_context(|| format!("writing secret key to {}", tmp_file.path().display()))?;

        // Close the file handle before persisting so Windows does not contend with an open handle.
        let tmp_path = tmp_file.into_temp_path();
        match tmp_path.persist_noclobber(&key_path) {
            Ok(_) => {
                #[cfg(unix)]
                if let Ok(dir) = std::fs::File::open(data_dir) {
                    let _ = dir.sync_all();
                }
                tracing::info!(
                    "Generated new node identity, saved to {}",
                    key_path.display()
                );
                Ok(key)
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another process created `iroh_secret.key` concurrently; load it instead of overwriting.
                let mut existing = std::fs::read(&key_path)
                    .with_context(|| format!("reading concurrently created secret key from {}", key_path.display()))?;
                if existing.len() != 32 {
                    zeroize_bytes(&mut existing);
                    anyhow::bail!("secret key file has wrong length — delete it to regenerate");
                }
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&existing);
                zeroize_bytes(&mut existing);
                let loaded = SecretKey::from_bytes(&arr);
                zeroize_bytes(&mut arr);
                Ok(loaded)
            }
            Err(e) => Err(e.error)
                .with_context(|| format!("persisting temp key to {}", key_path.display())),
        }
    }
}

/// On Windows, remove inherited ACEs and restrict the key file to the
/// current user only using `%SystemRoot%\System32\icacls.exe` (AUDIT-44).
#[cfg(windows)]
pub(crate) fn restrict_file_to_current_user(path: &std::path::Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let full_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let path_str = full_path.to_string_lossy();

    // Resolve absolute System32 executables via Win32 GetWindowsDirectoryW (AUDIT-44, F-05).
    let icacls_exe =
        crate::storage::path_utils::resolve_windows_system_exe(&["System32", "icacls.exe"])
            .context("resolving System32\\icacls.exe")?;
    let whoami_exe =
        crate::storage::path_utils::resolve_windows_system_exe(&["System32", "whoami.exe"])
            .context("resolving System32\\whoami.exe")?;

    // Prefer the current user's SID via `whoami /user /fo csv /nh` (works on domain/Entra/AzureAD accounts),
    // falling back to `USERDOMAIN\USERNAME` or `USERNAME` if unavailable.
    let principal = Command::new(&whoami_exe)
        .args(["/user", "/fo", "csv", "/nh"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .and_then(|out| {
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            // Format: "DOMAIN\User","S-1-5-21-..."
            let sid = text.trim().rsplit(',').next()?.trim().trim_matches('"');
            if sid.starts_with("S-1-") {
                Some(format!("*{sid}"))
            } else {
                None
            }
        })
        .or_else(|| {
            let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).ok()?;
            if let Ok(domain) = std::env::var("USERDOMAIN") {
                if !domain.is_empty() {
                    return Some(format!("{domain}\\{user}"));
                }
            }
            Some(user)
        })
        .context("cannot determine current user SID/name for file ACL restriction")?;

    // Remove inherited permissions and grant current user full control only.
    let output = Command::new(&icacls_exe)
        .args([
            path_str.as_ref(),
            "/inheritance:r", // remove inherited ACEs
            "/grant:r",
            &format!("{principal}:(F)"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running icacls to restrict secret key permissions")?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "icacls failed with status {} (stdout: {}, stderr: {})",
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn secret_key_round_trips() {
        let dir = TempDir::new().unwrap();
        let key1 = load_or_create_secret_key(dir.path()).unwrap();
        let key2 = load_or_create_secret_key(dir.path()).unwrap();
        assert_eq!(key1.to_bytes(), key2.to_bytes());
    }

    #[test]
    fn fresh_key_is_created_when_missing() {
        let dir = TempDir::new().unwrap();
        assert!(!dir.path().join("iroh_secret.key").exists());
        let _key = load_or_create_secret_key(dir.path()).unwrap();
        assert!(dir.path().join("iroh_secret.key").exists());
    }

    #[test]
    fn test_endpoint_id_parse_base32_and_hex() {
        use std::str::FromStr;
        let b32_str = "uqpewh6pnmgqje4zt4t3b4aouf4lz3vpynmc6vvsjwbaknmo3twa";
        let hex_str = "a41e4b1fcf6b0d0493999f27b0f00ea178bceeafc3582f56b24d8205358edcec";
        let parsed_b32 = iroh::EndpointId::from_str(b32_str).unwrap();
        let parsed_hex = iroh::EndpointId::from_str(hex_str).unwrap();
        assert_eq!(parsed_b32, parsed_hex);
        println!("Both parsed to the exact same EndpointId: {:?}", parsed_b32);
    }

    #[test]
    fn vuln_06_secret_key_creation_leaves_no_temp_files_and_persists_32_bytes() {
        let dir = TempDir::new().unwrap();
        let _key = load_or_create_secret_key(dir.path()).unwrap();
        let key_path = dir.path().join("iroh_secret.key");
        assert_eq!(std::fs::metadata(&key_path).unwrap().len(), 32);

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["iroh_secret.key".to_string()]);
    }
}
