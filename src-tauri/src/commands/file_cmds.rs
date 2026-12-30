// src-tauri/src/commands/file_cmds.rs
// Tauri IPC commands for file operations: pin/unpin, read, add, delete, vote delete, and remote swarm download.

use tauri::{AppHandle, Emitter, Manager, State};

use crate::commands::sanitize_ipc_error;
use crate::p2p::engine::IrohEngine;
use crate::p2p::sync::{broadcast_catalog_event_with_db, SyncMessage};
use crate::storage::db::Database;
use crate::storage::blob_tracker::{
    cast_delete_vote_local, cast_keep_vote_local, get_blob, get_seed_count,
    list_all_blobs_filtered_for_node, record_peer_seed, remove_delete_vote, remove_keep_vote,
    rename_blob, set_pinned, touch_blob, upsert_blob, BlobRecord, DeletionTombstone,
};
use crate::storage::hosting_worker::is_blob_cached;
use crate::AppState;

/// Resolve the blob store for upload-only operations.
///
/// Uploads must work while the P2P engine is still starting (or fully offline),
/// so fall back to the preloaded store and the persisted identity. The returned
/// engine is `None` when there is no running node to broadcast catalog events.
async fn resolve_upload_context(
    state: &AppState,
) -> Result<(iroh_blobs::store::fs::FsStore, String, Option<IrohEngine>), String> {
    if let Some(engine) = state.snapshot_engine().await {
        return Ok((
            engine.store.clone(),
            engine.node_id().to_string(),
            Some(engine),
        ));
    }

    let store = state
        .snapshot_store()
        .await
        .ok_or_else(|| "Local storage is not ready yet. Please retry in a moment.".to_string())?;

    let key = crate::p2p::identity::load_or_create_secret_key_async(state.data_dir.clone())
        .await
        .map_err(|e| sanitize_ipc_error("Load local identity", e))?;
    Ok((store, key.public().to_string(), None))
}

/// Broadcast a catalog event scoped strictly to `db`'s workspace when a running engine is available (CRITICAL-1).
async fn broadcast_catalog_event_opt(engine: &Option<IrohEngine>, db: &Database, msg: SyncMessage) {
    if let Some(engine) = engine.as_ref() {
        broadcast_catalog_event_with_db(&engine.endpoint, db, &engine.sync_alpn, msg).await;
    }
}

/// Resolve this node's identity, the running engine (if any), and the persisted
/// secret key. Destructive/local actions must keep working while the engine is
/// starting or the app is offline.
async fn resolve_identity_context(
    state: &AppState,
) -> Result<(String, Option<IrohEngine>, iroh::SecretKey), String> {
    if let Some(engine) = state.snapshot_engine().await {
        let node_id = engine.node_id().to_string();
        let secret_key = engine.secret_key.clone();
        return Ok((node_id, Some(engine), secret_key));
    }

    let key = crate::p2p::identity::load_or_create_secret_key_async(state.data_dir.clone())
        .await
        .map_err(|e| sanitize_ipc_error("Load local identity", e))?;
    let node_id = key.public().to_string();
    Ok((node_id, None, key))
}

/// Resolve the local blob store without requiring the P2P engine.
async fn resolve_local_store(state: &AppState) -> Option<iroh_blobs::store::fs::FsStore> {
    if let Some(engine) = state.snapshot_engine().await {
        return Some(engine.store);
    }
    state.snapshot_store().await
}

/// Progress event emitted during local file additions and ZIP archive extractions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImportProgressPayload {
    pub import_id: String,
    pub archive_name: String,
    pub current_entry: usize,
    pub total_entries: usize,
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub current_file: String,
    pub bytes_per_sec: u64,
    pub status: String,
    pub error: Option<String>,
}

/// Emit import progress once — targeting the `main` webview window when available,
/// falling back to the global app handle otherwise (avoids duplicate Tauri v2 delivery).
pub(crate) fn emit_import_progress(app: Option<&AppHandle>, payload: &ImportProgressPayload) {
    if let Some(app) = app {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.emit("import-progress", payload);
        } else {
            let _ = app.emit("import-progress", payload);
        }
    }
}

/// Compute single-file upload speed (bytes/sec), ignoring sub-20ms spikes.
fn compute_upload_speed_bps(size_bytes: u64, elapsed_secs: f64) -> u64 {
    if elapsed_secs > 0.02 { (size_bytes as f64 / elapsed_secs) as u64 } else { 0 }
}

enum SingleFileProgressState {
    Importing,
    Error(String),
    Completed { bytes_per_sec: u64 },
}

fn build_single_file_progress_payload(
    import_id: String,
    clean_name: &str,
    total_bytes: u64,
    state: SingleFileProgressState,
) -> ImportProgressPayload {
    let (current_entry, bytes_processed, bytes_per_sec, status, error) = match state {
        SingleFileProgressState::Importing => (0, 0, 0, "importing", None),
        SingleFileProgressState::Error(err) => (0, 0, 0, "error", Some(err)),
        SingleFileProgressState::Completed { bytes_per_sec } => (1, total_bytes, bytes_per_sec, "completed", None),
    };
    ImportProgressPayload {
        import_id,
        archive_name: clean_name.to_string(),
        current_entry,
        total_entries: 1,
        bytes_processed,
        total_bytes,
        current_file: clean_name.to_string(),
        bytes_per_sec,
        status: status.to_string(),
        error,
    }
}

/// Upsert blob metadata, record the local peer seed, assemble `BlobRecord`, and broadcast `FileAdded`.
async fn publish_catalog_blob(
    db: &crate::storage::db::Database,
    engine: &Option<IrohEngine>,
    hash: &str,
    clean_name: &str,
    size_bytes: u64,
    owner_node_id: &str,
    last_accessed_at: i64,
) -> anyhow::Result<BlobRecord> {
    upsert_blob(db, hash, Some(clean_name), size_bytes, false, Some(owner_node_id))?;
    let _ = record_peer_seed(db, hash, owner_node_id);

    let record = BlobRecord {
        hash: hash.to_string(),
        name: Some(clean_name.to_string()),
        size_bytes,
        last_accessed_at,
        is_pinned: false,
        owner_node_id: Some(owner_node_id.to_string()),
        delete_votes: Vec::new(),
        keep_votes: Vec::new(),
        deletion_scheduled_at: None,
        seed_count: 1,
        is_cached: true,
        ..Default::default()
    };
    broadcast_catalog_event_opt(engine, db, SyncMessage::FileAdded(record.clone())).await;
    Ok(record)
}

#[derive(Debug)]
enum UploadIngestError {
    Direct(String),
    Store { message: String, total_bytes: u64 },
}

/// Shared orchestration for single-file uploads (`upload_file_bytes` and `upload_file_path`).
async fn upload_single_file<F, Fut>(
    app: Option<&AppHandle>,
    state: &AppState,
    clean_name: &str,
    initial_size_bytes: u64,
    create_parent_folders: bool,
    ingest_error_prefix: &str,
    ingest: F,
) -> Result<(String, String, u64), String>
where
    F: FnOnce(iroh_blobs::store::fs::FsStore) -> Fut,
    Fut: std::future::Future<Output = Result<(iroh_blobs::api::proto::TagInfo, u64), UploadIngestError>>,
{
    let import_id = format!(
        "upload-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    emit_import_progress(
        app,
        &build_single_file_progress_payload(import_id.clone(), clean_name, initial_size_bytes, SingleFileProgressState::Importing),
    );

    let start_time = std::time::Instant::now();
    let (store, owner_node_id, engine) = resolve_upload_context(state).await?;

    let (tag_info, size_bytes) = match ingest(store.clone()).await {
        Ok(res) => res,
        Err(UploadIngestError::Direct(err)) => return Err(err),
        Err(UploadIngestError::Store { message, total_bytes }) => {
            let err_msg = sanitize_ipc_error(ingest_error_prefix, message);
            emit_import_progress(
                app,
                &build_single_file_progress_payload(import_id, clean_name, total_bytes, SingleFileProgressState::Error(err_msg.clone())),
            );
            return Err(err_msg);
        }
    };

    let hash = tag_info.hash.to_hex().to_string();
    let _ = store.tags().set(clean_name.as_bytes(), tag_info).await;

    if create_parent_folders {
        if let Some((parent, _)) = clean_name.rsplit_once('/') {
            let _ = crate::storage::blob_tracker::create_virtual_folder_with_limits(
                &state.db,
                parent,
                Some(&owner_node_id),
                None,
                None,
            );
        }
    }

    // Clear any prior deletion tombstone since the owner is intentionally re-uploading.
    let _ = crate::storage::blob_tracker::remove_deletion_tombstone(&state.db, &hash);
    state.bandwidth.record_upload(size_bytes);
    state.disk_size_cache.mark_dirty();

    let now = crate::storage::blob_tracker::now_unix();
    publish_catalog_blob(&state.db, &engine, &hash, clean_name, size_bytes, &owner_node_id, now)
        .await
        .map_err(|e| sanitize_ipc_error("Publish uploaded file", e))?;

    let speed = compute_upload_speed_bps(size_bytes, start_time.elapsed().as_secs_f64());
    emit_import_progress(
        app,
        &build_single_file_progress_payload(import_id, clean_name, size_bytes, SingleFileProgressState::Completed { bytes_per_sec: speed }),
    );

    Ok((hash, owner_node_id, size_bytes))
}

/// List all tracked files and blobs from the SQLite database with live cache status.
/// Works 100% offline using the preloaded local store and SQLite metadata.
#[tauri::command]
pub async fn list_files(state: State<'_, AppState>) -> Result<Vec<BlobRecord>, String> {
    list_files_impl(&state).await
}

async fn list_files_impl(state: &AppState) -> Result<Vec<BlobRecord>, String> {
    // Determine our node ID and clone the local store handle before the catalog loop
    // so neither engine nor store read locks are held across SQLite queries, async I/O, or disk scans.
    let engine_opt = state.snapshot_engine().await;
    let my_node_id = if let Some(engine) = engine_opt.as_ref() {
        Some(engine.node_id().to_string())
    } else {
        crate::p2p::identity::load_or_create_secret_key_async(state.data_dir.clone())
            .await
            .ok()
            .map(|k| k.public().to_string())
    };

    let db_list = state.db.clone();
    let node_id_list = my_node_id.clone();
    let (mut blobs, blob_dir) = tokio::task::spawn_blocking(move || {
        let blobs = list_all_blobs_filtered_for_node(&db_list, true, node_id_list.as_deref())
            .map_err(|e| sanitize_ipc_error("List workspace files", e))?;
        let blob_dir = db_list.resolve_blob_dir();
        Ok::<_, String>((blobs, blob_dir))
    })
    .await
    .map_err(|e| sanitize_ipc_error("List workspace files", e))??;

    let maybe_store = match engine_opt {
        Some(engine) => Some(engine.store),
        None => state.snapshot_store().await,
    };

    // 1. Query local `FsStore` cache status asynchronously with bounded concurrency.
    let mut store_cached = vec![false; blobs.len()];
    let mut parsed_hashes: Vec<Option<iroh_blobs::Hash>> = blobs
        .iter()
        .map(|b| b.hash.parse::<iroh_blobs::Hash>().ok())
        .collect();

    if let Some(store) = maybe_store.as_ref() {
        const STORE_STATUS_CONCURRENCY: usize = 16;
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(STORE_STATUS_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, parsed_opt) in parsed_hashes.iter().copied().enumerate() {
            let Some(parsed_hash) = parsed_opt else {
                continue;
            };
            let s = store.clone();
            let permit = sem.clone();
            join_set.spawn(async move {
                let Ok(_guard) = permit.acquire_owned().await else {
                    return (idx, false);
                };
                (idx, is_blob_cached(&s, &parsed_hash).await)
            });
        }
        while let Some(res) = join_set.join_next().await {
            if let Ok((idx, cached)) = res {
                store_cached[idx] = cached;
            }
        }
    }

    // 2. For any valid-hash blobs missing from redb store, batch all disk `.exists()` checks
    //    inside a single `spawn_blocking` task so Tokio workers never block on filesystem syscalls.
    let uncached_candidates: Vec<(usize, String)> = blobs
        .iter()
        .enumerate()
        .filter_map(|(idx, blob)| {
            if parsed_hashes[idx].is_some() && !store_cached[idx] {
                Some((idx, blob.hash.clone()))
            } else {
                None
            }
        })
        .collect();

    let disk_recovered: Vec<(usize, std::path::PathBuf)> = if uncached_candidates.is_empty() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(move || {
            let data_dir = blob_dir.join("data");
            let mut found = Vec::new();
            for (idx, hash) in uncached_candidates {
                let disk_file = data_dir.join(format!("{hash}.data"));
                if disk_file.exists() {
                    found.push((idx, disk_file));
                } else {
                    let fallback_disk_file = blob_dir.join(format!("{hash}.data"));
                    if fallback_disk_file.exists() {
                        found.push((idx, fallback_disk_file));
                    }
                }
            }
            found
        })
        .await
        .unwrap_or_default()
    };

    for (idx, found_path) in disk_recovered {
        store_cached[idx] = true;
        // Auto-heal / re-index into store asynchronously (AUDIT-35: verify BLAKE3 hash first)
        if let Some(store) = maybe_store.as_ref() {
            let s = store.clone();
            let expected_hash = parsed_hashes[idx];
            tokio::spawn(async move {
                if let Ok(bytes) = tokio::fs::read(&found_path).await {
                    if let Some(exp) = expected_hash {
                        if iroh_blobs::Hash::new(&bytes) == exp {
                            let _ = s.blobs().add_bytes(bytes).await;
                        } else {
                            tracing::warn!(
                                path = %found_path.display(),
                                "Purging corrupted disk blob failing BLAKE3 check during auto-heal"
                            );
                            let _ = tokio::fs::remove_file(&found_path).await;
                        }
                    }
                }
            });
        }
    }

    // 3. Reconcile SQLite presence markers in a single batched `spawn_blocking` transaction.
    let mut to_mark_local: Vec<(usize, String)> = Vec::new();
    let mut to_mark_remote: Vec<(usize, String)> = Vec::new();
    for (idx, blob) in blobs.iter_mut().enumerate() {
        if parsed_hashes[idx].take().is_some() {
            let is_cached = store_cached[idx];
            blob.is_cached = is_cached;
            if is_cached {
                if !blob.written_at.map(|w| w > 0).unwrap_or(false) {
                    to_mark_local.push((idx, blob.hash.clone()));
                }
            } else if blob.written_at.map(|w| w > 0).unwrap_or(false) {
                to_mark_remote.push((idx, blob.hash.clone()));
            }
            blob.seed_count = blob.seed_count.saturating_add(usize::from(blob.is_cached));
        }
    }

    if !to_mark_local.is_empty() || !to_mark_remote.is_empty() {
        let now = crate::storage::blob_tracker::now_unix();
        let db_sync = state.db.clone();
        let local_hashes: Vec<String> = to_mark_local.iter().map(|(_, h)| h.clone()).collect();
        let remote_hashes: Vec<String> = to_mark_remote.iter().map(|(_, h)| h.clone()).collect();
        let reconciled = tokio::task::spawn_blocking(move || {
            let mut conn = db_sync.lock();
            if let Ok(tx) = conn.transaction() {
                for hash in &local_hashes {
                    let h = hash.to_ascii_lowercase();
                    let _ = tx.execute(
                        "UPDATE local_blobs SET written_at = ?1 WHERE hash = ?2",
                        rusqlite::params![now, h],
                    );
                    let _ = tx.execute(
                        "DELETE FROM catalog_entry_senders WHERE hash = ?1",
                        rusqlite::params![h],
                    );
                }
                for hash in &remote_hashes {
                    let h = hash.to_ascii_lowercase();
                    let _ = tx.execute(
                        "UPDATE local_blobs SET written_at = 0 WHERE hash = ?1",
                        rusqlite::params![h],
                    );
                }
                return tx.commit().is_ok();
            }
            false
        })
        .await
        .unwrap_or(false);

        if reconciled {
            for (idx, _) in to_mark_local {
                blobs[idx].written_at = Some(now);
            }
            for (idx, _) in to_mark_remote {
                blobs[idx].written_at = Some(0);
            }
        }
    }

    Ok(blobs)
}

/// Set a blob's pinned state (true = protect from eviction).
#[tauri::command]
pub async fn pin_file(hash: String, state: State<'_, AppState>) -> Result<(), String> {
    pin_file_impl(hash, &state).await
}

async fn pin_file_impl(hash: String, state: &AppState) -> Result<(), String> {
    set_pinned(&state.db, &hash, true).map_err(|e| sanitize_ipc_error("Pin file", e))
}

/// Remove a blob's pinned protection.
#[tauri::command]
pub async fn unpin_file(hash: String, state: State<'_, AppState>) -> Result<(), String> {
    unpin_file_impl(hash, &state).await
}

async fn unpin_file_impl(hash: String, state: &AppState) -> Result<(), String> {
    set_pinned(&state.db, &hash, false).map_err(|e| sanitize_ipc_error("Unpin file", e))
}

/// Block a file locally, immediately purging physical bytes from disk and preventing
/// future catalog auto-sync or background hosting of this content.
#[tauri::command]
pub async fn block_file(
    hash: String,
    reason: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    block_file_impl(hash, reason, &state).await
}

async fn block_file_impl(
    hash: String,
    reason: Option<String>,
    state: &AppState,
) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    crate::storage::blob_tracker::block_blob(&state.db, &hash, reason.as_deref())
        .map_err(|e| sanitize_ipc_error("Block file", e))?;

    if !state.db.is_hash_referenced_in_other_workspaces(&hash) {
        if let Some(store) = resolve_local_store(state).await {
            let _ = store.tags().delete(hash.as_bytes()).await;
        }
    }

    state.disk_size_cache.mark_dirty();

    Ok(())
}

/// Unblock a previously blocked file hash.
#[tauri::command]
pub async fn unblock_file(hash: String, state: State<'_, AppState>) -> Result<(), String> {
    unblock_file_impl(hash, &state).await
}

async fn unblock_file_impl(hash: String, state: &AppState) -> Result<(), String> {
    crate::storage::blob_tracker::unblock_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Unblock file", e))
}

/// List all locally blocked file records with timestamps and reasons.
#[tauri::command]
pub async fn list_blocked_files_detailed(
    state: State<'_, AppState>,
) -> Result<Vec<crate::storage::blob_tracker::BlockedBlobRecord>, String> {
    list_blocked_files_detailed_impl(&state).await
}

async fn list_blocked_files_detailed_impl(
    state: &AppState,
) -> Result<Vec<crate::storage::blob_tracker::BlockedBlobRecord>, String> {
    crate::storage::blob_tracker::list_blocked_blobs_detailed(&state.db)
        .map_err(|e| sanitize_ipc_error("List blocked files", e))
}

fn check_read_file_access(db: &crate::storage::db::Database, hash: &str) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    if crate::storage::blob_tracker::is_quarantined(db, &hash).unwrap_or(false) {
        return Err(
            "File is quarantined by community security consensus. Reading bytes is restricted."
                .to_string(),
        );
    }
    if crate::storage::blob_tracker::is_blob_blocked(db, &hash).unwrap_or(false) {
        return Err("File is blocked by local security policy.".to_string());
    }
    Ok(())
}

/// Attempt to download a blob from candidate peers in order, reading the blob
/// bytes from the local store once after a peer download succeeds, and propagating
/// hard safety errors (such as in-memory size cap violations) immediately.
#[cfg(test)]
async fn download_blob_single_read_bounded<FDown, FutDown, FRead, FutRead>(
    candidates: &[String],
    mut download_from_peer: FDown,
    mut read_blob: FRead,
) -> Result<Option<(bytes::Bytes, String)>, String>
where
    FDown: FnMut(&str) -> FutDown,
    FutDown: std::future::Future<Output = bool>,
    FRead: FnMut() -> FutRead,
    FutRead: std::future::Future<Output = Result<Option<bytes::Bytes>, String>>,
{
    for peer_id in candidates {
        if download_from_peer(peer_id).await {
            if let Some(bytes) = read_blob().await? {
                return Ok(Some((bytes, peer_id.clone())));
            }
        }
    }
    Ok(None)
}

/// Test-compatible wrapper around `download_blob_single_read_bounded`.
#[cfg(test)]
async fn download_blob_single_read<FDown, FutDown, FRead, FutRead>(
    candidates: &[String],
    download_from_peer: FDown,
    mut read_blob: FRead,
) -> Option<(bytes::Bytes, String)>
where
    FDown: FnMut(&str) -> FutDown,
    FutDown: std::future::Future<Output = bool>,
    FRead: FnMut() -> FutRead,
    FutRead: std::future::Future<Output = Option<bytes::Bytes>>,
{
    download_blob_single_read_bounded(candidates, download_from_peer, || {
        let fut = read_blob();
        async move { Ok(fut.await) }
    })
    .await
    .ok()
    .flatten()
}

/// Read a file's bytes from the local iroh-blobs store, automatically downloading
/// on-demand from connected peers/swarm if not currently cached on disk.
///
/// Returns raw binary bytes via Tauri v2 `tauri::ipc::Response` for files of any
/// size, avoiding JSON integer-array serialization and chunked event emitters.
#[tauri::command]
pub async fn read_file_bytes(
    hash: String,
    _app: AppHandle,
    state: State<'_, AppState>,
) -> Result<tauri::ipc::Response, String> {
    let data = read_file_bytes_impl(&state, hash).await?;
    Ok(tauri::ipc::Response::new(data))
}

/// Maximum file size allowed for full in-memory binary IPC reads (`read_file_bytes`).
/// Larger files should be opened via `open_file_with_default_app` or exported via
/// `download_file_to_downloads` to avoid OOM crashes in the backend or WebView.
pub(crate) const MAX_IN_MEMORY_READ_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) async fn read_file_bytes_impl(
    state: &AppState,
    hash: String,
) -> Result<Vec<u8>, String> {
    let hash = hash.to_ascii_lowercase();
    check_read_file_access(&state.db, &hash)?;

    if let Ok(Some(rec)) = get_blob(&state.db, &hash) {
        if rec.size_bytes > MAX_IN_MEMORY_READ_BYTES {
            return Err(format!(
                "File is too large for in-app preview ({} MB; limit {} MB). Use 'Open with default app' or 'Download' instead.",
                rec.size_bytes / (1024 * 1024),
                MAX_IN_MEMORY_READ_BYTES / (1024 * 1024),
            ));
        }
    }

    // Update access timestamp (LRU tracking).
    let _ = touch_blob(&state.db, &hash);

    let parsed_hash = hash
        .parse::<iroh_blobs::Hash>()
        .map_err(|e| format!("invalid hash '{hash}': {e}"))?;

    // 1. Try reading from local blob store or verified disk fallback (works 100% offline!)
    let data = if let Some(bytes) =
        load_blob_bytes_bounded(state, parsed_hash, MAX_IN_MEMORY_READ_BYTES).await?
    {
        bytes
    } else {
        // Blob is not in local cache: fetch on-demand from the swarm peers!
        let engine = state.snapshot_engine().await.ok_or_else(|| {
            "File is not stored in local offline cache and peer network is currently disconnected."
                .to_string()
        })?;

        let blob_rec = get_blob(&state.db, &hash).ok().flatten();

        // Track in resume queue before download starts
        let _ = crate::storage::blob_tracker::add_or_update_resume_queue(
            &state.db,
            &hash,
            blob_rec.as_ref().and_then(|r| r.name.as_deref()),
            blob_rec.as_ref().map(|r| r.size_bytes).unwrap_or(0),
            0,
            blob_rec.as_ref().and_then(|r| r.owner_node_id.as_deref()),
        );

        let (downloaded, successful_seeder_id) =
            fetch_blob_from_peers(state, &hash, parsed_hash, MAX_IN_MEMORY_READ_BYTES).await?;

        // Record dynamic network download throughput
        state.bandwidth.record_download(downloaded.len() as u64);

        // Remove from transfer resume queue on successful download completion
        let _ = crate::storage::blob_tracker::remove_resume_queue(&state.db, &hash);

        // Step 41: Bilateral seeding receipt issuance
        let my_node_id = engine.node_id().to_string();
        if !crate::storage::db::is_matching_node_id(&successful_seeder_id, &my_node_id) {
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let bytes_count = downloaded.len() as u64;

            let data_dir = &state.data_dir;
            if let Ok(key) = crate::p2p::identity::load_or_create_secret_key(data_dir) {
                let net_domain = crate::p2p::sync::get_network_domain(&state.db);
                let payload = crate::p2p::sync::create_receipt_payload_for_network(
                    &net_domain,
                    &hash,
                    &successful_seeder_id,
                    &my_node_id,
                    bytes_count,
                    now_unix,
                );
                let signature_hex = crate::p2p::sync::sign_receipt(&key, &payload);
                let _ = crate::storage::blob_tracker::store_seeding_receipt(
                    &state.db,
                    &hash,
                    &successful_seeder_id,
                    &my_node_id,
                    bytes_count,
                    now_unix,
                    &signature_hex,
                );

                broadcast_catalog_event_with_db(
                    &engine.endpoint,
                    &state.db,
                    &engine.sync_alpn,
                    SyncMessage::SeedingReceipt {
                        hash: hash.clone(),
                        seeder_node_id: successful_seeder_id,
                        recipient_node_id: my_node_id.clone(),
                        bytes_transferred: bytes_count,
                        issued_at: now_unix,
                        signature_hex,
                    },
                )
                .await;
            }
        }

        // Broadcast to swarm that this node is now actively seeding this blob!
        broadcast_catalog_event_with_db(
            &engine.endpoint,
            &state.db,
            &engine.sync_alpn,
            SyncMessage::FileSeeded {
                hash: hash.clone(),
                seeder_node_id: my_node_id,
            },
        )
        .await;

        downloaded
    };

    Ok(data)
}

/// Save edited note content, replacing the previous revision of the file.
///
/// Only the file's owner may save over it. If the content did not change the
/// original hash is returned. Otherwise the old revision is tombstoned (so it
/// cannot be resurrected by peers) and the new revision is published.
#[tauri::command]
pub async fn save_note(
    hash: String,
    name: String,
    content: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    save_note_impl(hash, name, content, &state).await
}

/// Maximum note size accepted by `save_note` (10 MiB, F-04).
const MAX_NOTE_SIZE_BYTES: usize = 10 * 1024 * 1024;

/// Maximum blob size allowed for `open_file_with_default_app` preview materialization (256 MiB, F-05).
const MAX_PREVIEW_OPEN_BYTES: u64 = 256 * 1024 * 1024;

async fn save_note_impl(
    hash: String,
    name: String,
    content: String,
    state: &AppState,
) -> Result<String, String> {
    let hash = hash.to_ascii_lowercase();
    if !crate::storage::path_utils::is_valid_blob_hash(&hash) {
        return Err("Invalid note hash.".to_string());
    }
    if content.len() > MAX_NOTE_SIZE_BYTES {
        return Err(format!(
            "Note content exceeds maximum allowed size ({} MB).",
            MAX_NOTE_SIZE_BYTES / (1024 * 1024)
        ));
    }
    let clean_name = crate::storage::path_utils::sanitize_virtual_path(&name)
        .map_err(|e| format!("Invalid filename: {e}"))?;
    let size_bytes = content.len() as u64;

    // SECURITY (F-04): Verify note existence, caller ownership, and path collisions BEFORE
    // mutating FsStore or store.tags(), and fail closed when the target hash is missing.
    let (owner_node_id, engine, secret_key) = resolve_identity_context(state).await?;
    let store = resolve_local_store(state)
        .await
        .ok_or_else(|| "Local storage is not ready yet. Please retry in a moment.".to_string())?;

    let rec = get_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Lookup note metadata", e))?
        .ok_or_else(|| "Note not found in workspace.".to_string())?;
    let is_owner = rec
        .owner_node_id
        .as_deref()
        .map(|owner| crate::storage::db::is_matching_node_id(owner, &owner_node_id))
        .unwrap_or(false);
    if !is_owner {
        return Err("You can only edit notes that you own.".to_string());
    }

    if rec.name.as_deref() != Some(clean_name.as_str()) {
        use rusqlite::OptionalExtension;
        let existing_other: Option<(String, Option<String>)> = {
            let conn = state.db.lock();
            conn.query_row(
                "SELECT hash, owner_node_id FROM local_blobs WHERE name = ?1 AND hash != ?2 LIMIT 1",
                rusqlite::params![&clean_name, &hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| sanitize_ipc_error("Check note path collision", e))?
        };
        if let Some((_other_hash, other_owner)) = existing_other {
            let owns_other = other_owner
                .as_deref()
                .map(|o| crate::storage::db::is_matching_node_id(o, &owner_node_id))
                .unwrap_or(false);
            if !owns_other {
                return Err(
                    "Cannot save note: destination path is already owned by another peer."
                        .to_string(),
                );
            }
        }
    }

    let tag_info = store
        .blobs()
        .add_bytes(bytes::Bytes::from(content.into_bytes()))
        .await
        .map_err(|e| sanitize_ipc_error("Save note content", e))?;
    let new_hash = tag_info.hash.to_hex().to_string();

    if new_hash == hash {
        if rec.name.as_deref() != Some(clean_name.as_str()) {
            rename_blob(&state.db, &hash, &clean_name)
                .map_err(|e| sanitize_ipc_error("Rename note", e))?;
            if let Some(old_name) = rec.name.as_deref() {
                let _ = store.tags().delete(old_name.as_bytes()).await;
            }
            let _ = store.tags().set(clean_name.as_bytes(), tag_info).await;
        }
        let _ = touch_blob(&state.db, &hash);
        return Ok(hash);
    }

    // SECURITY (F-04): Always sign and persist a DeletionTombstone locally (even when offline /
    // engine is None) so reconnecting peers cannot resurrect the overwritten revision.
    let now = crate::storage::blob_tracker::now_unix();
    let net_domain = crate::p2p::sync::get_network_domain(&state.db);
    let tombstone = DeletionTombstone::create_signed_for_network(
        hash.clone(),
        owner_node_id.clone(),
        now,
        &net_domain,
        &secret_key,
    );
    let persisted = crate::storage::blob_tracker::record_deletion_tombstone_local(&state.db, &tombstone)
        .map_err(|e| sanitize_ipc_error("Record note tombstone", e))?;
    if !persisted {
        return Err("Failed to record note deletion tombstone.".to_string());
    }

    let referenced_elsewhere = {
        let db_check = state.db.clone();
        let h_check = hash.clone();
        tokio::task::spawn_blocking(move || db_check.is_hash_referenced_in_other_workspaces(&h_check))
            .await
            .unwrap_or(true)
    };
    if !referenced_elsewhere {
        if let Some(old_name) = rec.name.as_deref() {
            if old_name != clean_name {
                let _ = store.tags().delete(old_name.as_bytes()).await;
            }
        }
        let _ = store.tags().delete(hash.as_bytes()).await;
    }
    let _ = store.tags().set(clean_name.as_bytes(), tag_info).await;

    if let Some(engine) = engine.as_ref() {
        broadcast_catalog_event_with_db(
            &engine.endpoint,
            &state.db,
            &engine.sync_alpn,
            SyncMessage::FileDeletedTombstone(tombstone),
        )
        .await;
    }

    publish_catalog_blob(&state.db, &engine, &new_hash, &clean_name, size_bytes, &owner_node_id, now)
        .await
        .map_err(|e| sanitize_ipc_error("Publish saved note", e))?;
    state.disk_size_cache.mark_dirty();

    tracing::info!(old_hash = %hash, new_hash = %new_hash, name = %clean_name, "Saved note revision");
    Ok(new_hash)
}

/// Decode a UTF-8 percent-encoded IPC header value (produced by JS `encodeURIComponent`).
/// Unlike `application/x-www-form-urlencoded`, `+` is preserved literally.
pub(crate) fn decode_ipc_header_value(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("Invalid percent-encoding in IPC header".to_string());
            }
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "Invalid percent-encoding in IPC header".to_string())?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or_else(|| "Invalid percent-encoding in IPC header".to_string())?;
            decoded.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| "IPC header is not valid UTF-8".to_string())
}

/// Maximum byte size accepted via raw binary IPC fallback commands (`upload_file_bytes`,
/// `import_zip_bytes`) before rejecting to prevent unbounded memory consumption in the backend.
/// Larger files should use native file dialogs or native window drag-and-drop (streamed from disk).
pub(crate) const MAX_RAW_IPC_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Chunk size used when asynchronously spooling a borrowed raw IPC payload to a temporary file
/// without cloning the payload buffer on the heap.
const RAW_IPC_SPOOL_CHUNK_BYTES: usize = 256 * 1024;

/// Zero-copy bounded extraction of a raw binary IPC body slice.
pub(crate) fn extract_raw_ipc_body_bounded<'a>(
    body: &'a tauri::ipc::InvokeBody,
    max_bytes: usize,
    command_name: &str,
) -> Result<&'a [u8], String> {
    match body {
        tauri::ipc::InvokeBody::Raw(bytes) => {
            if bytes.len() > max_bytes {
                return Err(format!(
                    "Raw IPC payload for {command_name} exceeds the {} MB in-memory limit; please use the native file picker or drag-and-drop instead.",
                    max_bytes / (1024 * 1024)
                ));
            }
            Ok(bytes.as_slice())
        }
        tauri::ipc::InvokeBody::Json(_) => {
            Err(format!("Expected raw binary IPC body for {command_name}"))
        }
    }
}

pub(crate) fn extract_upload_file_bytes_request<'a>(
    headers: &tauri::http::HeaderMap,
    body: &'a tauri::ipc::InvokeBody,
) -> Result<(String, &'a [u8]), String> {
    let raw_name = headers
        .get("x-file-name")
        .ok_or_else(|| "Missing required 'x-file-name' IPC header".to_string())?
        .to_str()
        .map_err(|_| "Invalid ASCII in 'x-file-name' IPC header".to_string())?;
    let name = decode_ipc_header_value(raw_name)?;
    if name.trim().is_empty() {
        return Err("Invalid filename: name cannot be empty".to_string());
    }
    let data = extract_raw_ipc_body_bounded(body, MAX_RAW_IPC_UPLOAD_BYTES, "upload_file_bytes")?;
    Ok((name, data))
}

pub(crate) fn extract_import_zip_bytes_request<'a>(
    headers: &tauri::http::HeaderMap,
    body: &'a tauri::ipc::InvokeBody,
) -> Result<(&'a [u8], Option<String>), String> {
    let target_folder = match headers.get("x-target-folder") {
        Some(val) => {
            let raw = val
                .to_str()
                .map_err(|_| "Invalid ASCII in 'x-target-folder' IPC header".to_string())?;
            let decoded = decode_ipc_header_value(raw)?;
            if decoded.trim().is_empty() {
                None
            } else {
                Some(decoded)
            }
        }
        None => None,
    };
    let data = extract_raw_ipc_body_bounded(body, MAX_RAW_IPC_UPLOAD_BYTES, "import_zip_bytes")?;
    Ok((data, target_folder))
}

/// Spool a borrowed raw IPC payload slice directly into an OS-private `NamedTempFile` in bounded
/// async chunks without cloning the payload on the heap.
async fn spool_raw_ipc_slice_to_tempfile(
    bytes: &[u8],
    context: &str,
) -> Result<tempfile::NamedTempFile, String> {
    use tokio::io::AsyncWriteExt;

    let tmp = tokio::task::spawn_blocking(tempfile::NamedTempFile::new)
        .await
        .map_err(|e| sanitize_ipc_error(context, e))?
        .map_err(|e| sanitize_ipc_error(context, e))?;
    let std_file = tmp
        .reopen()
        .map_err(|e| sanitize_ipc_error(context, e))?;
    let mut async_file = tokio::fs::File::from_std(std_file);
    for chunk in bytes.chunks(RAW_IPC_SPOOL_CHUNK_BYTES) {
        async_file
            .write_all(chunk)
            .await
            .map_err(|e| sanitize_ipc_error(context, e))?;
    }
    async_file
        .flush()
        .await
        .map_err(|e| sanitize_ipc_error(context, e))?;
    Ok(tmp)
}

enum StagedRawUpload {
    TempFile {
        file: tempfile::NamedTempFile,
        size_bytes: u64,
    },
    StrippedImage(Vec<u8>),
}

/// Stage a borrowed raw upload payload without double-buffering non-image payloads.
/// Images are metadata-stripped directly from the borrowed slice; non-images are spooled
/// directly to a temporary file so the caller can drop `tauri::ipc::Request` before blob ingest.
async fn stage_raw_upload_slice(raw_bytes: &[u8]) -> Result<StagedRawUpload, String> {
    if crate::storage::metadata_stripper::is_strippable_image_magic(raw_bytes) {
        let size_bytes = raw_bytes.len() as u64;
        if size_bytes > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES {
            return Err("Image exceeds 100 MB metadata-stripping safety limit.".to_string());
        }
        // Privacy guard (AUDIT-36): strictly strip EXIF/GPS/text metadata directly from borrowed slice.
        let stripped = crate::storage::metadata_stripper::strip_metadata_strict(raw_bytes)?;
        Ok(StagedRawUpload::StrippedImage(stripped))
    } else {
        let size_bytes = raw_bytes.len() as u64;
        let file =
            spool_raw_ipc_slice_to_tempfile(raw_bytes, "Stage raw binary upload").await?;
        Ok(StagedRawUpload::TempFile { file, size_bytes })
    }
}

/// Consume `tauri::ipc::Request` into a staged upload and drop the IPC payload buffer BEFORE
/// `FsStore` ingestion begins.
async fn stage_upload_file_bytes_request(
    request: tauri::ipc::Request<'_>,
) -> Result<(String, StagedRawUpload), String> {
    let (name, raw_bytes) = extract_upload_file_bytes_request(request.headers(), request.body())?;
    let clean_name = crate::storage::path_utils::sanitize_virtual_path(&name)
        .map_err(|e| format!("Invalid filename: {e}"))?;
    let staged = stage_raw_upload_slice(raw_bytes).await?;
    Ok((clean_name, staged))
}

/// Toggle whether OS-level window drag-and-drop is currently permitted to approve dropped paths.
/// Called by the frontend whenever the active view or modal/overlay state changes so drops
/// outside the Explorer (or behind modals) never leave dangling path approvals in `AppState`.
#[tauri::command]
pub async fn set_native_drop_enabled(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.set_native_drop_enabled(enabled);
    Ok(())
}

/// Upload a file to the shared cloud workspace via raw binary IPC (`tauri::ipc::Request`)
/// with the target filename supplied in the percent-encoded `x-file-name` header.
#[tauri::command]
pub async fn upload_file_bytes(
    app: AppHandle,
    request: tauri::ipc::Request<'_>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let (clean_name, staged) = stage_upload_file_bytes_request(request).await?;
    upload_staged_raw_bytes_impl(Some(&app), clean_name, staged, &state).await
}

#[cfg(test)]
async fn upload_file_bytes_impl(
    app: Option<&AppHandle>,
    name: String,
    data: impl AsRef<[u8]>,
    state: &AppState,
) -> Result<String, String> {
    let clean_name = crate::storage::path_utils::sanitize_virtual_path(&name)
        .map_err(|e| format!("Invalid filename: {e}"))?;
    let staged = stage_raw_upload_slice(data.as_ref()).await?;
    upload_staged_raw_bytes_impl(app, clean_name, staged, state).await
}

async fn upload_staged_raw_bytes_impl(
    app: Option<&AppHandle>,
    clean_name: String,
    staged: StagedRawUpload,
    state: &AppState,
) -> Result<String, String> {
    let size_bytes = match &staged {
        StagedRawUpload::TempFile { size_bytes, .. } => *size_bytes,
        StagedRawUpload::StrippedImage(bytes) => bytes.len() as u64,
    };

    let (hash, owner_node_id, final_size) = upload_single_file(
        app,
        state,
        &clean_name,
        size_bytes,
        false,
        "blob import failed",
        |store| async move {
            match staged {
                StagedRawUpload::TempFile { file, size_bytes } => {
                    let res = store
                        .blobs()
                        .add_path(file.path())
                        .await
                        .map(|tag_info| (tag_info, size_bytes))
                        .map_err(|e| UploadIngestError::Store {
                            message: e.to_string(),
                            total_bytes: size_bytes,
                        });
                    drop(file);
                    res
                }
                StagedRawUpload::StrippedImage(data) => {
                    let len = data.len() as u64;
                    store
                        .blobs()
                        .add_bytes(bytes::Bytes::from(data))
                        .await
                        .map(|tag_info| (tag_info, len))
                        .map_err(|e| UploadIngestError::Store {
                            message: e.to_string(),
                            total_bytes: len,
                        })
                }
            }
        },
    )
    .await?;

    tracing::info!(hash = %hash, name = %clean_name, owner = %owner_node_id, bytes = final_size, "Uploaded file to workspace");
    Ok(hash)
}

/// Delete a file by hash.
/// ONLY the original uploader who owns the file can delete it unilaterally.
/// Non-owners are prevented from deleting other students' files.
#[tauri::command]
pub async fn delete_file(
    hash: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    delete_file_impl(hash, &state).await
}

async fn delete_file_impl(
    hash: String,
    state: &AppState,
) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    let blob = get_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Lookup file for deletion", e))?
        .ok_or_else(|| format!("file '{hash}' not found in workspace"))?;

    let (my_node_id, engine, secret_key) = resolve_identity_context(state).await?;

    let is_owner = blob
        .owner_node_id
        .as_deref()
        .map(|o| crate::storage::db::is_matching_node_id(o, &my_node_id))
        .unwrap_or(false);

    if !is_owner {
        return Err(
            "Permission denied: You can only directly delete files you uploaded. For community or orphaned files, use 'Vote to Delete' to mark them for removal.".to_string(),
        );
    }

    // 1. Create a cryptographically signed DeletionTombstone proving the owner authorized deletion
    let now = crate::storage::blob_tracker::now_unix();
    let net_domain = crate::p2p::sync::get_network_domain(&state.db);
    let tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed_for_network(
        hash.clone(),
        my_node_id.clone(),
        now,
        &net_domain,
        &secret_key,
    );

    // 2. Record tombstone in SQLite (which removes local_blobs and purges physical disk files)
    let persisted = crate::storage::blob_tracker::record_deletion_tombstone_local(&state.db, &tombstone)
        .map_err(|e| sanitize_ipc_error("Record deletion tombstone", e))?;
    if !persisted {
        return Err("Failed to record deletion tombstone.".to_string());
    }

    // 3. Delete blob data tags from local Iroh store only if no other workspace references the hash (HIGH-1)
    if let Some(store) = resolve_local_store(state).await {
        let db_check = state.db.clone();
        let h_check = hash.clone();
        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
            db_check.is_hash_referenced_in_other_workspaces(&h_check)
        })
        .await
        .unwrap_or(true);
        if !referenced_elsewhere {
            let _ = store.tags().delete(hash.as_bytes()).await;
        }
    }

    // 4. Broadcast cryptographically signed tombstone deletion event to this workspace's swarm
    broadcast_catalog_event_opt(&engine, &state.db, SyncMessage::FileDeletedTombstone(tombstone)).await;
    state.disk_size_cache.mark_dirty();

    tracing::info!(hash = %hash, "Deleted file from workspace (owner signed tombstone)");
    Ok(())
}

/// Cast a vote to mark a file for deletion.
/// Deletion requires >= 3 delete votes AND >= 86% delete consensus.
/// Even upon reaching this ratio, a 24-hour grace period begins, allowing peers to defend/keep the file.
#[tauri::command]
pub async fn vote_delete_file(
    hash: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    vote_delete_file_impl(hash, &state).await
}

async fn vote_delete_file_impl(
    hash: String,
    state: &AppState,
) -> Result<usize, String> {
    let hash = hash.to_ascii_lowercase();
    let _blob = get_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Lookup file for delete vote", e))?
        .ok_or_else(|| format!("file '{hash}' not found in workspace"))?;

    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    let votes = cast_delete_vote_local(&state.db, &hash, &my_node_id)
        .map_err(|e| sanitize_ipc_error("Record delete vote", e))?;

    // Broadcast vote to all connected swarm peers
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileVoteDelete {
            hash: hash.clone(),
            voter_node_id: my_node_id.clone(),
        },
    )
    .await;

    tracing::info!(hash = %hash, voter = %my_node_id, total_delete_votes = votes, "Voted to delete file");
    Ok(votes)
}

/// Retract a previously cast delete vote.
#[tauri::command]
pub async fn unvote_delete_file(
    hash: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    unvote_delete_file_impl(hash, &state).await
}

async fn unvote_delete_file_impl(
    hash: String,
    state: &AppState,
) -> Result<usize, String> {
    let hash = hash.to_ascii_lowercase();
    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    let votes = remove_delete_vote(&state.db, &hash, &my_node_id)
        .map_err(|e| sanitize_ipc_error("Remove delete vote", e))?;

    // Broadcast unvote to all swarm peers
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileUnvoteDelete {
            hash: hash.clone(),
            voter_node_id: my_node_id,
        },
    )
    .await;

    Ok(votes)
}

/// Cast a vote to KEEP / DEFEND a file against deletion.
/// Keep votes increase the defense quorum and will abort a scheduled deletion if ratio falls below 86%.
#[tauri::command]
pub async fn vote_keep_file(
    hash: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    vote_keep_file_impl(hash, &state).await
}

async fn vote_keep_file_impl(
    hash: String,
    state: &AppState,
) -> Result<usize, String> {
    let hash = hash.to_ascii_lowercase();
    let _blob = get_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Lookup file for keep vote", e))?
        .ok_or_else(|| format!("file '{hash}' not found in workspace"))?;

    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    let votes = cast_keep_vote_local(&state.db, &hash, &my_node_id)
        .map_err(|e| sanitize_ipc_error("Record keep vote", e))?;

    // Broadcast keep vote to all connected swarm peers
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileVoteKeep {
            hash: hash.clone(),
            voter_node_id: my_node_id.clone(),
        },
    )
    .await;

    tracing::info!(hash = %hash, voter = %my_node_id, total_keep_votes = votes, "Voted to keep/defend file");
    Ok(votes)
}

/// Retract a previously cast keep vote.
#[tauri::command]
pub async fn unvote_keep_file(
    hash: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    unvote_keep_file_impl(hash, &state).await
}

async fn unvote_keep_file_impl(
    hash: String,
    state: &AppState,
) -> Result<usize, String> {
    let hash = hash.to_ascii_lowercase();
    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    let votes = remove_keep_vote(&state.db, &hash, &my_node_id)
        .map_err(|e| sanitize_ipc_error("Remove keep vote", e))?;

    // Broadcast unvote to all swarm peers
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileUnvoteKeep {
            hash: hash.clone(),
            voter_node_id: my_node_id,
        },
    )
    .await;

    Ok(votes)
}

/// Evict a blob from the local device's cache without deleting it from the cloud catalog.
/// PREVENTED if the local node is the only active seed in the swarm to avoid irrecoverable data loss.
#[tauri::command]
pub async fn evict_local_file(hash: String, state: State<'_, AppState>) -> Result<(), String> {
    evict_local_file_impl(hash, &state).await
}

async fn evict_local_file_impl(hash: String, state: &AppState) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    // User requirement: "don't allow removing from disc if you're the only active seed"
    let remote_seeds = get_seed_count(&state.db, &hash, Some(&my_node_id), false)
        .map_err(|e| sanitize_ipc_error("Check remote seeds", e))?;
    if remote_seeds == 0 {
        return Err(
            "Cannot remove file from disk: You are the ONLY active seed in the swarm! Deleting your copy would permanently destroy this file for all students. Wait until another peer caches it, or vote to delete the file if it is no longer needed."
                .to_string(),
        );
    }

    if let Some(store) = resolve_local_store(state).await {
        let db_check = state.db.clone();
        let h_check = hash.clone();
        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
            db_check.is_hash_referenced_in_other_workspaces(&h_check)
        })
        .await
        .unwrap_or(true);
        if !referenced_elsewhere {
            let _ = store.tags().delete(hash.as_bytes()).await;
        }
    }

    // Broadcast to the swarm that this node is no longer seeding this blob
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileUnseeded {
            hash: hash.clone(),
            seeder_node_id: my_node_id,
        },
    )
    .await;
    state.disk_size_cache.mark_dirty();

    Ok(())
}

/// Move or rename a file to a new workspace path.
#[tauri::command]
pub async fn move_file(
    hash: String,
    new_path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    move_file_impl(hash, new_path, &state).await
}

async fn move_file_impl(
    hash: String,
    new_path: String,
    state: &AppState,
) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    let clean_path = crate::storage::path_utils::sanitize_virtual_path(&new_path)
        .map_err(|e| format!("Invalid destination path: {e}"))?;

    let blob = get_blob(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Lookup file to move", e))?
        .ok_or_else(|| format!("file '{hash}' not found in workspace"))?;

    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    // SECURITY (TRACK-6): Only the file's owner can move or rename it (fail-closed on NULL owner).
    let is_owner = blob
        .owner_node_id
        .as_deref()
        .map(|o| crate::storage::db::is_matching_node_id(o, &my_node_id))
        .unwrap_or(false);

    if !is_owner {
        return Err("Permission denied: You can only move or rename files you uploaded. For community files, organize them into folders using bookmarks or local copies.".to_string());
    }

    rename_blob(&state.db, &hash, &clean_path)
        .map_err(|e| sanitize_ipc_error("Move file", e))?;

    // Broadcast file moved event to connected peers
    broadcast_catalog_event_opt(
        &engine,
        &state.db,
        SyncMessage::FileMoved {
            hash,
            new_name: clean_path,
        },
    )
    .await;

    Ok(())
}

/// Save a blob to a specified local destination file path.
///
/// `dest_path` is expected to be an absolute path chosen by the native save
/// dialog. Relative paths are resolved under the OS Downloads directory.
#[tauri::command]
pub async fn export_file(
    hash: String,
    dest_path: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let trimmed = dest_path.trim();
    let downloads_dir = if !trimmed.is_empty() && !std::path::Path::new(trimmed).is_absolute() {
        Some(
            app.path()
                .download_dir()
                .map_err(|e| sanitize_ipc_error("Resolve Downloads folder", e))?,
        )
    } else {
        None
    };
    export_file_impl(&state, hash, dest_path, downloads_dir.as_deref()).await
}

/// Returns true if a file extension requires neither EXIF/XMP image stripping nor full-archive
/// OOXML/ODF macro inspection, allowing direct 64 KiB chunked streaming to disk for any size.
fn can_stream_export_extension(name: &str) -> bool {
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "tif"
            | "tiff"
            | "zip"
            | "docx"
            | "docm"
            | "xlsx"
            | "xlsm"
            | "pptx"
            | "pptm"
            | "odt"
            | "ods"
            | "odp"
            | "odg"
            | "odf"
    )
}

pub(crate) async fn export_file_impl(
    state: &AppState,
    hash: String,
    dest_path: String,
    downloads_dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    let dest_path = dest_path.trim().to_string();
    if dest_path.is_empty() {
        return Err("Destination path is empty".to_string());
    }
    if dest_path.contains('\0') {
        return Err("Invalid destination path: contains null byte".to_string());
    }

    let parsed_hash = hash
        .parse::<iroh_blobs::Hash>()
        .map_err(|e| format!("invalid hash '{hash}': {e}"))?;

    let db_check = state.db.clone();
    let hash_check = hash.clone();
    let (is_quarantined, is_blocked, blob_size) = tokio::task::spawn_blocking(move || {
        let q = crate::storage::blob_tracker::is_quarantined(&db_check, &hash_check)
            .unwrap_or(false);
        let b = crate::storage::blob_tracker::is_blob_blocked(&db_check, &hash_check)
            .unwrap_or(false);
        let sz = get_blob(&db_check, &hash_check)
            .ok()
            .flatten()
            .map(|r| r.size_bytes)
            .unwrap_or(0);
        (q, b, sz)
    })
    .await
    .map_err(|e| sanitize_ipc_error("Check export permissions", e))?;

    if is_quarantined {
        return Err("Security restriction: Exporting this file is blocked because it has been quarantined by community safety reports.".to_string());
    }
    if is_blocked {
        return Err("Security restriction: Exporting this file is blocked because it is on your local blocklist.".to_string());
    }

    let store = resolve_local_store(state)
        .await
        .ok_or_else(|| {
            "File is not cached locally. Open or download it once before exporting.".to_string()
        })?;

    let requested = std::path::PathBuf::from(&dest_path);
    let target = if requested.is_absolute() {
        // SECURITY (AUDIT-09, F-10): Absolute export destinations must come from the file save dialog.
        if !state.consume_approved_path_for(crate::ApprovalPurpose::WriteFileExport, &dest_path) {
            return Err("Security restriction: Destination path must be selected via the native save dialog.".to_string());
        }
        requested
    } else {
        // SECURITY (AUDIT-33): Sanitize relative dest_path via sanitize_virtual_path before safe_join_new
        // to reject Windows ADS (::$DATA), trailing dots/spaces, DOS device names, and Bidi overrides.
        let clean_rel = crate::storage::path_utils::sanitize_virtual_path(&dest_path)
            .map_err(|e| format!("Invalid relative destination path: {e}"))?;
        let downloads = downloads_dir
            .ok_or_else(|| "Failed to resolve Downloads folder".to_string())?
            .to_path_buf();
        tokio::fs::create_dir_all(&downloads)
            .await
            .map_err(|e| sanitize_ipc_error("Create Downloads folder", e))?;
        tokio::task::spawn_blocking(move || {
            crate::storage::path_utils::safe_join_new(&downloads, &clean_rel)
                .map_err(|e| format!("Invalid relative destination path: {e}"))
        })
        .await
        .map_err(|e| sanitize_ipc_error("Resolve export path", e))??
    };

    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| sanitize_ipc_error("Create destination directory", e))?;
        }
    }

    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    let mut is_image_export = matches!(
        std::path::Path::new(&target_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp" | "gif" | "tif" | "tiff")
    );
    let mut use_buffered = !can_stream_export_extension(&target_name);
    if !use_buffered {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut reader = store.blobs().reader(parsed_hash);
        let mut header = [0u8; 4096];
        let mut header_len = 0usize;
        while header_len < header.len() {
            match reader.read(&mut header[header_len..]).await {
                Ok(0) => break,
                Ok(n) => header_len += n,
                Err(_) => {
                    return Err("File is not cached locally. Open or download it once before exporting.".to_string());
                }
            }
        }
        if is_executable_masquerading_as_doc(&target, &header[..header_len]) {
            return Err("Security alert: This file claims to be a document or image, but contains executable binary headers (masquerading attack). Export blocked.".to_string());
        }
        if !crate::commands::backup_cmds::can_stream_export_header(&header[..header_len]) {
            let actual_size = crate::storage::hosting_worker::get_cached_blob_size(&store, &parsed_hash)
                .await
                .unwrap_or(blob_size)
                .max(blob_size);
            if actual_size > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES {
                return Err("Image exceeds 100 MB metadata-stripping safety limit.".to_string());
            }
            is_image_export = true;
            use_buffered = true;
        } else {
            let mut out_file = tokio::fs::File::create(&target)
                .await
                .map_err(|e| sanitize_ipc_error("Write exported file", e))?;
            if header_len > 0 {
                if let Err(e) = out_file.write_all(&header[..header_len]).await {
                    drop(out_file);
                    let _ = tokio::fs::remove_file(&target).await;
                    return Err(sanitize_ipc_error("Write exported file", e));
                }
            }
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        drop(out_file);
                        let _ = tokio::fs::remove_file(&target).await;
                        return Err(sanitize_ipc_error("Read cached blob stream", e));
                    }
                };
                if let Err(e) = out_file.write_all(&buf[..n]).await {
                    drop(out_file);
                    let _ = tokio::fs::remove_file(&target).await;
                    return Err(sanitize_ipc_error("Write exported file", e));
                }
            }
            if let Err(e) = out_file.flush().await {
                drop(out_file);
                let _ = tokio::fs::remove_file(&target).await;
                return Err(sanitize_ipc_error("Write exported file", e));
            }
        }
    }

    if use_buffered {
        let max_buffered_bytes = if is_image_export {
            crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES
        } else {
            MAX_IN_MEMORY_READ_BYTES
        };
        if blob_size > max_buffered_bytes {
            return Err(if is_image_export {
                "Image exceeds 100 MB metadata-stripping safety limit.".to_string()
            } else {
                format_in_memory_limit_error(blob_size, max_buffered_bytes)
            });
        }
        let data = match read_store_blob_bytes_bounded(&store, parsed_hash, max_buffered_bytes).await {
            Ok(Some(b)) => b.to_vec(),
            Ok(None) => {
                return Err(
                    "File is not cached locally. Open or download it once before exporting."
                        .to_string(),
                );
            }
            Err(err) => {
                if is_image_export {
                    return Err("Image exceeds 100 MB metadata-stripping safety limit.".to_string());
                }
                return Err(err);
            }
        };

        let target_write = target.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if is_executable_masquerading_as_doc(&target_write, &data) {
                return Err("Security alert: This file claims to be a document or image, but contains executable binary headers (masquerading attack). Export blocked.".to_string());
            }

            let safe_data = crate::storage::metadata_stripper::strip_metadata_strict(&data)?;
            std::fs::write(&target_write, safe_data)
                .map_err(|e| sanitize_ipc_error("Write exported file", e))?;

            // SECURITY (AUDIT-33): Attach Mark-of-the-Web; allow FAT32/exFAT USB drives that do not
            // support NTFS Alternate Data Streams while still failing closed on unexpected I/O errors.
            if let Err(e) = attach_windows_zone_identifier_export(&target_write) {
                let _ = std::fs::remove_file(&target_write);
                return Err(format!("Security restriction: {e}. Exported file removed."));
            }
            Ok(())
        })
        .await
        .map_err(|e| sanitize_ipc_error("Write exported file", e))??;
    } else {
        let target_motw = target.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if let Err(e) = attach_windows_zone_identifier_export(&target_motw) {
                let _ = std::fs::remove_file(&target_motw);
                return Err(format!("Security restriction: {e}. Exported file removed."));
            }
            Ok(())
        })
        .await
        .map_err(|e| sanitize_ipc_error("Finalize exported file", e))??;
    }

    Ok(())
}

fn format_in_memory_limit_error(actual_size: u64, max_bytes: u64) -> String {
    if max_bytes >= 1024 * 1024 {
        format!(
            "File size ({} MB) exceeds the {} MB in-memory safety limit. Please export or download the file instead.",
            actual_size.div_ceil(1024 * 1024),
            max_bytes / (1024 * 1024),
        )
    } else {
        format!(
            "File size ({actual_size} bytes) exceeds the {max_bytes} byte in-memory safety limit. Please export or download the file instead."
        )
    }
}

/// Read a completely cached blob from `store` into memory only if its verified size
/// does not exceed `max_bytes` (prevents OOM when a peer under-reports catalog `size_bytes`).
async fn read_store_blob_bytes_bounded(
    store: &iroh_blobs::store::fs::FsStore,
    parsed_hash: iroh_blobs::Hash,
    max_bytes: u64,
) -> Result<Option<bytes::Bytes>, String> {
    let Some(actual_size) =
        crate::storage::hosting_worker::get_cached_blob_size(store, &parsed_hash).await
    else {
        return Ok(None);
    };
    if actual_size > max_bytes {
        return Err(format_in_memory_limit_error(actual_size, max_bytes));
    }
    match store.blobs().get_bytes(parsed_hash).await {
        Ok(bytes) => {
            if (bytes.len() as u64) > max_bytes {
                return Err(format_in_memory_limit_error(bytes.len() as u64, max_bytes));
            }
            Ok(Some(bytes))
        }
        Err(_) => Ok(None),
    }
}

/// Read a blob from the running engine, the preloaded store, or local disk fallback,
/// checking verified size against `max_bytes` before loading bytes into RAM.
/// Returns `Ok(None)` if the blob is absent locally, or `Err(...)` if it exceeds `max_bytes`.
async fn load_blob_bytes_bounded(
    state: &AppState,
    hash: iroh_blobs::Hash,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(engine) = state.snapshot_engine().await {
        if let Some(bytes) = read_store_blob_bytes_bounded(&engine.store, hash, max_bytes).await? {
            return Ok(Some(bytes.to_vec()));
        }
    }
    if let Some(store) = state.snapshot_store().await {
        if let Some(bytes) = read_store_blob_bytes_bounded(&store, hash, max_bytes).await? {
            return Ok(Some(bytes.to_vec()));
        }
    }

    // Disk fallback: check data_dir and blob_dir on disk if redb store missed it
    let hash_hex = hash.to_hex().to_string();
    let blob_dir = state.db.resolve_blob_dir();
    let disk_file = blob_dir.join("data").join(format!("{hash_hex}.data"));
    let fallback_disk_file = blob_dir.join(format!("{hash_hex}.data"));
    let found_path = if tokio::fs::try_exists(&disk_file).await.unwrap_or(false) {
        Some(disk_file)
    } else if tokio::fs::try_exists(&fallback_disk_file).await.unwrap_or(false) {
        Some(fallback_disk_file)
    } else {
        None
    };

    if let Some(path) = found_path {
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            if meta.len() > max_bytes {
                return Err(format_in_memory_limit_error(meta.len(), max_bytes));
            }
        }
        if let Ok(bytes) = tokio::fs::read(&path).await {
            // SECURITY (AUDIT-35): Always verify BLAKE3 integrity on disk fallback before
            // trusting, returning, or re-indexing bytes.
            if iroh_blobs::Hash::new(&bytes) != hash {
                tracing::warn!(
                    hash = %hash_hex,
                    path = %crate::storage::path_utils::redact_sensitive_path(&path),
                    "Corrupted/tampered disk blob failed BLAKE3 check; purging"
                );
                let _ = tokio::fs::remove_file(&path).await;
                return Ok(None);
            }
            // Auto-heal / re-index into store from disk path without duplicating the in-memory buffer
            if let Some(engine) = state.snapshot_engine().await {
                let _ = engine.store.blobs().add_path(&path).await;
            }
            let _ = crate::storage::blob_tracker::mark_blob_local(&state.db, &hash_hex);
            return Ok(Some(bytes));
        }
    }

    Ok(None)
}

#[cfg(test)]
async fn load_blob_bytes(state: &AppState, hash: iroh_blobs::Hash) -> Option<Vec<u8>> {
    load_blob_bytes_bounded(state, hash, MAX_IN_MEMORY_READ_BYTES)
        .await
        .ok()
        .flatten()
}

/// Fetch a blob from known peers (owner first, then active seeders), enforcing `max_bytes`
/// against the verified blob size before loading bytes into memory.
/// Returns `(verified_bytes, winning_seeder_node_id)` on success.
async fn fetch_blob_from_peers(
    state: &AppState,
    hash: &str,
    parsed_hash: iroh_blobs::Hash,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), String> {
    let hash = hash.to_ascii_lowercase();
    let hash = hash.as_str();
    let engine = state.snapshot_engine().await.ok_or_else(|| {
        "File is not stored in local offline cache and the peer network is currently disconnected."
            .to_string()
    })?;
    if let Some(actual_size) =
        crate::storage::hosting_worker::get_cached_blob_size(&engine.store, &parsed_hash).await
    {
        if actual_size > max_bytes {
            return Err(format_in_memory_limit_error(actual_size, max_bytes));
        }
    }
    let my_node_id = engine.node_id().to_string();
    let blob_rec = get_blob(&state.db, hash).ok().flatten();

    let mut owner_candidates = Vec::new();
    let mut owner_ids: Vec<iroh::EndpointId> = Vec::new();
    if let Some(owner) = blob_rec.as_ref().and_then(|r| r.owner_node_id.clone()) {
        if !crate::storage::db::is_matching_node_id(&owner, &my_node_id) {
            if let Ok(owner_id) = owner.parse::<iroh::EndpointId>() {
                owner_ids.push(owner_id);
            }
            owner_candidates.push(owner);
        }
    }

    let store_ref = &engine.store;
    if let Some(winning_owner) = crate::p2p::sync::download_blob_from_peers_batched(
        &engine.endpoint,
        &engine.store,
        &state.db,
        parsed_hash,
        &owner_ids,
        None,
        std::time::Duration::from_secs(120),
    )
    .await
    {
        if let Some(bytes) = read_store_blob_bytes_bounded(store_ref, parsed_hash, max_bytes).await?
        {
            let actual_hash = iroh_blobs::Hash::new(&bytes);
            if actual_hash != parsed_hash {
                tracing::error!(expected = %parsed_hash, actual = %actual_hash, "Corrupted/poisoned chunk received from peer!");
                return Err("Data integrity failure: downloaded payload does not match expected BLAKE3 hash.".to_string());
            }
            let _ = crate::storage::blob_tracker::mark_blob_local(&state.db, hash);
            state.disk_size_cache.mark_dirty();
            return Ok((Vec::from(bytes), winning_owner.to_string()));
        }
    }

    let mut seeder_ids: Vec<iroh::EndpointId> = Vec::new();
    {
        let conn = state.db.lock();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT peer_node_id FROM file_seeds WHERE hash = ?1 AND peer_node_id != ?2 ORDER BY last_seen_at DESC",
        ) {
            if let Ok(rows) =
                stmt.query_map(rusqlite::params![hash, &my_node_id], |r| r.get::<_, String>(0))
            {
                for row in rows.flatten() {
                    if let Ok(pid) = row.parse::<iroh::EndpointId>() {
                        if !owner_candidates
                            .iter()
                            .any(|o| crate::storage::db::is_matching_node_id(o, &row))
                            && !seeder_ids.contains(&pid)
                        {
                            seeder_ids.push(pid);
                        }
                    }
                }
            }
        };
    }

    if let Some(winning_seeder) = crate::p2p::sync::download_blob_from_peers_batched(
        &engine.endpoint,
        &engine.store,
        &state.db,
        parsed_hash,
        &seeder_ids,
        None,
        std::time::Duration::from_secs(120),
    )
    .await
    {
        if let Some(bytes) = read_store_blob_bytes_bounded(store_ref, parsed_hash, max_bytes).await? {
            let actual_hash = iroh_blobs::Hash::new(&bytes);
            if actual_hash != parsed_hash {
                tracing::error!(expected = %parsed_hash, actual = %actual_hash, "Corrupted/poisoned chunk received from peer!");
                return Err("Data integrity failure: downloaded payload does not match expected BLAKE3 hash.".to_string());
            }
            let _ = crate::storage::blob_tracker::mark_blob_local(&state.db, hash);
            state.disk_size_cache.mark_dirty();
            return Ok((Vec::from(bytes), winning_seeder.to_string()));
        }
    }

    let file_display = blob_rec
        .as_ref()
        .and_then(|r| r.name.as_deref())
        .unwrap_or(hash);

    let is_owner = if let Some(owner) = blob_rec.as_ref().and_then(|r| r.owner_node_id.as_deref()) {
        crate::storage::db::is_matching_node_id(owner, &my_node_id)
    } else {
        false
    };

    if is_owner {
        Err(format!(
            "Local file copy for \"{file_display}\" is missing from disk storage, and no other online peers currently have a copy to restore it."
        ))
    } else {
        Err(format!(
            "File \"{file_display}\" is not cached locally and no online peers are currently available to serve it."
        ))
    }
}

/// Ensure a cloud-only blob is downloaded into the local `FsStore` from known peers (owner first,
/// then active seeders) without loading the payload into RAM. Returns the verified cached size in
/// bytes if the blob is now available locally in `engine.store`.
async fn ensure_blob_cached_from_peers(
    state: &AppState,
    hash: &str,
    parsed_hash: iroh_blobs::Hash,
) -> Option<u64> {
    let hash_lower = hash.to_ascii_lowercase();
    let engine = state.snapshot_engine().await?;
    if let Some(sz) =
        crate::storage::hosting_worker::get_cached_blob_size(&engine.store, &parsed_hash).await
    {
        return Some(sz);
    }

    let my_node_id = engine.node_id().to_string();
    let blob_rec = get_blob(&state.db, &hash_lower).ok().flatten();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(owner) = blob_rec.as_ref().and_then(|r| r.owner_node_id.clone()) {
        if !crate::storage::db::is_matching_node_id(&owner, &my_node_id) {
            candidates.push(owner);
        }
    }
    {
        let conn = state.db.lock();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT peer_node_id FROM file_seeds WHERE hash = ?1 AND peer_node_id != ?2 ORDER BY last_seen_at DESC",
        ) {
            if let Ok(rows) =
                stmt.query_map(rusqlite::params![&hash_lower, &my_node_id], |r| r.get::<_, String>(0))
            {
                for row in rows.flatten() {
                    if !candidates
                        .iter()
                        .any(|c| crate::storage::db::is_matching_node_id(c, &row))
                    {
                        candidates.push(row);
                    }
                }
            }
        };
    }

    let peer_ids: Vec<iroh::EndpointId> = candidates
        .into_iter()
        .filter_map(|p| p.parse::<iroh::EndpointId>().ok())
        .collect();

    if crate::p2p::sync::download_blob_from_peers_batched(
        &engine.endpoint,
        &engine.store,
        &state.db,
        parsed_hash,
        &peer_ids,
        None,
        std::time::Duration::from_secs(120),
    )
    .await
    .is_some()
    {
        if let Some(actual_size) =
            crate::storage::hosting_worker::get_cached_blob_size(&engine.store, &parsed_hash).await
        {
            let _ = crate::storage::blob_tracker::mark_blob_local(&state.db, &hash_lower);
            state.disk_size_cache.mark_dirty();
            return Some(actual_size);
        }
    }

    None
}

/// Load a blob from local storage, falling back to an on-demand swarm fetch,
/// enforcing `max_bytes` before buffering bytes into memory.
async fn load_or_fetch_blob_bytes(
    state: &AppState,
    hash: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let hash = hash.to_ascii_lowercase();
    let hash = hash.as_str();
    let _ = crate::storage::blob_tracker::touch_blob(&state.db, hash);
    let parsed_hash = hash
        .parse::<iroh_blobs::Hash>()
        .map_err(|e| format!("invalid hash '{hash}': {e}"))?;
    if let Some(bytes) = load_blob_bytes_bounded(state, parsed_hash, max_bytes).await? {
        return Ok(bytes);
    }
    let (bytes, _seeder_id) = fetch_blob_from_peers(state, hash, parsed_hash, max_bytes).await?;
    Ok(bytes)
}

/// Reduce a user-supplied file name to a safe bare file name.
/// Strips Bidi/control characters, forbidden filesystem characters, and trailing dots/spaces
/// (preventing Windows CreateFileW extension & MotW bypasses, AUDIT-02).
fn safe_file_name(raw: &str, fallback: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let nfc_raw: String = raw.trim().nfc().collect();
    let candidate = std::path::Path::new(&nfc_raw)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let cleaned: String = candidate
        .chars()
        .filter(|c| {
            !c.is_control()
                && !crate::storage::path_utils::BIDI_CONTROL_CHARS.contains(c)
                && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned
        .trim()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return fallback.to_string();
    }
    const RESERVED_NAMES: &[&str] = &[
        "CON", "PRN", "AUX", "NUL",
        "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim().to_ascii_uppercase();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        return fallback.to_string();
    }
    trimmed.to_string()
}

/// Choose a non-colliding destination path by appending " (n)" before the extension.
fn unique_destination(dir: &std::path::Path, file_name: &str) -> std::path::PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let path = std::path::Path::new(file_name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy()));
    for index in 1..10_000 {
        let name = match &ext {
            Some(ext) => format!("{stem} ({index}){ext}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(file_name)
}

/// Prompt a native save dialog for exporting a single catalog file.
#[tauri::command]
pub async fn pick_file_save_dialog(
    default_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let name = safe_file_name(
        default_name.as_deref().unwrap_or("p2pstud-file.bin"),
        "p2pstud-file.bin",
    );
    let file = rfd::AsyncFileDialog::new()
        .set_file_name(&name)
        .set_title("Save File Copy")
        .save_file()
        .await;
    if let Some(h) = file {
        let p = h.path().to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFileExport, &p);
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

/// Save a copy of a catalog file directly into the user's Downloads folder.
#[tauri::command]
pub async fn download_file_to_downloads(
    hash: String,
    file_name: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let downloads = app
        .path()
        .download_dir()
        .map_err(|e| sanitize_ipc_error("Resolve Downloads folder", e))?;
    download_file_to_downloads_impl(&state, hash, file_name, &downloads).await
}

pub(crate) async fn download_file_to_downloads_impl(
    state: &AppState,
    hash: String,
    file_name: Option<String>,
    downloads_dir: &std::path::Path,
) -> Result<String, String> {
    let hash = hash.to_ascii_lowercase();
    let parsed_hash = hash
        .parse::<iroh_blobs::Hash>()
        .map_err(|e| format!("invalid hash '{hash}': {e}"))?;

    let fallback = format!("{}-{}", &hash[..hash.len().min(8)], "download");
    let name = safe_file_name(file_name.as_deref().unwrap_or(&fallback), &fallback);

    let db_meta = state.db.clone();
    let hash_meta = hash.clone();
    let downloads_owned = downloads_dir.to_path_buf();
    let name_for_dest = name.clone();
    let (is_quarantined, is_blocked, blob_size, target) =
        tokio::task::spawn_blocking(move || {
            let q = crate::storage::blob_tracker::is_quarantined(&db_meta, &hash_meta)
                .unwrap_or(false);
            let b = crate::storage::blob_tracker::is_blob_blocked(&db_meta, &hash_meta)
                .unwrap_or(false);
            let sz = get_blob(&db_meta, &hash_meta)
                .ok()
                .flatten()
                .map(|r| r.size_bytes)
                .unwrap_or(0);
            let target = unique_destination(&downloads_owned, &name_for_dest);
            (q, b, sz, target)
        })
        .await
        .map_err(|e| sanitize_ipc_error("Prepare download destination", e))?;

    if is_quarantined {
        return Err("Security restriction: Downloading this file is blocked because it has been quarantined by community safety reports.".to_string());
    }
    if is_blocked {
        return Err("Security restriction: Downloading this file is blocked because it is on your local blocklist.".to_string());
    }

    let store_opt = resolve_local_store(state).await;
    let mut cached_size = if let Some(store) = store_opt.as_ref() {
        crate::storage::hosting_worker::get_cached_blob_size(store, &parsed_hash).await
    } else {
        None
    };

    // If the blob is cloud-only and we are online, download it into the local `FsStore` first
    // (streaming to disk inside `iroh-blobs` without buffering in RAM) so non-image/non-archive
    // files take the streamed export path cleanly on the very first download click.
    if cached_size.is_none() {
        cached_size = ensure_blob_cached_from_peers(state, &hash, parsed_hash).await;
    }

    let mut streamed = false;
    if let (Some(store), Some(actual_size)) = (store_opt.as_ref(), cached_size) {
        let effective_size = actual_size.max(blob_size);
        if can_stream_export_extension(&name) {
            let db_touch = state.db.clone();
            let hash_touch = hash.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = crate::storage::blob_tracker::touch_blob(&db_touch, &hash_touch);
            })
            .await;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut reader = store.blobs().reader(parsed_hash);
            let mut header = [0u8; 4096];
            let mut header_len = 0usize;
            while header_len < header.len() {
                match reader.read(&mut header[header_len..]).await {
                    Ok(0) => break,
                    Ok(n) => header_len += n,
                    Err(e) => {
                        return Err(sanitize_ipc_error("Read cached blob stream", e));
                    }
                }
            }
            if is_executable_masquerading_as_doc(&target, &header[..header_len]) {
                return Err("Security alert: This file claims to be a document or image, but contains executable binary headers (masquerading attack). Download blocked.".to_string());
            }
            if !crate::commands::backup_cmds::can_stream_export_header(&header[..header_len]) {
                if effective_size > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES {
                    return Err("Image exceeds 100 MB metadata-stripping safety limit.".to_string());
                }
                // Fall through to buffered path for EXIF/XMP metadata stripping.
            } else {
                tokio::fs::create_dir_all(downloads_dir)
                    .await
                    .map_err(|e| sanitize_ipc_error("Create Downloads folder", e))?;
                let mut out_file = tokio::fs::File::create(&target)
                    .await
                    .map_err(|e| sanitize_ipc_error("Save downloaded file", e))?;
                if header_len > 0 {
                    if let Err(e) = out_file.write_all(&header[..header_len]).await {
                        drop(out_file);
                        let _ = tokio::fs::remove_file(&target).await;
                        return Err(sanitize_ipc_error("Save downloaded file", e));
                    }
                }
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = match reader.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) => {
                            drop(out_file);
                            let _ = tokio::fs::remove_file(&target).await;
                            return Err(sanitize_ipc_error("Read cached blob stream", e));
                        }
                    };
                    if let Err(e) = out_file.write_all(&buf[..n]).await {
                        drop(out_file);
                        let _ = tokio::fs::remove_file(&target).await;
                        return Err(sanitize_ipc_error("Save downloaded file", e));
                    }
                }
                if let Err(e) = out_file.flush().await {
                    drop(out_file);
                    let _ = tokio::fs::remove_file(&target).await;
                    return Err(sanitize_ipc_error("Save downloaded file", e));
                }
                streamed = true;
            }
        }
    }

    if !streamed {
        let data = load_or_fetch_blob_bytes(state, &hash, MAX_IN_MEMORY_READ_BYTES).await?;
        let target_write = target.clone();
        let downloads_write = downloads_dir.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if is_executable_masquerading_as_doc(&target_write, &data) {
                return Err("Security alert: This file claims to be a document or image, but contains executable binary headers (masquerading attack). Download blocked.".to_string());
            }

            let safe_data = crate::storage::metadata_stripper::strip_metadata_strict(&data)?;
            std::fs::create_dir_all(&downloads_write)
                .map_err(|e| sanitize_ipc_error("Create Downloads folder", e))?;
            std::fs::write(&target_write, safe_data)
                .map_err(|e| sanitize_ipc_error("Save downloaded file", e))?;

            if let Err(e) = attach_windows_zone_identifier_export(&target_write) {
                let _ = std::fs::remove_file(&target_write);
                return Err(format!("Security restriction: {e}. Downloaded file removed."));
            }
            Ok(())
        })
        .await
        .map_err(|e| sanitize_ipc_error("Save downloaded file", e))??;
    } else {
        let target_motw = target.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if let Err(e) = attach_windows_zone_identifier_export(&target_motw) {
                let _ = std::fs::remove_file(&target_motw);
                return Err(format!("Security restriction: {e}. Downloaded file removed."));
            }
            Ok(())
        })
        .await
        .map_err(|e| sanitize_ipc_error("Finalize downloaded file", e))??;
    }

    Ok(target.to_string_lossy().to_string())
}

/// Attach Mark-of-the-Web (Zone.Identifier) on Windows so downloaded/materialized files
/// are properly inspected and sandboxed by Windows Defender, SmartScreen, and Office Protected View.
/// Strict variant used for `open_file_with_default_app` (always on local OS NTFS cache drive).
pub(crate) fn attach_windows_zone_identifier(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let zone_path = format!("{}:Zone.Identifier", path.display());
        std::fs::write(&zone_path, "[ZoneTransfer]\r\nZoneId=3\r\n")
            .map_err(|e| sanitize_ipc_error("Attach Windows Mark-of-the-Web", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    let _ = path;
    Ok(())
}

/// Export/download variant of `attach_windows_zone_identifier`: tolerates non-NTFS filesystems
/// (FAT32/exFAT USB drives and SD cards) where NTFS Alternate Data Streams are unsupported
/// (Windows error codes 1, 50, 123), while still failing closed on unexpected I/O errors.
pub(crate) fn attach_windows_zone_identifier_export(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let zone_path = format!("{}:Zone.Identifier", path.display());
        if let Err(e) = std::fs::write(&zone_path, "[ZoneTransfer]\r\nZoneId=3\r\n") {
            if matches!(e.raw_os_error(), Some(1) | Some(50) | Some(123)) {
                tracing::warn!(
                    path = %crate::storage::path_utils::redact_sensitive_path(path),
                    error = %e,
                    "Destination filesystem does not support NTFS Zone.Identifier ADS (e.g. FAT32/exFAT); skipping MotW"
                );
                return Ok(());
            }
            return Err(sanitize_ipc_error("Attach Windows Mark-of-the-Web", e));
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = path;
    Ok(())
}

/// Strict allowlist of safe document and media extensions permitted for OS default-app launch (AUDIT-08).
/// Rejects extensionless files, executables, scripts, macro Office formats, legacy OLE Office formats,
/// web/HTML/SVG formats, and OS shortcut/installer handlers.
fn is_safe_open_extension(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    const ALLOWED_OPEN_EXTENSIONS: &[&str] = &[
        "pdf",
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff",
        "txt", "md", "csv", "json",
        "docx", "xlsx", "pptx", "odt", "ods", "odp",
        "mp3", "mp4", "wav", "flac", "ogg", "webm", "mkv", "avi", "mov",
        "epub",
    ];
    ALLOWED_OPEN_EXTENSIONS.contains(&lower.as_str())
}

/// Check if a target file has an executable, macro, or potentially hazardous script extension.
#[allow(dead_code)]
fn is_dangerous_file_extension(path: &std::path::Path) -> bool {
    !is_safe_open_extension(path)
}

/// Check if file content contains executable/script/OLE2-macro binary headers
/// masquerading under harmless document, image, or text extensions, or fails
/// positive magic-byte verification for known structured formats (AUDIT-08).
pub(crate) fn is_executable_masquerading_as_doc(path: &std::path::Path, data: &[u8]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    const DOC_EXTENSIONS: &[&str] = &[
        "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff",
        "txt", "md", "csv", "json", "docx", "xlsx", "pptx", "odt", "ods", "odp",
        "mp3", "mp4", "wav", "flac", "ogg", "webm", "mkv", "avi", "mov", "epub",
    ];
    if !DOC_EXTENSIONS.contains(&lower.as_str()) {
        return false;
    }

    // Windows PE / DOS binary: starts with "MZ" (0x4D, 0x5A)
    if data.len() >= 2 && &data[0..2] == b"MZ" {
        return true;
    }
    // Linux ELF binary: starts with 0x7F, 'E', 'L', 'F'
    if data.len() >= 4 && &data[0..4] == b"\x7fELF" {
        return true;
    }
    // macOS Mach-O binary signatures
    if data.len() >= 4
        && (&data[0..4] == b"\xfe\xed\xfa\xce"
            || &data[0..4] == b"\xfe\xed\xfa\xcf"
            || &data[0..4] == b"\xce\xfa\xed\xfe"
            || &data[0..4] == b"\xcf\xfa\xed\xfe"
            || &data[0..4] == b"\xca\xfe\xba\xbe")
    {
        return true;
    }
    // Unix shebang scripts masquerading as documents/images
    if data.len() >= 2 && &data[0..2] == b"#!" && !matches!(lower.as_str(), "txt" | "md") {
        return true;
    }
    // Legacy OLE2 Compound Binary (macro-capable .doc/.xls/.ppt) masquerading as modern OOXML/ODF/PDF/image
    if data.len() >= 8 && &data[0..8] == b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1" {
        return true;
    }

    // Positive magic-byte verification for common structured formats (AUDIT-08, AUDIT-52)
    match lower.as_str() {
        "pdf" => {
            let head = &data[..data.len().min(1024)];
            !head.windows(5).any(|w| w == b"%PDF-")
        }
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" => {
            const MAX_DOC_ZIP_ENTRIES: usize = 4096;
            const MAX_CONTENT_TYPES_BYTES: u64 = 1024 * 1024;
            if data.len() < 4 || &data[0..4] != b"PK\x03\x04" {
                return true;
            }
            // SECURITY (AUDIT-52): Inspect ZIP entries of OOXML/ODF docs for embedded VBA/Basic/XLM
            // macros, ActiveX controls, embedded OLE/object payloads, oversized archives, or unreadable entries;
            // fail closed on any violation or error.
            let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(data)) else {
                return true;
            };
            if archive.len() > MAX_DOC_ZIP_ENTRIES {
                return true;
            }
            for idx in 0..archive.len() {
                let Ok(mut entry) = archive.by_index(idx) else {
                    return true;
                };
                if std::str::from_utf8(entry.name_raw()).is_err() {
                    return true;
                }
                let Ok(raw_name) = entry.name().map(|n| n.into_owned()) else {
                    return true;
                };
                if is_disallowed_doc_archive_entry(&raw_name) {
                    return true;
                }
                // Inspect OOXML `[Content_Types].xml` for macro/ActiveX/OLE content types
                // declared at non-standard entry paths.
                if raw_name
                    .replace('\\', "/")
                    .trim_start_matches('/')
                    .eq_ignore_ascii_case("[Content_Types].xml")
                {
                    use std::io::Read;
                    let mut buf = Vec::new();
                    if entry
                        .by_ref()
                        .take(MAX_CONTENT_TYPES_BYTES + 1)
                        .read_to_end(&mut buf)
                        .is_err()
                    {
                        return true;
                    }
                    if buf.len() as u64 > MAX_CONTENT_TYPES_BYTES {
                        return true;
                    }
                    let Ok(xml_str) = std::str::from_utf8(&buf) else {
                        return true;
                    };
                    let lower = xml_str.to_ascii_lowercase();
                    if lower.contains("macrosheet")
                        || lower.contains("vbaproject")
                        || lower.contains("activex")
                        || lower.contains("oleobject")
                    {
                        return true;
                    }
                }
            }
            false
        }
        "epub" => data.len() < 4 || &data[0..4] != b"PK\x03\x04",
        "png" => data.len() < 8 || &data[0..8] != b"\x89PNG\r\n\x1a\n",
        "jpg" | "jpeg" => data.len() < 3 || &data[0..3] != b"\xFF\xD8\xFF",
        "gif" => data.len() < 6 || (&data[0..6] != b"GIF87a" && &data[0..6] != b"GIF89a"),
        "webp" => data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP",
        _ => false,
    }
}

/// Returns `true` if a ZIP entry name inside an OOXML/ODF archive corresponds to
/// VBA/Basic/XLM macros, dialog sheets, ActiveX controls, or embedded OLE objects.
fn is_disallowed_doc_archive_entry(raw_name: &str) -> bool {
    let normalized = raw_name.to_ascii_lowercase().replace('\\', "/");
    let ename = normalized.trim_start_matches('/');
    ename.contains("vbaproject.bin")
        || ename.contains("vbaprojectsignature.bin")
        || ename.contains("vbadata.xml")
        || ename.ends_with(".vba")
        || ename.starts_with("basic/")
        || ename.contains("/basic/")
        || ename.starts_with("scripts/")
        || ename.contains("/scripts/")
        || ename.starts_with("macros/")
        || ename.contains("/macros/")
        || ename.starts_with("xl/macrosheets/")
        || ename.starts_with("macrosheets/")
        || ename.contains("/macrosheets/")
        || ename.starts_with("xl/dialogsheets/")
        || ename.starts_with("dialogsheets/")
        || ename.contains("/dialogsheets/")
        || ename.starts_with("activex/")
        || ename.contains("/activex/")
        || ename.starts_with("embeddings/")
        || ename.contains("/embeddings/")
        || ename.contains("oleobject")
}

/// Materialize a catalog file on disk and open it with the OS default application.
#[tauri::command]
pub async fn open_file_with_default_app(
    hash: String,
    _file_name: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let cache_dir = app
        .path()
        .app_cache_dir()
        .unwrap_or_else(|_| std::env::temp_dir());
    open_file_with_default_app_impl(&state, hash, _file_name, &cache_dir, true).await
}

pub(crate) async fn open_file_with_default_app_impl(
    state: &AppState,
    hash: String,
    _file_name: Option<String>,
    cache_dir: &std::path::Path,
    spawn_opener: bool,
) -> Result<String, String> {
    let hash = hash.to_ascii_lowercase();
    if !crate::storage::path_utils::is_valid_blob_hash(&hash) {
        return Err("Security restriction: Invalid file hash.".to_string());
    }
    if crate::storage::blob_tracker::is_quarantined(&state.db, &hash).unwrap_or(false) {
        return Err("Security restriction: Opening this file is blocked because it has been quarantined by community safety reports.".to_string());
    }
    if crate::storage::blob_tracker::is_blob_blocked(&state.db, &hash).unwrap_or(false) {
        return Err("Security restriction: Opening this file is blocked because it is on your local blocklist.".to_string());
    }

    // SECURITY (AUDIT-08, AUDIT-52, F-05): Require authoritative catalog DB metadata and enforce
    // safe extension + byte size caps BEFORE buffering blob bytes into RAM.
    let rec = crate::storage::blob_tracker::get_blob(&state.db, &hash)
        .ok()
        .flatten()
        .ok_or_else(|| "Security restriction: File metadata not found in catalog database.".to_string())?;
    let db_name = rec
        .name
        .ok_or_else(|| "Security restriction: File metadata not found in catalog database.".to_string())?;

    let hash_prefix = &hash[..hash.len().min(12)];
    let fallback = format!("{hash_prefix}-file");
    // Replace commas in preview filename so Windows `explorer.exe` never parses `,` as an option delimiter.
    let name = safe_file_name(&db_name, &fallback).replace(',', "_");

    // SECURITY (AUDIT-08, F-05): Strict allowlist of safe document/media extensions BEFORE fetching bytes.
    if !is_safe_open_extension(std::path::Path::new(&name)) {
        return Err(
            "Security restriction: Opening this file type directly with the system viewer is blocked. Only verified documents and media may be opened directly; please save the file to inspect it safely."
                .to_string(),
        );
    }

    if rec.size_bytes > MAX_PREVIEW_OPEN_BYTES {
        return Err(format!(
            "Security restriction: File size ({} MB) exceeds the {} MB preview limit. Please save the file instead.",
            rec.size_bytes / (1024 * 1024),
            MAX_PREVIEW_OPEN_BYTES / (1024 * 1024),
        ));
    }

    // SECURITY (F-05): Validate every ancestor directory against symlinks / NTFS junctions and
    // verify canonical containment inside `cache_dir` before writing any bytes.
    if crate::storage::path_utils::is_symlink_or_junction(cache_dir) {
        return Err("Security restriction: Preview cache directory must not be a symlink or junction.".to_string());
    }
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| sanitize_ipc_error("Create preview cache root", e))?;
    if crate::storage::path_utils::is_symlink_or_junction(cache_dir) {
        return Err("Security restriction: Preview cache directory must not be a symlink or junction.".to_string());
    }
    let canon_cache_dir = std::fs::canonicalize(cache_dir)
        .map_err(|e| sanitize_ipc_error("Resolve preview cache root", e))?;

    let preview_root = canon_cache_dir.join("preview");
    if crate::storage::path_utils::is_symlink_or_junction(&preview_root) {
        return Err("Security restriction: Preview directory must not be a symlink or junction.".to_string());
    }
    std::fs::create_dir_all(&preview_root)
        .map_err(|e| sanitize_ipc_error("Create preview directory", e))?;
    if crate::storage::path_utils::is_symlink_or_junction(&preview_root) {
        return Err("Security restriction: Preview directory must not be a symlink or junction.".to_string());
    }

    // Namespace preview path by hash prefix to prevent basename collisions (AUDIT-52).
    let preview_dir = preview_root.join(hash_prefix);
    if crate::storage::path_utils::is_symlink_or_junction(&preview_dir) {
        return Err("Security restriction: Preview target directory must not be a symlink or junction.".to_string());
    }
    std::fs::create_dir_all(&preview_dir)
        .map_err(|e| sanitize_ipc_error("Create preview cache", e))?;
    if crate::storage::path_utils::is_symlink_or_junction(&preview_dir) {
        return Err("Security restriction: Preview target directory must not be a symlink or junction.".to_string());
    }
    let canon_preview_dir = std::fs::canonicalize(&preview_dir)
        .map_err(|e| sanitize_ipc_error("Resolve preview directory", e))?;
    if !canon_preview_dir.starts_with(&canon_cache_dir) {
        return Err("Security restriction: Preview directory escapes cache root.".to_string());
    }

    let target = canon_preview_dir.join(&name);
    if crate::storage::path_utils::is_symlink_or_junction(&target) {
        return Err("Security restriction: Preview target file must not be a symlink or junction.".to_string());
    }

    let data = load_or_fetch_blob_bytes(state, &hash, MAX_PREVIEW_OPEN_BYTES).await?;
    if (data.len() as u64) > MAX_PREVIEW_OPEN_BYTES {
        return Err(format!(
            "Security restriction: Actual file size exceeds the {} MB preview limit.",
            MAX_PREVIEW_OPEN_BYTES / (1024 * 1024),
        ));
    }

    // SECURITY: Detect executable/macro masquerading or invalid magic-byte headers
    if is_executable_masquerading_as_doc(&target, &data) {
        return Err("Security alert: This file claims to be a document or image, but contains executable/macro binary headers or invalid magic bytes (masquerading attack). Opening blocked.".to_string());
    }

    // SECURITY (F-05): Stage into an exclusive non-reparse file, attach Mark-of-the-Web
    // (`:Zone.Identifier` ZoneId=3) BEFORE atomic rename to `target`, eliminating TOCTOU races.
    let staging_suffix = format!(
        ".stage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let staging = canon_preview_dir.join(format!("{name}{staging_suffix}"));
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut f = opts
            .open(&staging)
            .map_err(|e| sanitize_ipc_error("Create preview staging file", e))?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            let meta = f
                .metadata()
                .map_err(|e| sanitize_ipc_error("Inspect preview staging file", e))?;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                drop(f);
                let _ = std::fs::remove_file(&staging);
                return Err("Security restriction: Preview staging file is a reparse point.".to_string());
            }
        }
        if let Err(e) = f.write_all(&data).and_then(|_| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&staging);
            return Err(sanitize_ipc_error("Write preview file", e));
        }
    }

    if let Err(e) = attach_windows_zone_identifier(&staging) {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("Security restriction: {e}. Refusing to launch unmarked file."));
    }

    if crate::storage::path_utils::is_symlink_or_junction(&target) {
        let _ = std::fs::remove_file(&staging);
        return Err("Security restriction: Preview target file must not be a symlink or junction.".to_string());
    }
    if let Err(e) = std::fs::rename(&staging, &target) {
        let _ = std::fs::remove_file(&staging);
        return Err(sanitize_ipc_error("Finalize preview file", e));
    }

    let target_str = target
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();

    if !spawn_opener {
        return Ok(target_str);
    }

    #[cfg(target_os = "windows")]
    let mut opener = {
        // SECURITY (AUDIT-52, F-05): Resolve absolute `<WindowsDir>\explorer.exe` via Win32
        // GetWindowsDirectoryW to eliminate CWD/PATH binary planting.
        let explorer_exe = crate::storage::path_utils::resolve_windows_system_exe(&["explorer.exe"])
            .map_err(|e| sanitize_ipc_error("Resolve Windows Explorer", e))?;
        let mut cmd = std::process::Command::new(explorer_exe);
        cmd.arg(&target_str);
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut opener = {
        let mut cmd = std::process::Command::new("open");
        cmd.arg(&target_str);
        cmd
    };
    #[cfg(target_os = "linux")]
    let mut opener = {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&target_str);
        cmd
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let mut opener = std::process::Command::new("true");

    opener
        .spawn()
        .map_err(|e| sanitize_ipc_error("Open file with system viewer", e))?;
    Ok(target_str)
}

/// Strictly validate and open an `https://` URL in the OS default web browser.
/// Rejects `javascript:`, `file:`, `data:`, `http:`, credentials, and control characters.
pub(crate) fn validate_external_https_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Invalid external URL length.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("External URL contains disallowed whitespace or control characters.".to_string());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "External link is not a valid URL.".to_string())?;
    if parsed.scheme() != "https" {
        return Err("Security restriction: Only https:// links can be opened externally.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Security restriction: Embedded credentials in external URLs are not allowed.".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "External URL must specify a host.".to_string())?;
    if host.is_empty() {
        return Err("External URL must specify a host.".to_string());
    }
    let canonical = parsed.as_str().to_string();
    // Prevent Windows explorer.exe comma option-splitting if a URL contains a raw comma.
    if canonical.contains(',') {
        return Err("External URL contains an unsupported delimiter.".to_string());
    }
    Ok(canonical)
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let canonical = validate_external_https_url(&url)?;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        #[cfg(target_os = "windows")]
        let mut opener = {
            let explorer_exe = crate::storage::path_utils::resolve_windows_system_exe(&["explorer.exe"])
                .map_err(|e| sanitize_ipc_error("Resolve Windows Explorer", e))?;
            let mut cmd = std::process::Command::new(explorer_exe);
            cmd.arg(&canonical);
            cmd
        };
        #[cfg(target_os = "macos")]
        let mut opener = {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(&canonical);
            cmd
        };
        #[cfg(target_os = "linux")]
        let mut opener = {
            let mut cmd = std::process::Command::new("xdg-open");
            cmd.arg(&canonical);
            cmd
        };
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        let mut opener = std::process::Command::new("true");

        opener
            .spawn()
            .map_err(|e| sanitize_ipc_error("Open external URL", e))?;
        Ok(())
    })
    .await
    .map_err(|e| sanitize_ipc_error("Open external URL task", e))?
}


/// Summary of files imported from a ZIP archive.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ZipImportSummary {
    pub files_imported: usize,
    pub total_bytes: u64,
    pub errors: Vec<String>,
}

/// File metadata returned by native file selection dialogs and native drag-and-drop events.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SelectedFileInfo {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
}

/// Native file picker dialog to pick one or more files without loading them into browser memory.
#[tauri::command]
pub async fn pick_files_dialog(
    state: State<'_, AppState>,
) -> Result<Option<Vec<SelectedFileInfo>>, String> {
    let files = rfd::AsyncFileDialog::new()
        .set_title("Select Files to Upload")
        .pick_files()
        .await;

    if let Some(handles) = files {
        let mut list = Vec::new();
        for handle in handles {
            let path = handle.path().to_path_buf();
            let meta = std::fs::metadata(&path)
                .map_err(|e| sanitize_ipc_error("Inspect selected file", e))?;
            let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let path_str = path.to_string_lossy().to_string();
            state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &path_str);
            // F-07: User-selected .zip files can be either uploaded raw or unpacked via ZipImportModal;
            // approving both purposes and revoking the pair on consume preserves single-use AUDIT-09.
            if name.to_ascii_lowercase().ends_with(".zip") {
                state.approve_path_for(crate::ApprovalPurpose::ReadImportZip, &path_str);
            }
            list.push(SelectedFileInfo {
                path: path_str,
                name,
                size_bytes: meta.len(),
            });
        }
        Ok(Some(list))
    } else {
        Ok(None)
    }
}

/// Native file picker dialog to pick a ZIP file without loading it into browser memory.
#[tauri::command]
pub async fn pick_zip_dialog(
    state: State<'_, AppState>,
) -> Result<Option<SelectedFileInfo>, String> {
    let file = rfd::AsyncFileDialog::new()
        .add_filter("ZIP Archives", &["zip"])
        .set_title("Select ZIP Archive to Import")
        .pick_file()
        .await;

    if let Some(handle) = file {
        let path = handle.path().to_path_buf();
        let meta = std::fs::metadata(&path)
            .map_err(|e| sanitize_ipc_error("Inspect selected ZIP archive", e))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let path_str = path.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::ReadImportZip, &path_str);
        // F-07: Allow ZipImportModal "Upload as Single .zip" on a user-selected ZIP (single-use pair).
        state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &path_str);
        Ok(Some(SelectedFileInfo {
            path: path_str,
            name,
            size_bytes: meta.len(),
        }))
    } else {
        Ok(None)
    }
}

const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_ZIP_ENTRY_SIZE: u64 = 500 * 1024 * 1024; // 500 MB limit per entry
const MAX_TOTAL_UNCOMPRESSED: u64 = 5 * 1024 * 1024 * 1024; // 5 GB total limit
const MAX_ZIP_RATIO: u64 = 100;
const ZIP_RATIO_CHECK_THRESHOLD: u64 = 1024 * 1024; // Enforce ratio cap once entry exceeds 1 MB

/// Streaming counting `Read` wrapper that enforces BOTH an absolute byte cap AND a
/// decompression ratio cap on every `read()` call so spoofed ZIP headers cannot cause
/// hundreds of megabytes to be buffered into RAM before rejection (TRACK-5).
pub(crate) struct BoundedRatioReader<R> {
    inner: R,
    bytes_read: u64,
    max_bytes: u64,
    compressed_size: u64,
    max_ratio: u64,
    ratio_threshold: u64,
}

impl<R: std::io::Read> BoundedRatioReader<R> {
    pub(crate) fn new(
        inner: R,
        max_bytes: u64,
        compressed_size: u64,
        max_ratio: u64,
        ratio_threshold: u64,
    ) -> Self {
        Self {
            inner,
            bytes_read: 0,
            max_bytes,
            compressed_size,
            max_ratio,
            ratio_threshold,
        }
    }
}

impl<R: std::io::Read> std::io::Read for BoundedRatioReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Ok(0);
        }
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "decompressed size exceeded {} byte limit (zip bomb protection)",
                    self.max_bytes
                ),
            ));
        }
        if self.bytes_read > self.ratio_threshold
            && (self.compressed_size == 0
                || self.bytes_read / self.compressed_size > self.max_ratio)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompression ratio exceeded safe limit (zip bomb protection)",
            ));
        }
        Ok(n)
    }
}

/// Returns `true` if a ZIP entry is a symlink via either `is_symlink()` or POSIX `unix_mode` `0o120000`.
pub(crate) fn is_zip_entry_symlink<R: std::io::Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    entry.is_symlink()
        || entry
            .unix_mode()
            .map(|m| (m & 0o170000) == 0o120000)
            .unwrap_or(false)
}

/// Validate actual decompressed byte size against compressed size to defeat spoofed headers
/// and sub-10MB ratio bombs (AUDIT-15).
fn validate_actual_zip_ratio(actual_bytes: u64, compressed_size: u64) -> Result<(), String> {
    if actual_bytes > ZIP_RATIO_CHECK_THRESHOLD
        && (compressed_size == 0 || actual_bytes / compressed_size > MAX_ZIP_RATIO)
    {
        return Err(
            "ZIP entry actual decompression ratio exceeds safe limit (zip bomb protection)"
                .to_string(),
        );
    }
    Ok(())
}
fn validate_zip_entry_bounds(
    total_entries: usize,
    entry_size: u64,
    compressed_size: u64,
    running_total: u64,
) -> Result<u64, String> {
    if total_entries > MAX_ZIP_ENTRIES {
        return Err(format!(
            "ZIP archive exceeds maximum entry count ({total_entries} > {MAX_ZIP_ENTRIES})"
        ));
    }
    if entry_size > MAX_ZIP_ENTRY_SIZE {
        return Err("ZIP entry exceeds safe decompression limit (zip bomb protection)".to_string());
    }
    if entry_size > 10 * 1024 * 1024
        && (compressed_size == 0 || entry_size / compressed_size > MAX_ZIP_RATIO)
    {
        return Err("ZIP entry has suspicious compression ratio (zip bomb protection)".to_string());
    }
    let next_total = running_total.saturating_add(entry_size);
    if next_total > MAX_TOTAL_UNCOMPRESSED {
        return Err("ZIP archive exceeds total safe decompression limit (zip bomb protection)".to_string());
    }
    Ok(next_total)
}

enum ZipEntryExtractOutcome {
    Directory(Option<String>),
    Error(String),
    Abort(String),
    Extracted {
        entry_name: String,
        sanitized_path: String,
        stripped_bytes: Vec<u8>,
        actual_entry_len: u64,
        entry_compressed_size: u64,
    },
}

/// Generic helper to unpack and import any seekable ZIP archive into Iroh store & SQLite.
pub async fn import_zip_archive_internal<R: std::io::Read + std::io::Seek + Send + 'static>(
    archive: zip::ZipArchive<R>,
    archive_name: &str,
    target_folder: Option<String>,
    state: &AppState,
    app: Option<&AppHandle>,
) -> Result<ZipImportSummary, String> {
    let (store, owner_node_id, engine) = resolve_upload_context(state).await?;

    let mut summary = ZipImportSummary {
        files_imported: 0,
        total_bytes: 0,
        errors: Vec::new(),
    };

    let target_prefix = match target_folder {
        Some(f) => {
            let trimmed = f.trim().trim_matches('/');
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    // Offload central-directory scan & AUDIT-15 bounds validation to blocking pool.
    let (mut archive, total_entries, total_uncompressed_bytes, prescan_err) =
        tokio::task::spawn_blocking(move || {
            let mut archive = archive;
            let total_entries = archive.len();
            if total_entries > MAX_ZIP_ENTRIES {
                return (
                    archive,
                    total_entries,
                    0u64,
                    Some(format!(
                        "ZIP archive exceeds maximum entry count ({total_entries} > {MAX_ZIP_ENTRIES})"
                    )),
                );
            }

            let mut total_uncompressed_bytes: u64 = 0;
            let mut prescan_err: Option<String> = None;
            for idx in 0..total_entries {
                let entry_meta = archive.by_index(idx).ok().and_then(|entry| {
                    if entry.is_dir() {
                        None
                    } else {
                        Some((entry.size(), entry.compressed_size()))
                    }
                });
                if let Some((size, compressed_size)) = entry_meta {
                    match validate_zip_entry_bounds(
                        total_entries,
                        size,
                        compressed_size,
                        total_uncompressed_bytes,
                    ) {
                        Ok(next_total) => total_uncompressed_bytes = next_total,
                        Err(msg) => {
                            prescan_err = Some(msg);
                            break;
                        }
                    }
                }
            }
            (archive, total_entries, total_uncompressed_bytes, prescan_err)
        })
        .await
        .map_err(|e| sanitize_ipc_error("Pre-scan ZIP archive", e))?;

    if let Some(msg) = prescan_err {
        summary.errors.push(msg);
        return Ok(summary);
    }

    let import_id = format!(
        "zip-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    let mut last_emit_time = std::time::Instant::now();
    let mut last_emit_bytes = 0u64;
    let mut rolling_bps = 0u64;

    emit_import_progress(
        app,
        &ImportProgressPayload {
            import_id: import_id.clone(),
            archive_name: archive_name.to_string(),
            current_entry: 0,
            total_entries,
            bytes_processed: 0,
            total_bytes: total_uncompressed_bytes,
            current_file: "Starting extraction...".to_string(),
            bytes_per_sec: 0,
            status: "importing".to_string(),
            error: None,
        },
    );

    let mut actual_total_extracted: u64 = 0;
    let mut actual_total_compressed: u64 = 0;

    for i in 0..total_entries {
        let prefix_clone = target_prefix.clone();
        let cur_total_extracted = actual_total_extracted;
        let cur_total_compressed = actual_total_compressed;

        let (returned_archive, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = {
                use std::io::Read;
                match archive.by_index(i) {
                    Err(e) => ZipEntryExtractOutcome::Error(format!("entry {i} read error: {e}")),
                    Ok(mut file) => match file.name() {
                        Err(e) => ZipEntryExtractOutcome::Error(format!(
                            "entry {i} has invalid name/header: {e}"
                        )),
                        Ok(n) => {
                            let entry_name = n.to_string();
                            // SECURITY (AUDIT-53, TRACK-5): Reject symlink entries (both is_symlink and unix_mode 0o120000)
                            if is_zip_entry_symlink(&file) {
                                ZipEntryExtractOutcome::Error(format!(
                                    "Skipped symlink entry '{entry_name}' in ZIP archive"
                                ))
                            } else if file.is_dir() {
                                let enclosed = entry_name.trim_end_matches('/');
                                let raw = if let Some(ref prefix) = prefix_clone {
                                    format!("{prefix}/{enclosed}")
                                } else {
                                    enclosed.to_string()
                                };
                                let clean =
                                    crate::storage::path_utils::sanitize_virtual_path(&raw).ok();
                                ZipEntryExtractOutcome::Directory(clean)
                            } else if let Some(enclosed) = file
                                .enclosed_name()
                                .map(|path| path.to_string_lossy().replace('\\', "/"))
                            {
                                let raw_virtual_path = if let Some(ref prefix) = prefix_clone {
                                    format!("{prefix}/{enclosed}")
                                } else {
                                    enclosed
                                };

                                match crate::storage::path_utils::sanitize_virtual_path(
                                    &raw_virtual_path,
                                ) {
                                    Err(e) => ZipEntryExtractOutcome::Error(format!(
                                        "Invalid path for entry '{entry_name}': {e}"
                                    )),
                                    Ok(sanitized_path) => {
                                        // Streaming counting reader enforces BOTH byte cap and ratio cap on every chunk
                                        // without trusting ZIP header `size()` (AUDIT-15, TRACK-5).
                                        let remaining_budget = MAX_TOTAL_UNCOMPRESSED
                                            .saturating_sub(cur_total_extracted);
                                        let read_cap = MAX_ZIP_ENTRY_SIZE.min(remaining_budget);
                                        let entry_compressed_size = file.compressed_size();
                                        let mut file_bytes = Vec::with_capacity(
                                            (file.size().min(16 * 1024 * 1024)) as usize,
                                        );
                                        let mut bounded = BoundedRatioReader::new(
                                            &mut file,
                                            read_cap,
                                            entry_compressed_size,
                                            MAX_ZIP_RATIO,
                                            ZIP_RATIO_CHECK_THRESHOLD,
                                        );
                                        if let Err(e) = bounded.read_to_end(&mut file_bytes) {
                                            if e.kind() == std::io::ErrorKind::InvalidData {
                                                ZipEntryExtractOutcome::Abort(format!(
                                                    "Entry '{sanitized_path}': {e}"
                                                ))
                                            } else {
                                                ZipEntryExtractOutcome::Error(format!(
                                                    "Failed reading bytes for entry '{sanitized_path}': {e}"
                                                ))
                                            }
                                        } else {
                                            let actual_entry_len = file_bytes.len() as u64;
                                            if actual_entry_len > MAX_ZIP_ENTRY_SIZE {
                                                ZipEntryExtractOutcome::Abort(format!(
                                                    "Entry '{sanitized_path}' exceeded {MAX_ZIP_ENTRY_SIZE} byte limit during decompression (zip bomb protection)"
                                                ))
                                            } else if let Err(msg) = validate_actual_zip_ratio(
                                                actual_entry_len,
                                                entry_compressed_size,
                                            ) {
                                                ZipEntryExtractOutcome::Abort(format!(
                                                    "Entry '{sanitized_path}': {msg}"
                                                ))
                                            } else {
                                                let next_total_extracted = cur_total_extracted
                                                    .saturating_add(actual_entry_len);
                                                let next_total_compressed = cur_total_compressed
                                                    .saturating_add(entry_compressed_size);
                                                if next_total_extracted > MAX_TOTAL_UNCOMPRESSED {
                                                    ZipEntryExtractOutcome::Abort(
                                                        "ZIP archive exceeded total decompression ceiling during extraction"
                                                            .to_string(),
                                                    )
                                                } else if next_total_extracted > 10 * 1024 * 1024
                                                    && (next_total_compressed == 0
                                                        || next_total_extracted
                                                            / next_total_compressed
                                                            > MAX_ZIP_RATIO)
                                                {
                                                    ZipEntryExtractOutcome::Abort(
                                                        "ZIP archive cumulative compression ratio exceeds safe limit (zip bomb protection)"
                                                            .to_string(),
                                                    )
                                                } else {
                                                    // Privacy guard (AUDIT-17): strictly strip EXIF/GPS/text metadata from extracted JPEG/PNG images by magic bytes
                                                    match crate::storage::metadata_stripper::strip_metadata_strict(&file_bytes) {
                                                        Ok(stripped_bytes) => {
                                                            ZipEntryExtractOutcome::Extracted {
                                                                entry_name,
                                                                sanitized_path,
                                                                stripped_bytes,
                                                                actual_entry_len,
                                                                entry_compressed_size,
                                                            }
                                                        }
                                                        Err(e) => ZipEntryExtractOutcome::Error(
                                                            format!("Skipped '{sanitized_path}': {e}"),
                                                        ),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                // Security check: Zip Slip prevention
                                ZipEntryExtractOutcome::Error(format!(
                                    "Zip Slip directory traversal detected for entry {entry_name}"
                                ))
                            }
                        }
                    },
                }
            };
            (archive, outcome)
        })
        .await
        .map_err(|e| sanitize_ipc_error("Extract ZIP archive", e))?;
        archive = returned_archive;

        let (entry_name, sanitized_path, file_bytes) = match outcome {
            ZipEntryExtractOutcome::Directory(Some(clean)) => {
                let db = state.db.clone();
                let owner_for_dir = owner_node_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::storage::blob_tracker::create_virtual_folder_with_limits(
                        &db,
                        &clean,
                        Some(&owner_for_dir),
                        None,
                        None,
                    )
                })
                .await;
                continue;
            }
            ZipEntryExtractOutcome::Directory(None) => continue,
            ZipEntryExtractOutcome::Error(msg) => {
                summary.errors.push(msg);
                continue;
            }
            ZipEntryExtractOutcome::Abort(msg) => {
                summary.errors.push(msg);
                break;
            }
            ZipEntryExtractOutcome::Extracted {
                entry_name,
                sanitized_path,
                stripped_bytes,
                actual_entry_len,
                entry_compressed_size,
            } => {
                actual_total_extracted = actual_total_extracted.saturating_add(actual_entry_len);
                actual_total_compressed =
                    actual_total_compressed.saturating_add(entry_compressed_size);
                (entry_name, sanitized_path, stripped_bytes)
            }
        };

        let size_bytes = file_bytes.len() as u64;

        let tag_info = match store
            .blobs()
            .add_bytes(bytes::Bytes::from(file_bytes))
            .await
        {
            Ok(t) => t,
            Err(e) => {
                summary
                    .errors
                    .push(sanitize_ipc_error(&format!("Import '{sanitized_path}' to store"), e));
                continue;
            }
        };

        let hash = tag_info.hash.to_hex().to_string();

        let _ = store
            .tags()
            .set(sanitized_path.as_bytes(), tag_info)
            .await;

        let db_for_entry = state.db.clone();
        let hash_for_db = hash.clone();
        let path_for_db = sanitized_path.clone();
        let owner_for_db = owner_node_id.clone();
        let db_res = tokio::task::spawn_blocking(move || {
            // Auto-create parent folders in SQLite
            if let Some((parent, _)) = path_for_db.rsplit_once('/') {
                let _ = crate::storage::blob_tracker::create_virtual_folder_with_limits(
                    &db_for_entry,
                    parent,
                    Some(&owner_for_db),
                    None,
                    None,
                );
            }
            let _ =
                crate::storage::blob_tracker::remove_deletion_tombstone(&db_for_entry, &hash_for_db);
            upsert_blob(
                &db_for_entry,
                &hash_for_db,
                Some(&path_for_db),
                size_bytes,
                false,
                Some(&owner_for_db),
            )?;
            let _ = record_peer_seed(&db_for_entry, &hash_for_db, &owner_for_db);
            Ok::<(), anyhow::Error>(())
        })
        .await;

        match db_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                summary.errors.push(sanitize_ipc_error(
                    &format!("Save catalog metadata for '{sanitized_path}'"),
                    e,
                ));
                continue;
            }
            Err(e) => {
                summary.errors.push(sanitize_ipc_error(
                    &format!("Save catalog metadata for '{sanitized_path}'"),
                    e,
                ));
                continue;
            }
        }

        let record = BlobRecord {
            hash: hash.clone(),
            name: Some(sanitized_path.clone()),
            size_bytes,
            last_accessed_at: crate::storage::blob_tracker::now_unix(),
            is_pinned: false,
            owner_node_id: Some(owner_node_id.clone()),
            delete_votes: Vec::new(),
            keep_votes: Vec::new(),
            deletion_scheduled_at: None,
            seed_count: 1,
            is_cached: true,
            ..Default::default()
        };

        broadcast_catalog_event_opt(&engine, &state.db, SyncMessage::FileAdded(record)).await;
        summary.files_imported += 1;
        summary.total_bytes += size_bytes;
        state.bandwidth.record_upload(size_bytes);

        let now = std::time::Instant::now();
        let dt = now.duration_since(last_emit_time).as_secs_f64();
        if dt >= 0.08 || i + 1 == total_entries {
            let delta_bytes = summary.total_bytes.saturating_sub(last_emit_bytes);
            if dt > 0.01 {
                let inst_bps = (delta_bytes as f64 / dt) as u64;
                rolling_bps = if rolling_bps == 0 {
                    inst_bps
                } else {
                    ((rolling_bps as f64 * 0.35) + (inst_bps as f64 * 0.65)) as u64
                };
            }
            last_emit_time = now;
            last_emit_bytes = summary.total_bytes;

            emit_import_progress(
                app,
                &ImportProgressPayload {
                    import_id: import_id.clone(),
                    archive_name: archive_name.to_string(),
                    current_entry: i + 1,
                    total_entries,
                    bytes_processed: summary.total_bytes,
                    total_bytes: total_uncompressed_bytes.max(summary.total_bytes),
                    current_file: entry_name.clone(),
                    bytes_per_sec: rolling_bps,
                    status: "importing".to_string(),
                    error: None,
                },
            );
        }
    }

    emit_import_progress(
        app,
        &ImportProgressPayload {
            import_id: import_id.clone(),
            archive_name: archive_name.to_string(),
            current_entry: total_entries,
            total_entries,
            bytes_processed: summary.total_bytes,
            total_bytes: total_uncompressed_bytes.max(summary.total_bytes),
            current_file: "Completed".to_string(),
            bytes_per_sec: 0,
            status: "completed".to_string(),
            error: None,
        },
    );

    if summary.files_imported > 0 {
        state.disk_size_cache.mark_dirty();
    }

    tracing::info!(
        imported = summary.files_imported,
        bytes = summary.total_bytes,
        "Finished ZIP archive import"
    );

    Ok(summary)
}

/// Consume `tauri::ipc::Request` into a spooled temporary ZIP file and drop the IPC payload
/// buffer BEFORE `ZipArchive` parsing and extraction begin.
async fn stage_import_zip_bytes_request(
    request: tauri::ipc::Request<'_>,
) -> Result<(tempfile::NamedTempFile, Option<String>), String> {
    let (raw_bytes, target_folder) =
        extract_import_zip_bytes_request(request.headers(), request.body())?;
    let tmp = spool_raw_ipc_slice_to_tempfile(raw_bytes, "Stage raw ZIP upload").await?;
    Ok((tmp, target_folder))
}

/// Unpack and import raw binary IPC ZIP archive bytes (`tauri::ipc::Request`)
/// with an optional percent-encoded `x-target-folder` header.
/// Spools the raw payload to a temporary file and drops the IPC request before unpacking
/// so peak RAM stays bounded without double-buffering the archive.
#[tauri::command]
pub async fn import_zip_bytes(
    app: AppHandle,
    request: tauri::ipc::Request<'_>,
    state: State<'_, AppState>,
) -> Result<ZipImportSummary, String> {
    let (tmp, target_folder) = stage_import_zip_bytes_request(request).await?;
    import_zip_tempfile_impl(Some(&app), tmp, target_folder, &state).await
}

#[cfg(test)]
async fn import_zip_bytes_impl(
    app: Option<&AppHandle>,
    data: impl AsRef<[u8]>,
    target_folder: Option<String>,
    state: &AppState,
) -> Result<ZipImportSummary, String> {
    let tmp = spool_raw_ipc_slice_to_tempfile(data.as_ref(), "Stage raw ZIP upload").await?;
    import_zip_tempfile_impl(app, tmp, target_folder, state).await
}

async fn import_zip_tempfile_impl(
    app: Option<&AppHandle>,
    tmp: tempfile::NamedTempFile,
    target_folder: Option<String>,
    state: &AppState,
) -> Result<ZipImportSummary, String> {
    let file = tmp
        .reopen()
        .map_err(|e| sanitize_ipc_error("Reopen staged ZIP archive", e))?;
    let archive = tokio::task::spawn_blocking(move || {
        let reader = std::io::BufReader::new(file);
        zip::ZipArchive::new(reader)
            .map_err(|e| sanitize_ipc_error("Open invalid zip archive", e))
    })
    .await
    .map_err(|e| sanitize_ipc_error("Open ZIP archive", e))??;
    let res = import_zip_archive_internal(archive, "Archive.zip", target_folder, state, app).await;
    drop(tmp);
    res
}

/// Import a local ZIP archive file directly from disk via streaming BufReader (supports multi-GB ZIPs).
#[tauri::command]
pub async fn import_zip_file(
    app: AppHandle,
    file_path: String,
    target_folder: Option<String>,
    state: State<'_, AppState>,
) -> Result<ZipImportSummary, String> {
    import_zip_file_impl(Some(&app), file_path, target_folder, &state).await
}

async fn import_zip_file_impl(
    app: Option<&AppHandle>,
    file_path: String,
    target_folder: Option<String>,
    state: &AppState,
) -> Result<ZipImportSummary, String> {
    // SECURITY (AUDIT-09, F-10, F-07): Only allow importing ZIP files selected via native picker
    // and revoke paired single-use ReadUploadFile approval upon consumption.
    if !state.consume_approved_path_for(crate::ApprovalPurpose::ReadImportZip, &file_path) {
        return Err("Security restriction: ZIP archive path must be selected via the native file picker.".to_string());
    }
    state.revoke_approved_path_for(crate::ApprovalPurpose::ReadUploadFile, &file_path);
    let archive_name = std::path::Path::new(&file_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "Archive.zip".to_string());
    let archive = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&file_path)
            .map_err(|e| sanitize_ipc_error("Open ZIP archive", e))?;
        let reader = std::io::BufReader::new(file);
        zip::ZipArchive::new(reader).map_err(|e| sanitize_ipc_error("Read ZIP archive", e))
    })
    .await
    .map_err(|e| sanitize_ipc_error("Open ZIP archive", e))??;
    import_zip_archive_internal(archive, &archive_name, target_folder, state, app).await
}

/// Read up to `IMAGE_MAGIC_HEADER_LEN` bytes from `reader`, retrying on `ErrorKind::Interrupted`
/// and terminating cleanly at EOF (`Ok(0)`). Returns an error on non-`Interrupted` I/O failures
/// so callers fail closed instead of silently skipping metadata stripping.
fn read_magic_header_from_reader<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<([u8; crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN], usize)> {
    let mut header_buf = [0u8; crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN];
    let mut header_len = 0;
    while header_len < header_buf.len() {
        match reader.read(&mut header_buf[header_len..]) {
            Ok(0) => break,
            Ok(n) => header_len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((header_buf, header_len))
}

fn read_magic_header_from_path(
    path: &std::path::Path,
) -> Result<([u8; crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN], usize), UploadIngestError> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| UploadIngestError::Direct(sanitize_ipc_error("Open selected file", e)))?;
    read_magic_header_from_reader(&mut file)
        .map_err(|e| UploadIngestError::Direct(sanitize_ipc_error("Read file header", e)))
}

/// Upload a file directly from a disk path (supports multi-GB files without memory exhaustion).
#[tauri::command]
pub async fn upload_file_path(
    app: AppHandle,
    file_path: String,
    target_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    upload_file_path_impl(Some(&app), file_path, target_name, &state).await
}

async fn upload_file_path_impl(
    app: Option<&AppHandle>,
    file_path: String,
    target_name: Option<String>,
    state: &AppState,
) -> Result<String, String> {
    // SECURITY (AUDIT-09, F-10, F-07): Only allow uploading files selected via native picker
    // and revoke paired single-use ReadImportZip approval upon consumption.
    if !state.consume_approved_path_for(crate::ApprovalPurpose::ReadUploadFile, &file_path) {
        return Err("Security restriction: File path must be selected via the native file picker.".to_string());
    }
    state.revoke_approved_path_for(crate::ApprovalPurpose::ReadImportZip, &file_path);
    let path = std::path::Path::new(&file_path);
    let meta = std::fs::metadata(path).map_err(|e| sanitize_ipc_error("Inspect selected file", e))?;
    if !meta.is_file() {
        return Err("Selected path is not a regular file".to_string());
    }
    let size_bytes = meta.len();

    let raw_name = target_name.unwrap_or_else(|| {
        path.file_name().unwrap_or_default().to_string_lossy().to_string()
    });
    let clean_name = crate::storage::path_utils::sanitize_virtual_path(&raw_name)
        .map_err(|e| format!("Invalid filename: {e}"))?;

    let path_buf = path.to_path_buf();
    let (hash, _, _) = upload_single_file(
        app,
        state,
        &clean_name,
        size_bytes,
        true,
        "failed streaming file import",
        |store| async move {
            // AUDIT-17, AUDIT-58: Inspect magic bytes (not file extension) so renamed JPEGs/PNGs/WebPs are always stripped,
            // fail closed on malformed images or header read errors instead of falling back to raw bytes, and record stripped.len().
            let (header_buf, header_len) = read_magic_header_from_path(&path_buf)?;
            let is_strippable_image =
                crate::storage::metadata_stripper::is_strippable_image_magic(&header_buf[..header_len]);

            let (add_result, final_size_bytes) = if is_strippable_image {
                if size_bytes > crate::storage::metadata_stripper::MAX_STRIPPABLE_IMAGE_BYTES {
                    return Err(UploadIngestError::Direct("Image exceeds 100 MB metadata-stripping safety limit.".to_string()));
                }
                let raw_bytes = tokio::fs::read(&path_buf)
                    .await
                    .map_err(|e| {
                        UploadIngestError::Direct(sanitize_ipc_error(
                            "Read image for EXIF stripping",
                            e,
                        ))
                    })?;
                let stripped = crate::storage::metadata_stripper::strip_metadata_strict(&raw_bytes)
                    .map_err(UploadIngestError::Direct)?;
                let stripped_len = stripped.len() as u64;
                (store.blobs().add_bytes(bytes::Bytes::from(stripped)).await, stripped_len)
            } else {
                (store.blobs().add_path(&path_buf).await, size_bytes)
            };

            add_result
                .map(|tag_info| (tag_info, final_size_bytes))
                .map_err(|e| UploadIngestError::Store { message: e.to_string(), total_bytes: final_size_bytes })
        },
    )
    .await?;

    Ok(hash)
}

/// Batch delete files owned by user or cast delete votes for community files.
#[tauri::command]
pub async fn batch_delete_files(
    hashes: Vec<String>,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    batch_delete_files_impl(hashes, &state).await
}

async fn batch_delete_files_impl(
    hashes: Vec<String>,
    state: &AppState,
) -> Result<Vec<String>, String> {
    let mut deleted = Vec::new();
    let (my_id, engine, secret_key) = resolve_identity_context(state).await?;
    let store = resolve_local_store(state).await;

    for hash in hashes {
        let hash = hash.to_ascii_lowercase();
        let Ok(Some(blob)) = get_blob(&state.db, &hash) else {
            continue;
        };
        let is_owner = blob
            .owner_node_id
            .as_deref()
            .map(|o| crate::storage::db::is_matching_node_id(o, &my_id))
            .unwrap_or(false);

        if is_owner {
            let now = crate::storage::blob_tracker::now_unix();
            let net_domain = crate::p2p::sync::get_network_domain(&state.db);
            let tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed_for_network(
                hash.clone(),
                my_id.clone(),
                now,
                &net_domain,
                &secret_key,
            );
            if matches!(
                crate::storage::blob_tracker::record_deletion_tombstone_local(&state.db, &tombstone),
                Ok(true)
            ) {
                if let Some(store) = store.as_ref() {
                    let db_check = state.db.clone();
                    let h_check = hash.clone();
                    let referenced_elsewhere = tokio::task::spawn_blocking(move || {
                        db_check.is_hash_referenced_in_other_workspaces(&h_check)
                    })
                    .await
                    .unwrap_or(true);
                    if !referenced_elsewhere {
                        let _ = store.tags().delete(hash.as_bytes()).await;
                    }
                }
                broadcast_catalog_event_opt(&engine, &state.db, SyncMessage::FileDeletedTombstone(tombstone)).await;
                deleted.push(hash);
            }
        } else {
            // Community voting delete
            if cast_delete_vote_local(&state.db, &hash, &my_id).is_ok() {
                broadcast_catalog_event_opt(
                    &engine,
                    &state.db,
                    SyncMessage::FileVoteDelete {
                        hash: hash.clone(),
                        voter_node_id: my_id.clone(),
                    },
                )
                .await;
                deleted.push(hash);
            }
        }
    }
    if !deleted.is_empty() {
        state.disk_size_cache.mark_dirty();
    }
    Ok(deleted)
}

/// Batch move files to a specified target folder.
#[tauri::command]
pub async fn batch_move_files(
    hashes: Vec<String>,
    target_folder: String,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    batch_move_files_impl(hashes, target_folder, &state).await
}

async fn batch_move_files_impl(
    hashes: Vec<String>,
    target_folder: String,
    state: &AppState,
) -> Result<Vec<String>, String> {
    let mut moved = Vec::new();
    let clean_target = target_folder.trim().trim_matches('/');
    let (my_node_id, engine, _) = resolve_identity_context(state).await?;

    // Auto-create target folder if non-empty
    if !clean_target.is_empty() {
        let _ = crate::storage::blob_tracker::create_virtual_folder_with_limits(
            &state.db,
            clean_target,
            Some(&my_node_id),
            None,
            None,
        );
    }

    for hash in hashes {
        let hash = hash.to_ascii_lowercase();
        if let Ok(Some(blob)) = get_blob(&state.db, &hash) {
            // SECURITY (TRACK-6): Only allow owner to move files (fail-closed on NULL owner).
            let is_owner = blob
                .owner_node_id
                .as_deref()
                .map(|o| crate::storage::db::is_matching_node_id(o, &my_node_id))
                .unwrap_or(false);

            if !is_owner {
                continue;
            }

            let old_name = blob.name.unwrap_or_else(|| hash.clone());
            let basename = old_name.split('/').next_back().unwrap_or(&old_name);
            let new_path = if clean_target.is_empty() {
                basename.to_string()
            } else {
                format!("{clean_target}/{basename}")
            };

            if let Ok(sanitized) = crate::storage::path_utils::sanitize_virtual_path(&new_path) {
                if rename_blob(&state.db, &hash, &sanitized).is_ok() {
                    broadcast_catalog_event_opt(
                        &engine,
                        &state.db,
                        SyncMessage::FileMoved {
                            hash: hash.clone(),
                            new_name: sanitized,
                        },
                    )
                    .await;
                    moved.push(hash);
                }
            }
        }
    }
    Ok(moved)
}

/// Cast a community rating on a file (-1, 0, or 1).
#[tauri::command]
pub async fn rate_file(
    hash: String,
    rating: i8,
    state: State<'_, AppState>,
) -> Result<(), String> {
    rate_file_impl(hash, rating, &state).await
}

async fn rate_file_impl(
    hash: String,
    rating: i8,
    state: &AppState,
) -> Result<(), String> {
    let hash = hash.to_ascii_lowercase();
    let engine = state
        .snapshot_engine()
        .await
        .ok_or("Iroh engine not started")?;
    let my_id = engine.node_id().to_string();

    crate::storage::blob_tracker::rate_file_local(&state.db, &hash, &my_id, rating)
        .map_err(|e| sanitize_ipc_error("Rate file", e))?;

    broadcast_catalog_event_with_db(
        &engine.endpoint,
        &state.db,
        &engine.sync_alpn,
        SyncMessage::FileRated {
            hash,
            voter_node_id: my_id,
            rating,
        },
    )
    .await;
    Ok(())
}

/// Toggle bookmark / star state for a file locally.
#[tauri::command]
pub async fn toggle_star(
    hash: String,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    toggle_star_impl(hash, &state).await
}

async fn toggle_star_impl(
    hash: String,
    state: &AppState,
) -> Result<bool, String> {
    crate::storage::blob_tracker::toggle_star(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Toggle file bookmark", e))
}

/// Report a file as dangerous. Triggers emergency quarantine if 5 reports arrive in 1 hour.
#[tauri::command]
pub async fn report_dangerous(
    hash: String,
    reason: Option<String>,
    state: State<'_, AppState>,
) -> Result<crate::storage::blob_tracker::QuarantineStatus, String> {
    report_dangerous_impl(hash, reason, &state).await
}

async fn report_dangerous_impl(
    hash: String,
    reason: Option<String>,
    state: &AppState,
) -> Result<crate::storage::blob_tracker::QuarantineStatus, String> {
    let hash = hash.to_ascii_lowercase();
    let engine = state
        .snapshot_engine()
        .await
        .ok_or("Iroh engine not started")?;
    let my_id = engine.node_id().to_string();

    let status = crate::storage::blob_tracker::report_dangerous_local(
        &state.db,
        &hash,
        &my_id,
        reason.as_deref(),
    )
    .map_err(|e| sanitize_ipc_error("Submit security report", e))?;

    broadcast_catalog_event_with_db(
        &engine.endpoint,
        &state.db,
        &engine.sync_alpn,
        SyncMessage::FileQuarantineReport {
            hash,
            reporter_node_id: my_id,
            reason,
        },
    )
    .await;
    Ok(status)
}

/// Retrieve full quarantine status and reported reasons for a file.
#[tauri::command]
pub async fn get_quarantine_info(
    hash: String,
    state: State<'_, AppState>,
) -> Result<crate::storage::blob_tracker::QuarantineInfo, String> {
    get_quarantine_info_impl(hash, &state).await
}

async fn get_quarantine_info_impl(
    hash: String,
    state: &AppState,
) -> Result<crate::storage::blob_tracker::QuarantineInfo, String> {
    crate::storage::blob_tracker::get_quarantine_info(&state.db, &hash)
        .map_err(|e| sanitize_ipc_error("Load quarantine details", e))
}

/// Create and persist a virtual folder, broadcasting it to the swarm.
#[tauri::command]
pub async fn create_folder(
    folder_path: Option<String>,
    virtual_path: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    create_folder_impl(folder_path, virtual_path, &state).await
}

async fn create_folder_impl(
    folder_path: Option<String>,
    virtual_path: Option<String>,
    state: &AppState,
) -> Result<(), String> {
    let path = folder_path.or(virtual_path).ok_or("Missing folder path parameter")?;
    let (our_node_id, engine_opt, _) = resolve_identity_context(state).await?;
    crate::storage::blob_tracker::create_virtual_folder_with_limits(
        &state.db,
        &path,
        Some(&our_node_id),
        None,
        None,
    )
    .map_err(|e| sanitize_ipc_error("Create folder", e))?;

    if let Some(engine) = engine_opt {
        broadcast_catalog_event_with_db(
            &engine.endpoint,
            &state.db,
            &engine.sync_alpn,
            SyncMessage::FolderCreated { path: path.clone() },
        )
        .await;
    }
    Ok(())
}

/// List all explicitly persisted virtual folders.
#[tauri::command]
pub async fn list_folders(
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    list_folders_impl(&state).await
}

async fn list_folders_impl(
    state: &AppState,
) -> Result<Vec<String>, String> {
    crate::storage::blob_tracker::list_virtual_folders(&state.db)
        .map_err(|e| sanitize_ipc_error("List folders", e))
}

/// Delete a virtual folder. If `recursive` is true, recursively removes all contained files,
/// generates signed deletion tombstones for owned files, and cleans up storage.
#[tauri::command]
pub async fn delete_folder(
    folder_path: Option<String>,
    virtual_path: Option<String>,
    recursive: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    delete_folder_impl(folder_path, virtual_path, recursive, &state).await
}

async fn delete_folder_impl(
    folder_path: Option<String>,
    virtual_path: Option<String>,
    recursive: Option<bool>,
    state: &AppState,
) -> Result<(), String> {
    let path = folder_path.or(virtual_path).ok_or("Missing folder path parameter")?;
    let is_recursive = recursive.unwrap_or(true);

    if is_recursive {
        // Destructive local actions must work even while the engine is still starting.
        let (our_node_id, engine_opt, secret_key) = resolve_identity_context(state).await?;

        let (deleted_hashes, tombstones) = crate::storage::blob_tracker::delete_virtual_folder_recursive(
            &state.db,
            &path,
            Some(&our_node_id),
            Some(&secret_key),
        )
        .map_err(|e| sanitize_ipc_error("Delete folder", e))?;

        // Prune raw blob storage tags for deleted hashes only when unreferenced by other workspaces (HIGH-1).
        // Uses `resolve_local_store` so tag cleanup also runs when the P2P engine is offline.
        if let Some(store) = resolve_local_store(state).await {
            for h in &deleted_hashes {
                let db_check = state.db.clone();
                let h_check = h.clone();
                let referenced_elsewhere = tokio::task::spawn_blocking(move || {
                    db_check.is_hash_referenced_in_other_workspaces(&h_check)
                })
                .await
                .unwrap_or(true);
                if !referenced_elsewhere {
                    let _ = store.tags().delete(h.as_bytes()).await;
                }
            }
        }

        if let Some(engine) = engine_opt.as_ref() {
            // Broadcast deletion tombstones first
            if !tombstones.is_empty() {
                broadcast_catalog_event_with_db(
                    &engine.endpoint,
                    &state.db,
                    &engine.sync_alpn,
                    SyncMessage::TombstoneDump(tombstones),
                )
                .await;
            }

            // Broadcast FolderDeleted
            broadcast_catalog_event_with_db(
                &engine.endpoint,
                &state.db,
                &engine.sync_alpn,
                SyncMessage::FolderDeleted { path: path.clone() },
            )
            .await;
        }

        // Clean up orphaned disk blobs to keep disk and database in lockstep
        let blob_dir = state.db.resolve_blob_dir();
        let cleanup_db = state.db.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::storage::path_utils::cleanup_orphaned_disk_blobs(&blob_dir, &cleanup_db)
        })
        .await;
        state.disk_size_cache.mark_dirty();
    } else {
        crate::storage::blob_tracker::delete_virtual_folder(&state.db, &path)
            .map_err(|e| sanitize_ipc_error("Delete folder", e))?;

        if let Some(engine) = state.snapshot_engine().await {
            broadcast_catalog_event_with_db(
                &engine.endpoint,
                &state.db,
                &engine.sync_alpn,
                SyncMessage::FolderDeleted { path: path.clone() },
            )
            .await;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_dangerous_file_extension_blocking() {
        // Block dangerous execution / script payloads
        assert!(is_dangerous_file_extension(Path::new("malware.exe")));
        assert!(is_dangerous_file_extension(Path::new("script.bat")));
        assert!(is_dangerous_file_extension(Path::new("payload.cmd")));
        assert!(is_dangerous_file_extension(Path::new("macro.vbs")));
        assert!(is_dangerous_file_extension(Path::new("autorun.ps1")));
        assert!(is_dangerous_file_extension(Path::new("installer.msi")));
        assert!(is_dangerous_file_extension(Path::new("screensaver.scr")));
        assert!(is_dangerous_file_extension(Path::new("app.hta")));
        assert!(is_dangerous_file_extension(Path::new("app.jar")));
        assert!(is_dangerous_file_extension(Path::new("shortcut.lnk")));
        assert!(is_dangerous_file_extension(Path::new("disk.iso")));
        assert!(is_dangerous_file_extension(Path::new("lib.dll")));

        // Allow benign documents and media
        assert!(!is_dangerous_file_extension(Path::new("lecture_notes.pdf")));
        assert!(!is_dangerous_file_extension(Path::new("readme.md")));
        assert!(!is_dangerous_file_extension(Path::new("assignment.txt")));
        assert!(!is_dangerous_file_extension(Path::new("diagram.png")));
        assert!(!is_dangerous_file_extension(Path::new("photo.jpg")));
        assert!(!is_dangerous_file_extension(Path::new("dataset.csv")));

        // AUDIT-08: Strict allowlist blocks additional dangerous handlers & extensionless files
        assert!(is_dangerous_file_extension(Path::new("shortcut.url")));
        assert!(is_dangerous_file_extension(Path::new("help.chm")));
        assert!(is_dangerous_file_extension(Path::new("legacy.doc")));
        assert!(is_dangerous_file_extension(Path::new("launcher.desktop")));
        assert!(is_dangerous_file_extension(Path::new("script.command")));
        assert!(is_dangerous_file_extension(Path::new("extensionless")));
        assert!(is_dangerous_file_extension(Path::new("archive.zip")));
    }

    #[test]
    fn test_audit_02_safe_file_name_strips_trailing_dots_and_bidi() {
        assert_eq!(safe_file_name("payload.exe.", "fallback.bin"), "payload.exe");
        assert_eq!(safe_file_name("payload.exe.   ", "fallback.bin"), "payload.exe");
        assert_eq!(safe_file_name("doc\u{202E}fdp.exe", "fallback.bin"), "docfdp.exe");
        assert_eq!(safe_file_name("CON .txt", "fallback.bin"), "fallback.bin");
    }

    #[test]
    fn test_executable_masquerading_detection() {
        // Windows MZ executable header disguised as pdf/png/txt
        let mz_header = b"MZ\x90\x00\x03\x00\x00\x00\x04\x00";
        assert!(is_executable_masquerading_as_doc(Path::new("syllabus.pdf"), mz_header));
        assert!(is_executable_masquerading_as_doc(Path::new("chart.png"), mz_header));
        assert!(is_executable_masquerading_as_doc(Path::new("notes.txt"), mz_header));

        // Linux ELF binary disguised as pdf
        let elf_header = b"\x7fELF\x02\x01\x01\x00";
        assert!(is_executable_masquerading_as_doc(Path::new("homework.pdf"), elf_header));

        // AUDIT-08: Legacy OLE2 macro document renamed to .docx must be rejected
        let ole2_header = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1rest";
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), ole2_header));

        // AUDIT-08: Shebang script disguised as .pdf must be rejected
        assert!(is_executable_masquerading_as_doc(Path::new("notes.pdf"), b"#!/bin/sh\nrm -rf /"));

        // AUDIT-52: Truncated/corrupt ZIP claiming to be .docx must fail closed
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), b"PK\x03\x04dummy"));

        // Legitimate macro-free OOXML .docx (valid ZIP containing word/document.xml)
        let build_zip = |entries: &[(&str, &[u8])]| -> Vec<u8> {
            use std::io::Write;
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut z = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default();
                for (name, content) in entries {
                    z.start_file(*name, opts).unwrap();
                    z.write_all(content).unwrap();
                }
                z.finish().unwrap();
            }
            cursor.into_inner()
        };

        let valid_docx = build_zip(&[("word/document.xml", b"<w:document/>")]);
        assert!(!is_executable_masquerading_as_doc(Path::new("report.docx"), &valid_docx));

        let valid_xlsx = build_zip(&[
            ("xl/workbook.xml", b"<workbook/>"),
            ("xl/worksheets/sheet1.xml", b"<worksheet/>"),
        ]);
        assert!(!is_executable_masquerading_as_doc(Path::new("sheet.xlsx"), &valid_xlsx));

        // AUDIT-52: OOXML .docx containing embedded VBA macros (word/vbaProject.bin) must be rejected
        let macro_docx = build_zip(&[("word/vbaProject.bin", b"macro-payload")]);
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &macro_docx));

        // 4097-entry .docx with word/vbaProject.bin at index 4096 must fail closed
        let padded_4097_docx = {
            use std::io::Write;
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut z = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored);
                for i in 0..4096 {
                    z.start_file(format!("pad/{i:04}.txt"), opts).unwrap();
                }
                z.start_file("word/vbaProject.bin", opts).unwrap();
                z.write_all(b"macro-payload").unwrap();
                z.finish().unwrap();
            }
            cursor.into_inner()
        };
        assert!(is_executable_masquerading_as_doc(Path::new("notes.docx"), &padded_4097_docx));

        // 4096-entry clean .docx at the inspection boundary must still be allowed
        let clean_4096_docx = {
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut z = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored);
                for i in 0..4096 {
                    z.start_file(format!("pad/{i:04}.txt"), opts).unwrap();
                }
                z.finish().unwrap();
            }
            cursor.into_inner()
        };
        assert!(!is_executable_masquerading_as_doc(Path::new("notes.docx"), &clean_4096_docx));

        // Excel 4.0 XLM macro sheet must be rejected
        let xlm_xlsx = build_zip(&[
            ("xl/workbook.xml", b"<workbook/>"),
            ("xl/macrosheets/sheet1.xml", b"<xm:macrosheet/>"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("sheet.xlsx"), &xlm_xlsx));

        // Mixed-case & Windows backslash path normalization for XLM macro sheet
        let backslash_xlm_xlsx = build_zip(&[
            ("xl/workbook.xml", b"<workbook/>"),
            (r"XL\MacroSheets\Sheet1.XML", b"<xm:macrosheet/>"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("sheet.xlsx"), &backslash_xlm_xlsx));

        // Excel dialog sheet must be rejected
        let dialog_xlsx = build_zip(&[
            ("xl/workbook.xml", b"<workbook/>"),
            ("xl/dialogsheets/sheet1.xml", b"<dialogsheet/>"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("sheet.xlsx"), &dialog_xlsx));

        // ActiveX control in OOXML must be rejected
        let activex_docx = build_zip(&[
            ("word/document.xml", b"<w:document/>"),
            ("word/activex/activeX1.xml", b"<ax:ocx/>"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &activex_docx));

        // Embedded OLE object in OOXML must be rejected
        let ole_docx = build_zip(&[
            ("word/document.xml", b"<w:document/>"),
            ("word/embeddings/oleObject1.bin", b"ole-payload"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &ole_docx));

        // VBA data artifact in OOXML must be rejected
        let vbadata_docx = build_zip(&[
            ("word/document.xml", b"<w:document/>"),
            ("word/vbaData.xml", b"<wne:vbaSuppData/>"),
        ]);
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &vbadata_docx));

        // Non-UTF-8 entry name (with UTF-8 flag bit 11 set) must fail closed (entry.name() returns Err)
        let mut non_utf8_docx = build_zip(&[("word/caf\u{00e9}.xml", b"<w:document/>")]);
        let needle = "word/caf\u{00e9}.xml".as_bytes();
        let replacement = b"word/caf\xff\xfe.xml";
        assert_eq!(needle.len(), replacement.len());
        let mut pos = 0;
        let mut replaced = 0;
        while let Some(idx) = non_utf8_docx[pos..].windows(needle.len()).position(|w| w == needle) {
            let start = pos + idx;
            non_utf8_docx[start..start + needle.len()].copy_from_slice(replacement);
            pos = start + needle.len();
            replaced += 1;
        }
        assert!(replaced >= 2, "expected filename in both local header and central directory");
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &non_utf8_docx));

        // Encrypted/unreadable entry must fail closed (archive.by_index() returns Err)
        let mut encrypted_docx = build_zip(&[("word/document.xml", b"<w:document/>")]);
        // Central directory header starts with PK\x01\x02; general purpose bit flag is at +8..+10.
        // Setting bit 0 marks the entry as encrypted, causing archive.by_index(0) to return Err.
        let cd_pos = encrypted_docx
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header present");
        encrypted_docx[cd_pos + 8] |= 0x01;
        assert!(is_executable_masquerading_as_doc(Path::new("report.docx"), &encrypted_docx));

        // Legitimate PDF (starts with %PDF-)
        let real_pdf = b"%PDF-1.7\n%\xb5\xed\xae\xfb\n";
        assert!(!is_executable_masquerading_as_doc(Path::new("homework.pdf"), real_pdf));

        // Legitimate PNG (starts with \x89PNG)
        let real_png = b"\x89PNG\r\n\x1a\n";
        assert!(!is_executable_masquerading_as_doc(Path::new("diagram.png"), real_png));

        // Legitimate plain text
        let real_text = b"Hello world! This is my lecture notes.";
        assert!(!is_executable_masquerading_as_doc(Path::new("notes.txt"), real_text));
    }

    #[test]
    fn test_zip_bomb_guards() {
        // Normal entry succeeds
        assert_eq!(validate_zip_entry_bounds(10, 1024 * 1024, 512 * 1024, 0).unwrap(), 1024 * 1024);

        // Excessive entry count rejected
        assert!(validate_zip_entry_bounds(MAX_ZIP_ENTRIES + 1, 100, 50, 0).is_err());

        // Single entry > 500 MB rejected
        assert!(validate_zip_entry_bounds(1, MAX_ZIP_ENTRY_SIZE + 1, 1024, 0).is_err());

        // Suspicious > 100:1 compression ratio on > 10 MB entry rejected
        assert!(validate_zip_entry_bounds(1, 200 * 1024 * 1024, 1024, 0).is_err());

        // Total uncompressed overflow / > 5 GB rejected
        assert!(validate_zip_entry_bounds(2, 100 * 1024 * 1024, 50 * 1024 * 1024, MAX_TOTAL_UNCOMPRESSED).is_err());
    }

    #[test]
    fn track5_bounded_ratio_reader_aborts_zip_bomb_during_streaming() {
        use std::io::Read;

        // Simulate a 4 MB all-zero stream with only 4 KB compressed size (~1000:1 ratio)
        let payload = vec![0u8; 4 * 1024 * 1024];
        let mut reader = BoundedRatioReader::new(
            std::io::Cursor::new(payload),
            MAX_ZIP_ENTRY_SIZE,
            4096, // compressed_size = 4 KB
            MAX_ZIP_RATIO,
            ZIP_RATIO_CHECK_THRESHOLD,
        );
        let mut out = Vec::new();
        let err = reader.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("zip bomb protection"),
            "unexpected error: {err}"
        );
        // Must have aborted shortly after crossing the 1 MB ratio threshold, NOT after reading 4 MB
        assert!(
            out.len() < 2 * 1024 * 1024,
            "reader buffered too much data before aborting: {} bytes",
            out.len()
        );

        // Normal ratio (2 MB decompressed from 1 MB compressed = 2:1) succeeds
        let ok_payload = vec![0x42u8; 2 * 1024 * 1024];
        let mut ok_reader = BoundedRatioReader::new(
            std::io::Cursor::new(ok_payload),
            MAX_ZIP_ENTRY_SIZE,
            1024 * 1024,
            MAX_ZIP_RATIO,
            ZIP_RATIO_CHECK_THRESHOLD,
        );
        let mut ok_out = Vec::new();
        ok_reader.read_to_end(&mut ok_out).unwrap();
        assert_eq!(ok_out.len(), 2 * 1024 * 1024);
    }

    #[tokio::test]
    async fn track5_import_zip_rejects_symlinks_and_streaming_zip_bomb() {
        use std::io::Write;
        let (state, _dir) = AppState::new_for_test().await;

        // Build a ZIP containing:
        // 1. A POSIX symlink entry (unix_mode 0o120777)
        // 2. A high-ratio deflated bomb entry (2 MB of zeros -> ~2 KB compressed, ratio > 100:1)
        // 3. A benign text file
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let symlink_opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            z.add_symlink("evil_symlink.txt", "/etc/passwd", symlink_opts)
                .unwrap();

            let benign_opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            z.start_file("notes/safe.txt", benign_opts).unwrap();
            z.write_all(b"safe lecture notes").unwrap();

            let bomb_opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            z.start_file("bomb.bin", bomb_opts).unwrap();
            z.write_all(&vec![0u8; 2 * 1024 * 1024]).unwrap();

            z.finish().unwrap();
        }

        let archive = zip::ZipArchive::new(std::io::Cursor::new(buf.into_inner())).unwrap();
        let summary = import_zip_archive_internal(archive, "test.zip", None, &state, None)
            .await
            .unwrap();

        // Only notes/safe.txt should be imported; symlink skipped and bomb aborted
        assert_eq!(summary.files_imported, 1);
        assert!(
            summary.errors.iter().any(|e| e.contains("symlink")),
            "expected symlink rejection in errors: {:?}",
            summary.errors
        );
        assert!(
            summary.errors.iter().any(|e| e.contains("zip bomb protection")),
            "expected zip bomb rejection in errors: {:?}",
            summary.errors
        );
    }

    fn make_test_state(data_dir: &Path) -> AppState {
        let db = std::sync::Arc::new(
            crate::storage::db::Database::open(&data_dir.join("p2pstud.db")).unwrap(),
        );
        AppState::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            db,
            std::sync::Arc::new(crate::p2p::bandwidth::BandwidthTracker::new()),
            data_dir.to_path_buf(),
            std::sync::Arc::new(crate::storage::path_utils::DiskSizeCache::new()),
        )
    }

    #[tokio::test]
    async fn test_load_blob_bytes_disk_fallback_verifies_hash_and_marks_local() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_test_state(dir.path());

        let payload = b"verified disk fallback payload".to_vec();
        let expected_hash = iroh_blobs::Hash::new(&payload);
        let hash_hex = expected_hash.to_hex().to_string();

        // Insert a remote catalog entry (written_at = 0)
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at)
                 VALUES (?1, ?2, 100, 0, 'notes.txt', 'remote_owner', 0)",
                rusqlite::params![&hash_hex, payload.len() as i64],
            )
            .unwrap();
        }

        // Configure a custom_blob_dir to also verify resolve_blob_dir integration
        let custom_blob_dir = dir.path().join("custom_blobs");
        let data_subdir = custom_blob_dir.join("data");
        std::fs::create_dir_all(&data_subdir).unwrap();
        state
            .db
            .set_setting("custom_blob_dir", &custom_blob_dir.to_string_lossy())
            .unwrap();

        let disk_file = data_subdir.join(format!("{hash_hex}.data"));
        std::fs::write(&disk_file, &payload).unwrap();

        let loaded = load_blob_bytes(&state, expected_hash).await;
        assert_eq!(loaded, Some(payload));

        let record = get_blob(&state.db, &hash_hex).unwrap().unwrap();
        assert!(
            record.written_at.unwrap_or(0) > 0,
            "verified disk fallback must mark the blob as local in SQLite"
        );
    }

    #[tokio::test]
    async fn test_load_blob_bytes_disk_fallback_purges_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_test_state(dir.path());

        let expected_hash = iroh_blobs::Hash::new(b"original content");
        let hash_hex = expected_hash.to_hex().to_string();

        // Insert a remote catalog entry (written_at = 0)
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at)
                 VALUES (?1, 16, 100, 0, 'corrupt.txt', 'remote_owner', 0)",
                rusqlite::params![&hash_hex],
            )
            .unwrap();
        }

        let blob_data_dir = state.db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).unwrap();
        let corrupt_file = blob_data_dir.join(format!("{hash_hex}.data"));
        std::fs::write(&corrupt_file, b"tampered content").unwrap();
        assert!(corrupt_file.exists());

        let loaded = load_blob_bytes(&state, expected_hash).await;
        assert_eq!(loaded, None);
        assert!(
            !corrupt_file.exists(),
            "corrupted disk fallback blob failing BLAKE3 check must be purged"
        );

        let record = get_blob(&state.db, &hash_hex).unwrap().unwrap();
        assert_eq!(
            record.written_at.unwrap_or(0),
            0,
            "corrupted disk blob must not be marked local"
        );
    }

    /// Helper to seed a blob into the test AppState's FsStore and catalog DB.
    async fn seed_test_blob(state: &AppState, name: Option<&str>, content: &[u8]) -> String {
        let store = state.store.read().await.as_ref().unwrap().clone();
        let tag = store
            .blobs()
            .add_bytes(bytes::Bytes::copy_from_slice(content))
            .await
            .expect("failed to seed blob into FsStore");
        let hash = tag.hash.to_hex().to_string();
        if name.is_some() {
            crate::storage::blob_tracker::upsert_blob(
                &state.db,
                &hash,
                name,
                content.len() as u64,
                false,
                None,
            )
            .expect("failed to upsert test blob record");
        }
        hash
    }

    /// Build a minimal JPEG containing an APP1 EXIF segment for metadata-stripping assertions.
    fn minimal_jpeg_with_exif() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8]); // SOI
        // APP1 EXIF segment: marker (2) + length (2) + payload
        let exif_payload = b"Exif\0\0CAMERA_GPS_SECRET";
        let seg_len = (exif_payload.len() + 2) as u16;
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(exif_payload);
        // Minimal SOS + image data + EOI
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        out.extend_from_slice(&[0x00, 0xFF, 0xD9]);
        out
    }

    #[tokio::test]
    async fn cdc9eec_read_file_bytes_and_fetch_blob_from_peers_cache_and_offline_handling() {
        let (state, _dir) = AppState::new_for_test().await;

        // 1. Local FsStore cache hit works 100% offline.
        let payload = b"Lecture 4 - Distributed Hash Tables";
        let hash = seed_test_blob(&state, Some("courses/dht.txt"), payload).await;
        let read = read_file_bytes_impl(&state, hash.clone())
            .await
            .unwrap();
        assert_eq!(read, payload);

        // 2. Quarantined and locally blocked blobs are rejected.
        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1 WHERE hash = ?1",
                rusqlite::params![&hash],
            )
            .unwrap();
        }
        let q_err = read_file_bytes_impl(&state, hash.clone())
            .await
            .unwrap_err();
        assert!(q_err.contains("quarantined"), "unexpected error: {q_err}");

        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 0 WHERE hash = ?1",
                rusqlite::params![&hash],
            )
            .unwrap();
        }
        crate::storage::blob_tracker::block_blob(&state.db, &hash, Some("test block")).unwrap();
        let b_err = read_file_bytes_impl(&state, hash.clone())
            .await
            .unwrap_err();
        assert!(b_err.contains("blocked"), "unexpected error: {b_err}");

        // 3. Disk fallback verifies BLAKE3 integrity and purges corrupted disk files.
        let disk_payload = b"valid disk fallback content";
        let disk_hash = iroh_blobs::Hash::new(disk_payload).to_hex().to_string();
        let disk_data_dir = state.data_dir.join("blobs").join("data");
        std::fs::create_dir_all(&disk_data_dir).unwrap();
        let disk_file = disk_data_dir.join(format!("{disk_hash}.data"));
        std::fs::write(&disk_file, disk_payload).unwrap();
        let fallback_read = read_file_bytes_impl(&state, disk_hash).await.unwrap();
        assert_eq!(fallback_read, disk_payload);

        let expected_missing = iroh_blobs::Hash::new(b"expected uncached payload");
        let missing_hex = expected_missing.to_hex().to_string();
        let tampered_file = disk_data_dir.join(format!("{missing_hex}.data"));
        std::fs::write(&tampered_file, b"tampered bytes").unwrap();

        // Missing/corrupted blob with disconnected engine returns clean offline error and purges tampered file.
        let offline_err = read_file_bytes_impl(&state, missing_hex.clone())
            .await
            .unwrap_err();
        assert!(
            offline_err.contains("disconnected"),
            "unexpected offline error: {offline_err}"
        );
        assert!(
            !tampered_file.exists(),
            "corrupted disk fallback file must be purged"
        );

        // 4. fetch_blob_from_peers returns clean disconnected error when engine is offline.
        let peer_err = fetch_blob_from_peers(
            &state,
            &missing_hex,
            expected_missing,
            MAX_IN_MEMORY_READ_BYTES,
        )
        .await
        .unwrap_err();
        assert!(
            peer_err.contains("disconnected"),
            "unexpected fetch_blob_from_peers error: {peer_err}"
        );

        // 5. Empty 0-byte blob returns Ok(vec![]) cleanly.
        let empty_hash = seed_test_blob(&state, Some("empty.txt"), b"").await;
        let empty_bytes = read_file_bytes_impl(&state, empty_hash)
            .await
            .unwrap();
        assert!(empty_bytes.is_empty());
    }

    #[tokio::test]
    async fn cdc9eec_export_file_and_download_to_downloads_security_and_metadata_stripping() {
        let (state, dir) = AppState::new_for_test().await;
        let downloads_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let jpeg_bytes = minimal_jpeg_with_exif();
        assert!(jpeg_bytes.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"));
        let jpeg_hash = seed_test_blob(&state, Some("slides/photo.jpg"), &jpeg_bytes).await;

        // 1. Absolute export destination requires prior native-dialog write allowlist approval.
        let abs_dest = dir.path().join("exported.jpg");
        let abs_dest_str = abs_dest.to_string_lossy().to_string();
        let unapproved = export_file_impl(&state, jpeg_hash.clone(), abs_dest_str.clone(), None)
            .await
            .unwrap_err();
        assert!(
            unapproved.contains("native save dialog"),
            "unexpected error: {unapproved}"
        );
        assert!(!abs_dest.exists());

        // Approve once -> succeeds and strips EXIF metadata.
        state.approve_path_for(crate::ApprovalPurpose::WriteFileExport, &abs_dest_str);
        export_file_impl(&state, jpeg_hash.clone(), abs_dest_str.clone(), None)
            .await
            .unwrap();
        let exported = std::fs::read(&abs_dest).unwrap();
        assert!(
            !exported.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"),
            "EXIF metadata must be stripped on export"
        );

        // Single-use allowlist entry must be consumed; second export to same path fails.
        let replay = export_file_impl(&state, jpeg_hash.clone(), abs_dest_str, None)
            .await
            .unwrap_err();
        assert!(replay.contains("native save dialog"));

        // 2. Relative path resolves under downloads_dir and rejects traversal.
        export_file_impl(
            &state,
            jpeg_hash.clone(),
            "sub/clean.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap();
        assert!(downloads_dir.join("sub/clean.jpg").exists());

        let traversal = export_file_impl(
            &state,
            jpeg_hash.clone(),
            "../escape.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err();
        assert!(traversal.contains("Invalid relative destination path"));

        // 3. Masquerading executable (MZ header claiming .pdf) is blocked on export and download.
        let fake_pdf_hash = seed_test_blob(&state, Some("fake.pdf"), b"MZ\x90\x00evil").await;
        let fake_dest = dir.path().join("fake.pdf");
        let fake_dest_str = fake_dest.to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteFileExport, &fake_dest_str);
        let masq_export = export_file_impl(&state, fake_pdf_hash.clone(), fake_dest_str, None)
            .await
            .unwrap_err();
        assert!(masq_export.contains("masquerading"));
        assert!(!fake_dest.exists());

        let masq_dl = download_file_to_downloads_impl(
            &state,
            fake_pdf_hash,
            Some("fake.pdf".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap_err();
        assert!(masq_dl.contains("masquerading"));

        // 4. download_file_to_downloads strips metadata and avoids filename collisions.
        let dl1 = download_file_to_downloads_impl(
            &state,
            jpeg_hash.clone(),
            Some("photo.jpg".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap();
        let dl2 = download_file_to_downloads_impl(
            &state,
            jpeg_hash.clone(),
            Some("photo.jpg".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap();
        assert_ne!(dl1, dl2);
        let dl_bytes = std::fs::read(&dl1).unwrap();
        assert!(!dl_bytes.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"));

        // 5. Quarantined and blocked blobs are rejected by both export_file and download_file_to_downloads.
        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1 WHERE hash = ?1",
                rusqlite::params![&jpeg_hash],
            )
            .unwrap();
        }
        assert!(export_file_impl(
            &state,
            jpeg_hash.clone(),
            "q.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err()
        .contains("quarantined"));
        assert!(download_file_to_downloads_impl(
            &state,
            jpeg_hash.clone(),
            Some("q.jpg".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap_err()
        .contains("quarantined"));

        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 0 WHERE hash = ?1",
                rusqlite::params![&jpeg_hash],
            )
            .unwrap();
        }
        crate::storage::blob_tracker::block_blob(&state.db, &jpeg_hash, Some("blocked")).unwrap();
        assert!(export_file_impl(
            &state,
            jpeg_hash.clone(),
            "b.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err()
        .contains("blocklist"));
        assert!(download_file_to_downloads_impl(
            &state,
            jpeg_hash,
            Some("b.jpg".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap_err()
        .contains("blocklist"));
    }

    #[tokio::test]
    async fn cdc9eec_open_file_with_default_app_enforces_catalog_name_prefix_commas_and_safety() {
        let (state, dir) = AppState::new_for_test().await;
        let cache_dir = dir.path().join("cache");

        // 1. Missing catalog DB metadata is rejected even if IPC supplies a safe file_name.
        let uncataloged_hash = seed_test_blob(&state, None, b"%PDF-1.7\nbody").await;
        let no_meta = open_file_with_default_app_impl(
            &state,
            uncataloged_hash,
            Some("spoofed.pdf".to_string()),
            &cache_dir,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            no_meta.contains("catalog database"),
            "unexpected error: {no_meta}"
        );

        // 2. Valid PDF with commas in catalog filename is materialized under preview/<hash_prefix>/
        // with commas replaced by underscores, without spawning an OS process.
        let pdf_bytes = b"%PDF-1.7\nlecture notes";
        let pdf_hash = seed_test_blob(&state, Some("math/week1, part2, final.pdf"), pdf_bytes).await;
        let target_str = open_file_with_default_app_impl(
            &state,
            pdf_hash.clone(),
            Some("ignored.exe".to_string()),
            &cache_dir,
            false,
        )
        .await
        .unwrap();
        let target_path = Path::new(&target_str);
        assert!(target_path.exists());
        assert_eq!(std::fs::read(target_path).unwrap(), pdf_bytes);

        let expected_prefix = &pdf_hash[..12];
        assert!(
            target_str.contains(&format!("preview{}{}", std::path::MAIN_SEPARATOR, expected_prefix)),
            "preview path must be namespaced by hash prefix: {target_str}"
        );
        let file_name = target_path.file_name().unwrap().to_string_lossy();
        assert!(
            !file_name.contains(','),
            "commas must be replaced for explorer.exe safety: {file_name}"
        );
        assert_eq!(file_name, "week1_ part2_ final.pdf");

        // 3. Unsafe extensions (e.g. .exe, .html) are blocked.
        let exe_hash = seed_test_blob(&state, Some("tools/runner.exe"), b"MZ\x90\x00").await;
        let ext_err = open_file_with_default_app_impl(
            &state,
            exe_hash,
            Some("spoof.pdf".to_string()),
            &cache_dir,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            ext_err.contains("file type"),
            "unexpected extension error: {ext_err}"
        );

        // 4. Executable masquerading as a .pdf is blocked.
        let masq_hash = seed_test_blob(&state, Some("docs/syllabus.pdf"), b"MZ\x90\x00payload").await;
        let masq_err = open_file_with_default_app_impl(&state, masq_hash, None, &cache_dir, false)
            .await
            .unwrap_err();
        assert!(
            masq_err.contains("masquerading"),
            "unexpected masquerading error: {masq_err}"
        );

        // 5. Quarantined and blocked files are rejected.
        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1 WHERE hash = ?1",
                rusqlite::params![&pdf_hash],
            )
            .unwrap();
        }
        assert!(
            open_file_with_default_app_impl(&state, pdf_hash.clone(), None, &cache_dir, false)
                .await
                .unwrap_err()
                .contains("quarantined")
        );
        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 0 WHERE hash = ?1",
                rusqlite::params![&pdf_hash],
            )
            .unwrap();
        }
        crate::storage::blob_tracker::block_blob(&state.db, &pdf_hash, Some("blocked")).unwrap();
        assert!(
            open_file_with_default_app_impl(&state, pdf_hash, None, &cache_dir, false)
                .await
                .unwrap_err()
                .contains("blocklist")
        );
    }

    #[test]
    fn test_compute_upload_speed_bps() {
        assert_eq!(compute_upload_speed_bps(10_000, 0.0), 0);
        assert_eq!(compute_upload_speed_bps(10_000, 0.019), 0);
        assert_eq!(compute_upload_speed_bps(10_000, 0.02), 0);
        assert_eq!(compute_upload_speed_bps(10_000, 0.5), 20_000);
        assert_eq!(compute_upload_speed_bps(0, 1.0), 0);
        assert_eq!(compute_upload_speed_bps(1_048_576, 2.0), 524_288);
    }

    #[test]
    fn test_build_single_file_progress_payload_states() {
        let importing = build_single_file_progress_payload(
            "upload-1".into(), "notes/lecture1.pdf", 4096, SingleFileProgressState::Importing,
        );
        assert_eq!((importing.import_id.as_str(), importing.archive_name.as_str(), importing.current_file.as_str()), ("upload-1", "notes/lecture1.pdf", "notes/lecture1.pdf"));
        assert_eq!((importing.current_entry, importing.total_entries, importing.bytes_processed, importing.total_bytes, importing.bytes_per_sec), (0, 1, 0, 4096, 0));
        assert_eq!((importing.status.as_str(), importing.error.as_deref()), ("importing", None));

        let err = build_single_file_progress_payload(
            "upload-2".into(), "photo.png", 2048, SingleFileProgressState::Error("blob import failed: disk full".into()),
        );
        assert_eq!((err.current_entry, err.total_entries, err.bytes_processed, err.total_bytes, err.bytes_per_sec), (0, 1, 0, 2048, 0));
        assert_eq!((err.status.as_str(), err.error.as_deref()), ("error", Some("blob import failed: disk full")));

        let completed = build_single_file_progress_payload(
            "upload-3".into(), "slides/week2.pdf", 8192, SingleFileProgressState::Completed { bytes_per_sec: 16384 },
        );
        assert_eq!((completed.current_entry, completed.total_entries, completed.bytes_processed, completed.total_bytes, completed.bytes_per_sec), (1, 1, 8192, 8192, 16384));
        assert_eq!((completed.status.as_str(), completed.error.as_deref()), ("completed", None));
    }

    #[tokio::test]
    async fn test_publish_catalog_blob_persists_records_and_propagates_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Database::open(&dir.path().join("catalog.db")).expect("open db");
        let (hash_a, hash_b, owner, custom_ts) = ("a".repeat(64), "b".repeat(64), "node-owner-123", 1_700_000_123i64);

        let record = publish_catalog_blob(&db, &None, &hash_a, "docs/readme.md", 512, owner, custom_ts)
            .await
            .expect("publish should succeed");
        assert_eq!((record.hash.as_str(), record.name.as_deref(), record.size_bytes, record.last_accessed_at), (hash_a.as_str(), Some("docs/readme.md"), 512, custom_ts));
        assert_eq!((record.is_pinned, record.owner_node_id.as_deref(), record.seed_count, record.is_cached), (false, Some(owner), 1, true));

        let stored = get_blob(&db, &hash_a).expect("get_blob").expect("blob should exist");
        assert_eq!((stored.name.as_deref(), stored.size_bytes, stored.owner_node_id.as_deref()), (Some("docs/readme.md"), 512, Some(owner)));
        assert_eq!(get_seed_count(&db, &hash_a, Some(owner), true).expect("seed count"), 1);

        // Path collision with a different hash must propagate the upsert_blob error
        assert!(publish_catalog_blob(&db, &None, &hash_b, "docs/readme.md", 1024, owner, custom_ts + 10).await.is_err());
        assert!(get_blob(&db, &hash_b).expect("get_blob").is_none());
    }

    #[test]
    fn test_read_file_access_security_guards() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::db::Database::open(&dir.path().join("test.db")).unwrap();

        let clean_hash = "a".repeat(64);
        assert!(check_read_file_access(&db, &clean_hash).is_ok());

        // Quarantined blob must return the exact consensus quarantine error
        let quarantined_hash = "b".repeat(64);
        upsert_blob(&db, &quarantined_hash, Some("suspect.pdf"), 1024, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1 WHERE hash = ?1",
                rusqlite::params![&quarantined_hash],
            )
            .unwrap();
        }
        let err = check_read_file_access(&db, &quarantined_hash).unwrap_err();
        assert_eq!(
            err,
            "File is quarantined by community security consensus. Reading bytes is restricted."
        );

        // Locally blocked blob must return the exact local security policy error
        let blocked_hash = "c".repeat(64);
        crate::storage::blob_tracker::block_blob(&db, &blocked_hash, Some("local block")).unwrap();
        let err = check_read_file_access(&db, &blocked_hash).unwrap_err();
        assert_eq!(err, "File is blocked by local security policy.");
    }

    #[tokio::test]
    async fn test_download_blob_single_read_calls_get_bytes_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let read_calls = Arc::new(AtomicUsize::new(0));
        let payload = bytes::Bytes::from(vec![42u8; 1024 * 1024]);

        // First candidate fails download, second succeeds -> get_bytes must be called exactly once
        let candidates = vec!["peer-offline".to_string(), "peer-online".to_string()];
        let read_calls_clone = Arc::clone(&read_calls);
        let payload_clone = payload.clone();

        let result = download_blob_single_read(
            &candidates,
            |peer| {
                let ok = peer == "peer-online";
                async move { ok }
            },
            || {
                let calls = Arc::clone(&read_calls_clone);
                let data = payload_clone.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some(data)
                }
            },
        )
        .await;

        let (bytes, seeder) = result.expect("expected download to succeed on second peer");
        assert_eq!(seeder, "peer-online");
        assert_eq!(bytes.len(), 1024 * 1024);
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            1,
            "get_bytes must be called exactly once after downloader.download succeeds"
        );
    }

    #[test]
    fn test_binary_ipc_response_raw_payload_exact_size() {
        use tauri::ipc::IpcResponse;

        for &size in &[0usize, 1024 * 1024, 16 * 1024 * 1024] {
            let input = vec![0xABu8; size];
            let resp = tauri::ipc::Response::new(input);
            match resp.body().expect("response body should succeed") {
                tauri::ipc::InvokeResponseBody::Raw(raw) => {
                    assert_eq!(raw.len(), size);
                }
                tauri::ipc::InvokeResponseBody::Json(_) => {
                    panic!("expected raw binary IPC response, got JSON");
                }
            }
        }
    }

    #[test]
    fn test_read_magic_header_detects_webp_and_handles_short_and_malformed_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Valid WebP with EXIF and XMP metadata chunks
        let mut body = Vec::new();
        body.extend_from_slice(b"WEBP");
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&[0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        body.extend_from_slice(b"EXIF");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(b"GPS_TEST_MARKER!");
        body.extend_from_slice(b"XMP ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(b"XMP_TEST_MARKER!");
        body.extend_from_slice(b"VP8 ");
        body.extend_from_slice(&4u32.to_le_bytes());
        body.extend_from_slice(b"PIXL");

        let mut webp_bytes = Vec::new();
        webp_bytes.extend_from_slice(b"RIFF");
        webp_bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        webp_bytes.extend_from_slice(&body);

        let webp_path = dir.path().join("photo.bin");
        std::fs::write(&webp_path, &webp_bytes).expect("write webp");

        let (header_buf, header_len) =
            read_magic_header_from_path(&webp_path).expect("read webp header");
        assert_eq!(header_len, crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN);
        assert!(
            crate::storage::metadata_stripper::is_strippable_image_magic(&header_buf[..header_len]),
            "WebP magic must be detected before blob ingestion"
        );
        let stripped = crate::storage::metadata_stripper::strip_metadata_strict(&webp_bytes)
            .expect("strip valid webp");
        assert!(!stripped.windows(16).any(|w| w == b"GPS_TEST_MARKER!"));
        assert!(!stripped.windows(16).any(|w| w == b"XMP_TEST_MARKER!"));
        assert!(stripped.windows(4).any(|w| w == b"PIXL"));

        // 2. Short files (< 12 bytes) terminate cleanly at EOF without UnexpectedEof
        let empty_path = dir.path().join("empty.txt");
        std::fs::write(&empty_path, b"").expect("write empty");
        let (empty_buf, empty_len) = read_magic_header_from_path(&empty_path).expect("read empty");
        assert_eq!(empty_len, 0);
        assert!(!crate::storage::metadata_stripper::is_strippable_image_magic(&empty_buf[..empty_len]));

        let short_path = dir.path().join("tiny.txt");
        std::fs::write(&short_path, b"hi").expect("write short");
        let (short_buf, short_len) = read_magic_header_from_path(&short_path).expect("read short");
        assert_eq!(short_len, 2);
        assert_eq!(&short_buf[..short_len], b"hi");
        assert!(!crate::storage::metadata_stripper::is_strippable_image_magic(&short_buf[..short_len]));

        // 3. Malformed WebP with valid 12-byte magic is detected and fails closed in strip_metadata_strict
        let malformed_webp = b"RIFF\xFF\x00\x00\x00WEBPbad";
        let malformed_path = dir.path().join("malformed.webp");
        std::fs::write(&malformed_path, malformed_webp).expect("write malformed webp");
        let (mal_buf, mal_len) =
            read_magic_header_from_path(&malformed_path).expect("read malformed webp header");
        assert_eq!(mal_len, crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN);
        assert!(crate::storage::metadata_stripper::is_strippable_image_magic(&mal_buf[..mal_len]));
        assert!(crate::storage::metadata_stripper::strip_metadata_strict(malformed_webp).is_err());

        // 4. Nonexistent path fails closed with UploadIngestError::Direct
        let missing_path = dir.path().join("does_not_exist.webp");
        assert!(matches!(
            read_magic_header_from_path(&missing_path),
            Err(UploadIngestError::Direct(_))
        ));
    }

    #[test]
    fn test_read_magic_header_from_reader_retries_partial_and_interrupted_and_fails_on_io_err() {
        struct ChunkedInterruptedReader {
            data: Vec<u8>,
            pos: usize,
            interrupt_next: bool,
        }

        impl std::io::Read for ChunkedInterruptedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.interrupt_next {
                    self.interrupt_next = false;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let take = (self.data.len() - self.pos).min(3).min(buf.len());
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                self.interrupt_next = true;
                Ok(take)
            }
        }

        let mut reader = ChunkedInterruptedReader {
            data: b"RIFF\x10\x00\x00\x00WEBPextra".to_vec(),
            pos: 0,
            interrupt_next: true,
        };
        let (buf, len) = read_magic_header_from_reader(&mut reader).expect("chunked webp header");
        assert_eq!(len, crate::storage::metadata_stripper::IMAGE_MAGIC_HEADER_LEN);
        assert!(crate::storage::metadata_stripper::is_strippable_image_magic(&buf[..len]));

        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated I/O failure",
                ))
            }
        }

        let err = read_magic_header_from_reader(&mut FailingReader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn uppercase_hash_ipc_requests_respect_lowercase_quarantine_and_blocklist() {
        let (state, dir) = AppState::new_for_test().await;
        // Private workspace enforces community quarantine quorum (open swarm downgrades to badges only).
        state.db.switch_network("private-uppercase-quarantine-test").unwrap();
        let downloads = dir.path().join("downloads");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&cache).unwrap();

        // 1. Quarantined lowercase blob must reject uppercase read, export, download, and open
        let quar_lower = seed_test_blob(&state, Some("Course/quarantined.txt"), b"quarantined bytes").await;
        let quar_upper = quar_lower.to_ascii_uppercase();
        for _ in 0..5 {
            let reporter = iroh::SecretKey::generate().public().to_string();
            crate::storage::blob_tracker::report_dangerous(
                &state.db,
                &quar_lower,
                &reporter,
                Some("malware"),
            )
            .unwrap();
        }
        assert!(crate::storage::blob_tracker::is_quarantined(&state.db, &quar_lower).unwrap());

        assert!(
            read_file_bytes_impl(&state, quar_upper.clone())
                .await
                .unwrap_err()
                .contains("quarantined")
        );
        assert!(
            export_file_impl(&state, quar_upper.clone(), "out.txt".to_string(), Some(&downloads))
                .await
                .unwrap_err()
                .contains("quarantined")
        );
        assert!(
            download_file_to_downloads_impl(&state, quar_upper.clone(), Some("out.txt".to_string()), &downloads)
                .await
                .unwrap_err()
                .contains("quarantined")
        );
        assert!(
            open_file_with_default_app_impl(&state, quar_upper, None, &cache, false)
                .await
                .unwrap_err()
                .contains("quarantined")
        );

        // 2. Locally blocked lowercase blob must reject uppercase read, export, download, and open
        let blocked_lower = seed_test_blob(&state, Some("Course/blocked.txt"), b"blocked bytes").await;
        let blocked_upper = blocked_lower.to_ascii_uppercase();
        crate::storage::blob_tracker::block_blob(&state.db, &blocked_lower, Some("harmful")).unwrap();

        assert!(
            read_file_bytes_impl(&state, blocked_upper.clone())
                .await
                .unwrap_err()
                .contains("blocked")
        );
        assert!(
            export_file_impl(&state, blocked_upper.clone(), "out2.txt".to_string(), Some(&downloads))
                .await
                .unwrap_err()
                .contains("blocked")
        );
        assert!(
            download_file_to_downloads_impl(&state, blocked_upper.clone(), Some("out2.txt".to_string()), &downloads)
                .await
                .unwrap_err()
                .contains("blocked")
        );
        assert!(
            open_file_with_default_app_impl(&state, blocked_upper, None, &cache, false)
                .await
                .unwrap_err()
                .contains("blocked")
        );
    }

    #[tokio::test]
    async fn export_file_large_renamed_images_strip_metadata_and_enforce_cap() {
        let (state, dir) = AppState::new_for_test().await;
        let downloads_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads_dir).unwrap();
        let store = state.store.read().await.as_ref().unwrap().clone();
        let large_size = 80 * 1024 * 1024;
        let oversized = 105 * 1024 * 1024;

        let seed_with_reported_size = |name: &str, content: &[u8], reported_size: u64| {
            let store = store.clone();
            let db = state.db.clone();
            let name = name.to_string();
            let bytes = bytes::Bytes::copy_from_slice(content);
            async move {
                let tag = store.blobs().add_bytes(bytes).await.unwrap();
                let hash = tag.hash.to_hex().to_string();
                crate::storage::blob_tracker::upsert_blob(
                    &db,
                    &hash,
                    Some(&name),
                    reported_size,
                    false,
                    None,
                )
                .unwrap();
                hash
            }
        };

        // 1. Large renamed JPEG falls back to buffered stripping and removes EXIF.
        let jpeg = minimal_jpeg_with_exif();
        let jpeg_hash = seed_with_reported_size("renamed_jpeg.bin", &jpeg, large_size).await;
        export_file_impl(
            &state,
            jpeg_hash,
            "renamed_jpeg.bin".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap();
        let out_jpeg = std::fs::read(downloads_dir.join("renamed_jpeg.bin")).unwrap();
        assert!(out_jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(out_jpeg.ends_with(&[0xFF, 0xD9]));
        assert!(!out_jpeg.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"));

        // 2. Large renamed PNG falls back to buffered stripping and removes tEXt.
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
        let png_hash = seed_with_reported_size("renamed_png.dat", &png, large_size).await;
        export_file_impl(
            &state,
            png_hash,
            "renamed_png.dat".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap();
        let out_png = std::fs::read(downloads_dir.join("renamed_png.dat")).unwrap();
        assert!(out_png.windows(9).any(|w| w == b"PIXELDATA"));
        assert!(!out_png.windows(10).any(|w| w == b"StudentTag"));

        // 3. Large renamed WebP falls back to buffered stripping and removes EXIF/XMP.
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
        let webp_hash = seed_with_reported_size("renamed_webp.mp4", &webp, large_size).await;
        export_file_impl(
            &state,
            webp_hash,
            "renamed_webp.mp4".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap();
        let out_webp = std::fs::read(downloads_dir.join("renamed_webp.mp4")).unwrap();
        assert!(out_webp.windows(4).any(|w| w == b"PIXL"));
        assert!(!out_webp.windows(8).any(|w| w == b"GPSDATA!"));
        assert!(!out_webp.windows(8).any(|w| w == b"XMPDATA!"));

        // 4. Oversized (>100 MB) renamed image fails closed and creates no output file.
        let oversized_hash = seed_with_reported_size("oversized.bin", &jpeg, oversized).await;
        let oversized_err = export_file_impl(
            &state,
            oversized_hash,
            "oversized.bin".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err();
        assert!(oversized_err.contains("100 MB"));
        assert!(!downloads_dir.join("oversized.bin").exists());

        // 5. Malformed large renamed image fails closed and creates no output file.
        let malformed_hash = seed_with_reported_size(
            "malformed.bin",
            &[0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0xFF],
            large_size,
        )
        .await;
        assert!(export_file_impl(
            &state,
            malformed_hash,
            "malformed.bin".to_string(),
            Some(&downloads_dir),
        )
        .await
        .is_err());
        assert!(!downloads_dir.join("malformed.bin").exists());

        // 6. Large non-image blob still streams cleanly to disk.
        let video_bytes = b"\x00\x00\x00\x18ftypmp42STREAMED_VIDEO_PAYLOAD";
        let video_hash = seed_with_reported_size("recording.mp4", video_bytes, large_size).await;
        export_file_impl(
            &state,
            video_hash,
            "recording.mp4".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(downloads_dir.join("recording.mp4")).unwrap(),
            video_bytes
        );
    }

    async fn seed_owned_blob_with_disk_and_tag(
        state: &AppState,
        owner_node_id: &str,
        name: &str,
        bytes: &[u8],
        pinned: bool,
    ) -> (String, std::path::PathBuf) {
        let store = resolve_local_store(state).await.expect("local store");
        let tag_info = store
            .blobs()
            .add_bytes(bytes::Bytes::copy_from_slice(bytes))
            .await
            .expect("add_bytes");
        let hash = tag_info.hash.to_hex().to_string();
        let _ = store.tags().set(hash.as_bytes(), tag_info).await;

        let blob_data_dir = state.db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).expect("create blob data dir");
        let disk_file = blob_data_dir.join(format!("{hash}.data"));
        std::fs::write(&disk_file, bytes).expect("write cached disk blob");

        upsert_blob(
            &state.db,
            &hash,
            Some(name),
            bytes.len() as u64,
            pinned,
            Some(owner_node_id),
        )
        .expect("upsert_blob");
        (hash, disk_file)
    }

    fn seed_owner_tombstones(state: &AppState, owner_node_id: &str, count: usize) {
        let canon_owner = crate::storage::db::to_canonical_node_id(owner_node_id);
        let now = crate::storage::blob_tracker::now_unix();
        let conn = state.db.lock();
        for i in 0..count {
            let h = format!("{i:064x}");
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature) VALUES(?1, ?2, ?3, ?4)",
                rusqlite::params![h, canon_owner, now - (count as i64) + (i as i64), "00".repeat(64)],
            )
            .expect("seed tombstone");
        }
    }

    fn count_tombstones_for_hash(state: &AppState, hash: &str) -> i64 {
        let conn = state.db.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM deleted_blobs WHERE hash = ?1",
            rusqlite::params![hash],
            |r| r.get(0),
        )
        .expect("count tombstones")
    }

    #[tokio::test]
    async fn delete_file_allows_local_owner_pinned_and_201st_deletion_and_fails_closed_on_rejection() {
        let (state, _dir) = AppState::new_for_test().await;
        let (owner_node_id, _, _) = resolve_identity_context(&state).await.expect("identity");
        let store = resolve_local_store(&state).await.expect("store");

        // 1. Pinned owned file is deleted locally (local_blobs, disk file, Iroh tag, tombstone).
        let (pinned_hash, pinned_disk) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "docs/pinned.txt",
            b"pinned owner file",
            true,
        )
        .await;
        assert!(store.tags().get(pinned_hash.as_bytes()).await.unwrap().is_some());

        delete_file_impl(pinned_hash.clone(), &state)
            .await
            .expect("owner must be able to delete own pinned file");

        assert!(get_blob(&state.db, &pinned_hash).unwrap().is_none());
        assert!(!pinned_disk.exists(), "cached disk file must be removed");
        assert!(store.tags().get(pinned_hash.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &pinned_hash), 1);

        // 2. 201st deletion succeeds past the 200-tombstone remote cap.
        seed_owner_tombstones(&state, &owner_node_id, 199);
        let (hash_201, disk_201) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "docs/file201.txt",
            b"201st deletion payload",
            false,
        )
        .await;

        delete_file_impl(hash_201.clone(), &state)
            .await
            .expect("owner 201st deletion must succeed");

        assert!(get_blob(&state.db, &hash_201).unwrap().is_none());
        assert!(!disk_201.exists(), "cached disk file for 201st deletion must be removed");
        assert!(store.tags().get(hash_201.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &hash_201), 1);

        // 3. When record_deletion_tombstone_local returns Ok(false) (invalid hash), fail closed
        //    before deleting the Iroh tag.
        let invalid_hash = "not-a-valid-blake3-hash".to_string();
        let dummy_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(b"dummy"))
            .await
            .unwrap();
        let _ = store.tags().set(invalid_hash.as_bytes(), dummy_tag).await;
        upsert_blob(
            &state.db,
            &invalid_hash,
            Some("docs/invalid.txt"),
            5,
            false,
            Some(&owner_node_id),
        )
        .unwrap();

        let err = delete_file_impl(invalid_hash.clone(), &state)
            .await
            .unwrap_err();
        assert!(
            err.contains("tombstone"),
            "expected tombstone failure error, got: {err}"
        );
        assert!(
            store.tags().get(invalid_hash.as_bytes()).await.unwrap().is_some(),
            "Iroh tag must not be deleted when tombstone persistence returns Ok(false)"
        );
        assert!(get_blob(&state.db, &invalid_hash).unwrap().is_some());
        assert_eq!(count_tombstones_for_hash(&state, &invalid_hash), 0);
    }

    #[tokio::test]
    async fn batch_delete_files_allows_local_owner_pinned_and_201st_deletion_and_keeps_community_votes() {
        let (state, _dir) = AppState::new_for_test().await;
        let (owner_node_id, _, _) = resolve_identity_context(&state).await.expect("identity");
        let store = resolve_local_store(&state).await.expect("store");

        // Pre-populate 200 tombstones for this owner so both owned deletions exceed the remote cap.
        seed_owner_tombstones(&state, &owner_node_id, 200);

        let (pinned_hash, pinned_disk) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "batch/pinned.txt",
            b"batch pinned payload",
            true,
        )
        .await;
        let (hash_202, disk_202) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "batch/over_cap.txt",
            b"batch over cap payload",
            false,
        )
        .await;

        let other_peer = iroh::SecretKey::generate().public().to_string();
        let (community_hash, _community_disk) = seed_owned_blob_with_disk_and_tag(
            &state,
            &other_peer,
            "batch/community.txt",
            b"other owner file",
            false,
        )
        .await;

        let deleted = batch_delete_files_impl(
            vec![pinned_hash.clone(), hash_202.clone(), community_hash.clone()],
            &state,
        )
        .await
        .expect("batch_delete_files_impl should succeed");

        assert_eq!(deleted.len(), 3);
        assert!(deleted.contains(&pinned_hash));
        assert!(deleted.contains(&hash_202));
        assert!(deleted.contains(&community_hash));

        // Both owned files (pinned and >200 cap) are fully removed and tombstoned.
        assert!(get_blob(&state.db, &pinned_hash).unwrap().is_none());
        assert!(!pinned_disk.exists());
        assert!(store.tags().get(pinned_hash.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &pinned_hash), 1);

        assert!(get_blob(&state.db, &hash_202).unwrap().is_none());
        assert!(!disk_202.exists());
        assert!(store.tags().get(hash_202.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &hash_202), 1);

        // Non-owned file stays in local_blobs with a community delete vote instead of a tombstone.
        let community_rec = get_blob(&state.db, &community_hash)
            .unwrap()
            .expect("community file must remain after a single delete vote");
        assert_eq!(community_rec.delete_votes.len(), 1);
        assert_eq!(count_tombstones_for_hash(&state, &community_hash), 0);
    }

    #[tokio::test]
    async fn save_note_allows_local_owner_pinned_and_201st_revision_and_fails_closed_on_rejection() {
        let (state, _dir) = AppState::new_for_test().await;
        let store = resolve_local_store(&state).await.expect("store");
        let engine = IrohEngine::start_for_test(&state.data_dir, state.db.clone(), store.clone())
            .await
            .expect("start test engine");
        let owner_node_id = engine.node_id().to_string();
        *state.engine.write().await = Some(engine);

        // 1. Saving a new revision of a locally pinned owned note removes the old revision.
        let (old_pinned_hash, old_pinned_disk) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "notes/lecture1.md",
            b"# Revision 1",
            true,
        )
        .await;

        let rev2_hash = save_note_impl(
            old_pinned_hash.clone(),
            "notes/lecture1.md".to_string(),
            "# Revision 2".to_string(),
            &state,
        )
        .await
        .expect("saving new revision of pinned owned note must succeed");

        assert_ne!(rev2_hash, old_pinned_hash);
        assert!(get_blob(&state.db, &old_pinned_hash).unwrap().is_none());
        assert!(!old_pinned_disk.exists(), "old pinned note disk file must be deleted");
        assert!(store.tags().get(old_pinned_hash.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &old_pinned_hash), 1);
        assert!(get_blob(&state.db, &rev2_hash).unwrap().is_some());

        // 2. Saving a new revision when owner already has 200 tombstones persists the 201st tombstone.
        seed_owner_tombstones(&state, &owner_node_id, 199);
        let (old_cap_hash, old_cap_disk) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "notes/lecture2.md",
            b"# Cap Rev 1",
            false,
        )
        .await;

        let cap_rev2_hash = save_note_impl(
            old_cap_hash.clone(),
            "notes/lecture2.md".to_string(),
            "# Cap Rev 2".to_string(),
            &state,
        )
        .await
        .expect("saving note revision past 200 tombstones must succeed");

        assert_ne!(cap_rev2_hash, old_cap_hash);
        assert!(get_blob(&state.db, &old_cap_hash).unwrap().is_none());
        assert!(!old_cap_disk.exists());
        assert!(store.tags().get(old_cap_hash.as_bytes()).await.unwrap().is_none());
        assert_eq!(count_tombstones_for_hash(&state, &old_cap_hash), 1);
        assert!(get_blob(&state.db, &cap_rev2_hash).unwrap().is_some());

        // 3. When record_deletion_tombstone_local returns Ok(false) (invalid old hash), fail closed
        //    before deleting the old Iroh tag or publishing the new revision.
        let invalid_old_hash = "invalid-note-hash".to_string();
        let dummy_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(b"old invalid note"))
            .await
            .unwrap();
        let _ = store.tags().set(invalid_old_hash.as_bytes(), dummy_tag).await;
        upsert_blob(
            &state.db,
            &invalid_old_hash,
            Some("notes/broken.md"),
            16,
            false,
            Some(&owner_node_id),
        )
        .unwrap();

        let new_content = "# New revision that must not be published";
        let expected_unpublished_hash = blake3::hash(new_content.as_bytes()).to_hex().to_string();
        let err = save_note_impl(
            invalid_old_hash.clone(),
            "notes/broken.md".to_string(),
            new_content.to_string(),
            &state,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("Invalid note hash"),
            "expected invalid hash rejection before store mutation, got: {err}"
        );
        assert!(
            store.tags().get(invalid_old_hash.as_bytes()).await.unwrap().is_some(),
            "old Iroh tag must remain intact on rejected save"
        );
        assert!(get_blob(&state.db, &invalid_old_hash).unwrap().is_some());
        assert_eq!(count_tombstones_for_hash(&state, &invalid_old_hash), 0);
        assert!(
            get_blob(&state.db, &expected_unpublished_hash).unwrap().is_none(),
            "new note revision must not be published to local_blobs when save fails"
        );
    }

    #[tokio::test]
    async fn f04_save_note_blocks_foreign_missing_oversized_and_records_offline_tombstone() {
        let (state, _dir) = AppState::new_for_test().await;
        let store = state.snapshot_store().await.unwrap();
        let (local_node_id, _, _) = resolve_identity_context(&state).await.unwrap();
        let foreign_owner = iroh::SecretKey::generate().public().to_string();

        // 1. Foreign-owned note: save_note must fail BEFORE mutating FsStore or tags
        let foreign_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(b"victim original note"))
            .await
            .unwrap();
        let foreign_hash = foreign_tag.hash.to_hex().to_string();
        let _ = store.tags().set(b"notes/victim.md", foreign_tag).await;
        upsert_blob(
            &state.db,
            &foreign_hash,
            Some("notes/victim.md"),
            20,
            false,
            Some(&foreign_owner),
        )
        .unwrap();

        let attacker_payload = "attacker clobber payload";
        let err = save_note_impl(
            foreign_hash.clone(),
            "notes/victim.md".to_string(),
            attacker_payload.to_string(),
            &state,
        )
        .await
        .unwrap_err();
        assert!(err.contains("only edit notes that you own"), "got: {err}");
        let tag_after = store
            .tags()
            .get(b"notes/victim.md")
            .await
            .unwrap()
            .expect("victim tag must remain intact");
        assert_eq!(tag_after.hash.to_hex().to_string(), foreign_hash);

        // 2. Missing hash must fail closed (never sign an arbitrary tombstone)
        let missing_hash = iroh_blobs::Hash::new(b"nonexistent-note").to_hex().to_string();
        let missing_err = save_note_impl(
            missing_hash.clone(),
            "notes/missing.md".to_string(),
            "hello".to_string(),
            &state,
        )
        .await
        .unwrap_err();
        assert!(missing_err.contains("not found"), "got: {missing_err}");
        assert!(!crate::storage::blob_tracker::is_blob_tombstoned(&state.db, &missing_hash).unwrap());

        // 3. Oversized note content must fail before allocation/import
        let own_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(b"my initial note"))
            .await
            .unwrap();
        let own_hash = own_tag.hash.to_hex().to_string();
        let _ = store.tags().set(b"notes/mine.md", own_tag).await;
        upsert_blob(
            &state.db,
            &own_hash,
            Some("notes/mine.md"),
            15,
            false,
            Some(&local_node_id),
        )
        .unwrap();

        let oversized = "x".repeat(MAX_NOTE_SIZE_BYTES + 1);
        let size_err = save_note_impl(
            own_hash.clone(),
            "notes/mine.md".to_string(),
            oversized,
            &state,
        )
        .await
        .unwrap_err();
        assert!(size_err.contains("exceeds maximum"), "got: {size_err}");

        // 4. Offline edit (engine == None) must still persist a signed DeletionTombstone
        let new_hash = save_note_impl(
            own_hash.clone(),
            "notes/mine-v2.md".to_string(),
            "updated offline content".to_string(),
            &state,
        )
        .await
        .expect("offline save_note should succeed");
        assert_ne!(new_hash, own_hash);
        assert!(
            crate::storage::blob_tracker::is_blob_tombstoned(&state.db, &own_hash).unwrap(),
            "offline save_note must persist signed tombstone to prevent resurrection"
        );
        assert!(
            store.tags().get(b"notes/mine.md").await.unwrap().is_none(),
            "old note name tag must be deleted on rename"
        );
    }

    #[tokio::test]
    async fn f05_open_file_blocks_unsafe_ext_and_oversized_before_fetch() {
        let (state, dir) = AppState::new_for_test().await;
        let cache_dir = dir.path().join("cache");
        let owner = iroh::SecretKey::generate().public().to_string();

        // 1. Unsafe extension (.exe) must be rejected BEFORE blob fetch (not in store, engine is None)
        let exe_hash = iroh_blobs::Hash::new(b"not-stored-exe").to_hex().to_string();
        upsert_blob(
            &state.db,
            &exe_hash,
            Some("evil.exe"),
            1024,
            false,
            Some(&owner),
        )
        .unwrap();
        let exe_err = open_file_with_default_app_impl(&state, exe_hash, None, &cache_dir, false)
            .await
            .unwrap_err();
        assert!(
            exe_err.contains("file type directly"),
            "unsafe extension must be rejected before attempting blob fetch; got: {exe_err}"
        );

        // 2. Oversized catalog blob (> MAX_PREVIEW_OPEN_BYTES) must be rejected BEFORE blob fetch
        let huge_hash = iroh_blobs::Hash::new(b"not-stored-huge-pdf").to_hex().to_string();
        upsert_blob(
            &state.db,
            &huge_hash,
            Some("huge.pdf"),
            MAX_PREVIEW_OPEN_BYTES + 1,
            false,
            Some(&owner),
        )
        .unwrap();
        let huge_err = open_file_with_default_app_impl(&state, huge_hash, None, &cache_dir, false)
            .await
            .unwrap_err();
        assert!(
            huge_err.contains("preview limit"),
            "oversized blob must be rejected before fetch; got: {huge_err}"
        );
    }

    #[tokio::test]
    async fn fetch_blob_from_peers_and_bounded_reads_reject_oversized_blobs_before_get_bytes() {
        let (state, _dir) = AppState::new_for_test().await;
        let store = resolve_local_store(&state).await.expect("store");
        let engine = IrohEngine::start_for_test(&state.data_dir, state.db.clone(), store.clone())
            .await
            .expect("start test engine");
        *state.engine.write().await = Some(engine);

        let payload = vec![0x5Au8; 256];
        let hash = seed_test_blob(&state, Some("docs/huge_spoofed.bin"), &payload).await;
        let parsed_hash: iroh_blobs::Hash = hash.parse().expect("valid hash");

        // 1. Direct bounded store helper rejects verified blob exceeding max_bytes.
        let bounded_err = read_store_blob_bytes_bounded(&store, parsed_hash, 64)
            .await
            .unwrap_err();
        assert!(
            bounded_err.contains("in-memory safety limit"),
            "unexpected error: {bounded_err}"
        );
        let bounded_ok = read_store_blob_bytes_bounded(&store, parsed_hash, 256)
            .await
            .expect("exact-limit read should succeed")
            .expect("blob should exist");
        assert_eq!(bounded_ok.as_ref(), payload.as_slice());

        // 2. load_blob_bytes_bounded rejects oversized local blob with Err instead of falling through.
        let load_err = load_blob_bytes_bounded(&state, parsed_hash, 64)
            .await
            .unwrap_err();
        assert!(
            load_err.contains("in-memory safety limit"),
            "unexpected load_blob_bytes_bounded error: {load_err}"
        );

        // 3. fetch_blob_from_peers rejects oversized blob in engine.store before calling get_bytes.
        let fetch_err = fetch_blob_from_peers(&state, &hash, parsed_hash, 64)
            .await
            .unwrap_err();
        assert!(
            fetch_err.contains("in-memory safety limit"),
            "unexpected fetch_blob_from_peers error: {fetch_err}"
        );

        // 4. download_blob_single_read_bounded propagates hard size-limit Err immediately
        //    without falling through to subsequent candidates.
        let candidates = vec!["peer-1".to_string(), "peer-2".to_string()];
        let mut attempted_peers = Vec::new();
        let propagated = download_blob_single_read_bounded(
            &candidates,
            |peer| {
                attempted_peers.push(peer.to_string());
                async { true }
            },
            || async { read_store_blob_bytes_bounded(&store, parsed_hash, 64).await },
        )
        .await
        .unwrap_err();
        assert!(propagated.contains("in-memory safety limit"));
        assert_eq!(
            attempted_peers,
            vec!["peer-1".to_string()],
            "must stop immediately on hard size-limit error without retrying other peers"
        );
    }

    #[tokio::test]
    async fn download_file_to_downloads_streams_large_cached_blobs_and_preserves_security_guards() {
        let (state, dir) = AppState::new_for_test().await;
        let downloads_dir = dir.path().join("downloads");
        let store = resolve_local_store(&state).await.expect("store");
        let over_256mb = 300 * 1024 * 1024;
        let large_size = 80 * 1024 * 1024;

        let seed_with_reported_size = |name: &str, content: &[u8], reported_size: u64| {
            let store = store.clone();
            let db = state.db.clone();
            let name = name.to_string();
            let bytes = bytes::Bytes::copy_from_slice(content);
            async move {
                let tag = store.blobs().add_bytes(bytes).await.unwrap();
                let hash = tag.hash.to_hex().to_string();
                upsert_blob(&db, &hash, Some(&name), reported_size, false, None).unwrap();
                hash
            }
        };

        // 1. >256 MiB offline cached non-image video streams cleanly without hitting in-memory limit.
        let video_bytes = b"\x00\x00\x00\x18ftypmp42LARGE_OFFLINE_VIDEO_STREAM";
        let video_hash = seed_with_reported_size("lecture_full.mp4", video_bytes, over_256mb).await;
        let out_path = download_file_to_downloads_impl(
            &state,
            video_hash,
            Some("lecture_full.mp4".to_string()),
            &downloads_dir,
        )
        .await
        .expect("large locally cached non-image file must stream cleanly to Downloads");
        assert_eq!(std::fs::read(&out_path).unwrap(), video_bytes);

        // 2. Large renamed JPEG falls back to buffered EXIF stripping and removes GPS marker.
        let jpeg = minimal_jpeg_with_exif();
        let jpeg_hash = seed_with_reported_size("renamed_large.bin", &jpeg, large_size).await;
        let out_jpeg_path = download_file_to_downloads_impl(
            &state,
            jpeg_hash,
            Some("renamed_large.bin".to_string()),
            &downloads_dir,
        )
        .await
        .expect("large renamed JPEG should fall back to buffered EXIF stripping");
        let out_jpeg = std::fs::read(&out_jpeg_path).unwrap();
        assert!(out_jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(!out_jpeg.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"));

        // 3. Large masquerading executable header claiming .pdf is blocked during header inspection.
        let masq_hash =
            seed_with_reported_size("masquerade_large.pdf", b"MZ\x90\x00evil-pe", over_256mb).await;
        let masq_err = download_file_to_downloads_impl(
            &state,
            masq_hash,
            Some("masquerade_large.pdf".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap_err();
        assert!(masq_err.contains("masquerading"), "got: {masq_err}");
        assert!(!downloads_dir.join("masquerade_large.pdf").exists());

        // 4. >100 MB renamed image fails closed before buffering.
        let oversized_img_hash =
            seed_with_reported_size("oversized_photo.bin", &jpeg, 105 * 1024 * 1024).await;
        let img_err = download_file_to_downloads_impl(
            &state,
            oversized_img_hash,
            Some("oversized_photo.bin".to_string()),
            &downloads_dir,
        )
        .await
        .unwrap_err();
        assert!(img_err.contains("100 MB"), "got: {img_err}");
        assert!(!downloads_dir.join("oversized_photo.bin").exists());
    }

    #[tokio::test]
    async fn batch_delete_files_skips_nonexistent_hashes_without_casting_orphan_votes() {
        let (state, _dir) = AppState::new_for_test().await;
        let nonexistent_hash = iroh_blobs::Hash::new(b"totally-nonexistent-blob")
            .to_hex()
            .to_string();

        let deleted = batch_delete_files_impl(vec![nonexistent_hash.clone()], &state)
            .await
            .expect("batch_delete_files_impl should succeed");
        assert!(
            deleted.is_empty(),
            "nonexistent hashes must not be reported as deleted: {deleted:?}"
        );

        let vote_count: i64 = state
            .db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1",
                rusqlite::params![&nonexistent_hash],
                |r| r.get(0),
            )
            .expect("query file_delete_votes");
        assert_eq!(
            vote_count, 0,
            "batch_delete_files_impl must never insert orphan delete votes for nonexistent hashes"
        );
    }

    #[tokio::test]
    async fn delete_folder_impl_cleans_up_local_store_tags_while_offline() {
        let (state, _dir) = AppState::new_for_test().await;
        assert!(
            state.engine.read().await.is_none(),
            "test requires offline state (engine == None)"
        );
        let (owner_node_id, _, _) = resolve_identity_context(&state).await.expect("identity");
        let store = resolve_local_store(&state).await.expect("local store");

        create_folder_impl(Some("offline_course".to_string()), None, &state)
            .await
            .expect("create folder");
        let (hash, disk_file) = seed_owned_blob_with_disk_and_tag(
            &state,
            &owner_node_id,
            "offline_course/syllabus.txt",
            b"offline folder deletion test",
            false,
        )
        .await;
        assert!(
            store.tags().get(hash.as_bytes()).await.unwrap().is_some(),
            "tag must exist before offline recursive folder deletion"
        );

        delete_folder_impl(Some("offline_course".to_string()), None, Some(true), &state)
            .await
            .expect("offline recursive delete_folder_impl should succeed");

        assert!(
            store.tags().get(hash.as_bytes()).await.unwrap().is_none(),
            "local FsStore tag must be deleted even when P2P engine is offline"
        );
        assert!(get_blob(&state.db, &hash).unwrap().is_none());
        assert!(!disk_file.exists());
        assert_eq!(count_tombstones_for_hash(&state, &hash), 1);
    }

    #[test]
    fn validate_external_https_url_allows_only_safe_https_urls() {
        let valid = validate_external_https_url("https://kuleuven.be/study?course=alg#week1")
            .expect("valid https URL should pass");
        assert_eq!(valid, "https://kuleuven.be/study?course=alg#week1");

        for rejected in [
            "",
            "   ",
            "http://example.com",
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
            "data:text/html,<script>alert(1)</script>",
            "https://user:pass@example.com/path",
            "https://user@example.com/path",
            "https://example.com/a b",
            "https://example.com/a\nb",
            "https://example.com/a\x00b",
            "https://example.com/a,b",
            "not-a-url",
        ] {
            assert!(
                validate_external_https_url(rejected).is_err(),
                "expected URL to be rejected: {rejected:?}"
            );
        }

        let oversized = format!("https://example.com/{}", "a".repeat(2050));
        assert!(validate_external_https_url(&oversized).is_err());
    }

    #[tokio::test]
    async fn export_file_impl_enforces_bounded_memory_caps_for_images_and_archives() {
        let (state, dir) = AppState::new_for_test().await;
        let downloads_dir = dir.path().join("downloads");
        let store = resolve_local_store(&state).await.expect("store");

        // 1. Oversized image (>100 MB) is rejected before buffering.
        let jpeg = minimal_jpeg_with_exif();
        let img_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::copy_from_slice(&jpeg))
            .await
            .unwrap();
        let img_hash = img_tag.hash.to_hex().to_string();
        upsert_blob(
            &state.db,
            &img_hash,
            Some("huge_photo.jpg"),
            105 * 1024 * 1024,
            false,
            None,
        )
        .unwrap();
        let img_err = export_file_impl(
            &state,
            img_hash,
            "huge_photo.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err();
        assert!(img_err.contains("100 MB"), "got: {img_err}");
        assert!(!downloads_dir.join("huge_photo.jpg").exists());

        // 2. Oversized buffered archive (>256 MB) is rejected before buffering.
        let zip_payload = b"PK\x03\x04dummy-zip";
        let zip_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(zip_payload))
            .await
            .unwrap();
        let zip_hash = zip_tag.hash.to_hex().to_string();
        upsert_blob(
            &state.db,
            &zip_hash,
            Some("huge_notes.zip"),
            300 * 1024 * 1024,
            false,
            None,
        )
        .unwrap();
        let zip_err = export_file_impl(
            &state,
            zip_hash,
            "huge_notes.zip".to_string(),
            Some(&downloads_dir),
        )
        .await
        .unwrap_err();
        assert!(zip_err.contains("256 MB"), "got: {zip_err}");
        assert!(!downloads_dir.join("huge_notes.zip").exists());

        // 3. Normal-sized image still exports cleanly with EXIF stripped.
        let normal_jpeg = minimal_jpeg_with_exif();
        let ok_img_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::copy_from_slice(&normal_jpeg))
            .await
            .unwrap();
        let ok_img_hash = ok_img_tag.hash.to_hex().to_string();
        upsert_blob(
            &state.db,
            &ok_img_hash,
            Some("lecture_board.jpg"),
            normal_jpeg.len() as u64,
            false,
            None,
        )
        .unwrap();
        export_file_impl(
            &state,
            ok_img_hash,
            "lecture_board.jpg".to_string(),
            Some(&downloads_dir),
        )
        .await
        .expect("normal image export must succeed");
        let exported = std::fs::read(downloads_dir.join("lecture_board.jpg")).unwrap();
        assert!(exported.starts_with(&[0xFF, 0xD8]));
        assert!(!exported.windows(17).any(|w| w == b"CAMERA_GPS_SECRET"));
    }
}

#[cfg(test)]
#[path = "file_cmds_tests.rs"]
mod file_cmds_tests;
