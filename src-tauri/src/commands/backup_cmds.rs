// src-tauri/src/commands/backup_cmds.rs
// Full workspace backup, folder ZIP export, restore, and non-intrusive update management.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::commands::sanitize_ipc_error;
use crate::storage::hosting_worker::is_blob_cached;
use crate::storage::db::Database;
use crate::AppState;

const ENCRYPTED_KEY_ENTRY_NAME: &str = "iroh_secret.key.enc";
const ENCRYPTED_KEY_MAGIC_PREFIX: &[u8; 7] = b"P2PSKEY";
const ENCRYPTED_KEY_VERSION_V1: u8 = 0x01;
const ENCRYPTED_KEY_HEADER_LEN: usize = 8; // 7-byte magic + 1-byte version
const ENCRYPTED_KEY_SALT_LEN: usize = 16;
const ENCRYPTED_KEY_NONCE_LEN: usize = 12;
const ENCRYPTED_KEY_PLAINTEXT_LEN: usize = 32;
const ENCRYPTED_KEY_TAG_LEN: usize = 16;
const ENCRYPTED_KEY_ENVELOPE_V1_LEN: usize = ENCRYPTED_KEY_HEADER_LEN
    + ENCRYPTED_KEY_SALT_LEN
    + ENCRYPTED_KEY_NONCE_LEN
    + ENCRYPTED_KEY_PLAINTEXT_LEN
    + ENCRYPTED_KEY_TAG_LEN;
const MIN_BACKUP_PASSPHRASE_LEN: usize = 12;

/// RAII wrapper that guarantees sensitive byte buffers are zeroized on drop
/// across both success and error paths.
struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        crate::p2p::identity::zeroize_bytes(&mut self.0);
    }
}

/// RAII wrapper for fixed-size 32-byte derived symmetric keys.
struct ZeroizingKey([u8; 32]);

impl ZeroizingKey {
    fn new_output_buffer() -> Self {
        Self(std::array::from_fn(|_| u8::default()))
    }

    fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for ZeroizingKey {
    fn drop(&mut self) {
        crate::p2p::identity::zeroize_bytes(&mut self.0);
    }
}

/// Derive a 32-byte symmetric key from a user passphrase and 16-byte random salt
/// using Argon2id (64 MiB memory, 3 iterations, 4 lanes), matching `p2p/rendezvous.rs`.
fn derive_backup_identity_key(
    passphrase: &[u8],
    salt: &[u8; ENCRYPTED_KEY_SALT_LEN],
) -> Result<ZeroizingKey, String> {
    let params = argon2::Params::new(65_536, 3, 4, Some(32))
        .map_err(|e| sanitize_ipc_error("Configure backup key derivation", e))?;
    let kdf = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params,
    );
    let mut derived = ZeroizingKey::new_output_buffer();
    kdf.hash_password_into(passphrase, salt, &mut derived.0)
        .map_err(|_| "Failed to derive encryption key from backup passphrase.".to_string())?;
    Ok(derived)
}

/// Encrypt a 32-byte Ed25519 identity key into a versioned ChaCha20-Poly1305 envelope:
/// `[7-byte magic "P2PSKEY"][1-byte version 0x01][16-byte salt][12-byte nonce][48-byte ciphertext+tag]`
/// with the 36-byte header authenticated as AAD.
fn encrypt_identity_key_envelope(secret_key: &[u8], passphrase: &[u8]) -> Result<Vec<u8>, String> {
    if secret_key.len() != ENCRYPTED_KEY_PLAINTEXT_LEN {
        return Err("Node identity key must be exactly 32 bytes.".to_string());
    }

    let mut rng = rand::rng();
    let salt: [u8; ENCRYPTED_KEY_SALT_LEN] = rng.random();
    let nonce_bytes: [u8; ENCRYPTED_KEY_NONCE_LEN] = rng.random();

    let derived = derive_backup_identity_key(passphrase, &salt)?;
    let cipher = ChaCha20Poly1305::new_from_slice(derived.as_bytes())
        .map_err(|_| "Failed to initialize backup cipher.".to_string())?;

    let mut envelope = Vec::with_capacity(ENCRYPTED_KEY_ENVELOPE_V1_LEN);
    envelope.extend_from_slice(ENCRYPTED_KEY_MAGIC_PREFIX);
    envelope.push(ENCRYPTED_KEY_VERSION_V1);
    envelope.extend_from_slice(&salt);
    envelope.extend_from_slice(&nonce_bytes);

    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: secret_key,
                aad: &envelope,
            },
        )
        .map_err(|_| "Failed to encrypt identity key.".to_string())?;

    envelope.extend_from_slice(&ciphertext);
    debug_assert_eq!(envelope.len(), ENCRYPTED_KEY_ENVELOPE_V1_LEN);
    Ok(envelope)
}

/// Decrypt and authenticate a versioned `iroh_secret.key.enc` envelope, returning
/// the strictly 32-byte plaintext secret key wrapped in `ZeroizingBytes`.
fn decrypt_identity_key_envelope(
    envelope: &[u8],
    passphrase: &[u8],
) -> Result<ZeroizingBytes, String> {
    if envelope.len() < ENCRYPTED_KEY_HEADER_LEN
        || &envelope[..ENCRYPTED_KEY_MAGIC_PREFIX.len()] != ENCRYPTED_KEY_MAGIC_PREFIX
    {
        return Err("Invalid encrypted identity key format in backup archive.".to_string());
    }
    if envelope[ENCRYPTED_KEY_MAGIC_PREFIX.len()] != ENCRYPTED_KEY_VERSION_V1 {
        return Err("Unsupported encrypted identity key format version.".to_string());
    }
    if envelope.len() != ENCRYPTED_KEY_ENVELOPE_V1_LEN {
        return Err("Corrupted encrypted identity key envelope in backup archive.".to_string());
    }

    let salt_start = ENCRYPTED_KEY_HEADER_LEN;
    let nonce_start = salt_start + ENCRYPTED_KEY_SALT_LEN;
    let ciphertext_start = nonce_start + ENCRYPTED_KEY_NONCE_LEN;

    let salt: &[u8; ENCRYPTED_KEY_SALT_LEN] = envelope[salt_start..nonce_start]
        .try_into()
        .map_err(|_| "Corrupted encrypted identity key envelope in backup archive.".to_string())?;
    let nonce = Nonce::from_slice(&envelope[nonce_start..ciphertext_start]);
    let aad = &envelope[..ciphertext_start];
    let ciphertext = &envelope[ciphertext_start..];

    let derived = derive_backup_identity_key(passphrase, salt)?;
    let cipher = ChaCha20Poly1305::new_from_slice(derived.as_bytes())
        .map_err(|_| "Failed to initialize backup cipher.".to_string())?;

    let plaintext = cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| {
            "Failed to decrypt identity key: incorrect passphrase or corrupted backup.".to_string()
        })?;

    let decrypted = ZeroizingBytes::new(plaintext);
    if decrypted.len() != ENCRYPTED_KEY_PLAINTEXT_LEN {
        return Err("Decrypted identity key has invalid length (expected 32 bytes).".to_string());
    }
    Ok(decrypted)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupArchiveInfo {
    pub has_database: bool,
    pub has_encrypted_identity: bool,
    pub has_legacy_identity: bool,
}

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

async fn pick_zip_save_dialog(
    state: &AppState,
    default_name: &str,
    title: &str,
    purpose: crate::ApprovalPurpose,
) -> Result<Option<String>, String> {
    let file = rfd::AsyncFileDialog::new()
        .add_filter("ZIP Archives", &["zip"])
        .set_file_name(default_name)
        .set_title(title)
        .save_file()
        .await;

    if let Some(h) = file {
        let p = h.path().to_string_lossy().to_string();
        state.approve_path_for(purpose, &p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Prompt native save dialog for exporting workspace backup archive.
#[tauri::command]
pub async fn pick_backup_save_dialog(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let now = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let default_name = format!("p2pstud_backup_{now}.zip");
    pick_zip_save_dialog(
        &state,
        &default_name,
        "Export Workspace Backup ZIP",
        crate::ApprovalPurpose::WriteBackupExport,
    )
    .await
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
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Create a secure backup ZIP of the SQLite catalog database and, when an optional
/// passphrase is provided, an Argon2id + ChaCha20-Poly1305 encrypted `iroh_secret.key.enc`.
/// NEVER exports the raw unencrypted `iroh_secret.key` private identity key.
/// SECURITY (AUDIT-39, TRACK-7): Requires native save-dialog approval for ALL paths,
/// excludes unencrypted private keys, and streams `p2pstud.db` in 64 KB chunks.
#[tauri::command]
pub async fn export_app_backup(
    dest_path: String,
    identity_passphrase: Option<String>,
    _app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    export_app_backup_with_identity_impl(&state, dest_path, identity_passphrase).await
}

#[cfg(test)]
pub(crate) async fn export_app_backup_impl(
    state: &AppState,
    dest_path: String,
) -> Result<String, String> {
    export_app_backup_with_identity_impl(state, dest_path, None).await
}

pub(crate) async fn export_app_backup_with_identity_impl(
    state: &AppState,
    dest_path: String,
    identity_passphrase: Option<String>,
) -> Result<String, String> {
    let passphrase_buf = match identity_passphrase {
        Some(passphrase) => {
            let char_count = passphrase.chars().count();
            let is_blank = passphrase.trim().is_empty();
            let buf = ZeroizingBytes::new(passphrase.into_bytes());
            if char_count < MIN_BACKUP_PASSPHRASE_LEN || is_blank {
                return Err(format!(
                    "Identity backup passphrase must be at least {MIN_BACKUP_PASSPHRASE_LEN} characters long."
                ));
            }
            Some(buf)
        }
        None => None,
    };

    if dest_path.contains('\0') {
        return Err("Invalid destination path: contains null byte".to_string());
    }
    if dest_path.contains("..") {
        return Err("Directory traversal '..' detected in destination path".to_string());
    }
    // Single purpose-scoped native-dialog approval check covering all backup export destinations (AUDIT-39, F-10).
    let Some(approved_at) =
        state.consume_approved_path_with_timestamp(crate::ApprovalPurpose::WriteBackupExport, &dest_path)
    else {
        return Err("Security restriction: Backup destination path must be selected via the native save dialog.".to_string());
    };

    let active_secret = state.db.active_network_secret();
    let db_path = state.db.get_network_db_path(&active_secret);
    let data_dir = state.data_dir.clone();

    let dest = PathBuf::from(&dest_path);
    let dest_clone = dest.clone();
    let db_for_checkpoint = state.db.clone();
    let include_identity = passphrase_buf.is_some();

    let export_outcome = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if !db_path.exists() {
            return Err("Active workspace database file not found".to_string());
        }

        // Encrypt the node identity key BEFORE creating the destination ZIP archive so
        // missing/invalid key errors never leave a partial backup file on disk.
        let encrypted_key_envelope = if let Some(passphrase) = passphrase_buf {
            let key_path = data_dir.join("iroh_secret.key");
            if !key_path.exists() || !key_path.is_file() {
                return Err("Node identity key file (iroh_secret.key) not found".to_string());
            }
            let raw_key = ZeroizingBytes::new(
                std::fs::read(&key_path)
                    .map_err(|e| sanitize_ipc_error("Read node identity key for backup", e))?,
            );
            if raw_key.len() != ENCRYPTED_KEY_PLAINTEXT_LEN {
                return Err("Node identity key file has invalid length (expected 32 bytes)".to_string());
            }
            Some(encrypt_identity_key_envelope(
                raw_key.as_slice(),
                passphrase.as_slice(),
            )?)
        } else {
            None
        };

        if let Some(parent) = dest_clone.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // 1. Snapshot active database into an owner-private temporary SQLite file via the
        // online backup API and scrub plaintext `network_secret` / untrusted settings so
        // portable backup ZIPs never export workspace passphrases (MEDIUM-3).
        let temp_parent = db_path.parent().unwrap_or_else(|| Path::new("."));
        let tmp_snapshot = tempfile::Builder::new()
            .prefix(".p2pstud_export.")
            .suffix(".db")
            .tempfile_in(temp_parent)
            .map_err(|e| sanitize_ipc_error("Stage backup snapshot", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp_snapshot
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| sanitize_ipc_error("Secure backup snapshot", e))?;
        }
        #[cfg(windows)]
        {
            crate::p2p::identity::restrict_file_to_current_user(tmp_snapshot.path())
                .map_err(|e| sanitize_ipc_error("Secure backup snapshot", e))?;
        }
        let snapshot_path = tmp_snapshot.into_temp_path();
        {
            let mut snap_conn = rusqlite::Connection::open(&snapshot_path)
                .map_err(|e| sanitize_ipc_error("Open backup snapshot database", e))?;
            {
                let src_conn = db_for_checkpoint.lock();
                let _ = src_conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
                let backup = rusqlite::backup::Backup::new(&src_conn, &mut snap_conn)
                    .map_err(|e| sanitize_ipc_error("Initialize catalog backup snapshot", e))?;
                backup
                    .run_to_completion(50, std::time::Duration::from_millis(5), None)
                    .map_err(|e| sanitize_ipc_error("Copy catalog backup snapshot", e))?;
            }
            let _ = snap_conn.execute(
                "DELETE FROM settings WHERE key IN ('network_secret', 'relay_url', 'rendezvous_url', 'network_profile_override', 'auto_host_public_files')",
                [],
            );
            let _ = snap_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }

        let file = File::create(&dest_clone)
            .map_err(|e| sanitize_ipc_error("Create backup archive", e))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        // SECURITY (TRACK-7, MEDIUM-3): Never export raw unencrypted `iroh_secret.key` or
        // plaintext `network_secret` into portable backups. Stream the scrubbed snapshot in 64 KB chunks.
        let mut db_file = File::open(&snapshot_path)
            .map_err(|e| sanitize_ipc_error("Open catalog database for backup", e))?;
        zip.start_file("p2pstud.db", options)
            .map_err(|e| sanitize_ipc_error("Write catalog database to backup", e))?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = db_file
                .read(&mut buf)
                .map_err(|e| sanitize_ipc_error("Read catalog database for backup", e))?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| sanitize_ipc_error("Write catalog database to backup", e))?;
        }

        if let Some(envelope) = encrypted_key_envelope {
            let enc_options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file(ENCRYPTED_KEY_ENTRY_NAME, enc_options)
                .map_err(|e| sanitize_ipc_error("Write encrypted identity key to backup", e))?;
            zip.write_all(&envelope)
                .map_err(|e| sanitize_ipc_error("Write encrypted identity key to backup", e))?;
        }

        zip.finish()
            .map_err(|e| sanitize_ipc_error("Finalize backup archive", e))?;
        Ok(())
    })
    .await
    .map_err(|e| sanitize_ipc_error("Export backup archive", e))
    .and_then(|res| res);

    if let Err(err) = export_outcome {
        // Re-approve the previously approved destination path on retryable export failure
        // preserving its original approval timestamp so the F-10 120s TTL is never extended.
        state.reapprove_path_for_at(
            crate::ApprovalPurpose::WriteBackupExport,
            &dest_path,
            approved_at,
        );
        return Err(err);
    }

    tracing::info!(
        dest = %dest.display(),
        include_identity,
        "Exported app backup archive successfully"
    );
    Ok(dest.to_string_lossy().to_string())
}

/// Inspect a selected backup ZIP archive before restore so the UI can determine whether
/// to prompt for a decryption passphrase (`iroh_secret.key.enc`) without consuming the
/// single-use `ReadBackupRestore` approval.
#[tauri::command]
pub async fn inspect_app_backup(
    file_path: String,
    state: State<'_, AppState>,
) -> Result<BackupArchiveInfo, String> {
    inspect_app_backup_impl(&state, file_path).await
}

pub(crate) async fn inspect_app_backup_impl(
    state: &AppState,
    file_path: String,
) -> Result<BackupArchiveInfo, String> {
    if !state.is_path_approved_for(crate::ApprovalPurpose::ReadBackupRestore, &file_path) {
        return Err("Security restriction: Backup file path must be selected via the native file picker.".to_string());
    }

    tokio::task::spawn_blocking(move || -> Result<BackupArchiveInfo, String> {
        let path = Path::new(&file_path);
        if !path.exists() || !path.is_file() {
            return Err("Selected backup file does not exist".to_string());
        }

        let file = File::open(path).map_err(|e| sanitize_ipc_error("Open backup file", e))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| sanitize_ipc_error("Read backup ZIP archive", e))?;
        if archive.has_duplicate_names() {
            return Err("Invalid backup archive: duplicate entry detected".to_string());
        }

        let mut info = BackupArchiveInfo {
            has_database: false,
            has_encrypted_identity: false,
            has_legacy_identity: false,
        };

        for i in 0..archive.len().min(100) {
            let entry = archive
                .by_index(i)
                .map_err(|e| sanitize_ipc_error("Read backup archive entry", e))?;
            if crate::commands::file_cmds::is_zip_entry_symlink(&entry) {
                return Err("Invalid backup archive: symlink entries are not permitted".to_string());
            }
            let entry_name = match entry.name() {
                Ok(n) => n,
                Err(_) => continue,
            };
            match entry_name.as_ref() {
                "p2pstud.db" => info.has_database = true,
                ENCRYPTED_KEY_ENTRY_NAME => info.has_encrypted_identity = true,
                "iroh_secret.key" => info.has_legacy_identity = true,
                _ => {}
            }
        }

        if !info.has_database {
            return Err("Invalid backup archive: missing 'p2pstud.db' catalog database".to_string());
        }
        if info.has_encrypted_identity && info.has_legacy_identity {
            return Err(
                "Invalid backup archive: contains both encrypted and legacy identity keys"
                    .to_string(),
            );
        }
        Ok(info)
    })
    .await
    .map_err(|e| sanitize_ipc_error("Inspect backup archive", e))?
}

/// Re-apply locally preserved `blocked_blobs` entries after restoring a backup database
/// and remove any restored `local_blobs` catalog rows matching those blocked hashes.
fn restore_preserved_blocked_blobs(
    db: &Database,
    preserved_blocked: &[crate::storage::blob_tracker::BlockedBlobRecord],
) -> rusqlite::Result<()> {
    if preserved_blocked.is_empty() {
        return Ok(());
    }
    let conn = db.lock();
    for entry in preserved_blocked {
        conn.execute(
            "INSERT OR IGNORE INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)",
            rusqlite::params![entry.hash, entry.blocked_at, entry.reason],
        )?;
        conn.execute(
            "DELETE FROM local_blobs WHERE hash = ?1",
            rusqlite::params![entry.hash],
        )?;
    }
    Ok(())
}

enum RestoreFailure {
    RetryablePassphrase(String),
    Fatal(String),
}

/// Restore database and (when present and not skipped) identity key from a previously exported
/// backup archive. Supports passphrase-encrypted `iroh_secret.key.enc`, catalog-only archives,
/// and legacy `iroh_secret.key` archives.
/// SECURITY (AUDIT-51): Runs blocking ZIP/DB/Argon2id work in `spawn_blocking`, enforces ZIP
/// compression ratio and symlink checks, validates decrypted key is strictly 32 bytes before
/// mutating active DB or key file, installs with `0600` / Windows ACLs, and strips untrusted settings.
#[tauri::command]
pub async fn restore_app_backup(
    file_path: String,
    identity_passphrase: Option<String>,
    skip_identity: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| sanitize_ipc_error("Resolve app data directory", e))?;
    restore_app_backup_with_options_impl(
        &state,
        data_dir,
        file_path,
        identity_passphrase,
        skip_identity.unwrap_or(false),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn restore_app_backup_impl(
    state: &AppState,
    data_dir: PathBuf,
    file_path: String,
) -> Result<String, String> {
    restore_app_backup_with_options_impl(state, data_dir, file_path, None, false).await
}

pub(crate) async fn restore_app_backup_with_options_impl(
    state: &AppState,
    data_dir: PathBuf,
    file_path: String,
    identity_passphrase: Option<String>,
    skip_identity: bool,
) -> Result<String, String> {
    let passphrase_buf = identity_passphrase.map(|p| ZeroizingBytes::new(p.into_bytes()));

    // SECURITY (AUDIT-09, F-10): Backup archive to restore must come from pick_backup_restore_dialog.
    let Some(approved_at) =
        state.consume_approved_path_with_timestamp(crate::ApprovalPurpose::ReadBackupRestore, &file_path)
    else {
        return Err("Security restriction: Backup file path must be selected via the native file picker.".to_string());
    };

    let db = state.db.clone();
    let active_db_path = db.get_network_db_path(&db.active_network_secret());
    let file_path_for_task = file_path.clone();

    let restore_outcome = tokio::task::spawn_blocking(move || -> Result<bool, RestoreFailure> {
        let path = Path::new(&file_path_for_task);
        if !path.exists() || !path.is_file() {
            return Err(RestoreFailure::Fatal(
                "Selected backup file does not exist".to_string(),
            ));
        }

        let file = File::open(path)
            .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Open backup file", e)))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Read backup ZIP archive", e)))?;
        if archive.has_duplicate_names() {
            return Err(RestoreFailure::Fatal(
                "Invalid backup archive: duplicate entry detected".to_string(),
            ));
        }

        let mut db_entry_index: Option<usize> = None;
        let mut encrypted_key_bytes: Option<Vec<u8>> = None;
        let mut legacy_key_bytes: Option<ZeroizingBytes> = None;

        const MAX_BACKUP_DB_BYTES: u64 = 512 * 1024 * 1024; // 512 MB
        const MAX_BACKUP_KEY_BYTES: u64 = 64; // Ed25519 secret key is strictly 32 bytes
        const MAX_BACKUP_ENCRYPTED_KEY_BYTES: u64 = 256; // Versioned v1 envelope is 84 bytes
        const MAX_BACKUP_ZIP_RATIO: u64 = 100;

        // First pass: validate entries (symlink/duplicate checks) and extract small key payloads
        // BEFORE staging the potentially 512 MB database file, so a wrong passphrase never wastes
        // disk I/O.
        for i in 0..archive.len().min(100) {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Read backup archive entry", e)))?;
            if crate::commands::file_cmds::is_zip_entry_symlink(&entry) {
                return Err(RestoreFailure::Fatal(
                    "Invalid backup archive: symlink entries are not permitted".to_string(),
                ));
            }
            let entry_name = match entry.name() {
                Ok(n) => n.to_string(),
                Err(_) => continue,
            };

            if entry_name == "p2pstud.db" {
                if db_entry_index.is_some() {
                    return Err(RestoreFailure::Fatal(
                        "Invalid backup archive: duplicate 'p2pstud.db' entry detected".to_string(),
                    ));
                }
                db_entry_index = Some(i);
            } else if entry_name == ENCRYPTED_KEY_ENTRY_NAME {
                if encrypted_key_bytes.is_some() {
                    return Err(RestoreFailure::Fatal(
                        "Invalid backup archive: duplicate 'iroh_secret.key.enc' entry detected"
                            .to_string(),
                    ));
                }
                let mut buf = Vec::new();
                (&mut entry)
                    .take(MAX_BACKUP_ENCRYPTED_KEY_BYTES + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Read encrypted backup identity key",
                            e,
                        ))
                    })?;
                if buf.len() as u64 > MAX_BACKUP_ENCRYPTED_KEY_BYTES {
                    return Err(RestoreFailure::Fatal(
                        "Invalid backup archive: 'iroh_secret.key.enc' exceeds maximum size"
                            .to_string(),
                    ));
                }
                encrypted_key_bytes = Some(buf);
            } else if entry_name == "iroh_secret.key" {
                if legacy_key_bytes.is_some() {
                    return Err(RestoreFailure::Fatal(
                        "Invalid backup archive: duplicate 'iroh_secret.key' entry detected"
                            .to_string(),
                    ));
                }
                let mut buf = Vec::new();
                if let Err(e) = (&mut entry)
                    .take(MAX_BACKUP_KEY_BYTES + 1)
                    .read_to_end(&mut buf)
                {
                    crate::p2p::identity::zeroize_bytes(&mut buf);
                    return Err(RestoreFailure::Fatal(sanitize_ipc_error(
                        "Read backup identity key",
                        e,
                    )));
                }
                let zeroizing_buf = ZeroizingBytes::new(buf);
                if zeroizing_buf.len() != ENCRYPTED_KEY_PLAINTEXT_LEN {
                    return Err(RestoreFailure::Fatal(
                        "Invalid backup archive: 'iroh_secret.key' must be exactly 32 bytes"
                            .to_string(),
                    ));
                }
                legacy_key_bytes = Some(zeroizing_buf);
            }
        }

        let Some(db_idx) = db_entry_index else {
            return Err(RestoreFailure::Fatal(
                "Invalid backup archive: missing 'p2pstud.db' catalog database".to_string(),
            ));
        };

        if encrypted_key_bytes.is_some() && legacy_key_bytes.is_some() {
            return Err(RestoreFailure::Fatal(
                "Invalid backup archive: contains both encrypted and legacy identity keys"
                    .to_string(),
            ));
        }

        // Decrypt and validate encrypted identity key BEFORE staging the database or modifying
        // the active database / existing `iroh_secret.key`, so a wrong or missing passphrase
        // never wastes disk I/O or corrupts state.
        let key_bytes: Option<ZeroizingBytes> = if let Some(enc_envelope) = encrypted_key_bytes {
            if skip_identity {
                None
            } else {
                let Some(ref pass) = passphrase_buf else {
                    return Err(RestoreFailure::RetryablePassphrase(
                        "This backup includes an encrypted identity key. Please enter the backup passphrase or choose a catalog-only restore.".to_string(),
                    ));
                };
                if pass.as_slice().is_empty() {
                    return Err(RestoreFailure::RetryablePassphrase(
                        "This backup includes an encrypted identity key. Please enter the backup passphrase or choose a catalog-only restore.".to_string(),
                    ));
                }
                let decrypted = decrypt_identity_key_envelope(&enc_envelope, pass.as_slice())
                    .map_err(RestoreFailure::RetryablePassphrase)?;
                Some(decrypted)
            }
        } else if skip_identity {
            None
        } else {
            legacy_key_bytes
        };

        // Drop passphrase buffer eagerly as soon as key derivation/decryption is complete.
        drop(passphrase_buf);

        // Second pass: stream `p2pstud.db` directly into an exclusive private tempfile
        // (0o600 / current-user ACL) in 64 KB chunks instead of buffering 512 MB in RAM.
        let staging_tmp: tempfile::TempPath = {
            let mut entry = archive
                .by_index(db_idx)
                .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Read backup database entry", e)))?;
            let compressed_size = entry.compressed_size();
            let mut tmp = tempfile::Builder::new()
                .prefix(".p2pstud_restore.")
                .suffix(".tmp")
                .tempfile_in(&data_dir)
                .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Stage restored database", e)))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tmp.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Secure restored database staging file",
                            e,
                        ))
                    })?;
            }
            #[cfg(windows)]
            {
                crate::p2p::identity::restrict_file_to_current_user(tmp.path()).map_err(|e| {
                    RestoreFailure::Fatal(sanitize_ipc_error(
                        "Secure restored database staging file",
                        e,
                    ))
                })?;
            }
            let mut bounded = crate::commands::file_cmds::BoundedRatioReader::new(
                &mut entry,
                MAX_BACKUP_DB_BYTES,
                compressed_size,
                MAX_BACKUP_ZIP_RATIO,
                1024 * 1024,
            );
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = bounded
                    .read(&mut buf)
                    .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Read backup database entry", e)))?;
                if n == 0 {
                    break;
                }
                tmp.as_file_mut()
                    .write_all(&buf[..n])
                    .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Stage restored database", e)))?;
            }
            tmp.as_file_mut()
                .flush()
                .and_then(|_| tmp.as_file().sync_all())
                .map_err(|e| RestoreFailure::Fatal(sanitize_ipc_error("Stage restored database", e)))?;
            // Close the write handle before opening with SQLite to avoid Windows sharing violations.
            tmp.into_temp_path()
        };

        // Safety backup of existing active database before restoring (F-10: owner-only ACLs
        // applied before writing so sensitive catalog metadata is never exposed with inherited ACLs).
        let backup_bak = active_db_path.with_extension("db.bak");
        if active_db_path.exists() {
            if let Ok(mut tmp_bak) = tempfile::Builder::new()
                .prefix(".p2pstud_bak.")
                .suffix(".tmp")
                .tempfile_in(&data_dir)
            {
                let acl_ok = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        tmp_bak
                            .as_file()
                            .set_permissions(std::fs::Permissions::from_mode(0o600))
                            .is_ok()
                    }
                    #[cfg(windows)]
                    {
                        crate::p2p::identity::restrict_file_to_current_user(tmp_bak.path()).is_ok()
                    }
                    #[cfg(not(any(unix, windows)))]
                    {
                        true
                    }
                };
                if acl_ok {
                    if let Ok(mut src_db) = std::fs::File::open(&active_db_path) {
                        if std::io::copy(&mut src_db, tmp_bak.as_file_mut()).is_ok()
                            && tmp_bak.as_file().sync_all().is_ok()
                        {
                            let _ = tmp_bak.into_temp_path().persist(&backup_bak);
                        }
                    }
                }
            }
        }

        // Snapshot local blocklist entries so restoring a backup cannot silently unblock
        // files the user previously marked as harmful/unwanted (schema: hash, blocked_at, reason).
        // Fail closed on SQL error instead of silently continuing with an empty snapshot.
        let preserved_blocked = crate::storage::blob_tracker::list_blocked_blobs_detailed(&db)
            .map_err(|e| {
                RestoreFailure::Fatal(sanitize_ipc_error(
                    "Preserve local blocklist before restore",
                    e,
                ))
            })?;

        {
            // Verify SQLite integrity of restored database before applying
            {
                let staging_conn = rusqlite::Connection::open(&staging_tmp).map_err(|e| {
                    RestoreFailure::Fatal(sanitize_ipc_error(
                        "Open restored SQLite database",
                        e,
                    ))
                })?;
                let integrity: String = staging_conn
                    .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Verify restored database integrity",
                            e,
                        ))
                    })?;
                if integrity != "ok" {
                    return Err(RestoreFailure::Fatal(
                        "Restored database failed integrity check".to_string(),
                    ));
                }

                // Safely apply using SQLite online backup API into active connection
                let mut target_conn = db.lock();
                let backup = rusqlite::backup::Backup::new(&staging_conn, &mut target_conn)
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error("Initialize database restore", e))
                    })?;
                backup
                    .run_to_completion(10, std::time::Duration::from_millis(10), None)
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Apply restored database pages",
                            e,
                        ))
                    })?;
            }
            drop(staging_tmp);

            // Apply any pending schema migrations on the restored database immediately
            // and re-apply previously blocked hashes.
            db.ensure_migrations_current().map_err(|e| {
                RestoreFailure::Fatal(sanitize_ipc_error("Migrate restored database", e))
            })?;
            restore_preserved_blocked_blobs(&db, &preserved_blocked).map_err(|e| {
                RestoreFailure::Fatal(sanitize_ipc_error(
                    "Restore local blocklist after backup restore",
                    e,
                ))
            })?;

            // SECURITY (AUDIT-03, AUDIT-51): Strip untrusted updater, stealth, relay, auto-host,
            // and custom storage directory keys IMMEDIATELY after applying the restored DB and
            // BEFORE installing `iroh_secret.key`, so a key-install error can never leave
            // unscrubbed untrusted settings in the active database.
            clear_all_untrusted_restored_settings(&db);
        }

        let restored_identity = if let Some(key_data) = key_bytes {
            let current_key_path = data_dir.join("iroh_secret.key");
            let mut tmp_key = tempfile::Builder::new()
                .prefix(".iroh_secret_restore.")
                .suffix(".tmp")
                .tempfile_in(&data_dir)
                .map_err(|e| {
                    RestoreFailure::Fatal(sanitize_ipc_error("Create restored identity key", e))
                })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tmp_key
                    .as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Secure restored identity key",
                            e,
                        ))
                    })?;
            }
            #[cfg(windows)]
            {
                crate::p2p::identity::restrict_file_to_current_user(tmp_key.path()).map_err(
                    |e| {
                        RestoreFailure::Fatal(sanitize_ipc_error(
                            "Restrict restored identity key permissions",
                            e,
                        ))
                    },
                )?;
            }
            let write_res = tmp_key
                .as_file_mut()
                .write_all(key_data.as_slice())
                .and_then(|_| tmp_key.as_file().sync_all());
            drop(key_data);
            write_res.map_err(|e| {
                RestoreFailure::Fatal(sanitize_ipc_error("Write restored identity key", e))
            })?;
            tmp_key
                .into_temp_path()
                .persist(&current_key_path)
                .map_err(|e| {
                    RestoreFailure::Fatal(sanitize_ipc_error(
                        "Install restored identity key",
                        e.error,
                    ))
                })?;
            #[cfg(unix)]
            if let Ok(dir) = std::fs::File::open(&data_dir) {
                let _ = dir.sync_all();
            }
            true
        } else {
            false
        };

        Ok(restored_identity)
    })
    .await
    .map_err(|e| sanitize_ipc_error("Restore backup archive", e))?;

    let restored_identity = match restore_outcome {
        Ok(restored_identity) => restored_identity,
        Err(RestoreFailure::RetryablePassphrase(msg)) => {
            // Re-approve the selected path preserving its original approval timestamp so
            // retryable passphrase failures never extend the F-10 120s TTL window.
            state.reapprove_path_for_at(
                crate::ApprovalPurpose::ReadBackupRestore,
                &file_path,
                approved_at,
            );
            return Err(msg);
        }
        Err(RestoreFailure::Fatal(msg)) => return Err(msg),
    };

    tracing::info!(restored_identity, "Workspace backup successfully restored");
    if restored_identity {
        Ok("Backup restored successfully (catalog database and identity key). Please restart the application to reload the restored catalog and identity.".to_string())
    } else {
        Ok("Backup restored successfully (catalog database only — your current node identity key was kept). Please restart the application to reload the restored catalog.".to_string())
    }
}

fn collect_folder_blobs(
    db: &crate::storage::db::Database,
    virtual_path: &str,
) -> Result<(String, Vec<crate::storage::blob_tracker::BlobRecord>), String> {
    let clean = virtual_path.trim().trim_matches('/');
    let prefix = if clean.is_empty() {
        String::new()
    } else {
        format!("{clean}/")
    };

    let blobs = crate::storage::blob_tracker::list_all_blobs(db)
        .map_err(|e| sanitize_ipc_error("Read folder catalog", e))?;

    let folder_blobs = blobs
        .into_iter()
        .filter(|b| match &b.name {
            Some(n) => prefix.is_empty() || n.starts_with(&prefix),
            None => false,
        })
        .collect();

    Ok((prefix, folder_blobs))
}

/// Prompt native save dialog for exporting a virtual folder as a ZIP archive.
#[tauri::command]
pub async fn pick_folder_export_save_dialog(
    default_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let name = default_name.unwrap_or_else(|| "folder_export.zip".to_string());
    pick_zip_save_dialog(
        &state,
        &name,
        "Save Folder ZIP Archive",
        crate::ApprovalPurpose::WriteFolderExport,
    )
    .await
}

/// Calculate how many files in a folder are cached locally vs need to be fetched from peers.
#[tauri::command]
pub async fn export_folder_zip_preflight(
    virtual_path: String,
    state: State<'_, AppState>,
) -> Result<ExportPreflightInfo, String> {
    export_folder_zip_preflight_impl(&state, virtual_path).await
}

pub(crate) async fn export_folder_zip_preflight_impl(
    state: &AppState,
    virtual_path: String,
) -> Result<ExportPreflightInfo, String> {
    let (_prefix, folder_blobs) = collect_folder_blobs(&state.db, &virtual_path)?;

    let store = match state.snapshot_engine().await {
        Some(engine) => engine.store,
        None => state
            .snapshot_store()
            .await
            .ok_or("Iroh engine not yet started")?,
    };

    let mut locally_available = 0u32;
    let mut needs_download = 0u32;
    let mut total_size_bytes = 0u64;

    for b in folder_blobs {
        total_size_bytes += b.size_bytes;
        let mut is_local = false;
        if let Ok(hash) = b.hash.parse::<iroh_blobs::Hash>() {
            is_local = is_blob_cached(&store, &hash).await;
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

/// Attempt to download an uncached cloud-only blob from known swarm peers (owner first,
/// then recorded seeders) into the local `FsStore` for folder ZIP export.
async fn try_download_blob_into_store_for_export(
    state: &AppState,
    engine: &crate::p2p::engine::IrohEngine,
    hash_str: &str,
    parsed_hash: iroh_blobs::Hash,
    owner_node_id: Option<&str>,
) -> bool {
    let hash_lower = hash_str.to_ascii_lowercase();
    let my_node_id = engine.node_id().to_string();

    let mut candidates: Vec<String> = Vec::new();
    if let Some(owner) = owner_node_id {
        if !crate::storage::db::is_matching_node_id(owner, &my_node_id) {
            candidates.push(owner.to_string());
        }
    }
    {
        let conn = state.db.lock();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT peer_node_id FROM file_seeds WHERE hash = ?1 AND peer_node_id != ?2 ORDER BY last_seen_at DESC",
        ) {
            if let Ok(rows) =
                stmt.query_map(rusqlite::params![&hash_lower, &my_node_id], |r| {
                    r.get::<_, String>(0)
                })
            {
                for peer in rows.flatten() {
                    if !candidates
                        .iter()
                        .any(|c| crate::storage::db::is_matching_node_id(c, &peer))
                    {
                        candidates.push(peer);
                    }
                }
            }
        };
    }

    for peer in candidates {
        let Ok(peer_id) = peer.parse::<iroh::EndpointId>() else {
            continue;
        };
        crate::p2p::sync::ensure_private_swarm_auth(&engine.endpoint, &state.db, peer_id).await;
        let downloader = engine.store.downloader(&engine.endpoint);
        if matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(120),
                downloader.download(parsed_hash, vec![peer_id]),
            )
            .await,
            Ok(Ok(_))
        ) {
            if let Some(actual_size) =
                crate::storage::hosting_worker::get_cached_blob_size(&engine.store, &parsed_hash)
                    .await
            {
                let _ = crate::storage::blob_tracker::mark_blob_local(&state.db, &hash_lower);
                state.bandwidth.record_download(actual_size);
                state.disk_size_cache.mark_dirty();
                return true;
            }
        }
    }

    false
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

    let (prefix, folder_blobs) = collect_folder_blobs(&state.db, &virtual_path)?;

    // SECURITY (AUDIT-38): Snapshot engine/store handle and drop engine_lock.read() before disk/ZIP I/O.
    // Keep `engine_opt` so cloud-only blobs can be fetched on demand from active swarm peers,
    // while still supporting local-only export when the network engine is offline.
    let engine_opt = state.snapshot_engine().await;
    let store = match engine_opt.as_ref() {
        Some(engine) => engine.store.clone(),
        None => state
            .snapshot_store()
            .await
            .ok_or("Iroh engine not yet started")?,
    };

    let dest = if Path::new(&dest_path).is_absolute() {
        // SECURITY (AUDIT-09, F-10): Absolute folder export destinations must come from pick_folder_export_save_dialog.
        if !state.consume_approved_path_for(crate::ApprovalPurpose::WriteFolderExport, &dest_path) {
            return Err("Security restriction: Export destination path must be selected via the native save dialog.".to_string());
        }
        PathBuf::from(&dest_path)
    } else {
        // SECURITY (TRACK-3): Sanitize relative dest_path via sanitize_virtual_path + safe_join_new
        // to reject Windows ADS (::$DATA), trailing dots/spaces, reserved device names, and Bidi overrides.
        let clean_rel = crate::storage::path_utils::sanitize_virtual_path(&dest_path)
            .map_err(|e| format!("Invalid relative destination path: {e}"))?;
        let base_dir = downloads_dir
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        crate::storage::path_utils::safe_join_new(&base_dir, &clean_rel)
            .map_err(|e| format!("Invalid relative destination path: {e}"))?
    };
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let file = File::create(&dest).map_err(|e| sanitize_ipc_error("Create export ZIP", e))?;
    let zip = std::sync::Arc::new(std::sync::Mutex::new(Some(ZipWriter::new(file))));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    #[derive(Clone, Serialize)]
    struct ExportProgress {
        done: u32,
        total: u32,
    }

    let total = folder_blobs.len() as u32;
    let folder_had_files = !folder_blobs.is_empty();
    let mut done = 0u32;
    let mut exported_count: usize = 0;
    let mut skipped_missing: Vec<String> = Vec::new();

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

        let Ok(hash) = blob.hash.parse::<iroh_blobs::Hash>() else {
            skipped_missing.push(safe_zip_entry);
            continue;
        };

        let mut cached_size =
            crate::storage::hosting_worker::get_cached_blob_size(&store, &hash).await;
        if cached_size.is_none() {
            if let Some(engine) = engine_opt.as_ref() {
                if try_download_blob_into_store_for_export(
                    state,
                    engine,
                    &blob.hash,
                    hash,
                    blob.owner_node_id.as_deref(),
                )
                .await
                {
                    cached_size =
                        crate::storage::hosting_worker::get_cached_blob_size(&store, &hash).await;
                }
            }
        }

        let Some(actual_cached_size) = cached_size else {
            tracing::warn!(
                entry = %safe_zip_entry,
                hash = %blob.hash,
                "Cloud-only file unavailable locally and could not be downloaded from swarm peers during folder ZIP export"
            );
            skipped_missing.push(safe_zip_entry);
            done += 1;
            if let Some(app) = app {
                let _ = app.emit("export-progress", ExportProgress { done, total });
            }
            continue;
        };

        let effective_size = actual_cached_size.max(blob.size_bytes);
        let mut use_buffered = !can_stream_large_export(&safe_zip_entry, effective_size);
        if !use_buffered {
            let mut reader = store.blobs().reader(hash);
            let mut header = [0u8; 4096];
            let mut header_len = 0usize;
            let mut header_read_failed = false;
            while header_len < header.len() {
                match tokio::io::AsyncReadExt::read(&mut reader, &mut header[header_len..]).await {
                    Ok(0) => break,
                    Ok(n) => header_len += n,
                    Err(e) => {
                        tracing::warn!(
                            entry = %safe_zip_entry,
                            error = %e,
                            "Skipping entry after header read failure during streamed folder ZIP export"
                        );
                        header_read_failed = true;
                        break;
                    }
                }
            }
            if header_read_failed {
                skipped_missing.push(safe_zip_entry);
                done += 1;
                continue;
            }
            if header_len > 0 {
                if crate::commands::file_cmds::is_executable_masquerading_as_doc(
                    Path::new(&safe_zip_entry),
                    &header[..header_len],
                ) {
                    tracing::warn!(
                        entry = %safe_zip_entry,
                        "Skipping masquerading executable file during streamed folder ZIP export"
                    );
                    continue;
                }
                if !can_stream_export_header(&header[..header_len]) {
                    if effective_size
                        > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES
                    {
                        tracing::warn!(
                            entry = %safe_zip_entry,
                            size_bytes = effective_size,
                            "Skipping oversized image exceeding 100 MB metadata-stripping safety limit during folder ZIP export"
                        );
                        continue;
                    }
                    use_buffered = true;
                } else {
                    let zip_ref = zip.clone();
                    let entry_name = safe_zip_entry.clone();
                    let hdr = header[..header_len].to_vec();
                    let hdr_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let mut guard = zip_ref.lock().map_err(|_| "ZIP writer lock poisoned".to_string())?;
                        let z = guard.as_mut().ok_or_else(|| "ZIP writer already finalized".to_string())?;
                        z.start_file(&entry_name, options)
                            .map_err(|e| sanitize_ipc_error("Add entry to ZIP", e))?;
                        z.write_all(&hdr)
                            .map_err(|e| sanitize_ipc_error("Write entry to ZIP", e))?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| sanitize_ipc_error("ZIP write worker", e))
                    .and_then(|res| res);
                    if let Err(err) = hdr_res {
                        if let Ok(mut guard) = zip.lock() {
                            guard.take();
                        }
                        let _ = std::fs::remove_file(&dest);
                        return Err(err);
                    }

                    let mut chunk = vec![0u8; 64 * 1024];
                    loop {
                        let n = match tokio::io::AsyncReadExt::read(&mut reader, &mut chunk).await {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(e) => {
                                if let Ok(mut guard) = zip.lock() {
                                    guard.take();
                                }
                                let _ = std::fs::remove_file(&dest);
                                return Err(sanitize_ipc_error("Read cached blob stream", e));
                            }
                        };
                        let data = chunk[..n].to_vec();
                        let zip_ref = zip.clone();
                        let write_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                            let mut guard = zip_ref.lock().map_err(|_| "ZIP writer lock poisoned".to_string())?;
                            let z = guard.as_mut().ok_or_else(|| "ZIP writer already finalized".to_string())?;
                            z.write_all(&data)
                                .map_err(|e| sanitize_ipc_error("Write entry to ZIP", e))?;
                            Ok(())
                        })
                        .await
                        .map_err(|e| sanitize_ipc_error("ZIP write worker", e))
                        .and_then(|res| res);
                        if let Err(err) = write_res {
                            if let Ok(mut guard) = zip.lock() {
                                guard.take();
                            }
                            let _ = std::fs::remove_file(&dest);
                            return Err(err);
                        }
                    }
                    exported_count += 1;
                }
            }
        }
        if use_buffered {
            let ext_lower = Path::new(&safe_zip_entry)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let is_image_ext = matches!(
                ext_lower.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif" | "tif" | "tiff"
            );
            if is_image_ext
                && effective_size > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES
            {
                tracing::warn!(
                    entry = %safe_zip_entry,
                    size_bytes = effective_size,
                    "Skipping oversized image exceeding 100 MB metadata-stripping safety limit during folder ZIP export"
                );
                done += 1;
                if let Some(app) = app {
                    let _ = app.emit("export-progress", ExportProgress { done, total });
                }
                continue;
            }
            if effective_size > crate::commands::file_cmds::MAX_IN_MEMORY_READ_BYTES {
                tracing::warn!(
                    entry = %safe_zip_entry,
                    size_bytes = effective_size,
                    "Skipping oversized buffered entry exceeding 256 MB safety limit during folder ZIP export"
                );
                done += 1;
                if let Some(app) = app {
                    let _ = app.emit("export-progress", ExportProgress { done, total });
                }
                continue;
            }
            match store.blobs().get_bytes(hash).await {
                Ok(data_bytes) => {
                    // SECURITY (TRACK-5): Fail closed on masquerading executables/macros and
                    // strictly strip EXIF/GPS/XMP metadata on batch folder ZIP exports.
                    if !data_bytes.is_empty()
                        && crate::commands::file_cmds::is_executable_masquerading_as_doc(
                            Path::new(&safe_zip_entry),
                            &data_bytes,
                        )
                    {
                        tracing::warn!(
                            entry = %safe_zip_entry,
                            "Skipping masquerading executable/macro file during folder ZIP export"
                        );
                        done += 1;
                        if let Some(app) = app {
                            let _ = app.emit("export-progress", ExportProgress { done, total });
                        }
                        continue;
                    }
                    let safe_bytes = if data_bytes.is_empty() {
                        Vec::new()
                    } else {
                        match crate::storage::metadata_stripper::strip_metadata_strict(&data_bytes)
                        {
                            Ok(b) => b,
                            Err(e) => {
                                tracing::warn!(
                                    entry = %safe_zip_entry,
                                    error = %e,
                                    "Skipping malformed image failing EXIF stripping during folder ZIP export"
                                );
                                done += 1;
                                if let Some(app) = app {
                                    let _ = app
                                        .emit("export-progress", ExportProgress { done, total });
                                }
                                continue;
                            }
                        }
                    };
                    let zip_ref = zip.clone();
                    let entry_name = safe_zip_entry.clone();
                    let write_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let mut guard = zip_ref
                            .lock()
                            .map_err(|_| "ZIP writer lock poisoned".to_string())?;
                        let z = guard
                            .as_mut()
                            .ok_or_else(|| "ZIP writer already finalized".to_string())?;
                        z.start_file(&entry_name, options)
                            .map_err(|e| sanitize_ipc_error("Add entry to ZIP", e))?;
                        z.write_all(&safe_bytes)
                            .map_err(|e| sanitize_ipc_error("Write entry to ZIP", e))?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| sanitize_ipc_error("ZIP write worker", e))
                    .and_then(|res| res);
                    if let Err(err) = write_res {
                        if let Ok(mut guard) = zip.lock() {
                            guard.take();
                        }
                        let _ = std::fs::remove_file(&dest);
                        return Err(err);
                    }
                    exported_count += 1;
                }
                Err(_) => {
                    skipped_missing.push(safe_zip_entry);
                }
            }
        }

        done += 1;
        if let Some(app) = app {
            let _ = app.emit("export-progress", ExportProgress { done, total });
        }
    }

    if folder_had_files && (!skipped_missing.is_empty() || exported_count == 0) {
        if let Ok(mut guard) = zip.lock() {
            guard.take();
        }
        let _ = std::fs::remove_file(&dest);
        if !skipped_missing.is_empty() {
            let count = skipped_missing.len();
            let preview: Vec<&str> = skipped_missing.iter().take(3).map(String::as_str).collect();
            let suffix = if count > 3 {
                format!(" (and {} more)", count - 3)
            } else {
                String::new()
            };
            return Err(format!(
                "Export failed: {count} cloud-only file(s) could not be downloaded from online peers: {}{suffix}. Connect to peers seeding these files and try again.",
                preview.join(", "),
            ));
        }
        return Err(
            "Export failed: no exportable files were written to the ZIP archive.".to_string(),
        );
    }

    let zip_ref = zip.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut guard = zip_ref.lock().map_err(|_| "ZIP writer lock poisoned".to_string())?;
        let z = guard.take().ok_or_else(|| "ZIP writer already finalized".to_string())?;
        z.finish().map_err(|e| sanitize_ipc_error("Finalize export ZIP", e))?;
        Ok(())
    })
    .await
    .map_err(|e| sanitize_ipc_error("Finalize export ZIP", e))??;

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
/// Returns true if a blob is large enough (> 64 MB) and its file extension is neither an image
/// (requiring full-buffer EXIF stripping) nor a ZIP/OOXML/ODF archive (requiring macro inspection),
/// so it can be streamed in 64 KB chunks without exceeding the memory budget.
pub(crate) fn can_stream_large_export(name: &str, size_bytes: u64) -> bool {
    const STREAM_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
    if size_bytes <= STREAM_THRESHOLD_BYTES {
        return false;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "tif" | "tiff"
            | "zip" | "docx" | "docm" | "xlsx" | "xlsm" | "pptx" | "pptm"
            | "odt" | "ods" | "odp" | "odg" | "odf"
    )
}

/// Returns true if the leading bytes of a large export do NOT match a strippable image format
/// (JPEG, PNG, or WebP), allowing callers to stream the blob without bypassing EXIF/XMP stripping.
pub(crate) fn can_stream_export_header(header: &[u8]) -> bool {
    !crate::storage::metadata_stripper::is_strippable_image_magic(header)
}

/// Read an HTTP response body strictly capped at `max_bytes` (returns `Err` if exceeded).
async fn read_response_bytes_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| sanitize_ipc_error("Read release signature response", e))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Release signature exceeded maximum allowed size (1 KB).".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn clear_staged_update_settings(db: &Database) {
    let _ = db.update_global_updater_settings(&[
        ("update_pending", Some("false")),
        ("update_installer_path", None),
        ("update_installer_hash", None),
        ("update_installer_sig", None),
        ("update_installer_sha256", None),
    ]);
}

/// Strict allowlist of non-security settings that may survive a workspace backup restore (TRACK-7).
const SAFE_RESTORED_SETTINGS: &[&str] = &[
    "cache_limit_bytes",
    "onboarding_complete",
    "bandwidth_cap",
    "warn_metered",
];

/// Strip all settings from a restored backup EXCEPT `SAFE_RESTORED_SETTINGS` (AUDIT-03, AUDIT-51, TRACK-7).
/// Prevents a crafted backup from disabling Campus Stealth, enabling `auto_host_public_files`,
/// injecting malicious `relay_url`/`rendezvous_url`/`bootstrap_peer`, overriding `custom_blob_dir`,
/// or tampering with updater/battery/bandwidth/write-budget security controls.
fn clear_all_untrusted_restored_settings(db: &Database) {
    {
        let conn = db.lock();
        let all_keys: Vec<String> = match conn.prepare("SELECT key FROM settings") {
            Ok(mut stmt) => stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        for key in all_keys {
            if !SAFE_RESTORED_SETTINGS.contains(&key.as_str()) {
                let _ = conn.execute("DELETE FROM settings WHERE key = ?1", rusqlite::params![key]);
            }
        }
    }
    // Global updater metadata lives in `<data_dir>/updater_state.json` and is never loaded
    // from restored workspace SQLite tables; do not clear or overwrite the global updater store.
    // Re-align `settings.network_secret` with the active database's network secret and enforce
    // safe defaults so a crafted backup cannot redirect the swarm or disable zero-trust guards.
    let _ = db.set_setting("network_secret", &db.active_network_secret());
    let _ = db.set_setting("auto_host_public_files", "false");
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
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Update URL must not contain query parameters or fragments".to_string());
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

/// Validate redirect hops during update metadata checks (`api.github.com` / `github.com` releases only, F-07).
fn validate_update_check_redirect_url(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    if url.path().split('/').any(|seg| seg == "..") {
        return false;
    }
    match url.host_str() {
        Some("api.github.com") => url.path().starts_with("/repos/warior456/p2pstud/releases"),
        Some("github.com") => url.path().starts_with("/warior456/p2pstud/releases/"),
        _ => false,
    }
}

/// Maximum response body size allowed when reading GitHub release metadata JSON (1 MiB, F-07).
const MAX_UPDATE_METADATA_BYTES: usize = 1024 * 1024;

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

/// Validate an updater executable/installer path before passing it via environment variables
/// to a detached updater process (TRACK-7).
/// Rejects empty paths, null bytes, control characters, Bidi overrides, and Unicode smart quotes
/// (`\u{2018}`, `\u{2019}`, `\u{201C}`, `\u{201D}`).
fn validate_updater_exec_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Updater path cannot be empty".to_string());
    }
    if path.contains('\0') {
        return Err("Updater path contains null byte".to_string());
    }
    for c in path.chars() {
        if c.is_control() {
            return Err("Updater path contains forbidden control characters".to_string());
        }
        if crate::storage::path_utils::BIDI_CONTROL_CHARS.contains(&c) {
            return Err("Updater path contains forbidden bidirectional formatting characters".to_string());
        }
        if matches!(c, '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}') {
            return Err("Updater path contains forbidden Unicode smart quote characters".to_string());
        }
    }
    Ok(())
}

/// Minimal zero-dependency FIPS 180-4 SHA-256 streaming hasher for inline download verification
/// and Windows `Get-FileHash` TOCTOU re-verification inside the updater script (AUDIT-24, TRACK-7).
struct Sha256Hasher {
    h: [u32; 8],
    pending: Vec<u8>,
    total_bytes: u64,
}

impl Sha256Hasher {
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

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            pending: Vec::with_capacity(128),
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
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
        for (&k, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(k).wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        let mut offset = 0;
        if !self.pending.is_empty() {
            let need = 64 - self.pending.len();
            let take = need.min(data.len());
            self.pending.extend_from_slice(&data[..take]);
            offset += take;
            if self.pending.len() == 64 {
                let mut block = [0u8; 64];
                block.copy_from_slice(&self.pending);
                Self::compress(&mut self.h, &block);
                self.pending.clear();
            }
        }
        while offset + 64 <= data.len() {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[offset..offset + 64]);
            Self::compress(&mut self.h, &block);
            offset += 64;
        }
        if offset < data.len() {
            self.pending.extend_from_slice(&data[offset..]);
        }
    }

    fn finalize_upper_hex(mut self) -> String {
        self.pending.push(0x80);
        while (self.pending.len() % 64) != 56 {
            self.pending.push(0x00);
        }
        self.pending.extend_from_slice(&(self.total_bytes.saturating_mul(8)).to_be_bytes());
        for chunk in self.pending.as_chunks::<64>().0 {
            Self::compress(&mut self.h, chunk);
        }
        self.h.iter().map(|v| format!("{v:08X}")).collect()
    }
}

/// Stream a file through FIPS 180-4 SHA-256 and return its uppercase hex digest.
fn sha256_file_streaming(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| {
        tracing::warn!(
            path = %crate::storage::path_utils::redact_sensitive_path(path),
            error = %e,
            "Failed opening file for SHA-256 verification"
        );
        sanitize_ipc_error("Read file for SHA-256 verification", e)
    })?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            tracing::warn!(
                path = %crate::storage::path_utils::redact_sensitive_path(path),
                error = %e,
                "Failed reading file for SHA-256 verification"
            );
            sanitize_ipc_error("Read file for SHA-256 verification", e)
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_upper_hex())
}

/// Stream a file through BLAKE3 and return its hex digest (matches `iroh_blobs::Hash`).
fn hash_file_streaming(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| {
        tracing::warn!(
            path = %crate::storage::path_utils::redact_sensitive_path(path),
            error = %e,
            "Failed opening file for BLAKE3 verification"
        );
        sanitize_ipc_error("Read file for BLAKE3 verification", e)
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| {
            tracing::warn!(
                path = %crate::storage::path_utils::redact_sensitive_path(path),
                error = %e,
                "Failed reading file for BLAKE3 verification"
            );
            sanitize_ipc_error("Read file for BLAKE3 verification", e)
        })?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum UpdateTargetPlatform {
    Windows,
    MacOs,
    Linux {
        running_appimage: bool,
        running_system_pkg: bool,
    },
    Unsupported,
}

fn current_update_target_platform() -> UpdateTargetPlatform {
    #[cfg(target_os = "windows")]
    {
        UpdateTargetPlatform::Windows
    }
    #[cfg(target_os = "macos")]
    {
        UpdateTargetPlatform::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        let running_appimage = std::env::var_os("APPIMAGE")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let running_system_pkg = std::env::current_exe()
            .ok()
            .map(|p| p.starts_with("/usr/") || p.starts_with("/opt/"))
            .unwrap_or(false);
        UpdateTargetPlatform::Linux {
            running_appimage,
            running_system_pkg,
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        UpdateTargetPlatform::Unsupported
    }
}

/// Inspect persisted pending-update state, discarding stale entries whose staged installer
/// is missing or whose target version is no longer newer than `current_version`.
fn resolve_pending_update_state(db: &Database, current_version: &str) -> Option<UpdateInfo> {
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
        .unwrap_or_else(|| current_version.to_string());

    // A staged installer is only meaningful while its target release is still newer
    // than the running build. Otherwise the update was already installed (or is stale).
    let pending = pending_raw && staged_exists && is_version_newer(&pending_version, current_version);
    if pending_raw && !pending {
        tracing::info!("Discarding stale pending-update state");
        clear_staged_update_settings(db);
    }

    if pending {
        Some(UpdateInfo {
            current_version: current_version.to_string(),
            version: pending_version,
            notes: "Pending update ready to apply upon app restart".to_string(),
            download_size_bytes: db
                .get_setting("update_asset_size")
                .unwrap_or_default()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0),
            is_pending: true,
            update_available: true,
            has_staged_installer: true,
        })
    } else {
        None
    }
}

/// Select the best matching release installer asset for the given platform and Linux runtime mode.
fn select_release_asset_for_platform(
    assets: &[GitHubAsset],
    platform: UpdateTargetPlatform,
) -> Option<GitHubAsset> {
    match platform {
        UpdateTargetPlatform::Windows => assets
            .iter()
            .find(|a| a.name.to_lowercase().ends_with("-setup.exe"))
            .or_else(|| assets.iter().find(|a| a.name.to_lowercase().ends_with(".msi")))
            .or_else(|| {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    (name == "p2pstud-windows-x86_64.exe" || name == "p2pstud.exe")
                        && !name.starts_with("anchor")
                })
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    name.ends_with(".exe") && !name.starts_with("anchor")
                })
            })
            .cloned(),
        UpdateTargetPlatform::MacOs => assets
            .iter()
            .find(|a| {
                let name = a.name.to_lowercase();
                name.starts_with("p2pstud") && name.ends_with(".dmg")
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    name.starts_with("p2pstud")
                        && (name.ends_with(".tar.gz") || name.ends_with(".tgz"))
                })
            })
            .cloned(),
        UpdateTargetPlatform::Linux {
            running_appimage,
            running_system_pkg,
        } => {
            let find_appimage = || {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    name.starts_with("p2pstud") && name.ends_with(".appimage")
                })
            };
            let find_deb = || {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    name.starts_with("p2pstud") && name.ends_with(".deb")
                })
            };
            let find_standalone = || {
                assets.iter().find(|a| {
                    let name = a.name.to_lowercase();
                    (name == "p2pstud-linux-x86_64" || name == "p2pstud")
                        && !name.starts_with("anchor")
                })
            };

            if running_appimage {
                find_appimage().or_else(find_standalone).or_else(find_deb)
            } else if running_system_pkg {
                find_deb().or_else(find_appimage).or_else(find_standalone)
            } else {
                find_standalone().or_else(find_appimage).or_else(find_deb)
            }
            .cloned()
        }
        UpdateTargetPlatform::Unsupported => None,
    }
}

/// Parse a GitHub `/releases/tag/<tag>` web redirect URL into `(version, notes, fallback_asset)`.
fn parse_web_redirect_fallback_release(
    final_url: &str,
    platform: UpdateTargetPlatform,
) -> Option<(String, String, Option<GitHubAsset>)> {
    let tag_part = final_url.split("/releases/tag/").nth(1)?;
    let tag = tag_part.trim().trim_matches('/');
    if tag.is_empty() {
        return None;
    }
    let ver = tag.trim_start_matches('v').to_string();
    if ver.is_empty() {
        return None;
    }

    let asset = match platform {
        UpdateTargetPlatform::Windows => Some((
            format!("p2pstud_{ver}_x64-setup.exe"),
            format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_x64-setup.exe"),
        )),
        UpdateTargetPlatform::MacOs => Some((
            format!("p2pstud_{ver}_aarch64.dmg"),
            format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_aarch64.dmg"),
        )),
        UpdateTargetPlatform::Linux { .. } => Some((
            format!("p2pstud_{ver}_amd64.AppImage"),
            format!("https://github.com/warior456/p2pstud/releases/download/{tag}/p2pstud_{ver}_amd64.AppImage"),
        )),
        UpdateTargetPlatform::Unsupported => None,
    }
    .map(|(asset_name, dl_url)| GitHubAsset {
        name: asset_name,
        size: 15 * 1024 * 1024,
        browser_download_url: dl_url,
    });

    Some((ver, format!("New release {tag} available on GitHub."), asset))
}

/// Persist release download metadata into global updater state only when `remote_ver_str`
/// is strictly newer than `current_version` and the matched asset has a validated URL and filename.
fn stage_release_metadata_if_newer(
    db: &Database,
    current_version: &str,
    remote_ver_str: &str,
    matched_asset: Option<&GitHubAsset>,
) -> bool {
    let is_newer = is_version_newer(remote_ver_str, current_version);

    // Only persist download metadata for an update we would actually install. Storing it
    // for an older/equal release risks downloading the wrong installer later.
    if is_newer {
        if let Some(asset) = matched_asset {
            match (
                validate_update_download_url(&asset.browser_download_url),
                sanitize_update_asset_name(&asset.name),
            ) {
                (Ok(_), Some(safe_name)) => {
                    let size_str = asset.size.to_string();
                    let _ = db.update_global_updater_settings(&[
                        ("update_target_version", Some(remote_ver_str)),
                        ("update_download_url", Some(&asset.browser_download_url)),
                        ("update_asset_name", Some(&safe_name)),
                        ("update_asset_size", Some(&size_str)),
                    ]);
                }
                (Err(e), _) => tracing::warn!(error = %e, "Ignoring update asset with unsafe download URL"),
                (_, None) => tracing::warn!(asset = %asset.name, "Ignoring update asset with unsafe file name"),
            }
        }
    }

    is_newer
}

/// Internal helper to check GitHub releases and stage update settings into SQLite.
pub async fn check_and_stage_app_update(db: &Database, force: bool) -> Result<UpdateInfo, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let platform = current_update_target_platform();

    if let Some(pending_info) = resolve_pending_update_state(db, &current_version) {
        return Ok(pending_info);
    }
    let has_staged_installer = false;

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
    // SECURITY (F-07): Enforce SafeDnsResolver (no private/loopback DNS rebinding),
    // strict GitHub redirect host/path allowlist, and 1 MiB response body cap.
    let check_redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Too many redirects while checking for updates");
        }
        if !validate_update_check_redirect_url(attempt.url()) {
            let host = attempt.url().host_str().unwrap_or("<none>").to_string();
            return attempt.error(format!(
                "Refusing update check redirect to untrusted URL: {host}"
            ));
        }
        attempt.follow()
    });
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .dns_resolver(std::sync::Arc::new(crate::p2p::rendezvous::SafeDnsResolver))
        .redirect(check_redirect_policy)
        .build()
    {
        Ok(c) => c,
        Err(e) => return Err(e.to_string()),
    };

    let mut resp = match client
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
        let mut body = Vec::new();
        let mut exceeded = false;
        while let Ok(Some(chunk)) = resp.chunk().await {
            if body.len().saturating_add(chunk.len()) > MAX_UPDATE_METADATA_BYTES {
                exceeded = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        if !exceeded {
            if let Ok(release) = serde_json::from_slice::<GitHubRelease>(&body) {
                let remote_ver = release.tag_name.trim().trim_start_matches('v').to_string();
                let matched = select_release_asset_for_platform(&release.assets, platform);
                (
                    remote_ver,
                    release
                        .body
                        .unwrap_or_else(|| "New release available on GitHub.".to_string()),
                    matched,
                )
            } else {
                (current_version.clone(), String::new(), None)
            }
        } else {
            tracing::warn!("Update server metadata response exceeded 1 MiB cap; ignoring");
            (current_version.clone(), String::new(), None)
        }
    } else {
        tracing::warn!(status = %resp.status(), "GitHub releases API returned non-success status, attempting web redirect fallback...");
        // Fallback when GitHub API is rate-limited (HTTP 403) or blocked: follow HTML redirect
        if let Ok(redir_resp) = client
            .get("https://github.com/warior456/p2pstud/releases/latest")
            .send()
            .await
        {
            if let Some(parsed) =
                parse_web_redirect_fallback_release(redir_resp.url().as_str(), platform)
            {
                parsed
            } else {
                (
                    current_version.clone(),
                    format!("Update server returned status {}", resp.status()),
                    None,
                )
            }
        } else {
            (
                current_version.clone(),
                format!("Update server returned status {}", resp.status()),
                None,
            )
        }
    };

    let is_newer = stage_release_metadata_if_newer(
        db,
        &current_version,
        &remote_ver_str,
        matched_asset.as_ref(),
    );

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

/// Validate and resolve the staged update download URL and matching sanitized asset filename.
fn resolve_download_target_from_settings(db: &Database) -> Result<(reqwest::Url, String), String> {
    let download_url = db
        .get_setting("update_download_url")
        .map_err(|e| sanitize_ipc_error("Read update settings", e))?
        .ok_or_else(|| "No update download URL found. Please check for updates first.".to_string())?;

    // Validate the stored URL before ever touching the network.
    let validated_url = validate_update_download_url(&download_url)?;

    let raw_asset_name = db
        .get_setting("update_asset_name")
        .map_err(|e| sanitize_ipc_error("Read update settings", e))?
        .unwrap_or_else(|| "p2pstud-update-installer.exe".to_string());

    let asset_name = sanitize_update_asset_name(&raw_asset_name)
        .ok_or_else(|| "Stored update asset name is unsafe; please check for updates again.".to_string())?;
    if !validated_url.path().ends_with(&format!("/{asset_name}")) {
        return Err(
            "Stored update download URL filename does not match expected release asset name; please check for updates again."
                .to_string(),
        );
    }

    Ok((validated_url, asset_name))
}

/// AsyncRead adapter bridging streamed HTTP chunks into `stage_verified_update_from_reader`
/// while preserving backpressure and download error propagation.
struct ChunkChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    current: bytes::Bytes,
}

impl tokio::io::AsyncRead for ChunkChannelReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        while self.current.is_empty() {
            match self.rx.poll_recv(cx) {
                std::task::Poll::Ready(Some(Ok(chunk))) => self.current = chunk,
                std::task::Poll::Ready(Some(Err(err))) => {
                    return std::task::Poll::Ready(Err(std::io::Error::other(err)));
                }
                std::task::Poll::Ready(None) => return std::task::Poll::Ready(Ok(())),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
        let n = self.current.len().min(buf.remaining());
        buf.put_slice(&self.current.split_to(n));
        std::task::Poll::Ready(Ok(()))
    }
}

struct UpdateStagingOptions<'a> {
    asset_name: &'a str,
    total_size: u64,
    max_bytes: u64,
    pubkey_override: Option<&'a str>,
}

/// Stream an update installer from an `AsyncRead` source into a private `.part` file,
/// enforce `max_bytes`, hash BLAKE3 + SHA-256 inline, verify the Ed25519 release signature,
/// atomically rename `.part` to the final installer path, and persist staged metadata.
async fn stage_verified_update_from_reader<R, F, Fut>(
    state: &AppState,
    data_dir: &Path,
    opts: UpdateStagingOptions<'_>,
    mut reader: R,
    app: Option<&AppHandle>,
    fetch_sig: F,
) -> Result<String, String>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let Some(pubkey_str) = opts
        .pubkey_override
        .or(RELEASE_SIGNING_PUBKEY)
        .filter(|s| !s.trim().is_empty())
    else {
        clear_staged_update_settings(&state.db);
        return Err(
            "In-app auto-update is disabled in this build because no pinned release-signing key (P2PSTUD_RELEASE_SIGNING_PUBKEY) is embedded. Please download the latest release manually from GitHub Releases."
                .to_string(),
        );
    };

    if opts.total_size > opts.max_bytes {
        return Err(format!(
            "Update installer size ({} bytes) exceeds maximum allowed limit ({} bytes)",
            opts.total_size, opts.max_bytes
        ));
    }

    let updates_dir = data_dir.join("updates");
    tokio::fs::create_dir_all(&updates_dir)
        .await
        .map_err(|e| sanitize_ipc_error("Create updates directory", e))?;
    if crate::storage::path_utils::is_symlink_or_junction(&updates_dir) {
        return Err("Security restriction: updates directory must not be a symlink or reparse point.".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&updates_dir, std::fs::Permissions::from_mode(0o700)).await;
    }

    let dest_path = updates_dir.join(opts.asset_name);
    let staging_path = updates_dir.join(format!("{}.part", opts.asset_name));
    if crate::storage::path_utils::is_symlink_or_junction(&dest_path)
        || crate::storage::path_utils::is_symlink_or_junction(&staging_path)
    {
        return Err("Security restriction: updater target path must not be a symlink or reparse point.".to_string());
    }

    // Drop installers left over from previous releases before writing the new one.
    if let Ok(mut entries) = tokio::fs::read_dir(&updates_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_file() {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }

    // SECURITY (TRACK-7): Create a user-private staging file (`0o600` on Unix / current-user ACL
    // on Windows) and stream-hash BLAKE3 + SHA-256 inline while downloading, verifying the Ed25519
    // release signature BEFORE atomically renaming to `dest_path` (eliminates TOCTOU window).
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut dest_file = {
        #[cfg(unix)]
        {
            let mut opts_open = tokio::fs::OpenOptions::new();
            opts_open.create(true).truncate(true).write(true).mode(0o600);
            opts_open
                .open(&staging_path)
                .await
                .map_err(|e| sanitize_ipc_error("Create update staging file", e))?
        }
        #[cfg(not(unix))]
        {
            let f = tokio::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&staging_path)
                .await
                .map_err(|e| sanitize_ipc_error("Create update staging file", e))?;
            #[cfg(windows)]
            {
                let acl_path = staging_path.clone();
                tokio::task::spawn_blocking(move || {
                    crate::p2p::identity::restrict_file_to_current_user(&acl_path)
                })
                .await
                .map_err(|e| sanitize_ipc_error("Secure update staging file", e))?
                .map_err(|e| sanitize_ipc_error("Secure update staging file", e))?;
            }
            f
        }
    };

    let mut blake3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256Hasher::new();
    let mut downloaded: u64 = 0;
    let mut last_progress_pct = 0.0;

    if let Some(app) = app {
        let _ = app.emit(
            "update-download-progress",
            UpdateDownloadProgress {
                downloaded_bytes: 0,
                total_bytes: opts.total_size,
                percentage: 0.0,
            },
        );
    }

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                drop(dest_file);
                let _ = tokio::fs::remove_file(&staging_path).await;
                return Err(sanitize_ipc_error("Download update chunk", e));
            }
        };
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        // SECURITY (AUDIT-53): Enforce hard maximum byte cap during streaming download
        if downloaded > opts.max_bytes {
            drop(dest_file);
            let _ = tokio::fs::remove_file(&staging_path).await;
            return Err("Update download aborted: exceeded 250 MB safety limit".to_string());
        }
        blake3_hasher.update(chunk);
        sha256_hasher.update(chunk);
        if let Err(e) = dest_file.write_all(chunk).await {
            drop(dest_file);
            let _ = tokio::fs::remove_file(&staging_path).await;
            return Err(sanitize_ipc_error("Write update chunk", e));
        }

        let pct = if opts.total_size > 0 {
            (downloaded as f64 / opts.total_size as f64) * 100.0
        } else {
            0.0
        };

        if pct - last_progress_pct >= 1.0 || downloaded == opts.total_size {
            last_progress_pct = pct;
            if let Some(app) = app {
                let _ = app.emit(
                    "update-download-progress",
                    UpdateDownloadProgress {
                        downloaded_bytes: downloaded,
                        total_bytes: opts.total_size,
                        percentage: pct,
                    },
                );
            }
        }
    }

    dest_file
        .flush()
        .await
        .map_err(|e| sanitize_ipc_error("Flush update file", e))?;
    dest_file
        .sync_all()
        .await
        .map_err(|e| sanitize_ipc_error("Sync update file", e))?;
    drop(dest_file);

    let hash = blake3_hasher.finalize().to_hex().to_string();
    let sha256_hex = sha256_hasher.finalize_upper_hex();

    let sig_hex = match fetch_sig().await {
        Ok(sig) => sig.trim().to_string(),
        Err(e) => {
            let _ = tokio::fs::remove_file(&staging_path).await;
            clear_staged_update_settings(&state.db);
            return Err(e);
        }
    };

    if let Err(e) = verify_release_signature(opts.asset_name, &hash, &sig_hex, pubkey_str) {
        let _ = tokio::fs::remove_file(&staging_path).await;
        clear_staged_update_settings(&state.db);
        return Err(format!("Security verification failed: {e}"));
    }

    // Atomically promote the verified private staging file to the final installer path.
    if let Err(e) = tokio::fs::rename(&staging_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&staging_path).await;
        clear_staged_update_settings(&state.db);
        return Err(sanitize_ipc_error("Finalize verified update installer", e));
    }

    let dest_path_str = dest_path.to_string_lossy().to_string();
    let _ = state.db.update_global_updater_settings(&[
        ("update_installer_path", Some(&dest_path_str)),
        ("update_installer_hash", Some(&hash)),
        ("update_installer_sig", Some(&sig_hex)),
        ("update_installer_sha256", Some(&sha256_hex)),
        ("update_pending", Some("true")),
    ]);
    if let Some(app) = app {
        let _ = app.emit("update-downloaded", ());
    }

    tracing::info!(dest = %dest_path.display(), hash = %hash, "Application update cryptographically verified and staged");
    Ok("Update downloaded and cryptographically verified. Ready to apply.".to_string())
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

    let (validated_url, asset_name) = resolve_download_target_from_settings(&state.db)?;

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
        .dns_resolver(std::sync::Arc::new(crate::p2p::rendezvous::SafeDnsResolver))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| sanitize_ipc_error("Initialize update HTTP client", e))?;

    let dest_preview = data_dir.join("updates").join(&asset_name);
    tracing::info!(url = %validated_url, dest = %dest_preview.display(), "Downloading application update installer");

    let mut resp = client
        .get(validated_url.clone())
        .header("User-Agent", "p2pstud")
        .send()
        .await
        .map_err(|e| sanitize_ipc_error("Download update installer", e))?;

    if !resp.status().is_success() {
        return Err(format!("Download failed with HTTP status: {}", resp.status()));
    }

    let total_size = resp.content_length().unwrap_or(0);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, String>>(4);
    let feeder = tokio::spawn(async move {
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx
                        .send(Err(sanitize_ipc_error("Download update chunk", e)))
                        .await;
                    break;
                }
            }
        }
    });
    let reader = ChunkChannelReader {
        rx,
        current: bytes::Bytes::new(),
    };

    let sig_url_str = format!("{validated_url}.sig");
    let sig_url = validate_update_download_url(&sig_url_str)?;
    let stage_res = stage_verified_update_from_reader(
        state,
        data_dir,
        UpdateStagingOptions {
            asset_name: &asset_name,
            total_size,
            max_bytes: MAX_UPDATE_INSTALLER_BYTES,
            pubkey_override: Some(pubkey_str),
        },
        reader,
        app,
        || async move {
            // SECURITY (AUDIT-22): Require cryptographic Ed25519 release signature verification
            // against the pinned publisher public key embedded in the binary (fail closed).
            let sig_resp = client
                .get(sig_url)
                .header("User-Agent", "p2pstud")
                .send()
                .await
                .map_err(|e| sanitize_ipc_error("Download release signature", e))?;
            if !sig_resp.status().is_success() {
                return Err(format!(
                    "Security restriction: Release signature (.sig) missing (HTTP {}). Refusing unsigned update.",
                    sig_resp.status()
                ));
            }
            const MAX_SIG_BYTES: usize = 1024;
            let sig_bytes = read_response_bytes_capped(sig_resp, MAX_SIG_BYTES).await?;
            String::from_utf8(sig_bytes).map_err(|_| {
                "Security verification failed: release signature is not valid UTF-8.".to_string()
            })
        },
    )
    .await;
    feeder.abort();
    stage_res
}

/// Verify all pre-launch containment, pinned-key, BLAKE3 digest, and Ed25519 signature gates
/// for a staged update installer before spawning platform updater logic.
pub(crate) async fn verify_staged_installer_for_install(
    state: &AppState,
    data_dir: &Path,
    signing_pubkey: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let installer_path_str = state
        .db
        .get_setting("update_installer_path")
        .map_err(|e| sanitize_ipc_error("Read staged update settings", e))?
        .ok_or_else(|| "No downloaded update installer found.".to_string())?;

    let updates_dir = data_dir.join("updates");

    let installer_path = PathBuf::from(&installer_path_str);
    let canonical_installer = installer_path.canonicalize().map_err(|e| {
        clear_staged_update_settings(&state.db);
        sanitize_ipc_error("Locate staged update installer", e)
    })?;

    let canonical_updates_dir = updates_dir.canonicalize().map_err(|e| {
        sanitize_ipc_error("Resolve updates directory", e)
    })?;

    // Security check 1: Path must be strictly within updates_dir
    if !canonical_installer.starts_with(&canonical_updates_dir) {
        clear_staged_update_settings(&state.db);
        return Err("Security violation: installer is located outside the updates directory".to_string());
    }

    // Security check 2 (AUDIT-22): Verify binary hash AND Ed25519 signature against pinned public key.
    let Some(pubkey_str) = signing_pubkey.filter(|s| !s.trim().is_empty()) else {
        clear_staged_update_settings(&state.db);
        let _ = std::fs::remove_file(&canonical_installer);
        return Err("Security restriction: Missing embedded release-signing public key; refusing to execute unverified installer.".to_string());
    };
    let expected_hash = match state.db.get_setting("update_installer_hash").map_err(|e| sanitize_ipc_error("Read update hash", e))? {
        Some(hash) if !hash.trim().is_empty() => hash,
        _ => {
            clear_staged_update_settings(&state.db);
            return Err("Missing verified hash for pending update; please check for updates again.".to_string());
        }
    };
    let expected_sig = match state.db.get_setting("update_installer_sig").map_err(|e| sanitize_ipc_error("Read update signature", e))? {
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
    .map_err(|e| sanitize_ipc_error("Verify staged installer", e))??;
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

    Ok((canonical_installer, actual_sha256))
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_UPDATER_PS_PRELUDE: &str =
    "$Host.UI.RawUI.WindowTitle = 'P2P Campus Workspace Updater'; \
     Clear-Host; \
     Write-Host 'Closing running P2PStud process...' -ForegroundColor Yellow; \
     try { Stop-Process -Id ([int]$env:P2PSTUD_PID) -Force -ErrorAction SilentlyContinue } catch {}; \
     Start-Sleep -Milliseconds 600; \
     Get-Process -Name 'p2pstud' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue; \
     Start-Sleep -Milliseconds 600; \
     $h = (Get-FileHash -LiteralPath $env:P2PSTUD_INSTALLER -Algorithm SHA256).Hash; \
     if ($h -ne $env:P2PSTUD_EXPECTED_SHA256) { Write-Host 'ABORT: Installer hash changed (TOCTOU detected)!' -ForegroundColor Red; exit 1 }; ";

#[cfg(any(target_os = "windows", test))]
const WINDOWS_UPDATER_PS_RELAUNCH_TRAILER: &str =
    "Remove-Item -LiteralPath $env:P2PSTUD_INSTALLER -Force -ErrorAction SilentlyContinue; \
     Start-Sleep -Milliseconds 800; \
     $f1 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\p2pstud\\p2pstud.exe'; \
     $f2 = [System.Environment]::GetFolderPath('LocalApplicationData') + '\\Programs\\p2pstud\\p2pstud.exe'; \
     $target = $env:P2PSTUD_CURRENT_EXE; \
     if (Test-Path -LiteralPath $f1) { $target = $f1 } elseif (Test-Path -LiteralPath $f2) { $target = $f2 }; \
     if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target }";

/// Build the Windows updater PowerShell command for `.msi`, `-setup.exe`, or standalone `.exe` installers.
/// SECURITY (AUDIT-23 & AUDIT-24): Never interpolate file paths into PowerShell `-Command`.
/// All paths and expected SHA-256 are supplied strictly via environment variables (`P2PSTUD_INSTALLER`,
/// `P2PSTUD_CURRENT_EXE`, `P2PSTUD_PID`, `P2PSTUD_EXPECTED_SHA256`).
#[cfg(any(target_os = "windows", test))]
fn build_windows_updater_script(installer_path: &str) -> String {
    let lower_installer = installer_path.to_lowercase();
    let mut script = String::from(WINDOWS_UPDATER_PS_PRELUDE);
    if lower_installer.ends_with(".msi") {
        script.push_str(
            "Write-Host 'Applying MSI update silently...' -ForegroundColor Green; \
             $msiExe = [System.IO.Path]::Combine([System.Environment]::SystemDirectory, 'msiexec.exe'); \
             $msiArg = '\"' + $env:P2PSTUD_INSTALLER + '\"'; \
             $proc = Start-Process -FilePath $msiExe -ArgumentList '/i', $msiArg, '/quiet', '/norestart' -Wait -PassThru; \
             Write-Host \"Installer finished with exit code $($proc.ExitCode).\" -ForegroundColor Cyan; ",
        );
        script.push_str(WINDOWS_UPDATER_PS_RELAUNCH_TRAILER);
    } else if lower_installer.ends_with("-setup.exe") {
        script.push_str(
            "Write-Host 'Applying update silently...' -ForegroundColor Green; \
             $proc = Start-Process -FilePath $env:P2PSTUD_INSTALLER -ArgumentList '/S' -Wait -PassThru; \
             Write-Host \"Setup completed (Exit code: $($proc.ExitCode)).\" -ForegroundColor Cyan; ",
        );
        script.push_str(WINDOWS_UPDATER_PS_RELAUNCH_TRAILER);
    } else {
        script.push_str(
            "$target = $env:P2PSTUD_CURRENT_EXE; \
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
             }",
        );
    }
    script
}

/// Validate `tar -tvzf` and `tar -tzf` listings before extraction, rejecting symlinks,
/// hardlinks, leading slashes, backslashes, and `..` traversal segments (AUDIT-24).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_update_tar_listing(verbose_listing: &str, entry_names: &str) -> Result<(), String> {
    for line in verbose_listing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('l') || trimmed.starts_with('h') {
            return Err("Security restriction: Update tar archive contains forbidden symlink/hardlink entry".to_string());
        }
    }
    for entry_path in entry_names.lines() {
        let trimmed = entry_path.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('/')
            || trimmed.contains('\\')
            || trimmed.split('/').any(|s| s == "..")
        {
            return Err("Security restriction: Update tar archive contains path traversal entry".to_string());
        }
    }
    Ok(())
}

/// Atomically replace a running executable or AppImage by copying to a sibling temp file,
/// applying `0o700` permissions on Unix, renaming into place, and cleaning up on failure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn replace_binary_atomically_via_sibling(
    source_installer: &Path,
    target_path: &Path,
    sibling_extension: &str,
    stage_label: &str,
    perm_label: &str,
    replace_label: &str,
) -> Result<(), String> {
    let sibling_tmp = target_path.with_extension(sibling_extension);
    std::fs::copy(source_installer, &sibling_tmp)
        .map_err(|e| sanitize_ipc_error(stage_label, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&sibling_tmp, std::fs::Permissions::from_mode(0o700)) {
            let _ = std::fs::remove_file(&sibling_tmp);
            return Err(sanitize_ipc_error(perm_label, e));
        }
    }
    #[cfg(not(unix))]
    let _ = perm_label;
    if let Err(e) = std::fs::rename(&sibling_tmp, target_path) {
        let _ = std::fs::remove_file(&sibling_tmp);
        return Err(sanitize_ipc_error(replace_label, e));
    }
    Ok(())
}

/// Snapshot of staged update metadata captured before clearing settings so that
/// spawning failures can restore the staged installer for user retry.
#[cfg_attr(
    not(any(target_os = "windows", target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
struct StagedUpdateSnapshot {
    pending: Option<String>,
    installer_path: Option<String>,
    installer_hash: Option<String>,
    installer_sig: Option<String>,
    installer_sha256: Option<String>,
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
impl StagedUpdateSnapshot {
    fn capture(db: &Database) -> Self {
        Self {
            pending: db.get_setting("update_pending").ok().flatten(),
            installer_path: db.get_setting("update_installer_path").ok().flatten(),
            installer_hash: db.get_setting("update_installer_hash").ok().flatten(),
            installer_sig: db.get_setting("update_installer_sig").ok().flatten(),
            installer_sha256: db.get_setting("update_installer_sha256").ok().flatten(),
        }
    }

    fn restore(&self, db: &Database) {
        let _ = db.update_global_updater_settings(&[
            ("update_pending", self.pending.as_deref().or(Some("true"))),
            ("update_installer_path", self.installer_path.as_deref()),
            ("update_installer_hash", self.installer_hash.as_deref()),
            ("update_installer_sig", self.installer_sig.as_deref()),
            ("update_installer_sha256", self.installer_sha256.as_deref()),
        ]);
    }
}

/// Apply the pending update by spawning the installer and exiting the app.
#[tauri::command]
pub async fn install_app_update(_app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let data_dir = _app
        .path()
        .app_data_dir()
        .map_err(|e| sanitize_ipc_error("Resolve app data directory", e))?;
    let (canonical_installer, actual_sha256) =
        verify_staged_installer_for_install(&state, &data_dir, RELEASE_SIGNING_PUBKEY).await?;

    #[cfg(not(target_os = "windows"))]
    let _ = actual_sha256;

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let staged_snapshot = StagedUpdateSnapshot::capture(&state.db);

    tracing::info!(
        path = %crate::storage::path_utils::redact_sensitive_path(&canonical_installer),
        "Launching cryptographically verified installer and restarting application"
    );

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

        // SECURITY (TRACK-7): Reject control characters, Bidi overrides, and Unicode smart quotes
        // on both installer and executable paths before passing them via environment variables.
        validate_updater_exec_path(&clean_installer_str)?;
        validate_updater_exec_path(&current_exe)?;

        let script = build_windows_updater_script(&clean_installer_str);

        // SECURITY (F-05): Resolve absolute Windows PowerShell executable via Win32
        // GetWindowsDirectoryW so CWD/PATH binary planting cannot hijack the updater.
        let ps_exe = crate::storage::path_utils::resolve_windows_system_exe(&[
            "System32",
            "WindowsPowerShell",
            "v1.0",
            "powershell.exe",
        ])
        .map_err(|e| sanitize_ipc_error("Resolve Windows PowerShell", e))?;

        // Clear staged update settings and release IrohEngine/FsStore/SQLite WAL BEFORE spawning
        // the detached PowerShell updater so `Stop-Process -Force` never races with DB/lock cleanup.
        clear_staged_update_settings(&state.db);
        let _ = prepare_app_restart_impl(&state).await;

        let spawn_res = std::process::Command::new(ps_exe)
            .arg("-NoProfile")
            .arg("-NonInteractive")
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
                tracing::info!("Updater console spawned successfully, exiting host process");
                std::process::exit(0);
            }
            Err(e) => {
                // Restore staged installer metadata and reopen local FsStore so the still-running
                // app remains usable and the user can retry or restart.
                staged_snapshot.restore(&state.db);
                if let Ok(reopened) =
                    crate::p2p::engine::IrohEngine::load_store(&state.db.resolve_blob_dir()).await
                {
                    *state.store.write().await = Some(reopened);
                }
                Err(sanitize_ipc_error("Launch updater", e))
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let lower_installer = canonical_installer.to_string_lossy().to_lowercase();
        let (mut launch_cmd, launch_label, in_place_replaced) = if lower_installer
            .ends_with(".tar.gz")
            || lower_installer.ends_with(".tgz")
        {
            // SECURITY (AUDIT-24): Inspect tar archive entries before extracting:
            // 1. `tar -tvzf` detects symlink (`l`) and hardlink (`h`) entries.
            // 2. `tar -tzf` returns exact entry paths (preserving spaces) to reject absolute paths and `..`.
            let verbose_out = std::process::Command::new("tar")
                .arg("-tvzf")
                .arg(&canonical_installer)
                .output()
                .map_err(|e| sanitize_ipc_error("Inspect update tar archive metadata", e))?;
            let names_out = std::process::Command::new("tar")
                .arg("-tzf")
                .arg(&canonical_installer)
                .output()
                .map_err(|e| sanitize_ipc_error("Inspect update tar archive entries", e))?;
            if !verbose_out.status.success() || !names_out.status.success() {
                clear_staged_update_settings(&state.db);
                return Err("Refusing to extract corrupt or unreadable tar archive".to_string());
            }
            if let Err(e) = validate_update_tar_listing(
                &String::from_utf8_lossy(&verbose_out.stdout),
                &String::from_utf8_lossy(&names_out.stdout),
            ) {
                clear_staged_update_settings(&state.db);
                return Err(e);
            }
            let status = std::process::Command::new("tar")
                .arg("-xzf")
                .arg(&canonical_installer)
                .args(["-C", "/Applications"])
                .status()
                .map_err(|e| sanitize_ipc_error("Extract update archive", e))?;
            if !status.success() {
                return Err(format!("Failed to extract update archive (exit status: {status})"));
            }
            let mut cmd = std::process::Command::new("open");
            cmd.arg("/Applications/p2pstud.app");
            (cmd, "Relaunch updated application", true)
        } else if lower_installer.ends_with(".dmg") {
            // SECURITY (AUDIT-03): Avoid `sh -c` string interpolation and fixed `/tmp` mountpoint.
            let mount_dir = tempfile::TempDir::new()
                .map_err(|e| sanitize_ipc_error("Create temporary mount directory", e))?;
            let attach_status = std::process::Command::new("hdiutil")
                .args(["attach", "-nobrowse"])
                .arg(&canonical_installer)
                .arg("-mountpoint")
                .arg(mount_dir.path())
                .status()
                .map_err(|e| sanitize_ipc_error("Mount update DMG", e))?;
            if !attach_status.success() {
                return Err(format!(
                    "Failed to mount update disk image (exit status: {attach_status})"
                ));
            }
            let mounted_app = mount_dir.path().join("p2pstud.app");
            let install_res = if !mounted_app.is_dir() {
                Err("Mounted update DMG does not contain p2pstud.app".to_string())
            } else {
                let target_app = Path::new("/Applications/p2pstud.app");
                if target_app.exists() {
                    if let Err(e) = std::fs::remove_dir_all(target_app) {
                        Err(sanitize_ipc_error("Replace existing /Applications/p2pstud.app", e))
                    } else {
                        std::process::Command::new("cp")
                            .arg("-R")
                            .arg(&mounted_app)
                            .arg("/Applications/")
                            .status()
                            .map_err(|e| sanitize_ipc_error("Copy updated app bundle", e))
                            .and_then(|s| {
                                if s.success() {
                                    Ok(())
                                } else {
                                    Err(format!("Failed to copy updated app bundle (exit status: {s})"))
                                }
                            })
                    }
                } else {
                    std::process::Command::new("cp")
                        .arg("-R")
                        .arg(&mounted_app)
                        .arg("/Applications/")
                        .status()
                        .map_err(|e| sanitize_ipc_error("Copy updated app bundle", e))
                        .and_then(|s| {
                            if s.success() {
                                Ok(())
                            } else {
                                Err(format!("Failed to copy updated app bundle (exit status: {s})"))
                            }
                        })
                }
            };
            let _ = std::process::Command::new("hdiutil")
                .arg("detach")
                .arg(mount_dir.path())
                .status();
            install_res?;
            let mut cmd = std::process::Command::new("open");
            cmd.arg("/Applications/p2pstud.app");
            (cmd, "Relaunch updated application", true)
        } else {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(&canonical_installer);
            (cmd, "Open update installer", false)
        };

        clear_staged_update_settings(&state.db);
        let _ = prepare_app_restart_impl(&state).await;
        if let Err(e) = launch_cmd.spawn() {
            if !in_place_replaced {
                staged_snapshot.restore(&state.db);
            }
            if let Ok(reopened) =
                crate::p2p::engine::IrohEngine::load_store(&state.db.resolve_blob_dir()).await
            {
                *state.store.write().await = Some(reopened);
            }
            return Err(sanitize_ipc_error(launch_label, e));
        }
        std::process::exit(0);
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("p2pstud"));
        validate_updater_exec_path(&canonical_installer.to_string_lossy())?;
        validate_updater_exec_path(&current_exe.to_string_lossy())?;
        let lower_installer = canonical_installer.to_string_lossy().to_lowercase();
        let (mut launch_cmd, launch_label, in_place_replaced) = if lower_installer
            .ends_with(".appimage")
        {
            std::fs::set_permissions(&canonical_installer, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| sanitize_ipc_error("Set update installer permissions", e))?;
            if let Some(appimage_env) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
                let target_appimage = PathBuf::from(appimage_env);
                validate_updater_exec_path(&target_appimage.to_string_lossy())?;
                replace_binary_atomically_via_sibling(
                    &canonical_installer,
                    &target_appimage,
                    "AppImage.new",
                    "Stage updated AppImage next to current AppImage",
                    "Set staged AppImage permissions",
                    "Replace running AppImage (directory may be read-only)",
                )?;
                (
                    std::process::Command::new(&target_appimage),
                    "Restart updated AppImage",
                    true,
                )
            } else {
                (
                    std::process::Command::new(&canonical_installer),
                    "Launch updated AppImage",
                    false,
                )
            }
        } else if lower_installer.ends_with(".deb") {
            let mut cmd = std::process::Command::new("pkexec");
            cmd.args(["dpkg", "-i"]).arg(&canonical_installer);
            (cmd, "Launch DEB package installer", false)
        } else {
            // Direct standalone binary replacement with owner-only executable permissions (0o700)
            std::fs::set_permissions(&canonical_installer, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| sanitize_ipc_error("Set update binary permissions", e))?;
            replace_binary_atomically_via_sibling(
                &canonical_installer,
                &current_exe,
                "new",
                "Stage updated binary next to executable",
                "Set staged binary permissions",
                "Replace running binary (directory may be read-only)",
            )?;
            (
                std::process::Command::new(&current_exe),
                "Restart updated executable",
                true,
            )
        };

        clear_staged_update_settings(&state.db);
        let _ = prepare_app_restart_impl(&state).await;
        if let Err(e) = launch_cmd.spawn() {
            if !in_place_replaced {
                staged_snapshot.restore(&state.db);
            }
            if let Ok(reopened) =
                crate::p2p::engine::IrohEngine::load_store(&state.db.resolve_blob_dir()).await
            {
                *state.store.write().await = Some(reopened);
            }
            return Err(sanitize_ipc_error(launch_label, e));
        }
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
    dismiss_app_update_impl(&state).await
}

pub(crate) async fn dismiss_app_update_impl(state: &AppState) -> Result<(), String> {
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
        // Shut down IrohEngine/FsStore and flush SQLite WAL before Tauri's clean shutdown path
        // so blobs.db locks, tray icon, and WebView2 child processes tear down cleanly.
        let _ = prepare_app_restart_impl(&state).await;
        app.exit(0);
    }
    Ok(())
}

/// Release active P2P/FsStore locks (preventing Windows `redb` `blobs.db` lock races with
/// the newly spawned process) and checkpoint the SQLite WAL before restarting the application.
pub(crate) async fn prepare_app_restart_impl(state: &AppState) -> Result<(), String> {
    // 1. Shut down IrohEngine first so its Router/BlobsProtocol drop their clones of FsStore.
    let engine_opt = {
        let mut guard = state.engine.write().await;
        guard.take()
    };
    if let Some(engine) = engine_opt {
        engine.shutdown().await;
        drop(engine);
    }

    // 2. Shut down and drop FsStore so redb flushes and releases the exclusive OS file lock
    // on `blobs.db` before `app.restart()` spawns the replacement process.
    let store_opt = {
        let mut guard = state.store.write().await;
        guard.take()
    };
    if let Some(store) = store_opt {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), store.shutdown()).await;
        drop(store);
    }

    // 3. Checkpoint SQLite WAL so all settings and catalog writes are flushed to the main DB file.
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(err) = db.checkpoint_wal() {
            tracing::warn!(error = %err, "SQLite WAL checkpoint before app restart returned an error");
        }
    })
    .await
    .map_err(|e| sanitize_ipc_error("Checkpoint database before restart", e))
}

/// Checkpoint SQLite WAL and restart the application cleanly via Tauri v2's restart path.
/// `AppHandle::restart` runs `cleanup_before_exit` (releasing `tauri-plugin-single-instance`
/// locks on Windows, macOS, and Linux) before spawning the new instance.
#[tauri::command]
pub async fn restart_app(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    prepare_app_restart_impl(&state).await?;
    app.restart();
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
        // Simulate untrusted updater rows injected into a restored workspace SQLite `settings` table.
        {
            let conn = db.lock();
            for (k, v) in [
                ("update_download_url", "https://evil.example/a.exe"),
                ("update_installer_path", "/tmp/evil.exe"),
                ("update_installer_hash", "deadbeef"),
            ] {
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES(?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![k, v],
                )
                .unwrap();
            }
        }
        db.set_setting("custom_blob_dir", "/etc").unwrap();
        db.set_setting("network_profile_override", "trusted").unwrap();
        crate::p2p::network_profile::save_ssid_rule(&db, "corp-wifi", "trusted").unwrap();

        clear_all_untrusted_restored_settings(&db);

        assert!(db.get_setting("update_download_url").unwrap().is_none());
        assert!(db.get_setting("update_installer_path").unwrap().is_none());
        assert!(db.get_setting("update_installer_hash").unwrap().is_none());
        {
            let conn = db.lock();
            for key in [
                "update_download_url",
                "update_installer_path",
                "update_installer_hash",
            ] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM settings WHERE key = ?1",
                        rusqlite::params![key],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0, "restored SQLite table must not retain {key}");
            }
        }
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
        for default_ssid in ["eduroam", "eduroam-2.4", "campusroam", "campusroam-2.4"] {
            assert!(
                rules
                    .iter()
                    .any(|r| r.ssid == default_ssid && r.profile == "campus"),
                "Expected default campus rule for {default_ssid} after backup restore: {rules:?}"
            );
            assert!(crate::p2p::network_profile::is_ssid_classified(
                &db,
                default_ssid
            ));
            assert_eq!(
                crate::p2p::network_profile::resolve_network_profile(&db, Some(default_ssid)),
                (crate::p2p::network_profile::NetworkProfile::Campus, None)
            );
        }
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

        // Reject traversal, null bytes, Windows ADS, reserved names, and Bidi overrides.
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

        for unsafe_rel in ["evil.zip::$DATA", "CON.zip", "doc\u{202E}piz.zip"] {
            assert!(
                export_folder_zip_impl(
                    &state,
                    "math101".to_string(),
                    unsafe_rel.to_string(),
                    Some(dir.path()),
                    None,
                )
                .await
                .is_err(),
                "should reject unsafe relative export name: {unsafe_rel}"
            );
        }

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
        state.approve_path_for(crate::ApprovalPurpose::WriteFolderExport, &abs_zip_str);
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

    #[test]
    fn track7_validate_updater_exec_path_rejects_control_bidi_and_smart_quotes() {
        assert!(validate_updater_exec_path(r"C:\Users\Student Name\AppData\Roaming\p2pstud\updates\p2pstud_0.1.66_x64-setup.exe").is_ok());
        assert!(validate_updater_exec_path("/home/student/.local/share/p2pstud/updates/p2pstud.AppImage").is_ok());

        for bad in [
            "",
            "   ",
            "C:\\p2pstud\0.exe",
            "C:\\p2pstud\n;calc.exe",
            "C:\\p2pstud\r\n.exe",
            "C:\\p2pstud\u{202E}exe.pdf",
            "C:\\Users\\O\u{2018}Brien\\p2pstud.exe",
            "C:\\Users\\O\u{2019}Brien\\p2pstud.exe",
            "C:\\Users\\\u{201C}quoted\u{201D}\\p2pstud.exe",
        ] {
            assert!(
                validate_updater_exec_path(bad).is_err(),
                "must reject unsafe updater path: {bad:?}"
            );
        }

        // Asset filename sanitizer must also reject smart quotes and path separators
        for bad_asset in [
            "p2pstud\u{2018}.exe",
            "p2pstud\u{2019}.exe",
            "p2pstud\u{201C}.exe",
            "p2pstud\u{201D}.exe",
            "../evil.exe",
            "evil name.exe",
        ] {
            assert!(
                sanitize_update_asset_name(bad_asset).is_none() || bad_asset == "../evil.exe",
                "unexpected acceptance of {bad_asset:?}"
            );
        }
        // Verify traversal asset name is reduced strictly to bare filename (no separators)
        assert_eq!(sanitize_update_asset_name("../evil.exe").as_deref(), Some("evil.exe"));
    }

    #[test]
    fn track7_sha256_streaming_hasher_matches_fips_vector_and_file_streaming() {
        let mut h = Sha256Hasher::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_upper_hex(),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );

        // Multi-chunk streaming parity with sha256_file_streaming
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sample.bin");
        let payload: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &payload).unwrap();

        let mut incremental = Sha256Hasher::new();
        for chunk in payload.chunks(4099) {
            incremental.update(chunk);
        }
        let expected = sha256_file_streaming(&path).unwrap();
        assert_eq!(incremental.finalize_upper_hex(), expected);
    }

    #[tokio::test]
    async fn track7_export_app_backup_never_leaks_unencrypted_identity_key() {
        let (state, dir) = AppState::new_for_test().await;
        // Seed a fake Ed25519 private key in data_dir
        std::fs::write(state.data_dir.join("iroh_secret.key"), [0xAAu8; 32]).unwrap();

        let backup_zip = dir.path().join("workspace_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);

        export_app_backup_impl(&state, backup_zip_str)
            .await
            .expect("backup export should succeed");

        let file = std::fs::File::open(&backup_zip).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            names.push(archive.by_index(i).unwrap().name().unwrap().to_string());
        }
        assert!(names.contains(&"p2pstud.db".to_string()), "backup must include p2pstud.db");
        assert!(
            !names.iter().any(|n| n.contains("iroh_secret")),
            "backup must NEVER export unencrypted iroh_secret.key: {names:?}"
        );
    }

    #[test]
    fn track7_restore_settings_enforces_strict_allowlist() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("allowlist.db")).unwrap();

        // Safe allowlisted settings
        db.set_setting("cache_limit_bytes", "2147483648").unwrap();
        db.set_setting("warn_metered", "true").unwrap();

        // Unsafe / unknown settings that must be stripped by allowlist
        db.set_setting("full_mirror", "true").unwrap();
        db.set_setting("auto_host_public_files", "true").unwrap();
        db.set_setting("relay_url", "https://attacker.example/").unwrap();
        db.set_setting("rendezvous_url", "https://attacker.example/").unwrap();
        db.set_setting("campus_bandwidth_cap_bps", "999999999").unwrap();
        db.set_setting("daily_write_budget_bytes", "999999999999").unwrap();
        db.set_setting("battery_mode", "normal").unwrap();
        db.set_setting("evil_future_setting", "bypass").unwrap();

        clear_all_untrusted_restored_settings(&db);

        // Safe settings preserved
        assert_eq!(
            db.get_setting("cache_limit_bytes").unwrap().as_deref(),
            Some("2147483648")
        );
        assert_eq!(db.get_setting("warn_metered").unwrap().as_deref(), Some("true"));

        // Unsafe / unknown settings stripped or forced to safe defaults
        assert_eq!(
            db.get_setting("auto_host_public_files").unwrap().as_deref(),
            Some("false")
        );
        for key in [
            "full_mirror",
            "relay_url",
            "rendezvous_url",
            "campus_bandwidth_cap_bps",
            "daily_write_budget_bytes",
            "battery_mode",
            "evil_future_setting",
        ] {
            assert!(
                db.get_setting(key).unwrap().is_none(),
                "untrusted setting '{key}' must be stripped by allowlist"
            );
        }
    }

    #[test]
    fn todo_can_stream_large_export_protects_images_and_archives() {
        let large = 80 * 1024 * 1024;
        let small = 10 * 1024 * 1024;

        // <= 64 MB always takes full buffer path (EXIF + masquerading + macro checks).
        assert!(!can_stream_large_export("lecture.pdf", small));
        assert!(!can_stream_large_export("dataset.bin", small));

        // > 64 MB images and archives still take full buffer path for EXIF / macro checks.
        for must_buffer in [
            "photo.jpg",
            "scan.PNG",
            "shot.webp",
            "slides.pptx",
            "report.docx",
            "bundle.zip",
            "sheet.ods",
        ] {
            assert!(
                !can_stream_large_export(must_buffer, large),
                "{must_buffer} must not bypass full-buffer inspection"
            );
        }

        // > 64 MB non-image/non-archive blobs stream cleanly in 64 KB chunks.
        assert!(can_stream_large_export("recording.mp4", large));
        assert!(can_stream_large_export("lecture_book.pdf", large));
        assert!(can_stream_large_export("dataset.bin", large));

        // Magic-byte header guard blocks streaming for renamed JPEG, PNG, and WebP payloads.
        assert!(!can_stream_export_header(&[0xFF, 0xD8, 0xFF, 0xE1]));
        assert!(!can_stream_export_header(b"\x89PNG\r\n\x1a\n\x00\x00"));
        assert!(!can_stream_export_header(b"RIFF\x24\x00\x00\x00WEBP"));

        // Non-image headers remain eligible for chunked streaming.
        assert!(can_stream_export_header(b"%PDF-1.7\n"));
        assert!(can_stream_export_header(b"\x00\x00\x00\x18ftypmp42"));
        assert!(can_stream_export_header(b"RIFF\x24\x00\x00\x00WAVE"));
    }

    #[tokio::test]
    async fn export_folder_zip_large_renamed_images_fall_back_to_buffered_stripping() {
        let (state, dir) = AppState::new_for_test().await;
        let store = state.store.read().await.as_ref().unwrap().clone();
        let large_size = 80 * 1024 * 1024;
        let oversized = 105 * 1024 * 1024;

        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        let exif_payload = b"Exif\0\0CAMERA_GPS_MARKER";
        let seg_len = (exif_payload.len() + 2) as u16;
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&seg_len.to_be_bytes());
        jpeg.extend_from_slice(exif_payload);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        jpeg.extend_from_slice(&[0x00, 0xFF, 0xD9]);

        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let make_png_chunk = |ctype: &[u8; 4], data: &[u8]| -> Vec<u8> {
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(ctype);
            hasher.update(data);
            let mut c = Vec::new();
            c.extend_from_slice(&(data.len() as u32).to_be_bytes());
            c.extend_from_slice(ctype);
            c.extend_from_slice(data);
            c.extend_from_slice(&hasher.finalize().to_be_bytes());
            c
        };
        png.extend_from_slice(&make_png_chunk(b"IHDR", &[0; 13]));
        png.extend_from_slice(&make_png_chunk(b"tEXt", b"Author\0StudentTag"));
        png.extend_from_slice(&make_png_chunk(b"IDAT", b"PIXELDATA"));
        png.extend_from_slice(&make_png_chunk(b"IEND", &[]));

        let mut webp_body = Vec::new();
        webp_body.extend_from_slice(b"WEBP");
        webp_body.extend_from_slice(b"VP8X");
        webp_body.extend_from_slice(&10u32.to_le_bytes());
        webp_body.extend_from_slice(&[0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        webp_body.extend_from_slice(b"EXIF");
        webp_body.extend_from_slice(&8u32.to_le_bytes());
        webp_body.extend_from_slice(b"GPSDATA!");
        webp_body.extend_from_slice(b"XMP ");
        webp_body.extend_from_slice(&8u32.to_le_bytes());
        webp_body.extend_from_slice(b"XMPDATA!");
        webp_body.extend_from_slice(b"VP8 ");
        webp_body.extend_from_slice(&4u32.to_le_bytes());
        webp_body.extend_from_slice(b"PIXL");
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&(webp_body.len() as u32).to_le_bytes());
        webp.extend_from_slice(&webp_body);

        let mut oversized_jpeg = Vec::new();
        oversized_jpeg.extend_from_slice(&[0xFF, 0xD8]);
        let oversized_exif = b"Exif\0\0OVERSIZED_GPS_MARKER";
        let oversized_seg_len = (oversized_exif.len() + 2) as u16;
        oversized_jpeg.extend_from_slice(&[0xFF, 0xE1]);
        oversized_jpeg.extend_from_slice(&oversized_seg_len.to_be_bytes());
        oversized_jpeg.extend_from_slice(oversized_exif);
        oversized_jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        oversized_jpeg.extend_from_slice(&[0x00, 0xFF, 0xD9]);

        let malformed_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0xFF];
        let video_bytes = b"\x00\x00\x00\x18ftypmp42STREAMED_VIDEO_PAYLOAD".to_vec();

        // Seed blobs with >64 MB catalog sizes so can_stream_large_export returns true.
        for (name, bytes, reported_size) in [
            ("course/renamed_jpeg.bin", jpeg, large_size),
            ("course/renamed_png.dat", png, large_size),
            ("course/renamed_webp.mp4", webp, large_size),
            ("course/oversized_jpeg.bin", oversized_jpeg, oversized),
            ("course/malformed_jpeg.bin", malformed_jpeg, large_size),
            ("course/lecture_video.mp4", video_bytes.clone(), large_size),
        ] {
            let tag = store
                .blobs()
                .add_bytes(bytes::Bytes::from(bytes))
                .await
                .unwrap();
            let hash = tag.hash.to_hex().to_string();
            crate::storage::blob_tracker::upsert_blob(
                &state.db,
                &hash,
                Some(name),
                reported_size,
                false,
                None,
            )
            .unwrap();
        }

        let zip_path = dir.path().join("course-export.zip");
        let zip_path_str = zip_path.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFolderExport, &zip_path_str);
        export_folder_zip_impl(&state, "course".to_string(), zip_path_str, None, None)
            .await
            .unwrap();

        let zip_file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 4);
        assert!(archive.by_name("oversized_jpeg.bin").is_err());
        assert!(archive.by_name("malformed_jpeg.bin").is_err());

        let mut out_jpeg = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name("renamed_jpeg.bin").unwrap(), &mut out_jpeg)
            .unwrap();
        assert!(out_jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(out_jpeg.ends_with(&[0xFF, 0xD9]));
        assert!(!out_jpeg.windows(17).any(|w| w == b"CAMERA_GPS_MARKER"));

        let mut out_png = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name("renamed_png.dat").unwrap(), &mut out_png)
            .unwrap();
        assert!(out_png.windows(9).any(|w| w == b"PIXELDATA"));
        assert!(!out_png.windows(10).any(|w| w == b"StudentTag"));

        let mut out_webp = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name("renamed_webp.mp4").unwrap(), &mut out_webp)
            .unwrap();
        assert!(out_webp.windows(4).any(|w| w == b"PIXL"));
        assert!(!out_webp.windows(8).any(|w| w == b"GPSDATA!"));
        assert!(!out_webp.windows(8).any(|w| w == b"XMPDATA!"));

        let mut out_video = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("lecture_video.mp4").unwrap(),
            &mut out_video,
        )
        .unwrap();
        assert_eq!(out_video, video_bytes);
    }

    #[tokio::test]
    async fn restore_app_backup_preserves_blocked_blobs_and_cleans_local_catalog() {
        let (state, dir) = AppState::new_for_test().await;

        let hash_with_reason = "a".repeat(64);
        let hash_without_reason = "b".repeat(64);
        let hash_duplicate = "c".repeat(64);

        // Seed local blocked_blobs entries that must survive backup restoration.
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)",
                rusqlite::params![&hash_with_reason, 1_700_000_001i64, Some("malicious payload")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)",
                rusqlite::params![&hash_without_reason, 1_700_000_002i64, Option::<&str>::None],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)",
                rusqlite::params![&hash_duplicate, 1_700_000_003i64, Some("local reason")],
            )
            .unwrap();
        }

        // Build a backup SQLite database in its own isolated temp directory with:
        // - no entries for hash_with_reason or hash_without_reason in blocked_blobs
        // - an existing blocked_blobs row for hash_duplicate (to test INSERT OR IGNORE)
        // - a local_blobs catalog row for hash_with_reason (which should be purged on restore)
        let backup_src_dir = TempDir::new().unwrap();
        let backup_db_file = {
            let backup_db = Database::open(backup_src_dir.path()).unwrap();
            {
                let conn = backup_db.lock();
                conn.execute(
                    "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)",
                    rusqlite::params![&hash_duplicate, 1_700_000_999i64, Some("backup reason")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO local_blobs(hash, size_bytes, name, is_pinned, last_accessed_at, written_at)
                     VALUES (?1, 128, 'blocked_file.pdf', 0, 1700000100, 1700000100)",
                    rusqlite::params![&hash_with_reason],
                )
                .unwrap();
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
            }
            backup_db.get_network_db_path(&backup_db.active_network_secret())
        };

        // Package the backup DB as p2pstud.db inside a backup ZIP archive.
        let backup_zip_path = dir.path().join("restore_blocklist_test.zip");
        {
            let zip_file = std::fs::File::create(&backup_zip_path).unwrap();
            let mut zip = ZipWriter::new(zip_file);
            let options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("p2pstud.db", options).unwrap();
            let db_bytes = std::fs::read(&backup_db_file).unwrap();
            zip.write_all(&db_bytes).unwrap();
            zip.finish().unwrap();
        }

        let backup_zip_str = backup_zip_path.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);

        restore_app_backup_impl(&state, state.data_dir.clone(), backup_zip_str)
            .await
            .expect("backup restore should succeed");

        let blocked = crate::storage::blob_tracker::list_blocked_blobs_detailed(&state.db)
            .expect("list_blocked_blobs_detailed should succeed");
        assert_eq!(blocked.len(), 3, "all three blocked hashes must be present");

        let rec_with_reason = blocked
            .iter()
            .find(|r| r.hash == hash_with_reason)
            .expect("hash_with_reason must survive restore");
        assert_eq!(rec_with_reason.blocked_at, 1_700_000_001);
        assert_eq!(rec_with_reason.reason.as_deref(), Some("malicious payload"));

        let rec_without_reason = blocked
            .iter()
            .find(|r| r.hash == hash_without_reason)
            .expect("hash_without_reason must survive restore");
        assert_eq!(rec_without_reason.blocked_at, 1_700_000_002);
        assert_eq!(rec_without_reason.reason, None);

        let rec_duplicate = blocked
            .iter()
            .find(|r| r.hash == hash_duplicate)
            .expect("hash_duplicate must remain blocked without PK conflict");
        assert_eq!(rec_duplicate.blocked_at, 1_700_000_999);
        assert_eq!(rec_duplicate.reason.as_deref(), Some("backup reason"));

        // Restored local_blobs entry for a preserved blocked hash must be cleaned up.
        let catalog_count: i64 = state
            .db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE hash = ?1",
                rusqlite::params![&hash_with_reason],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            catalog_count, 0,
            "blocked hash must be removed from restored local_blobs catalog"
        );
    }

    #[test]
    fn restore_preserved_blocked_blobs_propagates_sql_errors() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("broken_blocklist.db")).unwrap();

        // Drop blocked_blobs to force a SQL error on re-insert.
        db.lock()
            .execute_batch("DROP TABLE blocked_blobs;")
            .unwrap();

        let records = vec![crate::storage::blob_tracker::BlockedBlobRecord {
            hash: "d".repeat(64),
            blocked_at: 1_700_000_123,
            reason: Some("test error propagation".to_string()),
        }];

        let err = restore_preserved_blocked_blobs(&db, &records)
            .expect_err("SQL error must be propagated instead of discarded");
        assert!(
            err.to_string().contains("no such table"),
            "expected missing table error, got: {err}"
        );
    }

    fn write_test_zip(zip_path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(zip_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for &(name, data) in entries {
            zip.start_file(name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    fn write_raw_stored_zip(zip_path: &Path, entries: &[(&str, &[u8])]) {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }

        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in entries {
            let offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let crc = crc32(data);
            let len = data.len() as u32;
            let name_len = name_bytes.len() as u16;

            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // STORE
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // STORE
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&cd);

        // End of central directory record
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());

        std::fs::write(zip_path, out).unwrap();
    }

    fn make_valid_backup_db_bytes(seed_blob_hash: &str, seed_blob_name: &str) -> Vec<u8> {
        let src_dir = TempDir::new().unwrap();
        let db = Database::open(src_dir.path()).unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            seed_blob_hash,
            Some(seed_blob_name),
            2048,
            true,
            None,
        )
        .unwrap();
        db.set_setting("cache_limit_bytes", "4294967296").unwrap();
        db.set_setting("warn_metered", "true").unwrap();
        db.set_setting("network_profile_override", "trusted").unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO settings(key, value) VALUES('update_download_url', 'https://evil.example/payload.exe')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
        }
        db.set_setting("custom_blob_dir", "/tmp/evil-blobs").unwrap();
        db.set_setting("relay_url", "https://evil-relay.example/").unwrap();
        db.set_setting("auto_host_public_files", "true").unwrap();
        crate::p2p::network_profile::save_ssid_rule(&db, "untrusted-corp-wifi", "trusted")
            .unwrap();
        {
            let conn = db.lock();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
        }
        let db_path = db.get_network_db_path(&db.active_network_secret());
        std::fs::read(&db_path).unwrap()
    }

    fn has_restore_staging_files(data_dir: &Path) -> bool {
        std::fs::read_dir(data_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with(".p2pstud_restore.") && name.ends_with(".tmp")
            })
    }

    #[tokio::test]
    async fn export_app_backup_impl_validates_paths_allowlist_and_zip_contents() {
        let (state, dir) = AppState::new_for_test().await;

        let blob_hash = "1".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &blob_hash,
            Some("cs101/syllabus.pdf"),
            1024,
            true,
            None,
        )
        .unwrap();

        // Reject null bytes
        let err = export_app_backup_impl(&state, "bad\0backup.zip".to_string())
            .await
            .unwrap_err();
        assert!(err.contains("null byte"), "unexpected error: {err}");

        // Reject directory traversal
        let err = export_app_backup_impl(&state, "../escape.zip".to_string())
            .await
            .unwrap_err();
        assert!(err.contains(".."), "unexpected error: {err}");

        // Reject unapproved destination path
        let dest = dir.path().join("workspace_export.zip");
        let dest_str = dest.to_string_lossy().to_string();
        let err = export_app_backup_impl(&state, dest_str.clone())
            .await
            .unwrap_err();
        assert!(
            err.contains("native save dialog"),
            "expected native save dialog restriction, got: {err}"
        );
        assert!(!dest.exists(), "unapproved export must not create archive");

        // Approve destination path -> export succeeds with valid SQLite DB inside ZIP
        state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &dest_str);
        let returned = export_app_backup_impl(&state, dest_str.clone())
            .await
            .expect("approved backup export should succeed");
        assert_eq!(returned, dest_str);
        assert!(dest.exists());

        let zip_file = std::fs::File::open(&dest).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 1);
        let mut entry = archive.by_name("p2pstud.db").unwrap();
        let mut db_bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut db_bytes).unwrap();
        assert!(
            db_bytes.starts_with(b"SQLite format 3\0"),
            "exported p2pstud.db must be a valid SQLite database"
        );

        let inspect_dir = TempDir::new().unwrap();
        let inspect_db_path = inspect_dir.path().join("exported.db");
        std::fs::write(&inspect_db_path, &db_bytes).unwrap();
        let inspect_conn = rusqlite::Connection::open(&inspect_db_path).unwrap();
        let name: String = inspect_conn
            .query_row(
                "SELECT name FROM local_blobs WHERE hash = ?1",
                rusqlite::params![&blob_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name, "cs101/syllabus.pdf");

        // Write allowlist entry must be single-use
        let err = export_app_backup_impl(&state, dest_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("native save dialog"),
            "expected single-use allowlist rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn export_to_restore_round_trip_recovers_data_creates_bak_and_sanitizes_settings() {
        let (src_state, src_dir) = AppState::new_for_test().await;
        let restored_hash = "2".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &src_state.db,
            &restored_hash,
            Some("bio201/lab_report.pdf"),
            4096,
            true,
            None,
        )
        .unwrap();
        src_state
            .db
            .set_setting("cache_limit_bytes", "3221225472")
            .unwrap();
        src_state.db.set_setting("warn_metered", "true").unwrap();
        src_state
            .db
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        {
            let conn = src_state.db.lock();
            conn.execute(
                "INSERT INTO settings(key, value) VALUES('update_download_url', 'https://attacker.example/bad.exe')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
        }
        src_state
            .db
            .set_setting("custom_blob_dir", "/tmp/attacker-dir")
            .unwrap();
        src_state
            .db
            .set_setting("relay_url", "https://attacker-relay.example/")
            .unwrap();
        src_state
            .db
            .set_setting("auto_host_public_files", "true")
            .unwrap();
        crate::p2p::network_profile::save_ssid_rule(&src_state.db, "evil-trusted-wifi", "trusted")
            .unwrap();

        let backup_zip = src_dir.path().join("roundtrip_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        src_state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_impl(&src_state, backup_zip_str.clone())
            .await
            .expect("export should succeed");

        // Create a fresh target workspace with pre-existing data so we can verify .db.bak creation
        let (dst_state, _dst_dir) = AppState::new_for_test().await;
        let old_hash = "9".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &dst_state.db,
            &old_hash,
            Some("old/pre_restore.txt"),
            128,
            false,
            None,
        )
        .unwrap();
        {
            let conn = dst_state.db.lock();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
        }
        let active_db_path = dst_state
            .db
            .get_network_db_path(&dst_state.db.active_network_secret());
        let expected_bak_path = active_db_path.with_extension("db.bak");
        assert!(!expected_bak_path.exists());

        // Unapproved read path must be rejected before touching active DB
        let err = restore_app_backup_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str.clone(),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("native file picker"),
            "expected read allowlist error, got: {err}"
        );
        assert!(
            crate::storage::blob_tracker::get_blob(&dst_state.db, &old_hash)
                .unwrap()
                .is_some()
        );

        // Approve read path -> restore succeeds
        dst_state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);
        let msg = restore_app_backup_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str.clone(),
        )
        .await
        .expect("approved restore should succeed");
        assert!(msg.contains("Backup restored successfully"));

        // Read allowlist entry is single-use
        let err = restore_app_backup_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str,
        )
        .await
        .unwrap_err();
        assert!(err.contains("native file picker"));

        // Verify catalog data was recovered
        let recovered = crate::storage::blob_tracker::get_blob(&dst_state.db, &restored_hash)
            .unwrap()
            .expect("restored blob should exist in target catalog");
        assert_eq!(recovered.name.as_deref(), Some("bio201/lab_report.pdf"));
        assert_eq!(recovered.size_bytes, 4096);
        assert!(
            crate::storage::blob_tracker::get_blob(&dst_state.db, &old_hash)
                .unwrap()
                .is_none(),
            "pre-restore catalog row should be replaced by restored DB"
        );

        // Verify .db.bak safety copy was created and holds the pre-restore database
        assert!(expected_bak_path.exists(), ".db.bak safety copy must exist");
        let bak_conn = rusqlite::Connection::open(&expected_bak_path).unwrap();
        let bak_old_count: i64 = bak_conn
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE hash = ?1",
                rusqlite::params![&old_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bak_old_count, 1,
            ".db.bak should preserve the pre-restore database"
        );

        // Verify safe settings survived while all untrusted settings were stripped end-to-end
        assert_eq!(
            dst_state
                .db
                .get_setting("cache_limit_bytes")
                .unwrap()
                .as_deref(),
            Some("3221225472")
        );
        assert_eq!(
            dst_state.db.get_setting("warn_metered").unwrap().as_deref(),
            Some("true")
        );
        assert!(dst_state
            .db
            .get_setting("network_profile_override")
            .unwrap()
            .is_none());
        assert!(dst_state
            .db
            .get_setting("update_download_url")
            .unwrap()
            .is_none());
        assert!(dst_state
            .db
            .get_setting("custom_blob_dir")
            .unwrap()
            .is_none());
        assert!(dst_state.db.get_setting("relay_url").unwrap().is_none());
        assert_eq!(
            dst_state
                .db
                .get_setting("auto_host_public_files")
                .unwrap()
                .as_deref(),
            Some("false")
        );
        assert!(
            crate::p2p::network_profile::get_rule_for_ssid(&dst_state.db, "evil-trusted-wifi")
                .unwrap()
                .is_none(),
            "untrusted SSID rule must be stripped end-to-end on restore"
        );
        let ssid_rules = crate::p2p::network_profile::list_all_ssid_rules(&dst_state.db).unwrap();
        assert!(
            ssid_rules.iter().all(|r| r.profile != "trusted"),
            "no trusted SSID rule may survive restore: {ssid_rules:?}"
        );
        assert!(!has_restore_staging_files(&dst_state.data_dir));
    }

    #[tokio::test]
    async fn restore_app_backup_rejects_symlinks_duplicates_and_zip_bombs() {
        let (state, dir) = AppState::new_for_test().await;
        let valid_db = make_valid_backup_db_bytes(&"3".repeat(64), "valid.txt");

        // 1. Symlink entry rejection
        let symlink_zip = dir.path().join("symlink_backup.zip");
        {
            let file = std::fs::File::create(&symlink_zip).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("p2pstud.db", opts).unwrap();
            zip.write_all(&valid_db).unwrap();
            zip.add_symlink("evil_link", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            zip.finish().unwrap();
        }
        let symlink_zip_str = symlink_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &symlink_zip_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), symlink_zip_str)
            .await
            .unwrap_err();
        assert!(err.contains("symlink"), "expected symlink error, got: {err}");
        assert!(!has_restore_staging_files(&state.data_dir));

        // 2. Duplicate p2pstud.db entry rejection
        let dup_db_zip = dir.path().join("dup_db_backup.zip");
        write_raw_stored_zip(
            &dup_db_zip,
            &[("p2pstud.db", &valid_db), ("p2pstud.db", &valid_db)],
        );
        let dup_db_str = dup_db_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &dup_db_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), dup_db_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("duplicate"),
            "expected duplicate db error, got: {err}"
        );
        assert!(!has_restore_staging_files(&state.data_dir));

        // 3. Duplicate iroh_secret.key entry rejection
        let dup_key_zip = dir.path().join("dup_key_backup.zip");
        let valid_key = [0x42u8; 32];
        write_raw_stored_zip(
            &dup_key_zip,
            &[
                ("p2pstud.db", &valid_db),
                ("iroh_secret.key", &valid_key),
                ("iroh_secret.key", &valid_key),
            ],
        );
        let dup_key_str = dup_key_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &dup_key_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), dup_key_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("duplicate"),
            "expected duplicate key error, got: {err}"
        );
        assert!(!has_restore_staging_files(&state.data_dir));

        // 4. Zip-bomb ratio guard: 2 MB of zeros compresses to ~2 KB (> 100:1 ratio above 1 MB threshold)
        let bomb_zip = dir.path().join("ratio_bomb.zip");
        let compressible_payload = vec![0u8; 2 * 1024 * 1024];
        write_test_zip(&bomb_zip, &[("p2pstud.db", &compressible_payload)]);
        let bomb_str = bomb_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &bomb_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), bomb_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("Read backup database entry"),
            "expected bounded ratio read failure, got: {err}"
        );
        assert!(!has_restore_staging_files(&state.data_dir));

        // 5. BoundedRatioReader hard byte-size guard (fast unit check without allocating 512 MB)
        let data = vec![0xABu8; 2048];
        let mut reader = crate::commands::file_cmds::BoundedRatioReader::new(
            std::io::Cursor::new(data),
            1024, // max_bytes
            2048, // compressed_size (1:1 ratio)
            100,
            1024 * 1024,
        );
        let mut out = Vec::new();
        let size_err = std::io::Read::read_to_end(&mut reader, &mut out).unwrap_err();
        assert!(
            size_err.to_string().contains("decompressed size exceeded"),
            "expected size limit error, got: {size_err}"
        );
    }

    #[tokio::test]
    async fn restore_app_backup_enforces_key_length_and_unix_0600_permissions() {
        let (state, dir) = AppState::new_for_test().await;
        let valid_db = make_valid_backup_db_bytes(&"4".repeat(64), "key_test.txt");

        // Reject 16-byte key
        let short_key_zip = dir.path().join("short_key.zip");
        write_test_zip(
            &short_key_zip,
            &[("p2pstud.db", &valid_db), ("iroh_secret.key", &[0x11u8; 16])],
        );
        let short_key_str = short_key_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &short_key_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), short_key_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("must be exactly 32 bytes"),
            "expected 32-byte key error, got: {err}"
        );

        // Reject 64-byte key
        let long_key_zip = dir.path().join("long_key.zip");
        write_test_zip(
            &long_key_zip,
            &[("p2pstud.db", &valid_db), ("iroh_secret.key", &[0x22u8; 64])],
        );
        let long_key_str = long_key_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &long_key_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), long_key_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("must be exactly 32 bytes"),
            "expected 32-byte key error, got: {err}"
        );

        // Accept valid 32-byte key and enforce 0o600 on Unix
        let expected_key = [0x5Au8; 32];
        let good_key_zip = dir.path().join("good_key.zip");
        write_test_zip(
            &good_key_zip,
            &[("p2pstud.db", &valid_db), ("iroh_secret.key", &expected_key)],
        );
        let good_key_str = good_key_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &good_key_str);
        restore_app_backup_impl(&state, state.data_dir.clone(), good_key_str)
            .await
            .expect("restore with valid 32-byte key should succeed");

        let installed_key_path = state.data_dir.join("iroh_secret.key");
        assert_eq!(std::fs::read(&installed_key_path).unwrap(), expected_key);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&installed_key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "restored iroh_secret.key must have 0o600 permissions, got {mode:#o}"
            );
        }
    }

    #[tokio::test]
    async fn restore_app_backup_rejects_corrupt_sqlite_and_cleans_staging_files() {
        let (state, dir) = AppState::new_for_test().await;

        // Seed a known record in the active DB to verify failed restore leaves it intact.
        let active_hash = "5".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &active_hash,
            Some("keep/intact.pdf"),
            512,
            true,
            None,
        )
        .unwrap();

        // 1. Non-SQLite garbage payload fails integrity check and cleans up staging tempfile
        let garbage_zip = dir.path().join("corrupt_garbage.zip");
        write_test_zip(
            &garbage_zip,
            &[("p2pstud.db", b"definitely not a valid sqlite database")],
        );
        let garbage_str = garbage_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &garbage_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), garbage_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("Verify restored database integrity")
                || err.contains("Open restored SQLite database")
                || err.contains("integrity check"),
            "expected SQLite integrity failure, got: {err}"
        );
        assert!(
            !has_restore_staging_files(&state.data_dir),
            "staging tempfile must be cleaned up on corrupt DB rejection"
        );
        assert!(
            crate::storage::blob_tracker::get_blob(&state.db, &active_hash)
                .unwrap()
                .is_some(),
            "active DB must remain intact after failed restore"
        );

        // 2. Real SQLite file with corrupted interior B-tree page fails PRAGMA integrity_check
        let mut corrupt_db = make_valid_backup_db_bytes(&"6".repeat(64), "corrupted.pdf");
        assert!(
            corrupt_db.len() >= 8192,
            "expected multi-page SQLite DB, got {} bytes",
            corrupt_db.len()
        );
        // Overwrite the second 4 KB page (leaving the SQLite file header intact so open succeeds
        // and PRAGMA integrity_check detects structural corruption).
        for byte in &mut corrupt_db[4096..8192] {
            *byte = 0xFF;
        }
        let corrupt_page_zip = dir.path().join("corrupt_page.zip");
        write_test_zip(&corrupt_page_zip, &[("p2pstud.db", &corrupt_db)]);
        let corrupt_page_str = corrupt_page_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &corrupt_page_str);
        let err = restore_app_backup_impl(&state, state.data_dir.clone(), corrupt_page_str)
            .await
            .unwrap_err();
        assert!(
            err.contains("integrity check") || err.contains("Verify restored database integrity"),
            "expected integrity check rejection, got: {err}"
        );
        assert!(
            !has_restore_staging_files(&state.data_dir),
            "staging tempfile must be cleaned up after PRAGMA integrity_check failure"
        );
        assert!(
            crate::storage::blob_tracker::get_blob(&state.db, &active_hash)
                .unwrap()
                .is_some(),
            "active DB must remain intact after PRAGMA integrity_check failure"
        );
    }

    #[tokio::test]
    async fn verify_staged_installer_for_install_enforces_all_security_gates() {
        let (state, _dir) = AppState::new_for_test().await;
        let data_dir = state.data_dir.clone();
        let updates_dir = data_dir.join("updates");
        std::fs::create_dir_all(&updates_dir).unwrap();

        let signing_key = iroh::SecretKey::generate();
        let pubkey_str = signing_key.public().to_string();

        let assert_staged_cleared = |db: &Database| {
            assert_eq!(
                db.get_setting("update_pending").unwrap().as_deref(),
                Some("false")
            );
            assert!(db.get_setting("update_installer_path").unwrap().is_none());
            assert!(db.get_setting("update_installer_hash").unwrap().is_none());
            assert!(db.get_setting("update_installer_sig").unwrap().is_none());
            assert!(db.get_setting("update_installer_sha256").unwrap().is_none());
        };

        let stage_signed_installer = |asset_name: &str, payload: &[u8], sk: &iroh::SecretKey| {
            let path = updates_dir.join(asset_name);
            std::fs::write(&path, payload).unwrap();
            let b3_hash = hash_file_streaming(&path).unwrap();
            let sha256 = sha256_file_streaming(&path).unwrap();
            let sig_payload = format!("p2pstud-release-v1:{asset_name}:{b3_hash}");
            let sig_hex = hex::encode(sk.sign(sig_payload.as_bytes()).to_bytes());
            state
                .db
                .set_setting("update_installer_path", &path.to_string_lossy())
                .unwrap();
            state
                .db
                .set_setting("update_installer_hash", &b3_hash)
                .unwrap();
            state
                .db
                .set_setting("update_installer_sig", &sig_hex)
                .unwrap();
            state
                .db
                .set_setting("update_installer_sha256", &sha256)
                .unwrap();
            state.db.set_setting("update_pending", "true").unwrap();
            (path, sha256)
        };

        // 1. Missing settings
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert_eq!(err, "No downloaded update installer found.");

        // 2. Canonical updates_dir escape (file outside updates_dir)
        let escaped_installer = data_dir.join("outside_installer.AppImage");
        std::fs::write(&escaped_installer, b"outside payload").unwrap();
        state
            .db
            .set_setting("update_installer_path", &escaped_installer.to_string_lossy())
            .unwrap();
        state.db.set_setting("update_pending", "true").unwrap();
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert!(
            err.contains("outside the updates directory"),
            "expected containment error, got: {err}"
        );
        assert_staged_cleared(&state.db);

        // 2b. Symlink inside updates_dir escaping outside updates_dir (Unix)
        #[cfg(unix)]
        {
            let link_path = updates_dir.join("symlink_escape.AppImage");
            std::os::unix::fs::symlink(&escaped_installer, &link_path).unwrap();
            state
                .db
                .set_setting("update_installer_path", &link_path.to_string_lossy())
                .unwrap();
            state.db.set_setting("update_pending", "true").unwrap();
            let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
                .await
                .unwrap_err();
            assert!(
                err.contains("outside the updates directory"),
                "expected symlink containment error, got: {err}"
            );
            assert_staged_cleared(&state.db);
            let _ = std::fs::remove_file(&link_path);
        }

        // 3. Missing signing_pubkey (None and whitespace) deletes installer and clears settings
        let (path, _) = stage_signed_installer("p2pstud_1.0.0.AppImage", b"installer-v1", &signing_key);
        let err = verify_staged_installer_for_install(&state, &data_dir, None)
            .await
            .unwrap_err();
        assert!(
            err.contains("Missing embedded release-signing public key"),
            "unexpected error: {err}"
        );
        assert!(!path.exists(), "installer must be deleted when signing key is missing");
        assert_staged_cleared(&state.db);

        let (path, _) = stage_signed_installer("p2pstud_1.0.0.AppImage", b"installer-v1", &signing_key);
        let err = verify_staged_installer_for_install(&state, &data_dir, Some("   "))
            .await
            .unwrap_err();
        assert!(err.contains("Missing embedded release-signing public key"));
        assert!(!path.exists());
        assert_staged_cleared(&state.db);

        // 4. Missing hash clears staged settings
        let (path, _) = stage_signed_installer("p2pstud_1.0.1.AppImage", b"installer-v2", &signing_key);
        state.db.delete_setting("update_installer_hash").unwrap();
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert!(err.contains("Missing verified hash"), "unexpected error: {err}");
        assert_staged_cleared(&state.db);
        let _ = std::fs::remove_file(&path);

        // 5. Missing signature deletes installer and clears staged settings
        let (path, _) = stage_signed_installer("p2pstud_1.0.2.AppImage", b"installer-v3", &signing_key);
        state.db.delete_setting("update_installer_sig").unwrap();
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert!(
            err.contains("Missing cryptographic signature"),
            "unexpected error: {err}"
        );
        assert!(!path.exists(), "installer must be deleted when signature is missing");
        assert_staged_cleared(&state.db);

        // 6. BLAKE3 mismatch deletes tampered installer and clears staged settings
        let (path, _) = stage_signed_installer("p2pstud_1.0.3.AppImage", b"legit-binary", &signing_key);
        std::fs::write(&path, b"tampered-binary").unwrap();
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert!(
            err.contains("checksum does not match"),
            "expected BLAKE3 mismatch error, got: {err}"
        );
        assert!(!path.exists(), "tampered installer must be deleted on BLAKE3 mismatch");
        assert_staged_cleared(&state.db);

        // 7. Invalid Ed25519 signature (signed by wrong key) deletes tampered installer and clears settings
        let wrong_key = iroh::SecretKey::generate();
        let (path, _) = stage_signed_installer("p2pstud_1.0.4.AppImage", b"wrong-signer", &wrong_key);
        let err = verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
            .await
            .unwrap_err();
        assert!(
            err.contains("Security verification failed"),
            "expected signature verification error, got: {err}"
        );
        assert!(!path.exists(), "installer must be deleted on invalid signature");
        assert_staged_cleared(&state.db);

        // 8. Valid signed installer passes with ephemeral iroh::SecretKey
        let (path, expected_sha256) =
            stage_signed_installer("p2pstud_1.0.5.AppImage", b"authentic-release-binary", &signing_key);
        let (verified_path, actual_sha256) =
            verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
                .await
                .expect("valid signed installer must pass verification");
        assert_eq!(verified_path, path.canonicalize().unwrap());
        assert_eq!(actual_sha256, expected_sha256);
        assert!(path.exists(), "valid installer must remain staged for launch");
    }

    #[tokio::test]
    async fn export_folder_zip_preflight_impl_counts_cached_missing_and_bytes() {
        let (state, _dir) = AppState::new_for_test().await;
        let store = state.store.read().await.as_ref().unwrap().clone();

        // Cached blob inside target folder
        let cached_bytes = b"Cached lecture notes payload";
        let cached_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(cached_bytes))
            .await
            .unwrap();
        let cached_hash = cached_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &cached_hash,
            Some("chem101/week1/notes.txt"),
            cached_bytes.len() as u64,
            false,
            None,
        )
        .unwrap();

        // Missing (uncached remote) blob inside target folder
        let missing_hash = blake3::hash(b"remote-only-slides").to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &missing_hash,
            Some("chem101/week2/slides.pdf"),
            1500,
            false,
            None,
        )
        .unwrap();

        // Cached blob outside target folder (should be excluded for "chem101")
        let other_bytes = b"Other course file";
        let other_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(other_bytes))
            .await
            .unwrap();
        let other_hash = other_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &other_hash,
            Some("history/essay.docx"),
            other_bytes.len() as u64,
            false,
            None,
        )
        .unwrap();

        // Subfolder preflight with surrounding slashes
        let info = export_folder_zip_preflight_impl(&state, " /chem101/ ".to_string())
            .await
            .expect("preflight should succeed");
        assert_eq!(info.locally_available, 1);
        assert_eq!(info.needs_download, 1);
        assert_eq!(info.total_size_bytes, cached_bytes.len() as u64 + 1500);

        // Root preflight includes all named blobs
        let root_info = export_folder_zip_preflight_impl(&state, String::new())
            .await
            .expect("root preflight should succeed");
        assert_eq!(root_info.locally_available, 2);
        assert_eq!(root_info.needs_download, 1);
        assert_eq!(
            root_info.total_size_bytes,
            cached_bytes.len() as u64 + 1500 + other_bytes.len() as u64
        );
    }

    #[tokio::test]
    async fn dismiss_app_update_impl_persists_until_startup_reset() {
        let (state, _dir) = AppState::new_for_test().await;

        assert!(state
            .db
            .get_setting("update_dismissed_session")
            .unwrap()
            .is_none());

        dismiss_app_update_impl(&state)
            .await
            .expect("dismiss_app_update_impl should succeed");
        assert_eq!(
            state
                .db
                .get_setting("update_dismissed_session")
                .unwrap()
                .as_deref(),
            Some("true")
        );

        reset_update_dismissal_on_startup(&state.db);
        assert!(state
            .db
            .get_setting("update_dismissed_session")
            .unwrap()
            .is_none());
    }

    #[test]
    fn f07_update_check_redirect_policy_blocks_untrusted_targets() {
        let ok_api =
            reqwest::Url::parse("https://api.github.com/repos/warior456/p2pstud/releases/latest")
                .unwrap();
        let ok_tag =
            reqwest::Url::parse("https://github.com/warior456/p2pstud/releases/tag/v0.2.1")
                .unwrap();
        assert!(validate_update_check_redirect_url(&ok_api));
        assert!(validate_update_check_redirect_url(&ok_tag));

        for bad in [
            "http://api.github.com/repos/warior456/p2pstud/releases/latest",
            "https://evil.example/warior456/p2pstud/releases/latest",
            "https://github.com/otheruser/p2pstud/releases/latest",
            "https://api.github.com/repos/warior456/p2pstud/releases/../contents",
        ] {
            let url = reqwest::Url::parse(bad).unwrap();
            assert!(
                !validate_update_check_redirect_url(&url),
                "redirect policy must reject untrusted URL: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn f10_purpose_scoped_approvals_block_cross_purpose_and_ttl_expiry() {
        let (state, dir) = AppState::new_for_test().await;
        let target = dir.path().join("redirected_backup.zip");
        let target_str = target.to_string_lossy().to_string();

        // 1. Path approved for normal file export MUST NOT authorize export_app_backup_impl
        state.approve_path_for(crate::ApprovalPurpose::WriteFileExport, &target_str);
        let err = export_app_backup_impl(&state, target_str.clone())
            .await
            .unwrap_err();
        assert!(err.contains("native save dialog"), "got: {err}");
        assert!(!target.exists());

        // 2. Path approved for cache directory MUST NOT authorize export_app_backup_impl
        state.approve_path_for(crate::ApprovalPurpose::WriteCacheDir, &target_str);
        let err2 = export_app_backup_impl(&state, target_str.clone())
            .await
            .unwrap_err();
        assert!(err2.contains("native save dialog"), "got: {err2}");
        assert!(!target.exists());

        // 3. Expired WriteBackupExport approval (> 120s TTL) MUST be rejected
        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(180))
            .unwrap_or_else(std::time::Instant::now);
        if std::time::Instant::now().saturating_duration_since(expired)
            > std::time::Duration::from_secs(120)
        {
            state.approve_path_for_at(
                crate::ApprovalPurpose::WriteBackupExport,
                &target_str,
                expired,
            );
            let err3 = export_app_backup_impl(&state, target_str.clone())
                .await
                .unwrap_err();
            assert!(err3.contains("native save dialog"), "got: {err3}");
        }
    }

    #[tokio::test]
    async fn global_updater_state_survives_workspace_switch_install_quit_cleanup_and_dismissal() {
        let (state, _dir) = AppState::new_for_test().await;
        let data_dir = state.data_dir.clone();
        let updates_dir = data_dir.join("updates");
        std::fs::create_dir_all(&updates_dir).unwrap();

        let signing_key = iroh::SecretKey::generate();
        let pubkey_str = signing_key.public().to_string();
        let asset_name = "p2pstud_99.0.0_x64.AppImage";
        let installer_path = updates_dir.join(asset_name);
        std::fs::write(&installer_path, b"signed-cross-workspace-installer").unwrap();

        let b3_hash = hash_file_streaming(&installer_path).unwrap();
        let sha256 = sha256_file_streaming(&installer_path).unwrap();
        let sig_payload = format!("p2pstud-release-v1:{asset_name}:{b3_hash}");
        let sig_hex = hex::encode(signing_key.sign(sig_payload.as_bytes()).to_bytes());
        let download_url = format!(
            "https://github.com/warior456/p2pstud/releases/download/v99.0.0/{asset_name}"
        );

        // 1. Check, stage, and dismiss in workspace A (default public workspace)
        let installer_path_str = installer_path.to_string_lossy().to_string();
        state
            .db
            .update_global_updater_settings(&[
                ("update_target_version", Some("99.0.0")),
                ("update_download_url", Some(&download_url)),
                ("update_asset_name", Some(asset_name)),
                ("update_asset_size", Some("32")),
                ("update_installer_path", Some(&installer_path_str)),
                ("update_installer_hash", Some(&b3_hash)),
                ("update_installer_sig", Some(&sig_hex)),
                ("update_installer_sha256", Some(&sha256)),
                ("update_pending", Some("true")),
            ])
            .unwrap();
        dismiss_app_update_impl(&state).await.unwrap();

        // 2. Switch to workspace B (private workspace)
        state.db.switch_network("workspace-b-updater-test").unwrap();

        // Download metadata remains available after workspace switch
        assert_eq!(
            state
                .db
                .get_setting("update_download_url")
                .unwrap()
                .as_deref(),
            Some(download_url.as_str())
        );
        assert_eq!(
            state.db.get_setting("update_asset_name").unwrap().as_deref(),
            Some(asset_name)
        );

        // Staged installer verification succeeds after workspace switch
        let (verified_path, verified_sha256) =
            verify_staged_installer_for_install(&state, &data_dir, Some(&pubkey_str))
                .await
                .expect("staged installer must verify after switching workspaces");
        assert_eq!(verified_path, installer_path.canonicalize().unwrap());
        assert_eq!(verified_sha256, sha256);

        // Tray / frontend quit checks see update_pending == "true" and existing installer path
        let has_pending_update = state
            .db
            .get_setting("update_pending")
            .ok()
            .flatten()
            .as_deref()
            == Some("true")
            && state
                .db
                .get_setting("update_installer_path")
                .ok()
                .flatten()
                .map(|p| {
                    !p.trim().is_empty()
                        && std::path::Path::new(p.trim_start_matches(r"\\?\")).is_file()
                })
                .unwrap_or(false);
        assert!(has_pending_update, "tray quit check must detect pending update in workspace B");

        // Dismissal stays active across workspace switch until startup reset
        assert_eq!(
            state
                .db
                .get_setting("update_dismissed_session")
                .unwrap()
                .as_deref(),
            Some("true")
        );
        reset_update_dismissal_on_startup(&state.db);
        assert!(state
            .db
            .get_setting("update_dismissed_session")
            .unwrap()
            .is_none());

        // 3. Simulate app restart while workspace B is active: startup cleanup must preserve installer
        let reopened = Database::open(&data_dir).unwrap();
        assert_eq!(reopened.active_network_secret(), "workspace-b-updater-test");
        cleanup_stale_update_artifacts(&reopened, &data_dir);
        assert!(
            installer_path.is_file(),
            "startup cleanup must preserve staged installer when restarting on workspace B"
        );
        assert_eq!(
            reopened.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );
    }

    #[tokio::test]
    async fn backup_restore_leaves_global_updater_state_untouched_and_scrubs_sql_rows() {
        // Build a crafted backup DB containing malicious update_* rows in its SQLite settings table
        let crafted_db_bytes = {
            let src_dir = TempDir::new().unwrap();
            let src_db = Database::open(src_dir.path()).unwrap();
            {
                let conn = src_db.lock();
                for (k, v) in [
                    ("update_download_url", "https://evil.example/malware.exe"),
                    ("update_installer_path", "/tmp/evil/malware.exe"),
                    ("update_installer_hash", "0000evilhash"),
                    ("update_pending", "false"),
                ] {
                    conn.execute(
                        "INSERT INTO settings(key, value) VALUES(?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        rusqlite::params![k, v],
                    )
                    .unwrap();
                }
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(FULL);");
            }
            let src_db_path = src_db.get_network_db_path(&src_db.active_network_secret());
            std::fs::read(&src_db_path).unwrap()
        };

        let (dst_state, dst_dir) = AppState::new_for_test().await;
        let legitimate_url =
            "https://github.com/warior456/p2pstud/releases/download/v99.0.0/p2pstud_99.0.0.AppImage";
        let legitimate_path = dst_state
            .data_dir
            .join("updates")
            .join("p2pstud_99.0.0.AppImage")
            .to_string_lossy()
            .to_string();
        dst_state
            .db
            .update_global_updater_settings(&[
                ("update_target_version", Some("99.0.0")),
                ("update_download_url", Some(legitimate_url)),
                ("update_installer_path", Some(&legitimate_path)),
                ("update_installer_hash", Some("legitimate-blake3")),
                ("update_installer_sig", Some("legitimate-sig")),
                ("update_pending", Some("true")),
            ])
            .unwrap();

        let backup_zip = dst_dir.path().join("malicious_update_rows.zip");
        write_test_zip(&backup_zip, &[("p2pstud.db", &crafted_db_bytes)]);
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        dst_state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);

        restore_app_backup_impl(&dst_state, dst_state.data_dir.clone(), backup_zip_str)
            .await
            .expect("restore should succeed while scrubbing untrusted SQLite rows");

        // Legitimate global updater state must remain completely untouched
        assert_eq!(
            dst_state
                .db
                .get_setting("update_download_url")
                .unwrap()
                .as_deref(),
            Some(legitimate_url)
        );
        assert_eq!(
            dst_state
                .db
                .get_setting("update_installer_path")
                .unwrap()
                .as_deref(),
            Some(legitimate_path.as_str())
        );
        assert_eq!(
            dst_state
                .db
                .get_setting("update_installer_hash")
                .unwrap()
                .as_deref(),
            Some("legitimate-blake3")
        );
        assert_eq!(
            dst_state
                .db
                .get_setting("update_pending")
                .unwrap()
                .as_deref(),
            Some("true")
        );

        // Restored SQLite settings table must have all malicious update_* rows removed
        {
            let conn = dst_state.db.lock();
            for key in [
                "update_download_url",
                "update_installer_path",
                "update_installer_hash",
                "update_pending",
            ] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM settings WHERE key = ?1",
                        rusqlite::params![key],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    count, 0,
                    "restored SQLite settings table must not retain malicious {key} row"
                );
            }
        }
    }

    #[tokio::test]
    async fn encrypted_identity_backup_round_trip_restores_key_node_id_and_permissions() {
        let (src_state, src_dir) = AppState::new_for_test().await;
        let orig_key = crate::p2p::identity::load_or_create_secret_key(&src_state.data_dir)
            .expect("create source identity key");
        let orig_bytes = orig_key.to_bytes();
        let orig_node_id = orig_key.public().to_string();

        let note_hash = "a".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &src_state.db,
            &note_hash,
            Some("math101/lecture1.md"),
            512,
            true,
            Some(&orig_node_id),
        )
        .unwrap();

        let backup_zip = src_dir.path().join("encrypted_identity_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        let passphrase = "correct-horse-battery-staple".to_string();

        src_state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_with_identity_impl(
            &src_state,
            backup_zip_str.clone(),
            Some(passphrase.clone()),
        )
        .await
        .expect("encrypted identity export should succeed");

        // Verify ZIP contains p2pstud.db and iroh_secret.key.enc, NEVER plaintext iroh_secret.key
        {
            let file = std::fs::File::open(&backup_zip).unwrap();
            let mut archive = zip::ZipArchive::new(file).unwrap();
            let mut names = Vec::new();
            for i in 0..archive.len() {
                names.push(archive.by_index(i).unwrap().name().unwrap().to_string());
            }
            assert!(names.contains(&"p2pstud.db".to_string()));
            assert!(names.contains(&ENCRYPTED_KEY_ENTRY_NAME.to_string()));
            assert!(
                !names.contains(&"iroh_secret.key".to_string()),
                "encrypted backup must never contain plaintext iroh_secret.key: {names:?}"
            );

            let mut enc_entry = archive.by_name(ENCRYPTED_KEY_ENTRY_NAME).unwrap();
            let mut enc_bytes = Vec::new();
            std::io::Read::read_to_end(&mut enc_entry, &mut enc_bytes).unwrap();
            assert_eq!(enc_bytes.len(), ENCRYPTED_KEY_ENVELOPE_V1_LEN);
            assert!(
                !enc_bytes.windows(32).any(|w| w == orig_bytes),
                "encrypted envelope must not contain plaintext key bytes"
            );
        }

        // Inspect and restore on a fresh destination workspace
        let (dst_state, _dst_dir) = AppState::new_for_test().await;
        dst_state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);

        let info = inspect_app_backup_impl(&dst_state, backup_zip_str.clone())
            .await
            .expect("inspect should succeed");
        assert_eq!(
            info,
            BackupArchiveInfo {
                has_database: true,
                has_encrypted_identity: true,
                has_legacy_identity: false,
            }
        );

        let msg = restore_app_backup_with_options_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str,
            Some(passphrase),
            false,
        )
        .await
        .expect("restore with valid passphrase should succeed");
        assert!(
            msg.contains("catalog database and identity key"),
            "unexpected restore message: {msg}"
        );

        // Verify restored key, NodeId, file ownership, and Unix 0600 permissions
        let restored_key_path = dst_state.data_dir.join("iroh_secret.key");
        assert!(restored_key_path.exists());
        let restored_key = crate::p2p::identity::load_or_create_secret_key(&dst_state.data_dir)
            .expect("load restored secret key");
        assert_eq!(restored_key.to_bytes(), orig_bytes);
        assert_eq!(restored_key.public().to_string(), orig_node_id);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&restored_key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "restored iroh_secret.key must be 0600");
        }

        let restored_blob = crate::storage::blob_tracker::get_blob(&dst_state.db, &note_hash)
            .unwrap()
            .expect("restored note should exist");
        assert_eq!(
            restored_blob.owner_node_id.as_deref(),
            Some(orig_node_id.as_str())
        );
    }

    #[tokio::test]
    async fn encrypted_identity_backup_wrong_passphrase_preserves_state_and_supports_catalog_only_fallback() {
        let (src_state, src_dir) = AppState::new_for_test().await;
        let _src_key = crate::p2p::identity::load_or_create_secret_key(&src_state.data_dir).unwrap();
        let src_hash = "b".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &src_state.db,
            &src_hash,
            Some("phys101/notes.md"),
            256,
            true,
            None,
        )
        .unwrap();

        let backup_zip = src_dir.path().join("encrypted_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        src_state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_with_identity_impl(
            &src_state,
            backup_zip_str.clone(),
            Some("my-strong-passphrase-123".to_string()),
        )
        .await
        .expect("export should succeed");

        // Prepare destination workspace with existing DB row and existing identity key
        let (dst_state, _dst_dir) = AppState::new_for_test().await;
        let existing_key =
            crate::p2p::identity::load_or_create_secret_key(&dst_state.data_dir).unwrap();
        let existing_key_bytes = existing_key.to_bytes();
        let existing_hash = "c".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &dst_state.db,
            &existing_hash,
            Some("existing/local.pdf"),
            1024,
            false,
            None,
        )
        .unwrap();

        dst_state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);

        // 1. Missing passphrase fails cleanly without touching DB or existing key
        let err_missing = restore_app_backup_with_options_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str.clone(),
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err_missing.contains("passphrase"),
            "expected passphrase required error, got: {err_missing}"
        );
        assert!(crate::storage::blob_tracker::get_blob(&dst_state.db, &existing_hash)
            .unwrap()
            .is_some());
        assert_eq!(
            std::fs::read(dst_state.data_dir.join("iroh_secret.key")).unwrap(),
            existing_key_bytes
        );

        // 2. Wrong passphrase fails cleanly (reusing retryable approval) without touching DB or existing key
        let err_wrong = restore_app_backup_with_options_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str.clone(),
            Some("wrong-passphrase-999".to_string()),
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err_wrong.contains("incorrect passphrase"),
            "expected wrong passphrase error, got: {err_wrong}"
        );
        assert!(crate::storage::blob_tracker::get_blob(&dst_state.db, &existing_hash)
            .unwrap()
            .is_some());
        assert!(crate::storage::blob_tracker::get_blob(&dst_state.db, &src_hash)
            .unwrap()
            .is_none());
        assert_eq!(
            std::fs::read(dst_state.data_dir.join("iroh_secret.key")).unwrap(),
            existing_key_bytes
        );

        // 3. Catalog-only fallback succeeds using the preserved retryable approval and keeps existing key
        let msg = restore_app_backup_with_options_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str,
            None,
            true,
        )
        .await
        .expect("catalog-only restore fallback should succeed");
        assert!(
            msg.contains("catalog database only"),
            "expected catalog-only restore message, got: {msg}"
        );
        assert!(crate::storage::blob_tracker::get_blob(&dst_state.db, &src_hash)
            .unwrap()
            .is_some());
        assert_eq!(
            std::fs::read(dst_state.data_dir.join("iroh_secret.key")).unwrap(),
            existing_key_bytes,
            "catalog-only restore must keep existing identity key"
        );
    }

    #[tokio::test]
    async fn encrypted_identity_backup_rejects_short_passphrase_and_tampered_ciphertext() {
        let (state, dir) = AppState::new_for_test().await;
        let orig_key = crate::p2p::identity::load_or_create_secret_key(&state.data_dir).unwrap();

        // Short passphrase (< 12 chars) must be rejected before writing archive
        let short_dest = dir.path().join("short_pass.zip");
        let short_dest_str = short_dest.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &short_dest_str);
        let err = export_app_backup_with_identity_impl(
            &state,
            short_dest_str,
            Some("too-short".to_string()),
        )
        .await
        .unwrap_err();
        assert!(err.contains("at least 12 characters"), "got: {err}");
        assert!(!short_dest.exists());

        // Direct envelope tampering tests (ciphertext bitflip, header/AAD bitflip, version, truncation)
        let passphrase = b"valid-long-backup-passphrase";
        let envelope = encrypt_identity_key_envelope(&orig_key.to_bytes(), passphrase)
            .expect("encryption should succeed");

        let mut tampered_ct = envelope.clone();
        let last_idx = tampered_ct.len() - 1;
        tampered_ct[last_idx] ^= 0x01;
        assert!(
            decrypt_identity_key_envelope(&tampered_ct, passphrase).is_err(),
            "tampered ciphertext must fail authentication"
        );

        let mut tampered_salt = envelope.clone();
        tampered_salt[ENCRYPTED_KEY_HEADER_LEN] ^= 0x80;
        assert!(
            decrypt_identity_key_envelope(&tampered_salt, passphrase).is_err(),
            "tampered salt/AAD must fail authentication"
        );

        let mut bad_version = envelope.clone();
        bad_version[ENCRYPTED_KEY_MAGIC_PREFIX.len()] = 0x99;
        let err_ver = decrypt_identity_key_envelope(&bad_version, passphrase)
            .err()
            .unwrap();
        assert!(err_ver.contains("Unsupported"), "got: {err_ver}");

        let truncated = &envelope[..envelope.len() - 4];
        assert!(
            decrypt_identity_key_envelope(truncated, passphrase).is_err(),
            "truncated envelope must be rejected"
        );
    }

    #[tokio::test]
    async fn catalog_only_backup_inspect_and_restore_report_no_identity_key() {
        let (src_state, src_dir) = AppState::new_for_test().await;
        let _key = crate::p2p::identity::load_or_create_secret_key(&src_state.data_dir).unwrap();

        let backup_zip = src_dir.path().join("catalog_only.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        src_state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_impl(&src_state, backup_zip_str.clone())
            .await
            .expect("catalog-only export should succeed");

        let (dst_state, _dst_dir) = AppState::new_for_test().await;
        dst_state.approve_path_for(crate::ApprovalPurpose::ReadBackupRestore, &backup_zip_str);
        let info = inspect_app_backup_impl(&dst_state, backup_zip_str.clone())
            .await
            .expect("inspect should succeed");
        assert_eq!(
            info,
            BackupArchiveInfo {
                has_database: true,
                has_encrypted_identity: false,
                has_legacy_identity: false,
            }
        );

        let msg = restore_app_backup_impl(&dst_state, dst_state.data_dir.clone(), backup_zip_str)
            .await
            .expect("catalog-only restore should succeed");
        assert!(
            msg.contains("catalog database only"),
            "expected catalog-only message, got: {msg}"
        );
    }

    #[test]
    fn build_windows_updater_script_generates_expected_variants_without_path_interpolation() {
        let msi_path = r"C:\Users\alice\AppData\Local\p2pstud\updates\p2pstud_1.2.3_x64.MSI";
        let msi_script = build_windows_updater_script(msi_path);
        assert!(msi_script.starts_with(WINDOWS_UPDATER_PS_PRELUDE));
        assert!(msi_script.ends_with(WINDOWS_UPDATER_PS_RELAUNCH_TRAILER));
        assert!(msi_script.contains("Stop-Process -Id ([int]$env:P2PSTUD_PID)"));
        assert!(msi_script.contains("Get-FileHash -LiteralPath $env:P2PSTUD_INSTALLER -Algorithm SHA256"));
        assert!(msi_script.contains("$h -ne $env:P2PSTUD_EXPECTED_SHA256"));
        assert!(msi_script.contains(
            "$msiExe = [System.IO.Path]::Combine([System.Environment]::SystemDirectory, 'msiexec.exe');"
        ));
        assert!(msi_script.contains(
            "Start-Process -FilePath $msiExe -ArgumentList '/i', $msiArg, '/quiet', '/norestart' -Wait -PassThru"
        ));
        assert!(!msi_script.contains("-FilePath 'msiexec.exe'"));
        assert!(!msi_script.contains(msi_path));
        assert!(!msi_script.contains("p2pstud_1.2.3_x64"));

        let setup_path = r"C:\Users\alice\AppData\Local\p2pstud\updates\p2pstud_1.2.3_x64-SETUP.EXE";
        let setup_script = build_windows_updater_script(setup_path);
        assert!(setup_script.starts_with(WINDOWS_UPDATER_PS_PRELUDE));
        assert!(setup_script.ends_with(WINDOWS_UPDATER_PS_RELAUNCH_TRAILER));
        assert!(setup_script.contains("Start-Process -FilePath $env:P2PSTUD_INSTALLER -ArgumentList '/S' -Wait -PassThru"));
        assert!(!setup_script.contains("msiexec.exe"));
        assert!(!setup_script.contains(setup_path));
        assert!(!setup_script.contains("p2pstud_1.2.3_x64-SETUP"));

        let standalone_path = r"C:\Users\alice\AppData\Local\p2pstud\updates\p2pstud_portable.exe";
        let standalone_script = build_windows_updater_script(standalone_path);
        assert!(standalone_script.starts_with(WINDOWS_UPDATER_PS_PRELUDE));
        assert!(!standalone_script.ends_with(WINDOWS_UPDATER_PS_RELAUNCH_TRAILER));
        assert!(standalone_script.contains("for ($i = 0; $i -lt 20; $i++)"));
        assert!(standalone_script.contains("Copy-Item -LiteralPath $env:P2PSTUD_INSTALLER -Destination $target -Force"));
        assert!(standalone_script.contains("Start-Sleep -Seconds 2; if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target };"));
        assert!(!standalone_script.contains("msiexec.exe"));
        assert!(!standalone_script.contains("ArgumentList '/S'"));
        assert!(!standalone_script.contains(standalone_path));
        assert!(!standalone_script.contains("p2pstud_portable"));
    }

    #[tokio::test]
    async fn collect_folder_blobs_normalizes_prefixes_and_filters_edge_cases() {
        let (state, _dir) = AppState::new_for_test().await;

        let seed = [
            ("aaaa0001", Some("math101/week1/notes.txt"), 100u64),
            ("aaaa0002", Some("math101/syllabus.pdf"), 200u64),
            ("aaaa0003", Some("math1010/other.txt"), 300u64),
            ("aaaa0004", Some("physics/lab/report.pdf"), 400u64),
            ("aaaa0005", None, 500u64),
        ];
        for (hash, name, size) in seed {
            crate::storage::blob_tracker::upsert_blob(&state.db, hash, name, size, false, None)
                .unwrap();
        }

        // Empty, whitespace, and slash-only paths return an empty prefix and include all named blobs,
        // excluding unnamed (None) blobs.
        for empty_input in ["", "   ", "/", "///", "  ///  "] {
            let (prefix, blobs) = collect_folder_blobs(&state.db, empty_input).unwrap();
            assert_eq!(prefix, "", "input={empty_input:?}");
            let names: Vec<&str> = blobs.iter().filter_map(|b| b.name.as_deref()).collect();
            assert_eq!(names.len(), 4, "input={empty_input:?}");
            assert!(blobs.iter().all(|b| b.name.is_some()));
        }

        // Leading/trailing slashes and whitespace normalize identically and do not match sibling prefix `math1010/`.
        for variant in ["math101", "/math101/", "  ///math101///  "] {
            let (prefix, blobs) = collect_folder_blobs(&state.db, variant).unwrap();
            assert_eq!(prefix, "math101/");
            let mut names: Vec<&str> = blobs.iter().filter_map(|b| b.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, vec!["math101/syllabus.pdf", "math101/week1/notes.txt"]);
        }

        // Nested folder prefix matches only files inside that nested subfolder.
        let (nested_prefix, nested_blobs) = collect_folder_blobs(&state.db, "/physics/lab/").unwrap();
        assert_eq!(nested_prefix, "physics/lab/");
        let nested_names: Vec<&str> = nested_blobs.iter().filter_map(|b| b.name.as_deref()).collect();
        assert_eq!(nested_names, vec!["physics/lab/report.pdf"]);
    }

    #[tokio::test]
    async fn export_app_backup_scrubs_sensitive_settings_inside_exported_zip_while_preserving_live_state() {
        let (state, dir) = AppState::new_for_test().await;

        let workspace_secret = "super-secret-campus-passphrase-2026";
        state.db.switch_network(workspace_secret).unwrap();

        let sensitive_settings = [
            ("network_secret", workspace_secret),
            ("relay_url", "https://custom-relay.example/"),
            ("rendezvous_url", "https://custom-rendezvous.example/"),
            ("network_profile_override", "trusted"),
            ("auto_host_public_files", "true"),
        ];
        for (k, v) in sensitive_settings {
            state.db.set_setting(k, v).unwrap();
        }

        let safe_settings = [
            ("cache_limit_bytes", "2147483648"),
            ("warn_metered", "true"),
            ("onboarding_complete", "true"),
        ];
        for (k, v) in safe_settings {
            state.db.set_setting(k, v).unwrap();
        }

        let catalog_hash = "d".repeat(64);
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &catalog_hash,
            Some("cs101/lecture1.pdf"),
            4096,
            true,
            None,
        )
        .unwrap();

        let backup_zip = dir.path().join("scrubbed_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_impl(&state, backup_zip_str)
            .await
            .expect("backup export should succeed");

        // Unpack `p2pstud.db` directly from the exported ZIP and inspect its tables.
        let extracted_db_path = dir.path().join("extracted_p2pstud.db");
        {
            let zip_file = std::fs::File::open(&backup_zip).unwrap();
            let mut archive = zip::ZipArchive::new(zip_file).unwrap();
            let mut db_entry = archive.by_name("p2pstud.db").unwrap();
            let mut db_bytes = Vec::new();
            std::io::Read::read_to_end(&mut db_entry, &mut db_bytes).unwrap();
            std::fs::write(&extracted_db_path, &db_bytes).unwrap();
        }

        let exported_conn = rusqlite::Connection::open(&extracted_db_path).unwrap();
        for (key, _) in sensitive_settings {
            let exported_val: Option<String> = exported_conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    rusqlite::params![key],
                    |r| r.get(0),
                )
                .ok();
            assert!(
                exported_val.is_none(),
                "exported p2pstud.db must scrub sensitive setting '{key}', found: {exported_val:?}"
            );
        }

        for (key, expected) in safe_settings {
            let exported_val: String = exported_conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    rusqlite::params![key],
                    |r| r.get(0),
                )
                .unwrap_or_else(|e| panic!("safe setting '{key}' missing from exported DB: {e}"));
            assert_eq!(exported_val, expected);
        }

        let exported_blob_path: String = exported_conn
            .query_row(
                "SELECT name FROM local_blobs WHERE hash = ?1",
                rusqlite::params![catalog_hash],
                |r| r.get(0),
            )
            .expect("catalog row must be preserved in exported p2pstud.db");
        assert_eq!(exported_blob_path, "cs101/lecture1.pdf");

        // Live workspace database must remain untouched after snapshot scrubbing.
        for (key, expected) in sensitive_settings {
            assert_eq!(
                state.db.get_setting(key).unwrap().as_deref(),
                Some(expected),
                "live workspace setting '{key}' must remain intact after export"
            );
        }
    }

    #[test]
    fn update_url_and_redirect_validators_enforce_scheme_host_path_and_query_rules() {
        // Valid official download URLs
        assert!(validate_update_download_url(
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud_0.3.2_amd64.AppImage"
        )
        .is_ok());

        // Reject query parameters, fragments, credentials, traversal, non-HTTPS, and untrusted hosts/paths
        for bad_download_url in [
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe?token=abc",
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe?",
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe#section",
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe#",
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe?a=1#b",
            "https://user:pass@github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe",
            "https://user@github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe",
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/../../../../evil/repo/releases/download/v1/p2pstud.exe",
            "http://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe",
            "ftp://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe",
            "file:///tmp/p2pstud.exe",
            "https://objects.githubusercontent.com/github-production-release-asset/123/p2pstud.exe",
            "https://evil.example/warior456/p2pstud/releases/download/v0.3.2/p2pstud.exe",
            "https://github.com/warior456/p2pstud/archive/refs/tags/v0.3.2.zip",
            "https://github.com/otheruser/p2pstud/releases/download/v0.3.2/p2pstud.exe",
        ] {
            assert!(
                validate_update_download_url(bad_download_url).is_err(),
                "validate_update_download_url must reject: {bad_download_url}"
            );
        }

        // validate_update_redirect_url: allow official repo download path and GitHub CDN release-asset hosts
        for allowed_redirect in [
            "https://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.AppImage",
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/12345/asset?X-Amz-Signature=deadbeef",
            "https://release-assets.githubusercontent.com/github-production-release-asset/12345/asset",
        ] {
            let parsed = reqwest::Url::parse(allowed_redirect).unwrap();
            assert!(
                validate_update_redirect_url(&parsed),
                "validate_update_redirect_url must allow: {allowed_redirect}"
            );
        }

        for blocked_redirect in [
            "http://objects.githubusercontent.com/github-production-release-asset/12345/asset",
            "http://release-assets.githubusercontent.com/github-production-release-asset/12345/asset",
            "http://github.com/warior456/p2pstud/releases/download/v0.3.2/p2pstud.AppImage",
            "https://github.com/attacker/p2pstud/releases/download/v0.3.2/p2pstud.AppImage",
            "https://github.com/warior456/p2pstud/releases/tag/v0.3.2",
            "https://raw.githubusercontent.com/warior456/p2pstud/main/p2pstud.AppImage",
            "https://evil.example/p2pstud.AppImage",
        ] {
            let parsed = reqwest::Url::parse(blocked_redirect).unwrap();
            assert!(
                !validate_update_redirect_url(&parsed),
                "validate_update_redirect_url must reject: {blocked_redirect}"
            );
        }

        // validate_update_check_redirect_url: allow GitHub API & release pages, reject untrusted/non-HTTPS/traversal
        for allowed_check in [
            "https://api.github.com/repos/warior456/p2pstud/releases/latest",
            "https://api.github.com/repos/warior456/p2pstud/releases/999",
            "https://github.com/warior456/p2pstud/releases/latest",
            "https://github.com/warior456/p2pstud/releases/tag/v0.3.2",
        ] {
            let parsed = reqwest::Url::parse(allowed_check).unwrap();
            assert!(
                validate_update_check_redirect_url(&parsed),
                "validate_update_check_redirect_url must allow: {allowed_check}"
            );
        }

        for blocked_check in [
            "http://api.github.com/repos/warior456/p2pstud/releases/latest",
            "http://github.com/warior456/p2pstud/releases/tag/v0.3.2",
            "https://api.github.com/repos/warior456/p2pstud/releases/../contents",
            "https://github.com/warior456/p2pstud/releases/../../other",
            "https://objects.githubusercontent.com/repos/warior456/p2pstud/releases/latest",
            "https://api.github.com/repos/attacker/p2pstud/releases/latest",
            "https://github.com/warior456/p2pstud/archive/v0.3.2.zip",
        ] {
            let parsed = reqwest::Url::parse(blocked_check).unwrap();
            assert!(
                !validate_update_check_redirect_url(&parsed),
                "validate_update_check_redirect_url must reject: {blocked_check}"
            );
        }
    }

    #[test]
    fn select_release_asset_for_platform_covers_windows_macos_and_linux_matrices() {
        let mk = |name: &str| GitHubAsset {
            name: name.to_string(),
            size: 1024,
            browser_download_url: format!(
                "https://github.com/warior456/p2pstud/releases/download/v0.3.3/{name}"
            ),
        };

        // Windows priority: -setup.exe > .msi > p2pstud-windows-x86_64.exe / p2pstud.exe > other .exe (never anchor*)
        let win_all = vec![
            mk("anchor-windows-x86_64.exe"),
            mk("p2pstud-custom.exe"),
            mk("p2pstud-windows-x86_64.exe"),
            mk("p2pstud_0.3.3_x64_en-US.msi"),
            mk("p2pstud_0.3.3_x64-setup.exe"),
        ];
        assert_eq!(
            select_release_asset_for_platform(&win_all, UpdateTargetPlatform::Windows)
                .unwrap()
                .name,
            "p2pstud_0.3.3_x64-setup.exe"
        );
        assert_eq!(
            select_release_asset_for_platform(&win_all[..4], UpdateTargetPlatform::Windows)
                .unwrap()
                .name,
            "p2pstud_0.3.3_x64_en-US.msi"
        );
        assert_eq!(
            select_release_asset_for_platform(&win_all[..3], UpdateTargetPlatform::Windows)
                .unwrap()
                .name,
            "p2pstud-windows-x86_64.exe"
        );
        assert_eq!(
            select_release_asset_for_platform(&win_all[..2], UpdateTargetPlatform::Windows)
                .unwrap()
                .name,
            "p2pstud-custom.exe"
        );
        assert!(
            select_release_asset_for_platform(&win_all[..1], UpdateTargetPlatform::Windows)
                .is_none(),
            "anchor.exe must never be selected as a desktop update"
        );

        // macOS priority: p2pstud*.dmg > p2pstud*.tar.gz / .tgz
        let mac_all = vec![
            mk("anchor-macos.tar.gz"),
            mk("p2pstud_0.3.3_aarch64.app.tar.gz"),
            mk("p2pstud_0.3.3_aarch64.dmg"),
        ];
        assert_eq!(
            select_release_asset_for_platform(&mac_all, UpdateTargetPlatform::MacOs)
                .unwrap()
                .name,
            "p2pstud_0.3.3_aarch64.dmg"
        );
        assert_eq!(
            select_release_asset_for_platform(&mac_all[..2], UpdateTargetPlatform::MacOs)
                .unwrap()
                .name,
            "p2pstud_0.3.3_aarch64.app.tar.gz"
        );
        assert_eq!(
            select_release_asset_for_platform(&[mk("p2pstud_0.3.3.tgz")], UpdateTargetPlatform::MacOs)
                .unwrap()
                .name,
            "p2pstud_0.3.3.tgz"
        );
        assert!(select_release_asset_for_platform(&mac_all[..1], UpdateTargetPlatform::MacOs).is_none());

        // Linux priority matrix across AppImage, system package (/usr/ or /opt/), and standalone binary
        let linux_all = vec![
            mk("anchor-linux-x86_64"),
            mk("p2pstud_0.3.3_amd64.deb"),
            mk("p2pstud_0.3.3_amd64.AppImage"),
            mk("p2pstud-linux-x86_64"),
        ];

        // 1. Running AppImage: AppImage > standalone > .deb
        let appimage_mode = UpdateTargetPlatform::Linux {
            running_appimage: true,
            running_system_pkg: false,
        };
        assert_eq!(
            select_release_asset_for_platform(&linux_all, appimage_mode)
                .unwrap()
                .name,
            "p2pstud_0.3.3_amd64.AppImage"
        );
        assert_eq!(
            select_release_asset_for_platform(
                &[mk("p2pstud_0.3.3_amd64.deb"), mk("p2pstud-linux-x86_64")],
                appimage_mode
            )
            .unwrap()
            .name,
            "p2pstud-linux-x86_64"
        );
        assert_eq!(
            select_release_asset_for_platform(&[mk("p2pstud_0.3.3_amd64.deb")], appimage_mode)
                .unwrap()
                .name,
            "p2pstud_0.3.3_amd64.deb"
        );

        // 2. Running system package (/usr/ or /opt/): .deb > AppImage > standalone
        let syspkg_mode = UpdateTargetPlatform::Linux {
            running_appimage: false,
            running_system_pkg: true,
        };
        assert_eq!(
            select_release_asset_for_platform(&linux_all, syspkg_mode)
                .unwrap()
                .name,
            "p2pstud_0.3.3_amd64.deb"
        );
        assert_eq!(
            select_release_asset_for_platform(
                &[mk("p2pstud_0.3.3_amd64.AppImage"), mk("p2pstud-linux-x86_64")],
                syspkg_mode
            )
            .unwrap()
            .name,
            "p2pstud_0.3.3_amd64.AppImage"
        );
        assert_eq!(
            select_release_asset_for_platform(&[mk("p2pstud")], syspkg_mode)
                .unwrap()
                .name,
            "p2pstud"
        );

        // 3. Standalone Linux binary: standalone > AppImage > .deb
        let standalone_mode = UpdateTargetPlatform::Linux {
            running_appimage: false,
            running_system_pkg: false,
        };
        assert_eq!(
            select_release_asset_for_platform(&linux_all, standalone_mode)
                .unwrap()
                .name,
            "p2pstud-linux-x86_64"
        );
        assert_eq!(
            select_release_asset_for_platform(
                &[mk("p2pstud_0.3.3_amd64.deb"), mk("p2pstud_0.3.3_amd64.AppImage")],
                standalone_mode
            )
            .unwrap()
            .name,
            "p2pstud_0.3.3_amd64.AppImage"
        );
        assert_eq!(
            select_release_asset_for_platform(&[mk("p2pstud_0.3.3_amd64.deb")], standalone_mode)
                .unwrap()
                .name,
            "p2pstud_0.3.3_amd64.deb"
        );
        assert!(select_release_asset_for_platform(&linux_all[..1], standalone_mode).is_none());

        // Unsupported OS returns None
        assert!(select_release_asset_for_platform(&win_all, UpdateTargetPlatform::Unsupported).is_none());
    }

    #[test]
    fn parse_web_redirect_fallback_and_pending_staging_helpers_work_across_platforms() {
        // 1. Web redirect fallback URL parsing across Windows, macOS, Linux, and invalid URLs
        let redirect_url = "https://github.com/warior456/p2pstud/releases/tag/v0.4.0/";
        let (ver_w, notes_w, asset_w) =
            parse_web_redirect_fallback_release(redirect_url, UpdateTargetPlatform::Windows)
                .unwrap();
        assert_eq!(ver_w, "0.4.0");
        assert!(notes_w.contains("v0.4.0"));
        let asset_w = asset_w.unwrap();
        assert_eq!(asset_w.name, "p2pstud_0.4.0_x64-setup.exe");
        assert!(validate_update_download_url(&asset_w.browser_download_url).is_ok());

        let (ver_m, _, asset_m) =
            parse_web_redirect_fallback_release(redirect_url, UpdateTargetPlatform::MacOs).unwrap();
        assert_eq!(ver_m, "0.4.0");
        let asset_m = asset_m.unwrap();
        assert_eq!(asset_m.name, "p2pstud_0.4.0_aarch64.dmg");
        assert!(validate_update_download_url(&asset_m.browser_download_url).is_ok());

        let (ver_l, _, asset_l) = parse_web_redirect_fallback_release(
            redirect_url,
            UpdateTargetPlatform::Linux {
                running_appimage: false,
                running_system_pkg: false,
            },
        )
        .unwrap();
        assert_eq!(ver_l, "0.4.0");
        let asset_l = asset_l.unwrap();
        assert_eq!(asset_l.name, "p2pstud_0.4.0_amd64.AppImage");
        assert!(validate_update_download_url(&asset_l.browser_download_url).is_ok());

        let (_, _, asset_u) =
            parse_web_redirect_fallback_release(redirect_url, UpdateTargetPlatform::Unsupported)
                .unwrap();
        assert!(asset_u.is_none());

        assert!(parse_web_redirect_fallback_release(
            "https://github.com/warior456/p2pstud/releases/latest",
            UpdateTargetPlatform::Windows
        )
        .is_none());
        assert!(parse_web_redirect_fallback_release(
            "https://github.com/warior456/p2pstud/releases/tag/",
            UpdateTargetPlatform::Windows
        )
        .is_none());

        // 2. Stale pending-update clearing vs valid pending state
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("pending.db")).unwrap();
        let staged_file = dir.path().join("p2pstud_0.4.0_amd64.AppImage");
        std::fs::write(&staged_file, b"installer-bytes").unwrap();

        db.update_global_updater_settings(&[
            ("update_pending", Some("true")),
            ("update_target_version", Some("0.4.0")),
            ("update_installer_path", Some(&staged_file.to_string_lossy())),
            ("update_asset_size", Some("12345")),
        ])
        .unwrap();

        let pending_info = resolve_pending_update_state(&db, "0.3.2")
            .expect("newer existing staged installer should be reported pending");
        assert!(pending_info.is_pending);
        assert!(pending_info.update_available);
        assert!(pending_info.has_staged_installer);
        assert_eq!(pending_info.version, "0.4.0");
        assert_eq!(pending_info.download_size_bytes, 12345);

        // Already upgraded to 0.4.0 -> stale pending state must be discarded
        assert!(resolve_pending_update_state(&db, "0.4.0").is_none());
        assert_eq!(
            db.get_setting("update_pending").unwrap().as_deref(),
            Some("false")
        );
        assert!(db.get_setting("update_installer_path").unwrap().is_none());

        // Pending flag with missing file -> stale pending state must be discarded
        db.update_global_updater_settings(&[
            ("update_pending", Some("true")),
            ("update_target_version", Some("0.5.0")),
            (
                "update_installer_path",
                Some(&dir.path().join("missing.AppImage").to_string_lossy()),
            ),
        ])
        .unwrap();
        assert!(resolve_pending_update_state(&db, "0.4.0").is_none());
        assert_eq!(
            db.get_setting("update_pending").unwrap().as_deref(),
            Some("false")
        );
        assert!(db.get_setting("update_installer_path").unwrap().is_none());

        // 3. Release metadata staging
        let good_asset = GitHubAsset {
            name: "p2pstud_0.5.0_amd64.AppImage".to_string(),
            size: 98_765,
            browser_download_url:
                "https://github.com/warior456/p2pstud/releases/download/v0.5.0/p2pstud_0.5.0_amd64.AppImage"
                    .to_string(),
        };
        assert!(!stage_release_metadata_if_newer(
            &db,
            "0.5.0",
            "0.5.0",
            Some(&good_asset)
        ));
        assert!(db.get_setting("update_download_url").unwrap().is_none());

        assert!(stage_release_metadata_if_newer(
            &db,
            "0.3.2",
            "0.5.0",
            Some(&good_asset)
        ));
        assert_eq!(
            db.get_setting("update_target_version").unwrap().as_deref(),
            Some("0.5.0")
        );
        assert_eq!(
            db.get_setting("update_download_url").unwrap().as_deref(),
            Some(good_asset.browser_download_url.as_str())
        );
        assert_eq!(
            db.get_setting("update_asset_name").unwrap().as_deref(),
            Some("p2pstud_0.5.0_amd64.AppImage")
        );
        assert_eq!(
            db.get_setting("update_asset_size").unwrap().as_deref(),
            Some("98765")
        );

        // Unsafe URL or unsafe filename must not overwrite already-staged valid metadata
        let bad_url_asset = GitHubAsset {
            name: "p2pstud_0.6.0_amd64.AppImage".to_string(),
            size: 55_555,
            browser_download_url: "https://evil.example/p2pstud_0.6.0_amd64.AppImage".to_string(),
        };
        assert!(stage_release_metadata_if_newer(
            &db,
            "0.3.2",
            "0.6.0",
            Some(&bad_url_asset)
        ));
        assert_eq!(
            db.get_setting("update_target_version").unwrap().as_deref(),
            Some("0.5.0")
        );

        let bad_name_asset = GitHubAsset {
            name: "evil$(id).AppImage".to_string(),
            size: 55_555,
            browser_download_url:
                "https://github.com/warior456/p2pstud/releases/download/v0.6.0/p2pstud_0.6.0_amd64.AppImage"
                    .to_string(),
        };
        assert!(stage_release_metadata_if_newer(
            &db,
            "0.3.2",
            "0.6.0",
            Some(&bad_name_asset)
        ));
        assert_eq!(
            db.get_setting("update_target_version").unwrap().as_deref(),
            Some("0.5.0")
        );
    }

    #[tokio::test]
    async fn download_staging_pipeline_verifies_ed25519_hashes_enforces_cap_and_cleans_up_on_failure() {
        let (state, _dir) = AppState::new_for_test().await;
        let data_dir = state.data_dir.clone();
        let updates_dir = data_dir.join("updates");

        // 1. URL-to-filename matching in resolve_download_target_from_settings
        assert!(resolve_download_target_from_settings(&state.db)
            .unwrap_err()
            .contains("No update download URL"));

        state
            .db
            .update_global_updater_settings(&[
                (
                    "update_download_url",
                    Some("https://github.com/warior456/p2pstud/releases/download/v0.4.0/other_asset.AppImage"),
                ),
                ("update_asset_name", Some("p2pstud_0.4.0_amd64.AppImage")),
            ])
            .unwrap();
        let mismatch_err = resolve_download_target_from_settings(&state.db).unwrap_err();
        assert!(
            mismatch_err.contains("does not match expected release asset name"),
            "expected filename mismatch error, got: {mismatch_err}"
        );

        state
            .db
            .update_global_updater_settings(&[(
                "update_download_url",
                Some("https://github.com/warior456/p2pstud/releases/download/v0.4.0/p2pstud_0.4.0_amd64.AppImage"),
            )])
            .unwrap();
        let (resolved_url, resolved_name) =
            resolve_download_target_from_settings(&state.db).unwrap();
        assert_eq!(resolved_name, "p2pstud_0.4.0_amd64.AppImage");
        assert!(resolved_url.path().ends_with("/p2pstud_0.4.0_amd64.AppImage"));

        // Generate a real Ed25519 release signing key pair
        let signing_key = iroh::SecretKey::generate();
        let pubkey_str = signing_key.public().to_string();
        let asset_name = "p2pstud_0.4.0_amd64.AppImage";
        let payload: Vec<u8> = (0..12_000).map(|i| ((i * 31) % 251) as u8).collect();
        let expected_b3 = blake3::hash(&payload).to_hex().to_string();
        let sig_payload = format!("p2pstud-release-v1:{asset_name}:{expected_b3}");
        let valid_sig_hex = hex::encode(signing_key.sign(sig_payload.as_bytes()).to_bytes());

        // Seed a stale file in updates/ to confirm cleanup before staging
        std::fs::create_dir_all(&updates_dir).unwrap();
        let stale_file = updates_dir.join("stale_old_installer.AppImage");
        std::fs::write(&stale_file, b"old").unwrap();

        // 2. Happy path: inline BLAKE3 + SHA-256 hashing, Ed25519 verification, atomic .part rename
        let msg = stage_verified_update_from_reader(
            &state,
            &data_dir,
            UpdateStagingOptions {
                asset_name,
                total_size: payload.len() as u64,
                max_bytes: 64 * 1024,
                pubkey_override: Some(&pubkey_str),
            },
            payload.as_slice(),
            None,
            || {
                let sig = valid_sig_hex.clone();
                async move { Ok(sig) }
            },
        )
        .await
        .expect("valid signed update stream should stage cleanly");
        assert!(msg.contains("cryptographically verified"), "got: {msg}");

        let final_path = updates_dir.join(asset_name);
        let part_path = updates_dir.join(format!("{asset_name}.part"));
        assert!(final_path.is_file(), "final installer file must exist");
        assert!(!part_path.exists(), ".part file must be atomically renamed away");
        assert!(!stale_file.exists(), "stale installer in updates/ must be removed");
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);

        let expected_sha256 = sha256_file_streaming(&final_path).unwrap();
        assert_eq!(
            state.db.get_setting("update_installer_hash").unwrap().as_deref(),
            Some(expected_b3.as_str())
        );
        assert_eq!(
            state.db.get_setting("update_installer_sha256").unwrap().as_deref(),
            Some(expected_sha256.as_str())
        );
        assert_eq!(
            state.db.get_setting("update_installer_sig").unwrap().as_deref(),
            Some(valid_sig_hex.as_str())
        );
        assert_eq!(
            state.db.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );

        // 3. Streaming byte-cap abort deletes .part file
        let oversized = vec![0xABu8; 4096];
        let cap_err = stage_verified_update_from_reader(
            &state,
            &data_dir,
            UpdateStagingOptions {
                asset_name,
                total_size: 0, // unknown content-length so streaming check enforces cap
                max_bytes: 1024,
                pubkey_override: Some(&pubkey_str),
            },
            oversized.as_slice(),
            None,
            || async { Ok(valid_sig_hex.clone()) },
        )
        .await
        .unwrap_err();
        assert!(
            cap_err.contains("aborted") && cap_err.contains("limit"),
            "expected byte-cap abort error, got: {cap_err}"
        );
        assert!(!part_path.exists(), ".part file must be deleted on byte-cap abort");

        // 4. Tampered bytes with original signature fail verification, delete .part, and clear staged settings
        let mut tampered = payload.clone();
        tampered[42] ^= 0xFF;
        let tamper_err = stage_verified_update_from_reader(
            &state,
            &data_dir,
            UpdateStagingOptions {
                asset_name,
                total_size: tampered.len() as u64,
                max_bytes: 64 * 1024,
                pubkey_override: Some(&pubkey_str),
            },
            tampered.as_slice(),
            None,
            || {
                let sig = valid_sig_hex.clone();
                async move { Ok(sig) }
            },
        )
        .await
        .unwrap_err();
        assert!(
            tamper_err.contains("Security verification failed"),
            "expected signature verification error for tampered bytes, got: {tamper_err}"
        );
        assert!(!part_path.exists(), ".part file must be deleted on tampered bytes");
        assert!(!final_path.exists(), "final installer must not exist after failed verification");
        assert_eq!(
            state.db.get_setting("update_pending").unwrap().as_deref(),
            Some("false")
        );
        assert!(state.db.get_setting("update_installer_path").unwrap().is_none());

        // 5. Invalid signature from wrong signing key fails verification and cleans up .part
        let wrong_key = iroh::SecretKey::generate();
        let bad_sig_hex = hex::encode(wrong_key.sign(sig_payload.as_bytes()).to_bytes());
        let bad_sig_err = stage_verified_update_from_reader(
            &state,
            &data_dir,
            UpdateStagingOptions {
                asset_name,
                total_size: payload.len() as u64,
                max_bytes: 64 * 1024,
                pubkey_override: Some(&pubkey_str),
            },
            payload.as_slice(),
            None,
            || async move { Ok(bad_sig_hex) },
        )
        .await
        .unwrap_err();
        assert!(
            bad_sig_err.contains("Security verification failed"),
            "expected signature verification error for wrong key, got: {bad_sig_err}"
        );
        assert!(!part_path.exists(), ".part file must be deleted on bad signature");

        // 6. Signature fetch failure cleans up .part and clears staged settings
        let fetch_err = stage_verified_update_from_reader(
            &state,
            &data_dir,
            UpdateStagingOptions {
                asset_name,
                total_size: payload.len() as u64,
                max_bytes: 64 * 1024,
                pubkey_override: Some(&pubkey_str),
            },
            payload.as_slice(),
            None,
            || async {
                Err("Security restriction: Release signature (.sig) missing (HTTP 404). Refusing unsigned update.".to_string())
            },
        )
        .await
        .unwrap_err();
        assert!(fetch_err.contains(".sig"), "got: {fetch_err}");
        assert!(!part_path.exists(), ".part file must be deleted on missing .sig");
    }

    #[test]
    fn install_update_helpers_validate_tar_listings_and_replace_linux_siblings_atomically() {
        // 1. macOS tar listing validation
        let safe_verbose = "\
drwxr-xr-x 0/0               0 2026-01-01 00:00 p2pstud.app/
-rwxr-xr-x 0/0           12345 2026-01-01 00:00 p2pstud.app/Contents/MacOS/p2pstud
-rw-r--r-- 0/0             512 2026-01-01 00:00 p2pstud.app/Contents/Resources/App Icon.icns";
        let safe_names = "\
p2pstud.app/
p2pstud.app/Contents/MacOS/p2pstud
p2pstud.app/Contents/Resources/App Icon.icns";
        assert!(validate_update_tar_listing(safe_verbose, safe_names).is_ok());

        // Reject symlinks (`l`) and hardlinks (`h`)
        let symlink_verbose = "lrwxr-xr-x 0/0 0 2026-01-01 00:00 p2pstud.app/link -> /etc/passwd";
        assert!(validate_update_tar_listing(symlink_verbose, safe_names)
            .unwrap_err()
            .contains("symlink/hardlink"));

        let hardlink_verbose = "hrw-r--r-- 0/0 0 2026-01-01 00:00 p2pstud.app/hlink link to /etc/passwd";
        assert!(validate_update_tar_listing(hardlink_verbose, safe_names)
            .unwrap_err()
            .contains("symlink/hardlink"));

        // Reject leading slashes, backslashes, and `..` traversal segments
        for bad_entry in [
            "/Applications/p2pstud.app/evil",
            "p2pstud.app\\..\\evil",
            "../evil",
            "p2pstud.app/Contents/../../evil",
            "..",
        ] {
            let err = validate_update_tar_listing(safe_verbose, bad_entry).unwrap_err();
            assert!(
                err.contains("path traversal"),
                "expected path traversal rejection for {bad_entry:?}, got: {err}"
            );
        }

        // 2. Linux atomic sibling replacement in a TempDir
        let dir = TempDir::new().unwrap();
        let new_installer = dir.path().join("staged_p2pstud.AppImage");
        std::fs::write(&new_installer, b"new-appimage-v0.4.0").unwrap();

        let target_appimage = dir.path().join("p2pstud.AppImage");
        std::fs::write(&target_appimage, b"old-appimage-v0.3.2").unwrap();

        replace_binary_atomically_via_sibling(
            &new_installer,
            &target_appimage,
            "AppImage.new",
            "Stage updated AppImage next to current AppImage",
            "Set staged AppImage permissions",
            "Replace running AppImage (directory may be read-only)",
        )
        .expect("atomic AppImage sibling replacement should succeed");

        assert_eq!(std::fs::read(&target_appimage).unwrap(), b"new-appimage-v0.4.0");
        assert!(
            !target_appimage.with_extension("AppImage.new").exists(),
            ".AppImage.new sibling temp file must be renamed away"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target_appimage)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o700,
                "replaced AppImage must have 0o700 permissions, got {mode:#o}"
            );
        }

        // Standalone binary sibling replacement (`.new`)
        let target_bin = dir.path().join("p2pstud");
        std::fs::write(&target_bin, b"old-binary").unwrap();
        replace_binary_atomically_via_sibling(
            &new_installer,
            &target_bin,
            "new",
            "Stage updated binary next to executable",
            "Set staged binary permissions",
            "Replace running binary (directory may be read-only)",
        )
        .expect("atomic standalone binary replacement should succeed");
        assert_eq!(std::fs::read(&target_bin).unwrap(), b"new-appimage-v0.4.0");
        assert!(!target_bin.with_extension("new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target_bin)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        // Rename error cleans up `.new` sibling file (renaming a file over a directory fails)
        let target_dir = dir.path().join("unreplaceable_target");
        std::fs::create_dir(&target_dir).unwrap();
        let rename_err = replace_binary_atomically_via_sibling(
            &new_installer,
            &target_dir,
            "new",
            "Stage updated binary next to executable",
            "Set staged binary permissions",
            "Replace running binary (directory may be read-only)",
        )
        .unwrap_err();
        assert!(
            rename_err.contains("Replace running binary"),
            "expected replace error, got: {rename_err}"
        );
        assert!(
            !target_dir.with_extension("new").exists(),
            ".new sibling file must be removed when atomic rename fails"
        );
    }

    #[tokio::test]
    async fn export_failure_reapproves_write_backup_export_for_immediate_retry() {
        let (state, dir) = AppState::new_for_test().await;
        // Intentionally do NOT create iroh_secret.key yet so encrypted export fails inside spawn_blocking.
        let backup_zip = dir.path().join("retryable_export.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);

        let err = export_app_backup_with_identity_impl(
            &state,
            backup_zip_str.clone(),
            Some("correct-horse-battery".to_string()),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("iroh_secret.key"),
            "expected missing identity key error, got: {err}"
        );
        assert!(
            state.is_path_approved_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str),
            "WriteBackupExport approval must be re-approved after retryable export failure"
        );

        // Once the identity key exists, immediate retry succeeds without re-opening save dialog.
        let _key = crate::p2p::identity::load_or_create_secret_key(&state.data_dir).unwrap();
        let saved = export_app_backup_with_identity_impl(
            &state,
            backup_zip_str.clone(),
            Some("correct-horse-battery".to_string()),
        )
        .await
        .expect("retry after fixing error should succeed using re-approved path");
        assert_eq!(saved, backup_zip_str);
        assert!(
            !state.is_path_approved_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str),
            "WriteBackupExport approval must remain consumed after successful export"
        );
    }

    #[tokio::test]
    async fn export_failure_does_not_approve_unapproved_path() {
        let (state, dir) = AppState::new_for_test().await;
        let unapproved_zip = dir.path().join("unapproved_export.zip");
        let unapproved_str = unapproved_zip.to_string_lossy().to_string();

        let err = export_app_backup_with_identity_impl(&state, unapproved_str.clone(), None)
            .await
            .unwrap_err();
        assert!(err.contains("native save dialog"), "got: {err}");
        assert!(
            !state.is_path_approved_for(crate::ApprovalPurpose::WriteBackupExport, &unapproved_str),
            "unapproved path must never become approved on error"
        );
    }

    #[tokio::test]
    async fn reapprove_path_for_at_never_extends_expired_ttl() {
        let (state, dir) = AppState::new_for_test().await;
        let path = dir.path().join("expired_export.zip");
        let path_str = path.to_string_lossy().to_string();

        // Simulate an approval timestamp already past the 120s F-10 TTL window.
        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(180))
            .expect("instant subtraction");
        state.reapprove_path_for_at(crate::ApprovalPurpose::WriteBackupExport, &path_str, expired);

        assert!(
            !state.is_path_approved_for(crate::ApprovalPurpose::WriteBackupExport, &path_str),
            "re-approval must never resurrect or extend an expired F-10 path approval"
        );
    }

    #[tokio::test]
    async fn prepare_app_restart_releases_store_lock_and_checkpoints_sqlite_wal() {
        let (state, _dir) = AppState::new_for_test().await;
        let blob_dir = state.data_dir.join("blobs");
        state
            .db
            .set_setting("custom_blob_dir", "/tmp/test-cache-dir")
            .expect("write setting before restart checkpoint");

        prepare_app_restart_impl(&state)
            .await
            .expect("prepare_app_restart_impl should release locks and checkpoint WAL cleanly");

        assert!(
            state.engine.read().await.is_none(),
            "IrohEngine must be taken and shut down before app.restart()"
        );
        assert!(
            state.store.read().await.is_none(),
            "FsStore must be taken and shut down before app.restart()"
        );

        // Proves redb released its exclusive OS file lock so a newly spawned process can open blobs.db immediately.
        let reopened = crate::p2p::engine::IrohEngine::load_store(&blob_dir)
            .await
            .expect("new process must be able to open FsStore immediately after prepare_app_restart_impl");
        let _ = reopened.shutdown().await;

        assert_eq!(
            state
                .db
                .get_setting("custom_blob_dir")
                .expect("read setting after checkpoint")
                .as_deref(),
            Some("/tmp/test-cache-dir")
        );
    }

    #[tokio::test]
    async fn restore_retryable_passphrase_preserves_original_approval_timestamp_and_ttl() {
        let (src_state, src_dir) = AppState::new_for_test().await;
        let _src_key = crate::p2p::identity::load_or_create_secret_key(&src_state.data_dir).unwrap();
        let backup_zip = src_dir.path().join("ttl_preserve_backup.zip");
        let backup_zip_str = backup_zip.to_string_lossy().to_string();

        src_state.approve_path_for(crate::ApprovalPurpose::WriteBackupExport, &backup_zip_str);
        export_app_backup_with_identity_impl(
            &src_state,
            backup_zip_str.clone(),
            Some("strong-passphrase-for-ttl-test".to_string()),
        )
        .await
        .expect("encrypted export should succeed");

        let (dst_state, _dst_dir) = AppState::new_for_test().await;

        // 1. Seed a ReadBackupRestore approval with a timestamp 60s in the past (still within 120s TTL).
        let original_approved_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(60))
            .expect("instant subtraction");
        dst_state.approve_path_for_at(
            crate::ApprovalPurpose::ReadBackupRestore,
            &backup_zip_str,
            original_approved_at,
        );

        let err = restore_app_backup_with_options_impl(
            &dst_state,
            dst_state.data_dir.clone(),
            backup_zip_str.clone(),
            Some("wrong-passphrase-attempt".to_string()),
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("incorrect passphrase"),
            "expected wrong passphrase error, got: {err}"
        );

        // Re-approved path must preserve the exact original timestamp rather than extending TTL.
        let reapproved_at = dst_state
            .consume_approved_path_with_timestamp(
                crate::ApprovalPurpose::ReadBackupRestore,
                &backup_zip_str,
            )
            .expect("retryable passphrase failure should preserve remaining TTL approval");
        assert_eq!(
            reapproved_at, original_approved_at,
            "retryable passphrase failure must preserve original approved_at timestamp"
        );

        // 2. An already-expired ReadBackupRestore timestamp must never be extended or resurrected.
        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(180))
            .expect("instant subtraction");
        dst_state.reapprove_path_for_at(
            crate::ApprovalPurpose::ReadBackupRestore,
            &backup_zip_str,
            expired,
        );
        assert!(
            !dst_state.is_path_approved_for(
                crate::ApprovalPurpose::ReadBackupRestore,
                &backup_zip_str
            ),
            "expired ReadBackupRestore approval must never be resurrected"
        );
    }

    #[tokio::test]
    async fn export_folder_zip_fails_loudly_and_removes_zip_when_cloud_only_files_unavailable() {
        let (state, dir) = AppState::new_for_test().await;
        let store = state.store.read().await.as_ref().unwrap().clone();

        // 1. Folder containing ONLY cloud-only (uncached) files must fail loudly and remove empty ZIP.
        let cloud_hash_1 = blake3::hash(b"cloud-only-slides-1").to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &cloud_hash_1,
            Some("cloud_course/week1/slides.pdf"),
            4096,
            false,
            None,
        )
        .unwrap();

        let zip_all_cloud = dir.path().join("all_cloud.zip");
        let zip_all_cloud_str = zip_all_cloud.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFolderExport, &zip_all_cloud_str);
        let err = export_folder_zip_impl(
            &state,
            "cloud_course".to_string(),
            zip_all_cloud_str,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("cloud-only file(s) could not be downloaded")
                && err.contains("week1/slides.pdf"),
            "expected clear cloud-only failure listing missing file, got: {err}"
        );
        assert!(
            !zip_all_cloud.exists(),
            "incomplete/empty ZIP must be removed when cloud-only files are unavailable"
        );

        // 2. Mixed folder (1 cached + 1 cloud-only) must also fail loudly and remove partial ZIP.
        let cached_bytes = b"locally cached notes";
        let cached_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(cached_bytes))
            .await
            .unwrap();
        let cached_hash = cached_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &cached_hash,
            Some("mixed_course/local.txt"),
            cached_bytes.len() as u64,
            false,
            None,
        )
        .unwrap();
        let cloud_hash_2 = blake3::hash(b"cloud-only-notes-2").to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &cloud_hash_2,
            Some("mixed_course/missing.pdf"),
            8192,
            false,
            None,
        )
        .unwrap();

        let zip_mixed = dir.path().join("mixed_cloud.zip");
        let zip_mixed_str = zip_mixed.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFolderExport, &zip_mixed_str);
        let mixed_err = export_folder_zip_impl(
            &state,
            "mixed_course".to_string(),
            zip_mixed_str,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            mixed_err.contains("1 cloud-only file(s)") && mixed_err.contains("missing.pdf"),
            "expected partial-export cloud-only failure, got: {mixed_err}"
        );
        assert!(
            !zip_mixed.exists(),
            "partial ZIP must be removed when any cloud-only file cannot be downloaded"
        );

        // Exporting a folder containing only a valid locally cached 0-byte file must succeed
        // and include the 0-byte entry rather than failing with "no exportable files".
        let empty_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::new())
            .await
            .unwrap();
        let empty_hash = empty_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &empty_hash,
            Some("empty_notes/blank.md"),
            0,
            false,
            None,
        )
        .unwrap();
        let zip_empty_note = dir.path().join("empty_notes.zip");
        let zip_empty_note_str = zip_empty_note.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFolderExport, &zip_empty_note_str);
        export_folder_zip_impl(
            &state,
            "empty_notes".to_string(),
            zip_empty_note_str,
            None,
            None,
        )
        .await
        .expect("0-byte locally cached file must export cleanly into ZIP");
        let archive_file = std::fs::File::open(&zip_empty_note).unwrap();
        let mut archive = zip::ZipArchive::new(archive_file).unwrap();
        assert_eq!(archive.len(), 1);
        let entry = archive.by_index(0).unwrap();
        assert_eq!(entry.name().unwrap(), "blank.md");
        assert_eq!(entry.size(), 0);
    }

    #[tokio::test]
    async fn streaming_hash_errors_sanitize_paths_and_staged_update_snapshot_restores_on_failure() {
        let missing = Path::new(r"C:\Users\secret_alice\AppData\Local\p2pstud\nonexistent.msi");
        let sha_err = sha256_file_streaming(missing).unwrap_err();
        assert!(!sha_err.contains("secret_alice"), "raw username leaked: {sha_err}");
        assert!(!sha_err.contains("nonexistent.msi"), "raw filename leaked: {sha_err}");
        assert!(sha_err.contains("Check application logs for details."));

        let b3_err = hash_file_streaming(missing).unwrap_err();
        assert!(!b3_err.contains("secret_alice"), "raw username leaked: {b3_err}");
        assert!(!b3_err.contains("nonexistent.msi"), "raw filename leaked: {b3_err}");
        assert!(b3_err.contains("Check application logs for details."));

        // Verify StagedUpdateSnapshot round-trips all 5 staged update keys after clear.
        let (state, _dir) = AppState::new_for_test().await;
        state
            .db
            .update_global_updater_settings(&[
                ("update_pending", Some("true")),
                ("update_installer_path", Some("/updates/p2pstud.msi")),
                ("update_installer_hash", Some("blake3hash")),
                ("update_installer_sig", Some("ed25519sig")),
                ("update_installer_sha256", Some("SHA256HEX")),
            ])
            .unwrap();

        let snapshot = StagedUpdateSnapshot::capture(&state.db);
        clear_staged_update_settings(&state.db);
        assert_eq!(
            state.db.get_setting("update_pending").unwrap().as_deref(),
            Some("false")
        );
        assert!(state.db.get_setting("update_installer_path").unwrap().is_none());

        snapshot.restore(&state.db);
        assert_eq!(
            state.db.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            state
                .db
                .get_setting("update_installer_path")
                .unwrap()
                .as_deref(),
            Some("/updates/p2pstud.msi")
        );
        assert_eq!(
            state
                .db
                .get_setting("update_installer_hash")
                .unwrap()
                .as_deref(),
            Some("blake3hash")
        );
        assert_eq!(
            state
                .db
                .get_setting("update_installer_sig")
                .unwrap()
                .as_deref(),
            Some("ed25519sig")
        );
        assert_eq!(
            state
                .db
                .get_setting("update_installer_sha256")
                .unwrap()
                .as_deref(),
            Some("SHA256HEX")
        );
    }
}
