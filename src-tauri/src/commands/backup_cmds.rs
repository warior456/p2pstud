// src-tauri/src/commands/backup_cmds.rs
// Full workspace backup, folder ZIP export, restore, and non-intrusive update management.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::storage::hosting_worker::is_blob_cached;
use crate::storage::db::Database;
use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportPreflightInfo {
    pub locally_available: u32,
    pub needs_download: u32,
    pub total_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub version: String,
    pub notes: String,
    pub download_size_bytes: u64,
    pub is_pending: bool,
    pub update_available: bool,
    pub has_staged_installer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percentage: f64,
}

/// Prompt native save dialog for exporting workspace backup archive.
#[tauri::command]
pub async fn pick_backup_save_dialog(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let now = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let default_name = format!("p2pstud_backup_{now}.zip");
    let file = rfd::AsyncFileDialog::new()
        .add_filter("ZIP Archives", &["zip"])
        .set_file_name(&default_name)
        .set_title("Export Workspace Backup ZIP")
        .save_file()
        .await;

    if let Some(h) = file {
        let p = h.path().to_string_lossy().to_string();
        state.approve_write_path(&p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Prompt native file dialog for selecting a backup ZIP archive to restore.
#[tauri::command]
pub async fn pick_backup_restore_dialog(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let file = rfd::AsyncFileDialog::new()
        .add_filter("ZIP Archives", &["zip"])
        .set_title("Select Workspace Backup ZIP to Restore")
        .pick_file()
        .await;

    if let Some(h) = file {
        let p = h.path().to_string_lossy().to_string();
        state.approve_read_path(&p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Create a secure backup ZIP of identity and SQLite database only (no large blobs).
/// SECURITY (AUDIT-39): Requires native save-dialog approval for ALL paths (including relative paths)
/// and resolves the active network database dynamically via `get_network_db_path`.
#[tauri::command]
pub async fn export_app_backup(
    dest_path: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    if dest_path.contains('\0') {
        return Err("Invalid destination path: contains null byte".to_string());
    }
    if dest_path.contains("..") {
        return Err("Directory traversal '..' detected in destination path".to_string());
    }
    // Single native-dialog approval check covering all backup export destinations (AUDIT-39).
    if !state.consume_approved_write_path(&dest_path) {
        return Err("Security restriction: Backup destination path must be selected via the native save dialog.".to_string());
    }

    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))?;

    let key_path = data_dir.join("iroh_secret.key");
    let active_secret = state.db.active_network_secret();
    let db_path = state.db.get_network_db_path(&active_secret);

    if !db_path.exists() {
        return Err("Active workspace database file not found".to_string());
    }

    let dest = PathBuf::from(&dest_path);

    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // 1. Checkpoint WAL to flush pending writes
    {
        let conn = state.db.lock();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
    }

    let dest_clone = dest.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let file = File::create(&dest_clone).map_err(|e| format!("Failed to create backup ZIP file: {e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        if key_path.exists() {
            let key_data = std::fs::read(&key_path)
                .map_err(|e| format!("Failed to read iroh_secret.key: {e}"))?;
            zip.start_file("iroh_secret.key", options)
                .map_err(|e| format!("Failed to write key to ZIP: {e}"))?;
            zip.write_all(&key_data)
                .map_err(|e| format!("Failed to write key content to ZIP: {e}"))?;
        }

        let db_data = std::fs::read(&db_path)
            .map_err(|e| format!("Failed to read p2pstud.db: {e}"))?;
        zip.start_file("p2pstud.db", options)
            .map_err(|e| format!("Failed to write DB to ZIP: {e}"))?;
        zip.write_all(&db_data)
            .map_err(|e| format!("Failed to write DB content to ZIP: {e}"))?;

        zip.finish()
            .map_err(|e| format!("Failed to finalize backup ZIP: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("Backup worker failed: {e}"))??;

    tracing::info!(dest = %dest.display(), "Exported app backup archive successfully");
    Ok(dest.to_string_lossy().to_string())
}

/// Restore database and identity from a previously exported backup archive.
/// SECURITY (AUDIT-51): Runs blocking ZIP/DB I/O in `spawn_blocking`, enforces ZIP compression ratio
/// and symlink checks, validates `iroh_secret.key` is strictly 32 bytes with restricted permissions,
/// and strips all untrusted settings (stealth, relay, auto-host, updater).
#[tauri::command]
pub async fn restore_app_backup(
    file_path: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    // SECURITY (AUDIT-09): Backup archive to restore must come from the native open dialog.
    if !state.consume_approved_read_path(&file_path) {
        return Err("Security restriction: Backup file path must be selected via the native file picker.".to_string());
    }

    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))?;
    let db = state.db.clone();
    let active_db_path = db.get_network_db_path(&db.active_network_secret());

    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let path = Path::new(&file_path);
        if !path.exists() || !path.is_file() {
            return Err(format!("Backup file '{file_path}' does not exist"));
        }

        let file = File::open(path).map_err(|e| format!("Cannot open backup file: {e}"))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| format!("Invalid backup ZIP archive: {e}"))?;

        let mut found_db = false;
        let mut db_bytes: Option<Vec<u8>> = None;
        let mut key_bytes: Option<Vec<u8>> = None;

        const MAX_BACKUP_DB_BYTES: u64 = 512 * 1024 * 1024; // 512 MB
        const MAX_BACKUP_KEY_BYTES: u64 = 64; // Ed25519 secret key is strictly 32 bytes
        const MAX_BACKUP_ZIP_RATIO: u64 = 100;

        for i in 0..archive.len().min(100) {
            let mut entry = archive.by_index(i).map_err(|e| format!("Corrupt entry {i}: {e}"))?;
            if entry.is_symlink() {
                return Err("Invalid backup archive: symlink entries are not permitted".to_string());
            }
            let entry_name = match entry.name() {
                Ok(n) => n.to_string(),
                Err(_) => continue,
            };
            let compressed_size = entry.compressed_size();

            if entry_name == "p2pstud.db" {
                if found_db {
                    return Err("Invalid backup archive: duplicate 'p2pstud.db' entry detected".to_string());
                }
                found_db = true;
                let mut buf = Vec::new();
                (&mut entry)
                    .take(MAX_BACKUP_DB_BYTES + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("Failed reading p2pstud.db: {e}"))?;
                let actual_len = buf.len() as u64;
                if actual_len > MAX_BACKUP_DB_BYTES {
                    return Err("Backup archive 'p2pstud.db' exceeds maximum safe size (512 MB)".to_string());
                }
                if actual_len > 1024 * 1024
                    && (compressed_size == 0 || actual_len / compressed_size > MAX_BACKUP_ZIP_RATIO)
                {
                    return Err("Backup archive 'p2pstud.db' exceeded safe compression ratio (zip bomb guard)".to_string());
                }
                db_bytes = Some(buf);
            } else if entry_name == "iroh_secret.key" {
                if key_bytes.is_some() {
                    return Err("Invalid backup archive: duplicate 'iroh_secret.key' entry detected".to_string());
                }
                let mut buf = Vec::new();
                (&mut entry)
                    .take(MAX_BACKUP_KEY_BYTES + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("Failed reading iroh_secret.key: {e}"))?;
                if buf.len() != 32 {
                    return Err("Invalid backup archive: 'iroh_secret.key' must be exactly 32 bytes".to_string());
                }
                key_bytes = Some(buf);
            }
        }

        if !found_db || db_bytes.is_none() {
            return Err("Invalid backup archive: missing 'p2pstud.db' catalog database".to_string());
        }

        // Safety backup of existing active database before restoring
        if active_db_path.exists() {
            let backup_bak = active_db_path.with_extension("db.bak");
            let _ = std::fs::copy(&active_db_path, backup_bak);
        }

        if let Some(db_data) = db_bytes {
            let temp_staging_path = data_dir.join("p2pstud_restore_staging.tmp");
            std::fs::write(&temp_staging_path, &db_data)
                .map_err(|e| format!("Failed to stage restored p2pstud.db: {e}"))?;

            // Verify SQLite integrity of restored database before applying
            {
                let staging_conn = rusqlite::Connection::open(&temp_staging_path)
                    .map_err(|e| format!("Invalid restored SQLite database: {e}"))?;
                let integrity: String = staging_conn
                    .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                    .map_err(|e| format!("Failed running integrity check on restored database: {e}"))?;
                if integrity != "ok" {
                    let _ = std::fs::remove_file(&temp_staging_path);
                    return Err(format!("Restored database integrity check failed: {integrity}"));
                }

                // Safely apply using SQLite online backup API into active connection
                let mut target_conn = db.lock();
                let backup = rusqlite::backup::Backup::new(&staging_conn, &mut target_conn)
                    .map_err(|e| format!("Failed initializing SQLite backup restore: {e}"))?;
                backup
                    .run_to_completion(10, std::time::Duration::from_millis(10), None)
                    .map_err(|e| format!("Failed copying restored database pages: {e}"))?;
            }
            let _ = std::fs::remove_file(&temp_staging_path);
        }

        if let Some(key_data) = key_bytes {
            let current_key_path = data_dir.join("iroh_secret.key");
            let tmp_key_path = data_dir.join("iroh_secret.restore.tmp");
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .mode(0o600)
                    .open(&tmp_key_path)
                    .map_err(|e| format!("Failed to create restored key file: {e}"))?;
                f.write_all(&key_data)
                    .map_err(|e| format!("Failed to write restored iroh_secret.key: {e}"))?;
            }
            #[cfg(not(unix))]
            {
                std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&tmp_key_path)
                    .map_err(|e| format!("Failed to create restored key file: {e}"))?;
                #[cfg(windows)]
                crate::p2p::identity::restrict_file_to_current_user(&tmp_key_path)
                    .map_err(|e| format!("Failed to restrict restored key ACL: {e}"))?;
                std::fs::write(&tmp_key_path, &key_data)
                    .map_err(|e| format!("Failed to write restored iroh_secret.key: {e}"))?;
            }
            std::fs::rename(&tmp_key_path, &current_key_path)
                .map_err(|e| format!("Failed to install restored iroh_secret.key: {e}"))?;
        }

        // SECURITY (AUDIT-03, AUDIT-51): Strip untrusted updater, stealth, relay, auto-host,
        // and custom storage directory keys from restored backups.
        clear_all_untrusted_restored_settings(&db);
        Ok(())
    })
    .await
    .map_err(|e| format!("Restore worker failed: {e}"))??;

    tracing::info!("Workspace backup successfully restored");
    Ok("Backup restored successfully. Please restart the application to reload the restored catalog and identity.".to_string())
}

/// Prompt native save dialog for exporting a virtual folder as a ZIP archive.
#[tauri::command]
pub async fn pick_folder_export_save_dialog(
    default_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let name = default_name.unwrap_or_else(|| "folder_export.zip".to_string());
    let file = rfd::AsyncFileDialog::new()
        .add_filter("ZIP Archives", &["zip"])
        .set_file_name(&name)
        .set_title("Save Folder ZIP Archive")
        .save_file()
        .await;

    if let Some(h) = file {
        let p = h.path().to_string_lossy().to_string();
        state.approve_write_path(&p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Calculate how many files in a folder are cached locally vs need to be fetched from peers.
#[tauri::command]
pub async fn export_folder_zip_preflight(
    virtual_path: String,
    state: State<'_, AppState>,
) -> Result<ExportPreflightInfo, String> {
    let clean = virtual_path.trim().trim_matches('/');
    let prefix = if clean.is_empty() {
        String::new()
    } else {
        format!("{clean}/")
    };

    let blobs = crate::storage::blob_tracker::list_all_blobs(&state.db)
        .map_err(|e| e.to_string())?;

    let folder_blobs: Vec<_> = blobs
        .into_iter()
        .filter(|b| match &b.name {
            Some(n) => prefix.is_empty() || n.starts_with(&prefix),
            None => false,
        })
        .collect();

    let guard = state.engine.read().await;
    let engine = guard.as_ref().ok_or("Iroh engine not yet started")?;

    let mut locally_available = 0u32;
    let mut needs_download = 0u32;
    let mut total_size_bytes = 0u64;

    for b in folder_blobs {
        total_size_bytes += b.size_bytes;
        let mut is_local = false;
        if let Ok(hash) = b.hash.parse::<iroh_blobs::Hash>() {
            is_local = is_blob_cached(&engine.store, &hash).await;
        }

        if is_local {
            locally_available += 1;
        } else {
            needs_download += 1;
        }
    }

    Ok(ExportPreflightInfo {
        locally_available,
        needs_download,
        total_size_bytes,
    })
}

/// Export a virtual folder (and all nested subfolders) into a ZIP archive.
#[tauri::command]
pub async fn export_folder_zip(
    virtual_path: String,
    dest_path: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let downloads_dir = if !Path::new(&dest_path).is_absolute() {
        Some(app.path().download_dir().unwrap_or_else(|_| PathBuf::from(".")))
    } else {
        None
    };
    export_folder_zip_impl(
        &state,
        virtual_path,
        dest_path,
        downloads_dir.as_deref(),
        Some(&app),
    )
    .await
}

pub(crate) async fn export_folder_zip_impl(
    state: &AppState,
    virtual_path: String,
    dest_path: String,
    downloads_dir: Option<&Path>,
    app: Option<&AppHandle>,
) -> Result<(), String> {
    if dest_path.contains('\0') {
        return Err("Invalid destination path: contains null byte".to_string());
    }
    if dest_path.contains("..") {
        return Err("Directory traversal '..' detected in destination path".to_string());
    }

    let clean = virtual_path.trim().trim_matches('/');
    let prefix = if clean.is_empty() {
        String::new()
    } else {
        format!("{clean}/")
    };

    let blobs = crate::storage::blob_tracker::list_all_blobs(&state.db)
        .map_err(|e| e.to_string())?;

    let folder_blobs: Vec<_> = blobs
        .into_iter()
        .filter(|b| match &b.name {
            Some(n) => prefix.is_empty() || n.starts_with(&prefix),
            None => false,
        })
        .collect();

    // SECURITY (AUDIT-38): Clone store handle and drop engine_lock.read() before disk/ZIP I/O.
    // Fall back to the preloaded local store when the network engine is offline/uninitialized.
    let store = {
        let guard = state.engine.read().await;
        if let Some(engine) = guard.as_ref() {
            engine.store.clone()
        } else {
            drop(guard);
            let store_guard = state.store.read().await;
            store_guard
                .as_ref()
                .cloned()
                .ok_or("Iroh engine not yet started")?
        }
    };

    let dest = if Path::new(&dest_path).is_absolute() {
        // SECURITY (AUDIT-09): Absolute folder export destinations must come from the native save dialog.
        if !state.consume_approved_write_path(&dest_path) {
            return Err("Security restriction: Export destination path must be selected via the native save dialog.".to_string());
        }
        PathBuf::from(&dest_path)
    } else {
        let file_name = Path::new(&dest_path)
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("folder-export.zip"));
        downloads_dir
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
            .join(file_name)
    };
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let file = File::create(&dest).map_err(|e| format!("Failed to create export ZIP: {e}"))?;
    let zip = std::sync::Arc::new(std::sync::Mutex::new(Some(ZipWriter::new(file))));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let total = folder_blobs.len() as u32;
    let mut done = 0u32;

    for blob in folder_blobs {
        let name = blob.name.unwrap_or_else(|| format!("{}.bin", &blob.hash[..8]));
        // Strip folder prefix for relative directory inside the ZIP
        let zip_rel_name = if !prefix.is_empty() && name.starts_with(&prefix) {
            name.strip_prefix(&prefix).unwrap_or(&name).to_string()
        } else {
            name
        };
        // AUDIT-15: Sanitize ZIP entry paths via sanitize_virtual_path instead of non-iterative replace("..")
        let safe_zip_entry = match crate::storage::path_utils::sanitize_virtual_path(&zip_rel_name) {
            Ok(p) if !p.is_empty() => p,
            _ => continue,
        };

        if let Ok(hash) = blob.hash.parse::<iroh_blobs::Hash>() {
            if let Ok(data_bytes) = store.blobs().get_bytes(hash).await {
                if !data_bytes.is_empty() {
                    let zip_ref = zip.clone();
                    let entry_name = safe_zip_entry.clone();
                    tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let mut guard = zip_ref.lock().map_err(|_| "ZIP writer lock poisoned".to_string())?;
                        let z = guard.as_mut().ok_or_else(|| "ZIP writer already finalized".to_string())?;
                        z.start_file(&entry_name, options)
                            .map_err(|e| format!("Failed to add '{entry_name}' to ZIP: {e}"))?;
                        z.write_all(&data_bytes)
                            .map_err(|e| format!("Failed to write content for '{entry_name}': {e}"))?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| format!("ZIP write worker failed: {e}"))??;
                }
            }
        }

        done += 1;
        #[derive(Clone, Serialize)]
        struct ExportProgress {
            done: u32,
            total: u32,
        }
        if let Some(app) = app {
            let _ = app.emit("export-progress", ExportProgress { done, total });
        }
    }

    let zip_ref = zip.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut guard = zip_ref.lock().map_err(|_| "ZIP writer lock poisoned".to_string())?;
        let z = guard.take().ok_or_else(|| "ZIP writer already finalized".to_string())?;
        z.finish().map_err(|e| format!("Failed to finalize export ZIP: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("ZIP finalize worker failed: {e}"))??;

    if let Err(e) = crate::commands::file_cmds::attach_windows_zone_identifier_export(&dest) {
        let _ = std::fs::remove_file(&dest);
        return Err(format!("Security restriction: {e}. Exported ZIP removed."));
    }
    Ok(())
}

/// Check for application updates against https://github.com/warior456/p2pstud/releases.
#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    body: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// Parse a version string, tolerating a leading `v` and surrounding whitespace.
fn parse_version(raw: &str) -> Option<semver::Version> {
    semver::Version::parse(raw.trim().trim_start_matches('v')).ok()
}

/// True when `candidate` is strictly newer than `current`.
fn is_version_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => candidate.trim() != current.trim(),
    }
}

/// Forget any staged installer reference so stale "installer ready" banners disappear.
fn clear_staged_update_settings(db: &Database) {
    let _ = db.set_setting("update_pending", "false");
    let _ = db.delete_setting("update_installer_path");
    let _ = db.delete_setting("update_installer_hash");
    let _ = db.delete_setting("update_installer_sig");
    let _ = db.delete_setting("update_installer_sha256");
}

/// Clear all updater, stealth, relay, auto-host, and custom storage path settings after restoring
/// an untrusted backup (AUDIT-03, AUDIT-51).
fn clear_all_untrusted_restored_settings(db: &Database) {
    clear_staged_update_settings(db);
    for key in [
        "update_download_url",
        "update_asset_name",
        "update_asset_size",
        "update_target_version",
        "custom_blob_dir",
        "relay_url",
        "rendezvous_url",
        "bootstrap_peer",
        "auto_host_public_files",
        "network_profile_override",
    ] {
        let _ = db.delete_setting(key);
    }
    let _ = db.clear_network_ssid_rules();
    crate::p2p::network_profile::set_campus_stealth_flag(true);
    crate::p2p::network_profile::invalidate_ssid_cache();
}

/// Reject update URLs that are not HTTPS release downloads from the official p2pstud GitHub repo (AUDIT-03).
fn validate_update_download_url(raw: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|e| format!("Invalid update URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err("Update URL must use HTTPS".to_string());
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err("Update URL must not contain credentials".to_string());
    }
    match parsed.host_str() {
        Some("github.com") => {
            if !parsed.path().starts_with("/warior456/p2pstud/releases/download/") {
                return Err(format!(
                    "Refusing to download update from untrusted GitHub path: {}",
                    parsed.path()
                ));
            }
            if parsed.path().split('/').any(|seg| seg == "..") {
                return Err("Update URL path contains traversal segment".to_string());
            }
            Ok(parsed)
        }
        Some(host) => Err(format!("Refusing to download update from untrusted host: {host}")),
        None => Err("Update URL has no host".to_string()),
    }
}

/// Validate redirect hops during update download (allows GitHub CDN release-asset hosts only).
fn validate_update_redirect_url(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    match url.host_str() {
        Some("github.com") => url.path().starts_with("/warior456/p2pstud/releases/download/"),
        Some("objects.githubusercontent.com") | Some("release-assets.githubusercontent.com") => true,
        _ => false,
    }
}

/// Reduce a GitHub release asset name to a safe bare file name using a strict ASCII allowlist.
/// SECURITY (AUDIT-23): Blocks Unicode smart quotes (`\u{2018}`-`\u{201B}`), shell metacharacters,
/// whitespace, Bidi chars, and path separators.
fn sanitize_update_asset_name(raw: &str) -> Option<String> {
    let name = Path::new(raw.trim()).file_name()?.to_string_lossy().to_string();
    let name = name.trim_end_matches('.').to_string();
    if name.is_empty() || name == "." || name == ".." || name.len() > 128 {
        return None;
    }
    let valid = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if valid {
        Some(name)
    } else {
        None
    }
}

/// Pinned Ed25519 publisher public key (hex/base32 `iroh::PublicKey`) embedded at build time
/// via `P2PSTUD_RELEASE_SIGNING_PUBKEY` (AUDIT-22).
const RELEASE_SIGNING_PUBKEY: Option<&str> = option_env!("P2PSTUD_RELEASE_SIGNING_PUBKEY");

/// Maximum allowed installer download size (250 MB — AUDIT-53).
const MAX_UPDATE_INSTALLER_BYTES: u64 = 250 * 1024 * 1024;

/// Verify an Ed25519 release signature over `p2pstud-release-v1:{asset_name}:{blake3_hex}` (AUDIT-22).
fn verify_release_signature(
    asset_name: &str,
    blake3_hex: &str,
    sig_hex: &str,
    pubkey_str: &str,
) -> Result<(), String> {
    let pubkey: iroh::PublicKey = pubkey_str
        .trim()
        .parse()
        .map_err(|_| "Invalid embedded release-signing public key".to_string())?;
    let sig_bytes = hex::decode(sig_hex.trim())
        .map_err(|_| "Release signature is not valid hex".to_string())?;
    if sig_bytes.len() != 64 {
        return Err("Release signature must be 64 bytes (128 hex chars)".to_string());
    }
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&sig_bytes);
    let sig = iroh::Signature::from_bytes(&arr);
    let payload = format!("p2pstud-release-v1:{asset_name}:{blake3_hex}");
    pubkey
        .verify(payload.as_bytes(), &sig)
        .map_err(|_| "Cryptographic Ed25519 release signature verification failed!".to_string())
}

/// Minimal zero-dependency FIPS 180-4 SHA-256 streaming hasher for Windows `Get-FileHash`
/// TOCTOU re-verification inside the updater script (AUDIT-24).
fn sha256_file_streaming(path: &Path) -> Result<String, String> {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let compress = |h: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    };

    let mut file = File::open(path).map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending = Vec::with_capacity(128);
    let mut total_bytes: u64 = 0;

    loop {
        let n = file.read(&mut buf).map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        pending.extend_from_slice(&buf[..n]);
        while pending.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&pending[..64]);
            compress(&mut h, &block);
            pending.drain(..64);
        }
    }
    pending.push(0x80);
    while (pending.len() % 64) != 56 {
        pending.push(0x00);
    }
    pending.extend_from_slice(&(total_bytes.saturating_mul(8)).to_be_bytes());
    for chunk in pending.chunks_exact(64) {
        let mut block = [0u8; 64];
        block.copy_from_slice(chunk);
        compress(&mut h, &block);
    }
    Ok(h.iter().map(|v| format!("{v:08X}")).collect())
}

/// Stream a file through BLAKE3 and return its hex digest (matches `iroh_blobs::Hash`).
fn hash_file_streaming(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Remove stale staged installers and their settings.
///
/// Keeps exactly one artifact only when an update for a newer version is pending and the
/// staged file still exists inside the app's `updates` directory.
pub fn cleanup_stale_update_artifacts(db: &Database, data_dir: &Path) {
    let updates_dir = data_dir.join("updates");
    let current_version = env!("CARGO_PKG_VERSION");

    let staged_path = db
        .get_setting("update_installer_path")
        .ok()
        .flatten()
        .unwrap_or_default();
    let staged_file = PathBuf::from(staged_path.trim_start_matches(r"\\?\"));
    let pending = db
        .get_setting("update_pending")
        .ok()
        .flatten()
        .as_deref()
        == Some("true");
    let target_version = db
        .get_setting("update_target_version")
        .ok()
        .flatten()
        .unwrap_or_default();

    let staged_inside_updates = !staged_path.trim().is_empty() && staged_file.starts_with(&updates_dir);
    let keep_staged = pending
        && staged_inside_updates
        && staged_file.is_file()
        && is_version_newer(&target_version, current_version);

    if updates_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&updates_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let is_kept = keep_staged
                    && path.file_name().is_some()
                    && path.file_name() == staged_file.file_name();
                if !is_kept {
                    if let Err(e) = std::fs::remove_file(&path) {
                        tracing::warn!(path = %path.display(), error = %e, "Failed to remove stale update artifact");
                    } else {
                        tracing::info!(path = %path.display(), "Removed stale update artifact");
                    }
                }
            }
        }
    }

    if !keep_staged {
        clear_staged_update_settings(db);
    }
}

/// Internal helper to check GitHub releases and stage update settings into SQLite.
pub async fn check_and_stage_app_update(db: &Database, force: bool) -> Result<UpdateInfo, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_string();

    let staged_path = db
        .get_setting("update_installer_path")
        .unwrap_or_default()
        .unwrap_or_default();
    let staged_exists = !staged_path.trim().is_empty()
        && Path::new(staged_path.trim_start_matches(r"\\?\")).is_file();

    let pending_raw = db
        .get_setting("update_pending")
        .unwrap_or_default()
        .unwrap_or_default()
        == "true";

    let pending_version = db
        .get_setting("update_target_version")
        .unwrap_or_default()
        .unwrap_or_else(|| current_version.clone());

    // A staged installer is only meaningful while its target release is still newer
    // than the running build. Otherwise the update was already installed (or is stale).
    let pending = pending_raw && staged_exists && is_version_newer(&pending_version, &current_version);
    if pending_raw && !pending {
        tracing::info!("Discarding stale pending-update state");
        clear_staged_update_settings(db);
    }
    let has_staged_installer = pending && staged_exists;

    if pending {
        return Ok(UpdateInfo {
            current_version: current_version.clone(),
            version: pending_version,
            notes: "Pending update ready to apply upon app restart".to_string(),
            download_size_bytes: db
                .get_setting("update_asset_size")
                .unwrap_or_default()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0),
            is_pending: true,
            update_available: true,
            has_staged_installer,
        });
    }

    // Check if user dismissed updates for this session (ignored if manual check was forced)
    let dismissed = if force {
        false
    } else {
        db.get_setting("update_dismissed_session")
            .unwrap_or_default()
            .unwrap_or_default()
            == "true"
    };

    // Query GitHub releases for https://github.com/warior456/p2pstud/releases
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(e) => return Err(e.to_string()),
    };

    let resp = match client
        .get("https://api.github.com/repos/warior456/p2pstud/releases/latest")
        .header("User-Agent", format!("p2pstud/{current_version}"))
        .header("Accept", "application/vnd.github.v3+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to connect to GitHub releases API (possibly offline)");
            return Ok(UpdateInfo {
                current_version: current_version.clone(),
                version: current_version,
                notes: "Could not reach update server (offline or rate-limited)".to_string(),
                download_size_bytes: 0,
                is_pending: false,
                update_available: false,
                has_staged_installer,
            });
        }
    };

    let (remote_ver_str, notes_str, matched_asset) = if resp.status().is_success() {
        if let Ok(release) = resp.json::<GitHubRelease>().await {
            let remote_ver = release.tag_name.trim().trim_start_matches('v').to_string();
            let matched = {
                #[cfg(target_os = "windows")]
                {
                    release
                        .assets
                        .iter()
                        .find(|a| a.name.to_lowercase().ends_with("-setup.exe"))
                        .or_else(|| {
                            release
                                .assets
                                .iter()
                                .find(|a| a.name.to_lowercase().ends_with(".msi"))
                        })
                        .or_else(|| {
                            release
                                .assets
                                .iter()
                                .find(|a| {
                                    let name = a.name.to_lowercase();
                                    (name == "p2pstud-windows-x86_64.exe" || name == "p2pstud.exe")
                                        && !name.starts_with("anchor")
                                })
                        })
                        .or_else(|| {
                            release.assets.iter().find(|a| {
                                let name = a.name.to_lowercase();
                                name.ends_with(".exe")
                                    && !name.starts_with("anchor")
                            })
                        })
                        .cloned()
                }
                #[cfg(target_os = "macos")]
                {
                    release
                        .assets
                        .iter()
                        .find(|a| {
                            let name = a.name.to_lowercase();
                            name.ends_with(".tar.gz") || name.ends_with(".tgz") || name.ends_with(".dmg")
                        })
                        .cloned()
                }
                #[cfg(target_os = "linux")]
                {
                    release
                        .assets
                        .iter()
                        .find(|a| {
                            let name = a.name.to_lowercase();
                            (name == "p2pstud-linux-x86_64" || name == "p2pstud") && !name.starts_with("anchor")
                        })
                        .or_else(|| {
                            release.assets.iter().find(|a| {
                                let name = a.name.to_lowercase();
                                (name.ends_with(".appimage") || name.ends_with(".deb")) && !name.starts_with("anchor")
                            })
                        })
                        .cloned()
                }
                #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
                {
                    None
                }
            };
            (remote_ver, release.body.unwrap_or_else(|| "New release available on GitHub.".to_string()), matched)
        } else {
            (current_version.clone(), String::new(), None)
        }
    } else {
        tracing::warn!(status = %resp.status(), "GitHub releases API returned non-success status, attempting web redirect fallback...");
        // Fallback when GitHub API is rate-limited (HTTP 403) or blocked: follow HTML redirect
        if let Ok(redir_resp) = client.get("https://github.com/warior456/p2pstud/releases/latest").send().await {
            let final_url = redir_resp.url().as_str();
            if let Some(tag_part) = final_url.split("/releases/tag/").nth(1) {
                let tag = tag_part.trim().trim_matches('/');
                let ver = tag.trim_start_matches('v').to_string();

                #[cfg(target_os = "windows")]
                let (asset_name, dl_url) = (
                    format!("p2pstud_{ver}_x64-setup.exe"),
                    format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_x64-setup.exe"),
                );
                #[cfg(target_os = "macos")]
                let (asset_name, dl_url) = (
                    format!("p2pstud_{ver}_aarch64.dmg"),
                    format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_aarch64.dmg"),
                );
                #[cfg(target_os = "linux")]
                let (asset_name, dl_url) = (
                    format!("p2pstud_{ver}_amd64.AppImage"),
                    format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_amd64.AppImage"),
                );

                let asset = Some(GitHubAsset {
                    name: asset_name,
                    size: 15 * 1024 * 1024,
                    browser_download_url: dl_url,
                });

                (ver, format!("New release {tag} available on GitHub."), asset)
            } else {
                (current_version.clone(), format!("Update server returned status {}", resp.status()), None)
            }
        } else {
            (current_version.clone(), format!("Update server returned status {}", resp.status()), None)
        }
    };

    let is_newer = is_version_newer(&remote_ver_str, &current_version);

    // Only persist download metadata for an update we would actually install. Storing it
    // for an older/equal release risks downloading the wrong installer later.
    if is_newer {
        if let Some(asset) = &matched_asset {
            match (validate_update_download_url(&asset.browser_download_url), sanitize_update_asset_name(&asset.name)) {
                (Ok(_), Some(safe_name)) => {
                    let _ = db.set_setting("update_target_version", &remote_ver_str);
                    let _ = db.set_setting("update_download_url", &asset.browser_download_url);
                    let _ = db.set_setting("update_asset_name", &safe_name);
                    let _ = db.set_setting("update_asset_size", &asset.size.to_string());
                }
                (Err(e), _) => tracing::warn!(error = %e, "Ignoring update asset with unsafe download URL"),
                (_, None) => tracing::warn!(asset = %asset.name, "Ignoring update asset with unsafe file name"),
            }
        }
    }

    if is_newer && !dismissed {
        if let Some(asset) = matched_asset {
            return Ok(UpdateInfo {
                current_version,
                version: remote_ver_str,
                notes: notes_str,
                download_size_bytes: asset.size,
                is_pending: false,
                update_available: true,
                has_staged_installer,
            });
        }
    }
    let dl_size = matched_asset.as_ref().map(|a| a.size).unwrap_or(0);
    Ok(UpdateInfo {
        current_version: current_version.clone(),
        version: remote_ver_str,
        notes: if is_newer && matched_asset.is_none() {
            "New version found, but no compatible installer artifact was found for this platform.".to_string()
        } else {
            notes_str
        },
        download_size_bytes: dl_size,
        is_pending: false,
        update_available: false,
        has_staged_installer,
    })
}

#[tauri::command]
pub async fn check_app_update(force: Option<bool>, _app: AppHandle, state: State<'_, AppState>) -> Result<UpdateInfo, String> {
    check_and_stage_app_update(&state.db, force.unwrap_or(false)).await
}

/// Download application update installer from GitHub releases to disk with real-time progress.
#[tauri::command]
pub async fn download_app_update(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| state.data_dir.clone());
    download_app_update_impl(&state, &data_dir, Some(&app)).await
}

pub(crate) async fn download_app_update_impl(
    state: &AppState,
    data_dir: &Path,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    // SECURITY (AUDIT-22): Check for pinned release-signing key BEFORE downloading the installer
    // so unsigned builds fail fast without wasting bandwidth.
    let Some(pubkey_str) = RELEASE_SIGNING_PUBKEY.filter(|s| !s.trim().is_empty()) else {
        clear_staged_update_settings(&state.db);
        return Err(
            "In-app auto-update is disabled in this build because no pinned release-signing key (P2PSTUD_RELEASE_SIGNING_PUBKEY) is embedded. Please download the latest release manually from GitHub Releases."
                .to_string(),
        );
    };

    let download_url = state
        .db
        .get_setting("update_download_url")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No update download URL found. Please check for updates first.".to_string())?;

    // Validate the stored URL before ever touching the network.
    let validated_url = validate_update_download_url(&download_url)?;

    let raw_asset_name = state
        .db
        .get_setting("update_asset_name")
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "p2pstud-update-installer.exe".to_string());

    let asset_name = sanitize_update_asset_name(&raw_asset_name)
        .ok_or_else(|| "Stored update asset name is unsafe; please check for updates again.".to_string())?;

    let updates_dir = data_dir.join("updates");
    tokio::fs::create_dir_all(&updates_dir)
        .await
        .map_err(|e| format!("Failed to create updates directory: {e}"))?;

    let dest_path = updates_dir.join(&asset_name);

    // Drop installers left over from previous releases before writing the new one.
    if let Ok(mut entries) = tokio::fs::read_dir(&updates_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_file() && path != dest_path {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }

    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Too many redirects while downloading update");
        }
        if !validate_update_redirect_url(attempt.url()) {
            let host = attempt.url().host_str().unwrap_or("<none>").to_string();
            return attempt.error(format!(
                "Refusing update redirect to untrusted URL: {host}"
            ));
        }
        attempt.follow()
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| e.to_string())?;

    tracing::info!(url = %validated_url, dest = %dest_path.display(), "Downloading application update installer");

    let mut resp = client
        .get(validated_url.clone())
        .header("User-Agent", "p2pstud")
        .send()
        .await
        .map_err(|e| format!("Failed to download update installer: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download failed with HTTP status: {}", resp.status()));
    }

    let total_size = resp.content_length().unwrap_or(0);
    if total_size > MAX_UPDATE_INSTALLER_BYTES {
        return Err(format!(
            "Update installer size ({total_size} bytes) exceeds maximum allowed limit ({MAX_UPDATE_INSTALLER_BYTES} bytes)"
        ));
    }
    let mut downloaded: u64 = 0;

    use tokio::io::AsyncWriteExt;
    let mut dest_file = tokio::fs::File::create(&dest_path)
        .await
        .map_err(|e| format!("Failed to create update file: {e}"))?;

    let mut last_progress_pct = 0.0;

    if let Some(app) = app {
        let _ = app.emit(
            "update-download-progress",
            UpdateDownloadProgress {
                downloaded_bytes: 0,
                total_bytes: total_size,
                percentage: 0.0,
            },
        );
    }

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Error downloading update chunk: {e}"))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        // SECURITY (AUDIT-53): Enforce hard maximum byte cap during streaming download
        if downloaded > MAX_UPDATE_INSTALLER_BYTES {
            drop(dest_file);
            let _ = tokio::fs::remove_file(&dest_path).await;
            return Err("Update download aborted: exceeded 250 MB safety limit".to_string());
        }
        dest_file
            .write_all(&chunk)
            .await
            .map_err(|e| format!("Failed writing chunk to disk: {e}"))?;

        let pct = if total_size > 0 {
            (downloaded as f64 / total_size as f64) * 100.0
        } else {
            0.0
        };

        if pct - last_progress_pct >= 1.0 || downloaded == total_size {
            last_progress_pct = pct;
            if let Some(app) = app {
                let _ = app.emit(
                    "update-download-progress",
                    UpdateDownloadProgress {
                        downloaded_bytes: downloaded,
                        total_bytes: total_size,
                        percentage: pct,
                    },
                );
            }
        }
    }

    dest_file
        .flush()
        .await
        .map_err(|e| format!("Failed to flush update file: {e}"))?;
    drop(dest_file);

    // Hash on a blocking thread while streaming (BLAKE3 for Ed25519 signature + SHA-256 for Windows TOCTOU guard).
    let hash_path = dest_path.clone();
    let (hash, sha256_hex) = tokio::task::spawn_blocking(move || -> Result<(String, String), String> {
        let b3 = hash_file_streaming(&hash_path)?;
        let s256 = sha256_file_streaming(&hash_path)?;
        Ok((b3, s256))
    })
    .await
    .map_err(|e| format!("Installer verification worker failed: {e}"))??;

    // SECURITY (AUDIT-22): Require cryptographic Ed25519 release signature verification
    // against the pinned publisher public key embedded in the binary (fail closed).
    let sig_url_str = format!("{validated_url}.sig");
    let sig_url = validate_update_download_url(&sig_url_str)?;
    let sig_resp = client
        .get(sig_url)
        .header("User-Agent", "p2pstud")
        .send()
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&dest_path);
            format!("Failed to download release signature (.sig): {e}")
        })?;
    if !sig_resp.status().is_success() {
        let _ = tokio::fs::remove_file(&dest_path).await;
        clear_staged_update_settings(&state.db);
        return Err(format!(
            "Security restriction: Release signature (.sig) missing (HTTP {}). Refusing unsigned update.",
            sig_resp.status()
        ));
    }
    let sig_text = sig_resp
        .text()
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&dest_path);
            format!("Failed reading release signature: {e}")
        })?;
    let sig_hex = sig_text.trim().to_string();

    if let Err(e) = verify_release_signature(&asset_name, &hash, &sig_hex, pubkey_str) {
        let _ = tokio::fs::remove_file(&dest_path).await;
        clear_staged_update_settings(&state.db);
        return Err(format!("Security verification failed: {e}"));
    }

    let _ = state.db.set_setting("update_installer_path", &dest_path.to_string_lossy());
    let _ = state.db.set_setting("update_installer_hash", &hash);
    let _ = state.db.set_setting("update_installer_sig", &sig_hex);
    let _ = state.db.set_setting("update_installer_sha256", &sha256_hex);
    let _ = state.db.set_setting("update_pending", "true");
    if let Some(app) = app {
        let _ = app.emit("update-downloaded", ());
    }

    tracing::info!(dest = %dest_path.display(), hash = %hash, "Application update cryptographically verified and staged");
    Ok("Update downloaded and cryptographically verified. Ready to apply.".to_string())
}

/// Apply the pending update by spawning the installer and exiting the app.
#[tauri::command]
pub async fn install_app_update(_app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let installer_path_str = state
        .db
        .get_setting("update_installer_path")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No downloaded update installer found.".to_string())?;

    let data_dir = _app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))?;
    let updates_dir = data_dir.join("updates");

    let installer_path = PathBuf::from(&installer_path_str);
    let canonical_installer = installer_path.canonicalize().map_err(|_| {
        clear_staged_update_settings(&state.db);
        format!("Installer file not found at: {}", installer_path.display())
    })?;

    let canonical_updates_dir = updates_dir.canonicalize().map_err(|e| {
        format!("Updates directory cannot be resolved: {e}")
    })?;

    // Security check 1: Path must be strictly within updates_dir
    if !canonical_installer.starts_with(&canonical_updates_dir) {
        clear_staged_update_settings(&state.db);
        return Err("Security violation: installer is located outside the updates directory".to_string());
    }

    // Security check 2 (AUDIT-22): Verify binary hash AND Ed25519 signature against pinned public key.
    let Some(pubkey_str) = RELEASE_SIGNING_PUBKEY.filter(|s| !s.trim().is_empty()) else {
        clear_staged_update_settings(&state.db);
        let _ = std::fs::remove_file(&canonical_installer);
        return Err("Security restriction: Missing embedded release-signing public key; refusing to execute unverified installer.".to_string());
    };
    let expected_hash = match state.db.get_setting("update_installer_hash").map_err(|e| e.to_string())? {
        Some(hash) if !hash.trim().is_empty() => hash,
        _ => {
            clear_staged_update_settings(&state.db);
            return Err("Missing verified hash for pending update; please check for updates again.".to_string());
        }
    };
    let expected_sig = match state.db.get_setting("update_installer_sig").map_err(|e| e.to_string())? {
        Some(sig) if !sig.trim().is_empty() => sig,
        _ => {
            clear_staged_update_settings(&state.db);
            let _ = std::fs::remove_file(&canonical_installer);
            return Err("Missing cryptographic signature for pending update; refusing to execute.".to_string());
        }
    };
    let installer_file_name = canonical_installer
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(sanitize_update_asset_name)
        .ok_or_else(|| {
            clear_staged_update_settings(&state.db);
            "Invalid staged installer filename".to_string()
        })?;

    let hash_path = canonical_installer.clone();
    let (actual_hash, actual_sha256) = tokio::task::spawn_blocking(move || -> Result<(String, String), String> {
        let b3 = hash_file_streaming(&hash_path)?;
        let s256 = sha256_file_streaming(&hash_path)?;
        Ok((b3, s256))
    })
    .await
    .map_err(|e| format!("Installer verification worker failed: {e}"))??;
    if actual_hash != expected_hash {
        clear_staged_update_settings(&state.db);
        let _ = std::fs::remove_file(&canonical_installer);
        return Err("Security verification failed: staged installer binary checksum does not match expected release digest!".to_string());
    }
    if let Err(e) = verify_release_signature(&installer_file_name, &actual_hash, &expected_sig, pubkey_str) {
        clear_staged_update_settings(&state.db);
        let _ = std::fs::remove_file(&canonical_installer);
        return Err(format!("Security verification failed: {e}"));
    }

    #[cfg(not(target_os = "windows"))]
    let _ = actual_sha256;

    tracing::info!(path = %canonical_installer.display(), "Launching cryptographically verified installer and restarting application");

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x00000010;

        let pid = std::process::id().to_string();
        let current_exe = std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("p2pstud.exe"))
            .to_string_lossy()
            .to_string();

        let clean_installer_str = canonical_installer
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();

        // SECURITY (AUDIT-23 & AUDIT-24): Never interpolate file paths into PowerShell `-Command`.
        // Pass all paths and expected SHA-256 via environment variables and re-verify SHA-256
        // inside PowerShell immediately before execution to defeat TOCTOU swaps.
        let lower_installer = clean_installer_str.to_lowercase();
        let script: &str = if lower_installer.ends_with(".msi") {
            "$Host.UI.RawUI.WindowTitle = 'P2P Campus Workspace Updater'; \
             Clear-Host; \
             Write-Host 'Closing running P2PStud process...' -ForegroundColor Yellow; \
             try { Stop-Process -Id ([int]$env:P2PSTUD_PID) -Force -ErrorAction SilentlyContinue } catch {}; \
             Start-Sleep -Milliseconds 600; \
             Get-Process -Name 'p2pstud' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 600; \
             $h = (Get-FileHash -LiteralPath $env:P2PSTUD_INSTALLER -Algorithm SHA256).Hash; \
             if ($h -ne $env:P2PSTUD_EXPECTED_SHA256) { Write-Host 'ABORT: Installer hash changed (TOCTOU detected)!' -ForegroundColor Red; exit 1 }; \
             Write-Host 'Applying MSI update silently...' -ForegroundColor Green; \
             $proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i', $env:P2PSTUD_INSTALLER, '/quiet', '/norestart' -Wait -PassThru; \
             Write-Host \"Installer finished with exit code $($proc.ExitCode).\" -ForegroundColor Cyan; \
             Remove-Item -LiteralPath $env:P2PSTUD_INSTALLER -Force -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 800; \
             $f1 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\p2pstud\\p2pstud.exe'; \
             $f2 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\Programs\\p2pstud\\p2pstud.exe'; \
             $target = $env:P2PSTUD_CURRENT_EXE; \
             if (Test-Path -LiteralPath $f1) { $target = $f1 } elseif (Test-Path -LiteralPath $f2) { $target = $f2 }; \
             if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target }"
        } else if lower_installer.ends_with("-setup.exe") {
            "$Host.UI.RawUI.WindowTitle = 'P2P Campus Workspace Updater'; \
             Clear-Host; \
             Write-Host 'Closing running P2PStud process...' -ForegroundColor Yellow; \
             try { Stop-Process -Id ([int]$env:P2PSTUD_PID) -Force -ErrorAction SilentlyContinue } catch {}; \
             Start-Sleep -Milliseconds 600; \
             Get-Process -Name 'p2pstud' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 600; \
             $h = (Get-FileHash -LiteralPath $env:P2PSTUD_INSTALLER -Algorithm SHA256).Hash; \
             if ($h -ne $env:P2PSTUD_EXPECTED_SHA256) { Write-Host 'ABORT: Installer hash changed (TOCTOU detected)!' -ForegroundColor Red; exit 1 }; \
             Write-Host 'Applying update silently...' -ForegroundColor Green; \
             $proc = Start-Process -FilePath $env:P2PSTUD_INSTALLER -ArgumentList '/S' -Wait -PassThru; \
             Write-Host \"Setup completed (Exit code: $($proc.ExitCode)).\" -ForegroundColor Cyan; \
             Remove-Item -LiteralPath $env:P2PSTUD_INSTALLER -Force -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 800; \
             $f1 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\p2pstud\\p2pstud.exe'; \
             $f2 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\Programs\\p2pstud\\p2pstud.exe'; \
             $target = $env:P2PSTUD_CURRENT_EXE; \
             if (Test-Path -LiteralPath $f1) { $target = $f1 } elseif (Test-Path -LiteralPath $f2) { $target = $f2 }; \
             if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target }"
        } else {
            "$Host.UI.RawUI.WindowTitle = 'P2P Campus Workspace Updater'; \
             Clear-Host; \
             Write-Host 'Closing running P2PStud process...' -ForegroundColor Yellow; \
             try { Stop-Process -Id ([int]$env:P2PSTUD_PID) -Force -ErrorAction SilentlyContinue } catch {}; \
             Start-Sleep -Milliseconds 600; \
             Get-Process -Name 'p2pstud' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 600; \
             $h = (Get-FileHash -LiteralPath $env:P2PSTUD_INSTALLER -Algorithm SHA256).Hash; \
             if ($h -ne $env:P2PSTUD_EXPECTED_SHA256) { Write-Host 'ABORT: Installer hash changed (TOCTOU detected)!' -ForegroundColor Red; exit 1 }; \
             $target = $env:P2PSTUD_CURRENT_EXE; \
             $f1 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\p2pstud\\p2pstud.exe'; \
             $f2 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\Programs\\p2pstud\\p2pstud.exe'; \
             if (Test-Path -LiteralPath $f1) { $target = $f1 } elseif (Test-Path -LiteralPath $f2) { $target = $f2 }; \
             $replaced = $false; \
             for ($i = 0; $i -lt 20; $i++) { \
                 try { \
                     Copy-Item -LiteralPath $env:P2PSTUD_INSTALLER -Destination $target -Force; \
                     $replaced = $true; \
                     break; \
                 } catch { \
                     Start-Sleep -Milliseconds 300; \
                 } \
             }; \
             if ($replaced) { \
                 Remove-Item -LiteralPath $env:P2PSTUD_INSTALLER -Force -ErrorAction SilentlyContinue; \
                 Start-Process -FilePath $target; \
             } else { \
                 Start-Sleep -Seconds 2; \
                 if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target }; \
             }"
        };

        let spawn_res = std::process::Command::new("powershell.exe")
            .arg("-NoProfile")
            .arg("-Command")
            .arg(script)
            .env("P2PSTUD_INSTALLER", &clean_installer_str)
            .env("P2PSTUD_CURRENT_EXE", &current_exe)
            .env("P2PSTUD_PID", &pid)
            .env("P2PSTUD_EXPECTED_SHA256", &actual_sha256)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn();

        match spawn_res {
            Ok(_) => {
                clear_staged_update_settings(&state.db);
                tracing::info!("Updater console spawned successfully, exiting host process");
                std::process::exit(0);
            }
            Err(e) => {
                // Keep the staged installer usable so the user can retry the install.
                let _ = state.db.set_setting("update_pending", "true");
                tracing::error!(error = %e, "Failed to spawn updater process");
                Err(format!("Failed to launch updater: {e}"))
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let lower_installer = canonical_installer.to_string_lossy().to_lowercase();
        if lower_installer.ends_with(".tar.gz") || lower_installer.ends_with(".tgz") {
            // SECURITY (AUDIT-24): Inspect tar archive entries before extracting:
            // 1. `tar -tvzf` detects symlink (`l`) and hardlink (`h`) entries.
            // 2. `tar -tzf` returns exact entry paths (preserving spaces) to reject absolute paths and `..`.
            let verbose_out = std::process::Command::new("tar")
                .arg("-tvzf")
                .arg(&canonical_installer)
                .output()
                .map_err(|e| format!("Failed to inspect tar archive metadata: {e}"))?;
            let names_out = std::process::Command::new("tar")
                .arg("-tzf")
                .arg(&canonical_installer)
                .output()
                .map_err(|e| format!("Failed to inspect tar archive entries: {e}"))?;
            if !verbose_out.status.success() || !names_out.status.success() {
                clear_staged_update_settings(&state.db);
                return Err("Refusing to extract corrupt or unreadable tar archive".to_string());
            }
            for line in String::from_utf8_lossy(&verbose_out.stdout).lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('l') || trimmed.starts_with('h') {
                    clear_staged_update_settings(&state.db);
                    return Err("Security restriction: Update tar archive contains forbidden symlink/hardlink entry".to_string());
                }
            }
            for entry_path in String::from_utf8_lossy(&names_out.stdout).lines() {
                let trimmed = entry_path.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.starts_with('/')
                    || trimmed.contains('\\')
                    || trimmed.split('/').any(|s| s == "..")
                {
                    clear_staged_update_settings(&state.db);
                    return Err("Security restriction: Update tar archive contains path traversal entry".to_string());
                }
            }
            let _ = std::process::Command::new("tar")
                .arg("-xzf")
                .arg(&canonical_installer)
                .args(["-C", "/Applications"])
                .status();
            let _ = std::process::Command::new("open")
                .arg("/Applications/p2pstud.app")
                .spawn();
        } else if lower_installer.ends_with(".dmg") {
            // SECURITY (AUDIT-03): Avoid `sh -c` string interpolation and fixed `/tmp` mountpoint.
            if let Ok(mount_dir) = tempfile::TempDir::new() {
                let attach_ok = std::process::Command::new("hdiutil")
                    .args(["attach", "-nobrowse"])
                    .arg(&canonical_installer)
                    .arg("-mountpoint")
                    .arg(mount_dir.path())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if attach_ok {
                    let _ = std::process::Command::new("cp")
                        .arg("-R")
                        .arg(mount_dir.path().join("p2pstud.app"))
                        .arg("/Applications/")
                        .status();
                    let _ = std::process::Command::new("hdiutil")
                        .arg("detach")
                        .arg(mount_dir.path())
                        .status();
                    let _ = std::process::Command::new("open")
                        .arg("/Applications/p2pstud.app")
                        .spawn();
                }
            }
        } else {
            let _ = std::process::Command::new("open")
                .arg(&canonical_installer)
                .spawn();
        }
        clear_staged_update_settings(&state.db);
        std::process::exit(0);
    }

    #[cfg(target_os = "linux")]
    {
        let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("p2pstud"));
        let lower_installer = canonical_installer.to_string_lossy().to_lowercase();
        if lower_installer.ends_with(".appimage") {
            let _ = std::process::Command::new("chmod")
                .arg("+x")
                .arg(&canonical_installer)
                .status();
            let _ = std::process::Command::new(&canonical_installer).spawn();
        } else if lower_installer.ends_with(".deb") {
            let _ = std::process::Command::new("pkexec")
                .args(["dpkg", "-i"])
                .arg(&canonical_installer)
                .spawn();
        } else {
            // Direct standalone binary replacement
            let _ = std::process::Command::new("chmod")
                .arg("+x")
                .arg(&canonical_installer)
                .status();
            let _ = std::fs::copy(&canonical_installer, &current_exe);
            let _ = std::process::Command::new(&current_exe).spawn();
        }
        clear_staged_update_settings(&state.db);
        std::process::exit(0);
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        _app.restart();
        Ok(())
    }
}

/// Dismiss the update notification for the current session.
#[tauri::command]
pub async fn dismiss_app_update(state: State<'_, AppState>) -> Result<(), String> {
    let _ = state.db.set_setting("update_dismissed_session", "true");
    Ok(())
}

/// Clear session dismissal flag on application startup so user is notified of updates in new sessions.
pub fn reset_update_dismissal_on_startup(db: &Database) {
    let _ = db.delete_setting("update_dismissed_session");
}

/// Gracefully exit or restart the application, optionally applying a pending update.
#[tauri::command]
pub async fn confirm_app_exit(
    install_update: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if install_update {
        install_app_update(app, state).await?;
    } else {
        std::process::exit(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn audit_03_update_url_pinned_to_official_repo() {
        assert!(validate_update_download_url(
            "https://github.com/warior456/p2pstud/releases/download/v0.1.59/p2pstud_0.1.59_x64-setup.exe"
        )
        .is_ok());

        // Reject other GitHub repositories
        assert!(validate_update_download_url(
            "https://github.com/attacker/evil/releases/download/v1.0/malware.exe"
        )
        .is_err());

        // Reject arbitrary githubusercontent URLs as initial download URL
        assert!(validate_update_download_url(
            "https://raw.githubusercontent.com/attacker/evil/main/payload.exe"
        )
        .is_err());

        // Reject HTTP
        assert!(validate_update_download_url(
            "http://github.com/warior456/p2pstud/releases/download/v0.1.59/p2pstud.exe"
        )
        .is_err());
    }

    #[test]
    fn audit_03_sanitize_update_asset_name_blocks_shell_metachars() {
        assert_eq!(
            sanitize_update_asset_name("p2pstud_0.1.59_x64-setup.exe").as_deref(),
            Some("p2pstud_0.1.59_x64-setup.exe")
        );
        assert!(sanitize_update_asset_name("evil'$(id).dmg").is_none());
        assert!(sanitize_update_asset_name("evil`whoami`.dmg").is_none());
        assert!(sanitize_update_asset_name("evil;rm.dmg").is_none());
    }

    #[test]
    fn audit_03_clear_untrusted_restored_settings() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        db.set_setting("update_download_url", "https://evil.example/a.exe").unwrap();
        db.set_setting("update_installer_path", "/tmp/evil.exe").unwrap();
        db.set_setting("update_installer_hash", "deadbeef").unwrap();
        db.set_setting("custom_blob_dir", "/etc").unwrap();
        db.set_setting("network_profile_override", "trusted").unwrap();
        crate::p2p::network_profile::save_ssid_rule(&db, "corp-wifi", "trusted").unwrap();

        clear_all_untrusted_restored_settings(&db);

        assert!(db.get_setting("update_download_url").unwrap().is_none());
        assert!(db.get_setting("update_installer_path").unwrap().is_none());
        assert!(db.get_setting("update_installer_hash").unwrap().is_none());
        assert!(db.get_setting("custom_blob_dir").unwrap().is_none());
        assert!(db.get_setting("network_profile_override").unwrap().is_none());

        let rules = crate::p2p::network_profile::list_all_ssid_rules(&db).unwrap();
        assert!(
            rules.iter().all(|r| r.profile != "trusted"),
            "No 'trusted' SSID rules should survive backup restore: {rules:?}"
        );
        assert!(
            crate::p2p::network_profile::get_rule_for_ssid(&db, "corp-wifi")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            crate::p2p::network_profile::resolve_network_profile(&db, Some("corp-wifi")),
            (crate::p2p::network_profile::NetworkProfile::Campus, None)
        );
        assert_eq!(
            crate::p2p::network_profile::resolve_network_profile(&db, Some("eduroam")),
            (crate::p2p::network_profile::NetworkProfile::Campus, None)
        );
    }

    #[test]
    fn audit_03_clear_untrusted_restored_settings_handles_missing_ssid_table() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("legacy.db")).unwrap();
        db.set_setting("network_profile_override", "trusted").unwrap();
        {
            let conn = db.lock();
            conn.execute("DROP TABLE network_ssid_rules", []).unwrap();
        }

        // Should succeed without panicking or erroring on pre-Migration 0007 databases.
        db.clear_network_ssid_rules().unwrap();
        clear_all_untrusted_restored_settings(&db);
        assert!(db.get_setting("network_profile_override").unwrap().is_none());
    }

    #[tokio::test]
    async fn cdc9eec_export_folder_zip_enforces_allowlist_and_exports_valid_zip() {
        let (state, dir) = AppState::new_for_test().await;
        let store = state.store.read().await.as_ref().unwrap().clone();

        // Seed two files inside "math101/" and one outside it.
        let f1_bytes = b"Linear algebra notes";
        let f1_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(f1_bytes))
            .await
            .unwrap();
        let f1_hash = f1_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &f1_hash,
            Some("math101/week1/notes.txt"),
            f1_bytes.len() as u64,
            false,
            None,
        )
        .unwrap();

        let f2_bytes = b"Other course file";
        let f2_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(f2_bytes))
            .await
            .unwrap();
        let f2_hash = f2_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &f2_hash,
            Some("physics/lab.txt"),
            f2_bytes.len() as u64,
            false,
            None,
        )
        .unwrap();

        // Reject traversal and null bytes.
        assert!(export_folder_zip_impl(
            &state,
            "math101".to_string(),
            "../evil.zip".to_string(),
            Some(dir.path()),
            None,
        )
        .await
        .unwrap_err()
        .contains(".."));

        assert!(export_folder_zip_impl(
            &state,
            "math101".to_string(),
            "bad\0name.zip".to_string(),
            Some(dir.path()),
            None,
        )
        .await
        .unwrap_err()
        .contains("null byte"));

        // Reject unapproved absolute path.
        let abs_zip = dir.path().join("math101-export.zip");
        let abs_zip_str = abs_zip.to_string_lossy().to_string();
        assert!(export_folder_zip_impl(
            &state,
            "math101".to_string(),
            abs_zip_str.clone(),
            None,
            None,
        )
        .await
        .unwrap_err()
        .contains("native save dialog"));
        assert!(!abs_zip.exists());

        // Approve write path -> succeeds and creates valid ZIP with only math101 entries.
        state.approve_write_path(&abs_zip_str);
        export_folder_zip_impl(
            &state,
            "math101".to_string(),
            abs_zip_str.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(abs_zip.exists());

        let zip_file = std::fs::File::open(&abs_zip).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 1);
        let mut entry = archive.by_name("week1/notes.txt").unwrap();
        let mut extracted = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut extracted).unwrap();
        assert_eq!(extracted, f1_bytes);

        // Allowlist entry is single-use.
        assert!(export_folder_zip_impl(
            &state,
            "math101".to_string(),
            abs_zip_str,
            None,
            None,
        )
        .await
        .unwrap_err()
        .contains("native save dialog"));
    }

    #[tokio::test]
    async fn cdc9eec_download_app_update_fails_fast_and_clears_staged_settings_without_signing_key() {
        let (state, _dir) = AppState::new_for_test().await;

        // Seed stale staged update settings before invoking download_app_update_impl.
        state
            .db
            .set_setting(
                "update_download_url",
                "https://github.com/warior456/p2pstud/releases/download/v0.1.99/p2pstud.exe",
            )
            .unwrap();
        state.db.set_setting("update_pending", "true").unwrap();
        state
            .db
            .set_setting("update_installer_path", "/tmp/stale-installer.exe")
            .unwrap();
        state
            .db
            .set_setting("update_installer_hash", "deadbeef")
            .unwrap();
        state
            .db
            .set_setting("update_installer_sig", "cafebabe")
            .unwrap();
        state
            .db
            .set_setting("update_installer_sha256", "01234567")
            .unwrap();

        // In unsigned test builds (P2PSTUD_RELEASE_SIGNING_PUBKEY unset), download_app_update_impl
        // must fail fast without touching the network and clear all staged installer settings.
        if RELEASE_SIGNING_PUBKEY.filter(|s| !s.trim().is_empty()).is_none() {
            let err = download_app_update_impl(&state, &state.data_dir, None)
                .await
                .unwrap_err();
            assert!(
                err.contains("P2PSTUD_RELEASE_SIGNING_PUBKEY"),
                "expected pinned signing key error, got: {err}"
            );
            assert_eq!(
                state.db.get_setting("update_pending").unwrap().as_deref(),
                Some("false")
            );
            assert!(state.db.get_setting("update_installer_path").unwrap().is_none());
            assert!(state.db.get_setting("update_installer_hash").unwrap().is_none());
            assert!(state.db.get_setting("update_installer_sig").unwrap().is_none());
            assert!(state.db.get_setting("update_installer_sha256").unwrap().is_none());
        }
    }
}
