// src-tauri/src/lib.rs
// Tauri app setup: initialise shared state, register IPC commands, system tray, and background workers.

// On Windows MSVC, `cargo:rustc-link-arg-bins` (from `tauri_build`) and `cargo:rustc-link-arg-tests`
// (from `build.rs`) do not apply to the library unit-test binary (`p2pstud_lib-*.exe`). Linking the
// compiled `resource.lib` under `cfg(test)` embeds the Common Controls v6 manifest required by
// `rfd`/`TaskDialogIndirect` (preventing 0xc0000139 STATUS_ENTRYPOINT_NOT_FOUND) without
// duplicating the resource in `[[bin]]` or integration-test targets.
#[cfg(all(test, target_os = "windows", target_env = "msvc"))]
#[link(name = "resource", kind = "dylib")]
extern "C" {}

pub mod commands;
pub mod p2p;
pub mod storage;

use std::sync::Arc;
use tauri::menu::{MenuBuilder, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};
use tokio::sync::RwLock;

use crate::p2p::bandwidth::BandwidthTracker;
use crate::p2p::engine::IrohEngine;
use crate::storage::db::Database;
use crate::storage::path_utils::DiskSizeCache;

/// Scoped native-dialog purpose tag for `AppState` single-use path approvals (F-10).
/// Prevents a path approved for one dialog (e.g., normal file save) from being redirected
/// by a compromised WebView into a different privileged IPC sink (e.g., `export_app_backup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalPurpose {
    ReadUploadFile,
    ReadImportZip,
    ReadBackupRestore,
    WriteBackupExport,
    WriteFolderExport,
    WriteFileExport,
    WriteCacheDir,
}

/// TTL for single-use native dialog path approvals (120 seconds, F-10).
const PATH_APPROVAL_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// Maximum number of concurrent pending path approvals before LRU eviction.
const MAX_APPROVED_PATHS: usize = 1024;

/// Normalize a filesystem path for purpose-scoped approval lookup:
/// - Canonicalizes existing paths; for not-yet-existing save targets, canonicalizes the parent
///   directory and joins the final filename component.
/// - Strips Windows `\\?\` extended prefix and lowercases on Windows for consistent comparison.
fn normalize_approval_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = std::path::Path::new(trimmed);
    let resolved = if let Ok(canon) = std::fs::canonicalize(path) {
        canon
    } else if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                canon_parent.join(file_name)
            } else {
                path.to_path_buf()
            }
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };
    let s = resolved.to_string_lossy();
    #[cfg(windows)]
    {
        s.trim_start_matches(r"\\?\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Shared application state injected into every Tauri command via `tauri::State`.
pub struct AppState {
    pub engine: Arc<RwLock<Option<IrohEngine>>>,
    pub store: Arc<RwLock<Option<iroh_blobs::store::fs::FsStore>>>,
    pub db: Arc<Database>,
    pub bandwidth: Arc<BandwidthTracker>,
    pub data_dir: std::path::PathBuf,
    /// Shared O(1) cache of the blob storage directory byte size.
    pub disk_size_cache: Arc<DiskSizeCache>,
    /// Backend-only single-use allowlist of paths approved via native `rfd` dialogs,
    /// scoped by `ApprovalPurpose`, canonicalized, and bounded by `PATH_APPROVAL_TTL` (AUDIT-09, F-10).
    approved_paths:
        std::sync::Mutex<std::collections::HashMap<(ApprovalPurpose, String), std::time::Instant>>,
}

impl AppState {
    pub fn new(
        engine: Arc<RwLock<Option<IrohEngine>>>,
        store: Arc<RwLock<Option<iroh_blobs::store::fs::FsStore>>>,
        db: Arc<Database>,
        bandwidth: Arc<BandwidthTracker>,
        data_dir: std::path::PathBuf,
        disk_size_cache: Arc<DiskSizeCache>,
    ) -> Self {
        Self {
            engine,
            store,
            db,
            bandwidth,
            data_dir,
            disk_size_cache,
            approved_paths: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Clone the `IrohEngine` handle and immediately drop the `RwLock` read guard
    /// so async I/O and disk loops never starve writers (e.g. network switches).
    pub async fn snapshot_engine(&self) -> Option<IrohEngine> {
        let guard = self.engine.read().await;
        guard.clone()
    }

    /// Clone the preloaded `FsStore` handle and immediately drop the `RwLock` read guard.
    pub async fn snapshot_store(&self) -> Option<iroh_blobs::store::fs::FsStore> {
        let guard = self.store.read().await;
        guard.clone()
    }

    fn insert_approved_path_at(
        &self,
        purpose: ApprovalPurpose,
        path: &str,
        approved_at: std::time::Instant,
    ) {
        let normalized = normalize_approval_path(path);
        if normalized.is_empty() {
            return;
        }
        if let Ok(mut map) = self.approved_paths.lock() {
            let now = std::time::Instant::now();
            map.retain(|_, ts| now.saturating_duration_since(*ts) <= PATH_APPROVAL_TTL);
            let key = (purpose, normalized);
            if !map.contains_key(&key) && map.len() >= MAX_APPROVED_PATHS {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                }
            }
            map.insert(key, approved_at);
        }
    }

    pub fn approve_path_for(&self, purpose: ApprovalPurpose, path: &str) {
        self.insert_approved_path_at(purpose, path, std::time::Instant::now());
    }

    #[cfg(test)]
    pub fn approve_path_for_at(
        &self,
        purpose: ApprovalPurpose,
        path: &str,
        approved_at: std::time::Instant,
    ) {
        self.insert_approved_path_at(purpose, path, approved_at);
    }

    pub fn consume_approved_path_for(&self, purpose: ApprovalPurpose, path: &str) -> bool {
        let normalized = normalize_approval_path(path);
        if normalized.is_empty() {
            return false;
        }
        if let Ok(mut map) = self.approved_paths.lock() {
            let now = std::time::Instant::now();
            map.retain(|_, ts| now.saturating_duration_since(*ts) <= PATH_APPROVAL_TTL);
            map.remove(&(purpose, normalized))
                .map(|ts| now.saturating_duration_since(ts) <= PATH_APPROVAL_TTL)
                .unwrap_or(false)
        } else {
            false
        }
    }

    /// Non-consuming check for whether `path` is currently approved for `purpose` within TTL.
    /// Used by `inspect_app_backup` so inspecting a selected backup archive does not consume
    /// the single-use approval required by `restore_app_backup`.
    pub fn is_path_approved_for(&self, purpose: ApprovalPurpose, path: &str) -> bool {
        let normalized = normalize_approval_path(path);
        if normalized.is_empty() {
            return false;
        }
        if let Ok(mut map) = self.approved_paths.lock() {
            let now = std::time::Instant::now();
            map.retain(|_, ts| now.saturating_duration_since(*ts) <= PATH_APPROVAL_TTL);
            map.get(&(purpose, normalized))
                .map(|ts| now.saturating_duration_since(*ts) <= PATH_APPROVAL_TTL)
                .unwrap_or(false)
        } else {
            false
        }
    }

    /// Revoke any paired approval entry for `path` (e.g. when a `.zip` chosen via native picker
    /// is consumed by either `import_zip_file` or `upload_file_path`, keeping approvals single-use).
    pub fn revoke_approved_path_for(&self, purpose: ApprovalPurpose, path: &str) {
        let normalized = normalize_approval_path(path);
        if normalized.is_empty() {
            return;
        }
        if let Ok(mut map) = self.approved_paths.lock() {
            map.remove(&(purpose, normalized));
        }
    }

    /// Construct an isolated `AppState` backed by a real temporary SQLite `Database`
    /// and initialized `FsStore` for unit and integration tests.
    #[cfg(test)]
    pub async fn new_for_test() -> (Self, tempfile::TempDir) {
        let temp_dir = tempfile::TempDir::new().expect("failed to create test temp dir");
        let data_dir = temp_dir.path().to_path_buf();
        let db = Arc::new(
            Database::open(&data_dir.join("p2pstud.db")).expect("failed to open test database"),
        );
        let blob_dir = data_dir.join("blobs");
        std::fs::create_dir_all(&blob_dir).expect("failed to create test blob dir");
        let fs_store = crate::p2p::engine::IrohEngine::load_store(&blob_dir)
            .await
            .expect("failed to load test FsStore");

        let state = Self {
            engine: Arc::new(RwLock::new(None)),
            store: Arc::new(RwLock::new(Some(fs_store))),
            db,
            bandwidth: Arc::new(BandwidthTracker::new()),
            data_dir,
            disk_size_cache: Arc::new(DiskSizeCache::new()),
            approved_paths: std::sync::Mutex::new(std::collections::HashMap::new()),
        };
        (state, temp_dir)
    }
}

/// Structured payload emitted to the frontend when OS files are dropped onto the window.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct NativeFileDropPayload {
    pub files: Vec<commands::file_cmds::SelectedFileInfo>,
    pub rejected: Vec<String>,
}

/// Inspect OS-dropped filesystem paths on the Rust backend, register regular files in
/// `AppState`'s AUDIT-09 / F-10 allowlist, and reject directories or non-regular files
/// with clear user-facing error descriptions.
pub(crate) fn process_dropped_paths(
    state: &AppState,
    paths: &[std::path::PathBuf],
) -> NativeFileDropPayload {
    let mut files = Vec::new();
    let mut rejected = Vec::new();

    for path in paths {
        let display_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "dropped item".to_string());

        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => {
                rejected.push(format!(
                    "\"{display_name}\" could not be accessed or does not exist"
                ));
                continue;
            }
        };

        if meta.is_dir() {
            rejected.push(format!(
                "\"{display_name}\" is a folder (compress as a .zip archive or drop individual files instead)"
            ));
            continue;
        }

        if !meta.is_file() {
            rejected.push(format!("\"{display_name}\" is not a regular file"));
            continue;
        }

        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let path_str = path.to_string_lossy().to_string();

        // SECURITY (AUDIT-09, F-10, F-07): Approve only OS-dropped regular files on the backend.
        // For `.zip` archives, approve both ReadUploadFile and ReadImportZip (single-use pair).
        state.approve_path_for(ApprovalPurpose::ReadUploadFile, &path_str);
        if name.to_ascii_lowercase().ends_with(".zip") {
            state.approve_path_for(ApprovalPurpose::ReadImportZip, &path_str);
        }

        files.push(commands::file_cmds::SelectedFileInfo {
            path: path_str,
            name,
            size_bytes: meta.len(),
        });
    }

    NativeFileDropPayload { files, rejected }
}

/// Validate whether a WebView navigation target URL is permitted.
///
/// SECURITY (AUDIT-14, AUDIT-47, TRACK-3):
/// - Permits only Tauri custom protocol (`tauri:`), exact `about:blank`, and `http(s)://tauri.localhost`
///   on its default port (`port().is_none()`).
/// - In debug builds only, additionally permits the local Vite dev server (`localhost:5173` / `127.0.0.1:5173`).
/// - Strictly blocks external origins, `file:`, `blob:`, `data:`, `javascript:`, `about:srcdoc`,
///   non-default `tauri.localhost` ports, and all `localhost`/`127.0.0.1` URLs in release builds.
pub(crate) fn is_navigation_url_allowed(url: &tauri::Url, is_debug: bool) -> bool {
    match url.scheme() {
        "tauri" => true,
        "about" => url.as_str() == "about:blank",
        "http" | "https" => {
            let host = url.host_str().unwrap_or("");
            if host == "tauri.localhost" && url.port().is_none() {
                true
            } else if is_debug {
                (host == "localhost" || host == "127.0.0.1") && url.port() == Some(5173)
            } else {
                false
            }
        }
        _ => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialise logging (respects RUST_LOG env var).
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "p2pstud=info,iroh=warn".into()),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        // SECURITY (AUDIT-14, AUDIT-47): Block WebView navigations to external origins so untrusted
        // peer content (e.g. markdown links) can never redirect the app window off-origin.
        // Release builds permit only `tauri:`, `about:blank`, and default-port `tauri.localhost`.
        .plugin(
            tauri::plugin::Builder::<tauri::Wry>::new("navigation-guard")
                .on_navigation(|_window, url| {
                    let allowed = is_navigation_url_allowed(url, cfg!(debug_assertions));
                    if !allowed {
                        tracing::warn!(url = %url, "Blocked off-origin WebView navigation");
                    }
                    allowed
                })
                .build(),
        )
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("failed to resolve app data dir");
            std::fs::create_dir_all(&data_dir)?;

            // Open SQLite database (runs migrations on first start).
            let db = Arc::new(
                storage::db::Database::open(&data_dir.join("p2pstud.db"))
                    .expect("failed to open database"),
            );

            // Reset any transient session-level update dismissal from past runs
            commands::backup_cmds::reset_update_dismissal_on_startup(&db);
            // Remove staged installers for updates that were already applied or are stale
            commands::backup_cmds::cleanup_stale_update_artifacts(&db, &data_dir);
            // Truncate SQLite WAL on startup to prevent excessive journal growth
            let _ = db.checkpoint_wal();

            // Periodic WAL checkpoint background task (every 5 minutes)
            let db_wal_cleaner = db.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
                loop {
                    interval.tick().await;
                    let db_for_wal = db_wal_cleaner.clone();
                    let _ = tokio::task::spawn_blocking(move || db_for_wal.checkpoint_wal()).await;
                }
            });

            // Store state; local blob store and Iroh engine are started asynchronously
            let engine: Arc<RwLock<Option<IrohEngine>>> = Arc::new(RwLock::new(None));
            let store: Arc<RwLock<Option<iroh_blobs::store::fs::FsStore>>> = Arc::new(RwLock::new(None));
            let bandwidth = Arc::new(BandwidthTracker::new());
            let disk_size_cache = Arc::new(DiskSizeCache::new());
            crate::p2p::bandwidth::set_global_bandwidth(bandwidth.clone());

            let blob_dir = db.resolve_blob_dir();
            let _ = std::fs::create_dir_all(&blob_dir);

            let state = AppState::new(
                engine.clone(),
                store.clone(),
                db.clone(),
                bandwidth.clone(),
                data_dir.clone(),
                disk_size_cache.clone(),
            );
            app.manage(state);

            // Warm the blob directory disk-size cache asynchronously on startup.
            let startup_disk_cache = disk_size_cache.clone();
            let startup_blob_dir = blob_dir.clone();
            tauri::async_runtime::spawn(async move {
                startup_disk_cache.refresh_now(startup_blob_dir).await;
            });

            // Create system tray icon and background persistence menu
            let show_item = MenuItem::with_id(app, "show", "Open P2P Campus Workspace", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit P2P Workspace", true, None::<&str>)?;

            let tray_menu = MenuBuilder::new(app)
                .item(&show_item)
                .separator()
                .item(&quit_item)
                .build()?;

            if let Some(icon) = app.default_window_icon() {
                let _ = TrayIconBuilder::with_id("main-tray")
                    .icon(icon.clone())
                    .menu(&tray_menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app_handle, event| match event.id().as_ref() {
                        "show" => {
                            if let Some(window) = app_handle.get_webview_window("main") {
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                        "quit" => {
                            let state = app_handle.state::<AppState>();
                            let db = state.db.clone();
                            let engine = state.engine.clone();
                            let app_handle_clone = app_handle.clone();
                            tauri::async_runtime::spawn(async move {
                                let (our_node_id, endpoint_opt) = {
                                    let guard = engine.read().await;
                                    (
                                        guard.as_ref().map(|e| e.node_id().to_string()).unwrap_or_default(),
                                        guard.as_ref().map(|e| e.endpoint.clone()),
                                    )
                                };
                                let workspaces = db.enabled_sync_workspaces();
                                let mut has_sole_seeds = false;
                                for (_secret, ws_db) in workspaces {
                                    if let Some(ref endpoint) = endpoint_opt {
                                        crate::commands::peer_cmds::verify_candidate_remote_seeds(
                                            endpoint,
                                            &ws_db,
                                            &our_node_id,
                                        )
                                        .await;
                                    }
                                    let sole_seeds =
                                        crate::storage::blob_tracker::get_sole_seed_files(
                                            &ws_db,
                                            &our_node_id,
                                        )
                                        .unwrap_or_default();
                                    if !sole_seeds.is_empty() {
                                        has_sole_seeds = true;
                                    }
                                }
                                let has_pending_update = db
                                    .get_setting("update_pending")
                                    .ok()
                                    .flatten()
                                    .as_deref()
                                    == Some("true")
                                    && db
                                        .get_setting("update_installer_path")
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            !p.trim().is_empty()
                                                && std::path::Path::new(
                                                    p.trim_start_matches(r"\\?\"),
                                                )
                                                .is_file()
                                        })
                                        .unwrap_or(false);
                                if !has_sole_seeds && !has_pending_update {
                                    // Direct shutdown when not the sole active seed and no staged update awaits install
                                    app_handle_clone.exit(0);
                                } else {
                                    // Sole seed or pending update: open window and show quit confirmation modal
                                    if let Some(window) = app_handle_clone.get_webview_window("main") {
                                        let _ = window.show();
                                        let _ = window.unminimize();
                                        let _ = window.set_focus();
                                        let _ = window.emit("app-quit-requested", ());
                                    }
                                    let _ = app_handle_clone.emit("app-quit-requested", ());
                                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                                    if let Some(window) = app_handle_clone.get_webview_window("main") {
                                        let _ = window.emit("app-quit-requested", ());
                                    }
                                    let _ = app_handle_clone.emit("app-quit-requested", ());
                                }
                            });
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app_handle = tray.app_handle();
                            if let Some(window) = app_handle.get_webview_window("main") {
                                let is_visible = window.is_visible().unwrap_or(false);
                                if is_visible {
                                    let _ = window.hide();
                                } else {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                            }
                        }
                    })
                    .build(app);
            }

            // Spawn the Iroh node startup on the async runtime.
            let data_dir_clone = data_dir.clone();
            let db_clone = db.clone();
            let engine_clone = engine.clone();
            let store_clone = store.clone();
            let bw_clone = bandwidth.clone();
            let disk_cache_clone = disk_size_cache.clone();
            let app_handle_for_workers = app.handle().clone();

            tauri::async_runtime::spawn(async move {
                // 1. Load the BlobStore first so offline file reading works immediately.
                let loaded_store = match p2p::engine::IrohEngine::load_store(&blob_dir).await {
                    Ok(s) => {
                        *store_clone.write().await = Some(s.clone());
                        tracing::info!("Preloaded local BlobStore from {}", blob_dir.display());
                        s
                    }
                    Err(e) => {
                        tracing::error!("Failed to load local BlobStore: {:#}", e);
                        return;
                    }
                };

                // Auto-heal local blob index and clean up orphaned files
                let heal_store = loaded_store.clone();
                let heal_blob_dir = blob_dir.clone();
                let heal_db = db_clone.clone();
                let heal_disk_cache = disk_cache_clone.clone();
                tauri::async_runtime::spawn(async move {
                    // First prune any orphaned files on disk left over from old sessions / database resets
                    let cleanup_dir = heal_blob_dir.clone();
                    let cleanup_db = heal_db.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        storage::path_utils::cleanup_orphaned_disk_blobs(&cleanup_dir, &cleanup_db)
                    })
                    .await;
                    heal_disk_cache.mark_dirty();

                    let heal_data_dir = heal_blob_dir.join("data");
                    if let Ok(mut dir_entries) = tokio::fs::read_dir(&heal_data_dir).await {
                        while let Ok(Some(entry)) = dir_entries.next_entry().await {
                            let path = entry.path();
                            if let Some(name) = path.file_name().and_then(|f| f.to_str()) {
                                if name.ends_with(".data") {
                                    let hash_str = name.trim_end_matches(".data");
                                    if let Ok(parsed) = hash_str.parse::<iroh_blobs::Hash>() {
                                        if !storage::hosting_worker::is_blob_cached(&heal_store, &parsed).await {
                                            // Stream from disk instead of loading multi-GB blobs into RAM (Track 8)
                                            if heal_store.blobs().add_path(&path).await.is_ok() {
                                                tracing::info!(hash = %hash_str, "Re-indexed existing disk blob into redb store");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Reconcile local_blobs in SQLite: if a blob was marked written_at > 0
                    // but the bytes are missing from both redb store and disk, reset written_at = 0
                    let candidate_hashes: Vec<String> = {
                        let conn = heal_db.lock();
                        let list = if let Ok(mut stmt) = conn.prepare("SELECT hash FROM local_blobs WHERE written_at IS NOT NULL AND written_at > 0") {
                            if let Ok(rows) = stmt.query_map([], |r| r.get(0)) {
                                rows.flatten().collect()
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        };
                        list
                    };

                    for hash_str in candidate_hashes {
                        if let Ok(parsed) = hash_str.parse::<iroh_blobs::Hash>() {
                            let in_store = storage::hosting_worker::is_blob_cached(&heal_store, &parsed).await;
                            let in_data_dir = tokio::fs::try_exists(heal_data_dir.join(format!("{hash_str}.data")))
                                .await
                                .unwrap_or(false);
                            let in_blob_dir = tokio::fs::try_exists(heal_blob_dir.join(format!("{hash_str}.data")))
                                .await
                                .unwrap_or(false);
                            if !in_store && !in_data_dir && !in_blob_dir {
                                let _ = storage::blob_tracker::mark_blob_remote(&heal_db, &hash_str);
                                tracing::warn!(hash = %hash_str, "Reconciled ghost blob: content missing from disk/store, marked remote");
                            }
                        }
                    }

                    // Refresh disk-size cache after startup auto-heal & orphan cleanup complete
                    heal_disk_cache.refresh_now(heal_blob_dir).await;
                });

                // 2. Start the Iroh node with the loaded store (shared store, no file lock conflict).
                let mut retry_delay = std::time::Duration::from_secs(3);
                loop {
                    match p2p::engine::IrohEngine::start(&data_dir_clone, db_clone.clone(), loaded_store.clone()).await {
                        Ok(e) => {
                            tracing::info!("Iroh node started: {}", e.node_id());
                            *engine_clone.write().await = Some(e);
                            let _ = app_handle_for_workers.emit("iroh-node-ready", ());
                            // Start background eviction, hosting, scarcity, and pruning workers
                            storage::eviction::spawn_eviction_worker(
                                db_clone.clone(),
                                engine_clone.clone(),
                                disk_cache_clone.clone(),
                            );
                            storage::hosting_worker::spawn_hosting_worker(
                                db_clone.clone(),
                                engine_clone.clone(),
                                bw_clone.clone(),
                                disk_cache_clone.clone(),
                            );
                            storage::scarcity::spawn_scarcity_worker(
                                db_clone.clone(),
                                engine_clone.clone(),
                                bw_clone,
                                app_handle_for_workers.clone(),
                                disk_cache_clone.clone(),
                            );
                            storage::pruning::spawn_lifecycle_pruning_worker(
                                db_clone.clone(),
                                engine_clone.clone(),
                                disk_cache_clone.clone(),
                            );
                            p2p::network_profile::spawn_network_profile_monitor(db_clone.clone(), app_handle_for_workers.clone(), Some(engine_clone.clone()));
                            break;
                        }
                        Err(err) => {
                            tracing::warn!("Iroh engine start delayed (offline/waiting): {:#}. Retrying in {:?}...", err, retry_delay);
                            tokio::time::sleep(retry_delay).await;
                            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(15));
                        }
                    }
                }

                // Step 40 (R23.3): Non-intrusive delayed startup update check against GitHub releases
                let app_for_updater = app_handle_for_workers.clone();
                let db_for_updater = db_clone.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if let Ok(info) = commands::backup_cmds::check_and_stage_app_update(&db_for_updater, false).await {
                        if info.update_available {
                            tracing::info!(remote = %info.version, current = %info.current_version, "Update available, notifying frontend");
                            let _ = app_for_updater.emit("update-available", info);
                        }
                    }
                });
            });

            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                // Minimize to system tray so P2P syncing continues in background
                api.prevent_close();
                let _ = window.hide();
            }
            tauri::WindowEvent::DragDrop(drag_event) => match drag_event {
                tauri::DragDropEvent::Enter { .. } => {
                    let _ = window.emit("native-drag-enter", ());
                }
                tauri::DragDropEvent::Leave => {
                    let _ = window.emit("native-drag-leave", ());
                }
                tauri::DragDropEvent::Drop { paths, .. } => {
                    let _ = window.emit("native-drag-leave", ());
                    if !paths.is_empty() {
                        let state = window.state::<AppState>();
                        let payload = process_dropped_paths(&state, paths);
                        let _ = window.emit("native-file-drop", payload);
                    }
                }
                tauri::DragDropEvent::Over { .. } => {}
                _ => {}
            },
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            commands::storage_cmds::get_storage_stats,
            commands::storage_cmds::get_connection_status,
            commands::storage_cmds::set_relay_url,
            commands::storage_cmds::hide_main_window,
            commands::storage_cmds::list_network_databases,
            commands::storage_cmds::switch_network_database,
            commands::storage_cmds::set_workspace_sync_enabled,
            commands::storage_cmds::set_workspace_name,
            commands::storage_cmds::transfer_network_files,
            commands::storage_cmds::delete_network_database,
            commands::storage_cmds::clear_active_database,
            commands::storage_cmds::get_app_settings,
            commands::storage_cmds::update_app_settings,
            commands::storage_cmds::set_bandwidth_cap,
            commands::storage_cmds::set_battery_mode,
            commands::storage_cmds::set_warn_metered,
            commands::storage_cmds::set_auto_host_public_files,
            commands::storage_cmds::set_network_secret,
            commands::storage_cmds::set_cache_limit,
            commands::storage_cmds::set_full_mirror,
            commands::storage_cmds::purge_unpinned_cache,
            commands::storage_cmds::optimize_database,
            commands::storage_cmds::open_data_dir,
            commands::storage_cmds::get_setting,
            commands::storage_cmds::is_autostart_enabled,
            commands::storage_cmds::set_autostart_enabled,
            commands::storage_cmds::get_cache_directory,
            commands::storage_cmds::pick_cache_directory,
            commands::storage_cmds::set_cache_directory,
            commands::file_cmds::pin_file,
            commands::file_cmds::unpin_file,
            commands::file_cmds::block_file,
            commands::file_cmds::unblock_file,
            commands::file_cmds::list_blocked_files_detailed,
            commands::file_cmds::list_files,
            commands::file_cmds::read_file_bytes,
            commands::file_cmds::save_note,
            commands::file_cmds::upload_file_bytes,
            commands::file_cmds::upload_file_path,
            commands::file_cmds::pick_files_dialog,
            commands::file_cmds::pick_zip_dialog,
            commands::file_cmds::import_zip_bytes,
            commands::file_cmds::import_zip_file,
            commands::file_cmds::batch_delete_files,
            commands::file_cmds::batch_move_files,
            commands::file_cmds::delete_file,
            commands::file_cmds::vote_delete_file,
            commands::file_cmds::unvote_delete_file,
            commands::file_cmds::vote_keep_file,
            commands::file_cmds::unvote_keep_file,
            commands::file_cmds::evict_local_file,
            commands::file_cmds::export_file,
            commands::file_cmds::pick_file_save_dialog,
            commands::file_cmds::download_file_to_downloads,
            commands::file_cmds::open_file_with_default_app,
            commands::file_cmds::move_file,
            commands::file_cmds::rate_file,
            commands::file_cmds::toggle_star,
            commands::file_cmds::report_dangerous,
            commands::file_cmds::get_quarantine_info,
            commands::file_cmds::create_folder,
            commands::file_cmds::list_folders,
            commands::file_cmds::delete_folder,
            commands::peer_cmds::list_peers,
            commands::peer_cmds::get_node_id,
            commands::peer_cmds::get_node_ticket,
            commands::peer_cmds::get_node_addr,
            commands::peer_cmds::connect_peer,
            commands::peer_cmds::get_network_profile,
            commands::peer_cmds::set_network_profile_override,
            commands::peer_cmds::add_ssid_rule,
            commands::peer_cmds::list_ssid_rules,
            commands::peer_cmds::delete_ssid_rule,
            commands::peer_cmds::get_sole_seed_files,
            commands::peer_cmds::refresh_swarm_catalog,
            commands::peer_cmds::get_swarm_version_info,
            commands::peer_cmds::reconnect_swarm,
            commands::peer_cmds::trigger_swarm_discovery,
            commands::peer_cmds::get_rendezvous_topic,
            commands::diagnostic_cmds::run_connection_doctor,
            commands::backup_cmds::export_app_backup,
            commands::backup_cmds::pick_backup_save_dialog,
            commands::backup_cmds::pick_backup_restore_dialog,
            commands::backup_cmds::inspect_app_backup,
            commands::backup_cmds::restore_app_backup,
            commands::backup_cmds::export_folder_zip_preflight,
            commands::backup_cmds::pick_folder_export_save_dialog,
            commands::backup_cmds::export_folder_zip,
            commands::backup_cmds::check_app_update,
            commands::backup_cmds::download_app_update,
            commands::backup_cmds::install_app_update,
            commands::backup_cmds::dismiss_app_update,
            commands::backup_cmds::confirm_app_exit,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;
    use tokio::sync::Notify;

    async fn build_test_app_state() -> (TempDir, Arc<AppState>) {
        let dir = TempDir::new().expect("tempdir");
        let data_dir = dir.path().to_path_buf();
        let db = Arc::new(Database::open(&data_dir.join("p2pstud.db")).expect("open db"));
        let store = IrohEngine::load_store(&data_dir.join("blobs"))
            .await
            .expect("load store");
        let engine = IrohEngine::start_for_test(&data_dir, db.clone(), store.clone())
            .await
            .expect("start test engine");

        let state = Arc::new(AppState::new(
            Arc::new(RwLock::new(Some(engine))),
            Arc::new(RwLock::new(Some(store))),
            db,
            Arc::new(BandwidthTracker::new()),
            data_dir,
            Arc::new(DiskSizeCache::new()),
        ));
        (dir, state)
    }

    #[tokio::test]
    async fn snapshot_helpers_prevent_writer_and_reader_starvation_during_async_io() {
        let _sync_test_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        let (_dir, state) = build_test_app_state().await;
        let simulated_io_duration = Duration::from_millis(200);

        // --- Baseline: holding RwLockReadGuard across async I/O starves writer & follow-up reader ---
        let baseline_started = Arc::new(Notify::new());
        let baseline_started_clone = baseline_started.clone();
        let state_baseline = state.clone();
        let baseline_reader = tokio::spawn(async move {
            let _guard = state_baseline.engine.read().await;
            baseline_started_clone.notify_one();
            tokio::time::sleep(simulated_io_duration).await;
        });
        baseline_started.notified().await;

        let t0 = Instant::now();
        let writer_handle = {
            let state_w = state.clone();
            tokio::spawn(async move {
                let _w = state_w.engine.write().await;
                Instant::now()
            })
        };
        // Give writer a brief moment to enqueue on the write-preferring RwLock
        tokio::time::sleep(Duration::from_millis(10)).await;
        let reader_t0 = Instant::now();
        let reader_handle = {
            let state_r = state.clone();
            tokio::spawn(async move {
                let _r = state_r.engine.read().await;
                Instant::now()
            })
        };
        let baseline_write_elapsed = writer_handle.await.unwrap().duration_since(t0);
        let baseline_read_elapsed = reader_handle.await.unwrap().duration_since(reader_t0);
        baseline_reader.await.unwrap();

        assert!(
            baseline_write_elapsed >= Duration::from_millis(150),
            "Baseline writer should have been blocked by held read guard, got {:?}",
            baseline_write_elapsed
        );
        assert!(
            baseline_read_elapsed >= Duration::from_millis(140),
            "Baseline follow-up reader should have been blocked behind queued writer, got {:?}",
            baseline_read_elapsed
        );

        // --- Post-fix: snapshot_engine() / snapshot_store() drop read guards before async I/O ---
        let io_started = Arc::new(Notify::new());
        let io_started_clone = io_started.clone();
        let state_io = state.clone();
        let slow_io_task = tokio::spawn(async move {
            let engine = state_io
                .snapshot_engine()
                .await
                .expect("engine should be present");
            let store = state_io
                .snapshot_store()
                .await
                .expect("store should be present");
            io_started_clone.notify_one();

            // Simulate slow P2P download / catalog sync / eviction pass
            tokio::time::sleep(simulated_io_duration).await;

            // Confirm cloned Arc-backed handles remain valid after concurrent network switch
            let _ = engine.node_id();
            let _ = store.blobs().status(iroh_blobs::Hash::EMPTY).await;
        });
        io_started.notified().await;

        // Concurrent network switch write lock + follow-up read lock must complete well under 50ms
        let write_start = Instant::now();
        {
            let mut guard = state.engine.write().await;
            if let Some(engine) = guard.as_mut() {
                engine.update_network_alpn(state.db.clone()).await;
            }
        }
        let post_fix_write_elapsed = write_start.elapsed();

        let read_start = Instant::now();
        let snap = state.snapshot_engine().await;
        let post_fix_read_elapsed = read_start.elapsed();
        assert!(snap.is_some());

        let store_write_start = Instant::now();
        {
            let _guard = state.store.write().await;
        }
        let store_write_elapsed = store_write_start.elapsed();

        let store_read_start = Instant::now();
        let store_snap = state.snapshot_store().await;
        let store_read_elapsed = store_read_start.elapsed();
        assert!(store_snap.is_some());

        eprintln!(
            "Lock contention timing — baseline write: {:?}, baseline follow-up read: {:?} | post-fix engine write: {:?}, engine read: {:?}, store write: {:?}, store read: {:?}",
            baseline_write_elapsed,
            baseline_read_elapsed,
            post_fix_write_elapsed,
            post_fix_read_elapsed,
            store_write_elapsed,
            store_read_elapsed
        );

        assert!(
            post_fix_write_elapsed < Duration::from_millis(50),
            "engine.write() waited too long during active async I/O: {:?}",
            post_fix_write_elapsed
        );
        assert!(
            post_fix_read_elapsed < Duration::from_millis(50),
            "snapshot_engine() waited too long during active async I/O: {:?}",
            post_fix_read_elapsed
        );
        assert!(
            store_write_elapsed < Duration::from_millis(50),
            "store.write() waited too long during active async I/O: {:?}",
            store_write_elapsed
        );
        assert!(
            store_read_elapsed < Duration::from_millis(50),
            "snapshot_store() waited too long during active async I/O: {:?}",
            store_read_elapsed
        );

        slow_io_task.await.unwrap();
    }

    #[test]
    fn navigation_guard_blocks_external_dangerous_and_release_localhost_urls() {
        let parse = |s: &str| tauri::Url::parse(s).expect("valid url");

        // Allowed in both debug and release
        for allowed in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/assets/app.js",
            "about:blank",
        ] {
            let u = parse(allowed);
            assert!(is_navigation_url_allowed(&u, false), "release should allow {allowed}");
            assert!(is_navigation_url_allowed(&u, true), "debug should allow {allowed}");
        }

        // Dev server URLs allowed ONLY in debug, strictly blocked in release
        for dev_url in ["http://localhost:5173/", "http://127.0.0.1:5173/index.html"] {
            let u = parse(dev_url);
            assert!(is_navigation_url_allowed(&u, true), "debug should allow {dev_url}");
            assert!(!is_navigation_url_allowed(&u, false), "release MUST block {dev_url}");
        }

        // Strictly blocked in BOTH debug and release
        for blocked in [
            "https://evil.example/phish",
            "http://evil.example/",
            "file:///C:/Windows/win.ini",
            "blob:http://tauri.localhost/1234-5678",
            "data:text/html,<script>alert(1)</script>",
            "javascript:alert(1)",
            "about:srcdoc",
            "http://tauri.localhost:8080/",
            "http://localhost:8080/",
            "http://127.0.0.1:8080/",
        ] {
            let u = parse(blocked);
            assert!(!is_navigation_url_allowed(&u, false), "release MUST block {blocked}");
            assert!(!is_navigation_url_allowed(&u, true), "debug MUST block {blocked}");
        }
    }

    #[tokio::test]
    async fn process_dropped_paths_approves_regular_and_zip_files_and_rejects_directories() {
        let (state, dir) = AppState::new_for_test().await;

        let regular_path = dir.path().join("lecture.pdf");
        std::fs::write(&regular_path, b"pdf-content").expect("write regular file");

        let zip_path = dir.path().join("course-pack.ZIP");
        std::fs::write(&zip_path, b"PK\x03\x04dummy").expect("write zip file");

        let subdir_path = dir.path().join("my_folder");
        std::fs::create_dir_all(&subdir_path).expect("create subdir");

        let missing_path = dir.path().join("missing.txt");

        let payload = process_dropped_paths(
            &state,
            &[
                regular_path.clone(),
                zip_path.clone(),
                subdir_path.clone(),
                missing_path.clone(),
            ],
        );

        assert_eq!(payload.files.len(), 2);
        assert_eq!(payload.files[0].name, "lecture.pdf");
        assert_eq!(payload.files[0].size_bytes, 11);
        assert_eq!(payload.files[1].name, "course-pack.ZIP");
        assert_eq!(payload.files[1].size_bytes, 9);

        assert_eq!(payload.rejected.len(), 2);
        assert!(payload.rejected[0].contains("my_folder") && payload.rejected[0].contains("folder"));
        assert!(payload.rejected[1].contains("missing.txt"));

        // Regular file: approved for ReadUploadFile only (not ReadImportZip).
        let regular_str = regular_path.to_string_lossy().to_string();
        assert!(state.is_path_approved_for(ApprovalPurpose::ReadUploadFile, &regular_str));
        assert!(!state.is_path_approved_for(ApprovalPurpose::ReadImportZip, &regular_str));

        // ZIP archive: approved for both ReadUploadFile and ReadImportZip (single-use pair).
        let zip_str = zip_path.to_string_lossy().to_string();
        assert!(state.is_path_approved_for(ApprovalPurpose::ReadUploadFile, &zip_str));
        assert!(state.is_path_approved_for(ApprovalPurpose::ReadImportZip, &zip_str));

        // Rejected directory & missing path: must NOT be approved.
        let subdir_str = subdir_path.to_string_lossy().to_string();
        let missing_str = missing_path.to_string_lossy().to_string();
        assert!(!state.is_path_approved_for(ApprovalPurpose::ReadUploadFile, &subdir_str));
        assert!(!state.is_path_approved_for(ApprovalPurpose::ReadImportZip, &subdir_str));
        assert!(!state.is_path_approved_for(ApprovalPurpose::ReadUploadFile, &missing_str));
    }
}
