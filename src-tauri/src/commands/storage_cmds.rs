// src-tauri/src/commands/storage_cmds.rs
// Tauri IPC commands for cache quota management, settings, and storage statistics.

use iroh::Watcher;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::commands::sanitize_ipc_error;
use crate::storage::blob_tracker::{delete_blob, oldest_unpinned, total_bytes, total_pinned_bytes};
use crate::AppState;

/// Payload returned to the frontend by `get_storage_stats`.
#[derive(Debug, Serialize, Deserialize)]
pub struct StorageStats {
    /// Total bytes currently stored (pinned + cached).
    pub used_bytes: u64,
    /// Quota ceiling in bytes. `u64::MAX` indicates full-mirror mode.
    pub quota_bytes: u64,
    /// Bytes occupied by pinned (protected) blobs.
    pub pinned_bytes: u64,
    /// Currently connected peer count.
    pub peer_count: usize,
    /// Whether full-mirror mode is active.
    pub full_mirror: bool,
    /// Instantaneous outbound network transfer rate (bytes per second).
    pub upload_bytes_per_sec: u64,
    /// Instantaneous inbound network transfer rate (bytes per second).
    pub download_bytes_per_sec: u64,
    /// Currently running application package version.
    pub current_version: String,
    /// Calculated median software version across all active swarm peers + local node.
    pub swarm_median_version: Option<String>,
    /// Whether swarm connectivity is currently active.
    pub is_online: bool,
    /// Whether connected to a working relay.
    pub relay_connected: bool,
    /// Size of the active SQLite database file on disk.
    #[serde(default)]
    pub db_bytes: u64,
    /// Size of the active SQLite WAL file on disk.
    #[serde(default)]
    pub wal_bytes: u64,
}

/// Swarm connection health and relay status.
#[derive(Debug, Serialize, Deserialize)]
pub struct ConnectionStatus {
    pub is_online: bool,
    pub peer_count: usize,
    pub relay_connected: bool,
    pub relay_url: Option<String>,
}

/// Global application settings.
#[derive(Serialize, Deserialize)]
pub struct AppSettings {
    pub relay_url: String,
    pub cache_limit_bytes: u64,
    pub full_mirror: bool,
    pub node_id: Option<String>,
    pub network_secret: String,
    #[serde(default)]
    pub onboarding_complete: Option<String>,
    #[serde(default)]
    pub bandwidth_cap: Option<String>,
    #[serde(default)]
    pub battery_mode: Option<String>,
    #[serde(default)]
    pub warn_metered: Option<bool>,
    #[serde(default)]
    pub auto_host_public_files: Option<bool>,
}

impl std::fmt::Debug for AppSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppSettings")
            .field("relay_url", &self.relay_url)
            .field("cache_limit_bytes", &self.cache_limit_bytes)
            .field("full_mirror", &self.full_mirror)
            .field("node_id", &self.node_id)
            .field(
                "network_secret",
                &if self.network_secret.trim().is_empty() {
                    "[PUBLIC]"
                } else {
                    "[REDACTED]"
                },
            )
            .field("onboarding_complete", &self.onboarding_complete)
            .field("bandwidth_cap", &self.bandwidth_cap)
            .field("battery_mode", &self.battery_mode)
            .field("warn_metered", &self.warn_metered)
            .field("auto_host_public_files", &self.auto_host_public_files)
            .finish()
    }
}

/// Core implementation of `get_storage_stats` (testable without `tauri::State`).
pub async fn get_storage_stats_inner(state: &AppState) -> Result<StorageStats, String> {
    let (my_id_opt, relay_connected) = match state.snapshot_engine().await {
        Some(engine) => {
            let mut home_status = engine.endpoint.home_relay_status();
            let active_relays = home_status.get();
            (Some(engine.node_id().to_string()), !active_relays.is_empty())
        }
        None => (None, false),
    };

    let (upload_bytes_per_sec, download_bytes_per_sec) = state.bandwidth.get_rates();
    let db = state.db.clone();
    let disk_size_cache = state.disk_size_cache.clone();

    tokio::task::spawn_blocking(move || {
        let db_bytes = total_bytes(&db).map_err(|e| sanitize_ipc_error("Read storage stats", e))?;
        let blob_dir = db.resolve_blob_dir();
        let disk_bytes = disk_size_cache.get_or_trigger_refresh(blob_dir);
        // Reflect actual disk consumption so displayed cache matches Windows Explorer
        let used_bytes = disk_bytes.max(db_bytes);
        let pinned_bytes =
            total_pinned_bytes(&db).map_err(|e| sanitize_ipc_error("Read pinned storage stats", e))?;

        let full_mirror = db
            .get_setting("full_mirror")
            .map_err(|e| sanitize_ipc_error("Read full_mirror setting", e))?
            .unwrap_or_default()
            .eq_ignore_ascii_case("true");

        let quota_bytes: u64 = if full_mirror {
            u64::MAX
        } else {
            db.get_setting("cache_limit_bytes")
                .map_err(|e| sanitize_ipc_error("Read cache_limit_bytes setting", e))?
                .unwrap_or_else(|| "5368709120".to_string())
                .parse()
                .unwrap_or(5_368_709_120)
        };

        let peer_count = match my_id_opt {
            Some(my_id) => {
                let fifteen_mins_ago = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
                    - 900;
                let count: i64 = {
                    let conn = db.lock();
                    conn.query_row(
                        "SELECT COUNT(DISTINCT peer_node_id) FROM file_seeds WHERE peer_node_id != ?1 AND last_seen_at >= ?2",
                        rusqlite::params![&my_id, fifteen_mins_ago],
                        |r| r.get(0),
                    )
                    .unwrap_or(0)
                };
                count.max(0) as usize
            }
            None => 0,
        };

        let is_online = relay_connected || peer_count > 0;
        let current_version = env!("CARGO_PKG_VERSION");
        let version_info =
            crate::storage::blob_tracker::calculate_swarm_median_version(&db, current_version);
        let (db_file_bytes, wal_file_bytes) = db.get_database_sizes();

        Ok(StorageStats {
            used_bytes,
            quota_bytes,
            pinned_bytes,
            peer_count,
            full_mirror,
            upload_bytes_per_sec,
            download_bytes_per_sec,
            current_version: current_version.to_string(),
            swarm_median_version: Some(version_info.median_version),
            is_online,
            relay_connected,
            db_bytes: db_file_bytes,
            wal_bytes: wal_file_bytes,
        })
    })
    .await
    .map_err(|e| sanitize_ipc_error("Read storage stats", e))?
}

/// Return current storage statistics to the frontend.
#[tauri::command]
pub async fn get_storage_stats(state: State<'_, AppState>) -> Result<StorageStats, String> {
    get_storage_stats_inner(&state).await
}

/// Core implementation of `optimize_database` (testable without `tauri::State`).
pub async fn optimize_database_inner(
    db: std::sync::Arc<crate::storage::db::Database>,
) -> Result<u64, String> {
    tokio::task::spawn_blocking(move || {
        db.checkpoint_wal().map_err(|e| sanitize_ipc_error("Optimize database", e))?;
        let _ = db.vacuum_db();
        let (db_bytes, wal_bytes) = db.get_database_sizes();
        Ok(db_bytes + wal_bytes)
    })
    .await
    .map_err(|e| sanitize_ipc_error("Optimize database", e))?
}

/// Checkpoint WAL, truncate temporary journals, and reclaim unused database storage.
#[tauri::command]
pub async fn optimize_database(state: State<'_, AppState>) -> Result<u64, String> {
    optimize_database_inner(state.db.clone()).await
}

/// Return all application configuration settings.
#[tauri::command]
pub async fn get_app_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
    get_app_settings_impl(&state).await
}

pub(crate) async fn get_app_settings_impl(state: &AppState) -> Result<AppSettings, String> {
    let relay_url = state
        .db
        .get_setting("relay_url")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_default();

    let cache_limit_bytes: u64 = state
        .db
        .get_setting("cache_limit_bytes")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_else(|| "5368709120".to_string())
        .parse()
        .unwrap_or(5_368_709_120);

    let full_mirror = state
        .db
        .get_setting("full_mirror")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_default()
        .eq_ignore_ascii_case("true");

    let node_id = state
        .snapshot_engine()
        .await
        .map(|e| e.node_id().to_string());

    let network_secret = state
        .db
        .get_setting("network_secret")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_default();

    let onboarding_complete = state
        .db
        .get_setting("onboarding_complete")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?;

    let bandwidth_cap = state
        .db
        .get_setting("bandwidth_cap")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_else(|| "512kb".to_string());

    let pause_on_battery = state
        .db
        .get_setting("pause_on_battery")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    let battery_mode = state
        .db
        .get_setting("battery_mode")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .unwrap_or_else(|| {
            if pause_on_battery {
                "pause".to_string()
            } else {
                "normal".to_string()
            }
        });

    let warn_metered = state
        .db
        .get_setting("warn_metered")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    let auto_host_public_files = state
        .db
        .get_setting("auto_host_public_files")
        .map_err(|e| sanitize_ipc_error("Load application settings", e))?
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    Ok(AppSettings {
        relay_url,
        cache_limit_bytes,
        full_mirror,
        node_id,
        network_secret,
        onboarding_complete,
        bandwidth_cap: Some(bandwidth_cap),
        battery_mode: Some(battery_mode),
        warn_metered: Some(warn_metered),
        auto_host_public_files: Some(auto_host_public_files),
    })
}

/// Validate a user-supplied relay URL setting (AUDIT-45).
fn validate_relay_setting(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("global")
        || trimmed.eq_ignore_ascii_case("eu")
    {
        return Ok(trimmed.to_string());
    }
    crate::p2p::relay::validate_https_remote_url(trimmed)
        .map_err(|e| format!("Invalid relay URL: {e}"))?;
    Ok(trimmed.to_string())
}

/// Save updated application settings.
#[tauri::command]
pub async fn update_app_settings(
    settings: AppSettings,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let prev_secret = state.db.active_network_secret();
    let requested_secret = settings.network_secret.trim().to_string();
    update_app_settings_impl(&state, settings).await?;
    if requested_secret != prev_secret {
        let _ = app.emit("network-database-switched", ());
    }
    Ok(())
}

pub(crate) async fn update_app_settings_impl(
    state: &AppState,
    settings: AppSettings,
) -> Result<(), String> {
    let valid_relay = validate_relay_setting(&settings.relay_url)?;

    // SECURITY (AUDIT-51, HIGH-4): Switch network database FIRST on a blocking worker thread,
    // pre-warm Argon2id keys off async threads, then remount the P2P router.
    let requested_secret = settings.network_secret.trim().to_string();
    if requested_secret != state.db.active_network_secret() {
        let db_switch = state.db.clone();
        let req_clone = requested_secret.clone();
        tokio::task::spawn_blocking(move || db_switch.switch_network(&req_clone))
            .await
            .map_err(|e| sanitize_ipc_error("Switch network database", e))?
            .map_err(|e| sanitize_ipc_error("Switch network database", e))?;
        let precomputed = crate::p2p::engine::prewarm_enabled_workspace_keys(&state.db).await;
        let mut guard = state.engine.write().await;
        if let Some(engine) = guard.as_mut() {
            engine
                .update_network_alpn_with_keys(state.db.clone(), &precomputed)
                .await;
        }
    }

    state
        .db
        .set_setting("relay_url", &valid_relay)
        .map_err(|e| sanitize_ipc_error("Save application settings", e))?;

    state
        .db
        .set_setting(
            "cache_limit_bytes",
            &settings.cache_limit_bytes.to_string(),
        )
        .map_err(|e| sanitize_ipc_error("Save application settings", e))?;

    state
        .db
        .set_setting("full_mirror", &settings.full_mirror.to_string())
        .map_err(|e| sanitize_ipc_error("Save application settings", e))?;

    if let Some(ref ob) = settings.onboarding_complete {
        state
            .db
            .set_setting("onboarding_complete", ob.trim())
            .map_err(|e| sanitize_ipc_error("Save application settings", e))?;
    }

    if let Some(ref cap) = settings.bandwidth_cap {
        state
            .db
            .set_setting("bandwidth_cap", cap.trim())
            .map_err(|e| sanitize_ipc_error("Save application settings", e))?;
    }

    if let Some(ref mode) = settings.battery_mode {
        let normalized = normalize_battery_mode(mode)?;
        state
            .db
            .set_setting("battery_mode", normalized)
            .map_err(|e| sanitize_ipc_error("Save application settings", e))?;
    }

    if let Some(warn) = settings.warn_metered {
        state
            .db
            .set_setting("warn_metered", &warn.to_string())
            .map_err(|e| sanitize_ipc_error("Save application settings", e))?;
    }

    if let Some(auto_host) = settings.auto_host_public_files {
        state
            .db
            .set_setting("auto_host_public_files", &auto_host.to_string())
            .map_err(|e| sanitize_ipc_error("Save application settings", e))?;
    }

    tracing::info!(?settings, "Updated application settings");
    Ok(())
}

/// Configure whether the local node automatically seeds unvetted public swarm files.
#[tauri::command]
pub async fn set_auto_host_public_files(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_auto_host_public_files_impl(&state, enabled).await
}

pub(crate) async fn set_auto_host_public_files_impl(
    state: &AppState,
    enabled: bool,
) -> Result<(), String> {
    state
        .db
        .set_setting("auto_host_public_files", &enabled.to_string())
        .map_err(|e| sanitize_ipc_error("Save auto-host setting", e))
}

/// Set background bandwidth limit (e.g. "128kb", "512kb", "2mb", "unlimited").
#[tauri::command]
pub async fn set_bandwidth_cap(
    cap: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_bandwidth_cap_impl(&state, cap).await
}

pub(crate) async fn set_bandwidth_cap_impl(state: &AppState, cap: String) -> Result<(), String> {
    state
        .db
        .set_setting("bandwidth_cap", cap.trim())
        .map_err(|e| sanitize_ipc_error("Save bandwidth cap", e))
}

/// Validate and canonicalize a battery-mode string.
fn normalize_battery_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pause" => Ok("pause"),
        "eco" => Ok("eco"),
        "normal" => Ok("normal"),
        other => Err(format!(
            "Unknown battery mode '{other}'. Expected one of: pause, eco, normal."
        )),
    }
}

/// Set the three-way battery behaviour: `pause`, `eco`, or `normal`.
#[tauri::command]
pub async fn set_battery_mode(mode: String, state: State<'_, AppState>) -> Result<(), String> {
    set_battery_mode_impl(&state, mode).await
}

pub(crate) async fn set_battery_mode_impl(state: &AppState, mode: String) -> Result<(), String> {
    let normalized = normalize_battery_mode(&mode)?;
    state
        .db
        .set_setting("battery_mode", normalized)
        .map_err(|e| sanitize_ipc_error("Save battery mode", e))
}

/// Set warn metered connection setting.
#[tauri::command]
pub async fn set_warn_metered(
    warn: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_warn_metered_impl(&state, warn).await
}

pub(crate) async fn set_warn_metered_impl(state: &AppState, warn: bool) -> Result<(), String> {
    state
        .db
        .set_setting("warn_metered", &warn.to_string())
        .map_err(|e| sanitize_ipc_error("Save metered warning setting", e))
}

/// Update the P2P network secret / workspace passphrase and isolate its database.
/// Optionally assigns a local display name when joining/creating a private workspace.
#[tauri::command]
pub async fn set_network_secret(
    secret: String,
    name: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let trimmed = secret.trim().to_string();
    let is_private = !trimmed.is_empty();
    let requested_name = name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    if let Some(ref custom_name) = requested_name {
        crate::storage::db::validate_workspace_name(&trimmed, custom_name)
            .map_err(|e| e.to_string())?;
    }

    let db_switch = state.db.clone();
    let secret_for_switch = trimmed.clone();
    tokio::task::spawn_blocking(move || {
        db_switch.switch_network(&secret_for_switch)?;
        if let Some(custom_name) = requested_name {
            db_switch.set_workspace_name(&secret_for_switch, &custom_name)?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|e| sanitize_ipc_error("Switch network database", e))?
    .map_err(|e| sanitize_ipc_error("Switch network database", e))?;

    // Pre-warm all enabled private workspace keys off async threads, then remount router (HIGH-4, HIGH-6)
    let precomputed = crate::p2p::engine::prewarm_enabled_workspace_keys(&state.db).await;
    {
        let mut guard = state.engine.write().await;
        if let Some(engine) = guard.as_mut() {
            engine
                .update_network_alpn_with_keys(state.db.clone(), &precomputed)
                .await;
        }
    }

    // SECURITY (AUDIT-57, MEDIUM-3): Never emit plaintext network_secret in event payloads.
    let _ = app.emit("network-database-switched", ());
    tracing::info!(is_private, "Switched network secret and isolated database");
    Ok(())
}

/// Update the cache limit quota and optional full-mirror flag.
#[tauri::command]
pub async fn set_cache_limit(
    bytes: Option<u64>,
    full_mirror: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_cache_limit_impl(&state, bytes, full_mirror).await
}

pub(crate) async fn set_cache_limit_impl(
    state: &AppState,
    bytes: Option<u64>,
    full_mirror: Option<bool>,
) -> Result<(), String> {
    if let Some(fm) = full_mirror {
        state
            .db
            .set_setting("full_mirror", &fm.to_string())
            .map_err(|e| sanitize_ipc_error("Save full-mirror setting", e))?;
    }
    if let Some(val) = bytes {
        state
            .db
            .set_setting("cache_limit_bytes", &val.to_string())
            .map_err(|e| sanitize_ipc_error("Save cache limit", e))?;
        tracing::info!(val, "Updated cache limit bytes");
    }
    Ok(())
}

/// Toggle full-mirror mode.
#[tauri::command]
pub async fn set_full_mirror(enabled: bool, state: State<'_, AppState>) -> Result<(), String> {
    set_full_mirror_impl(&state, enabled).await
}

pub(crate) async fn set_full_mirror_impl(state: &AppState, enabled: bool) -> Result<(), String> {
    state
        .db
        .set_setting("full_mirror", &enabled.to_string())
        .map_err(|e| sanitize_ipc_error("Save full-mirror setting", e))?;
    tracing::info!(enabled, "Toggled full mirror mode");
    Ok(())
}

/// Purge all unpinned cached blobs from disk to immediately free space.
/// SECURITY (AUDIT-53): Protects sole-seed files so purging cache never destroys the only copy in the swarm.
#[tauri::command]
pub async fn purge_unpinned_cache(state: State<'_, AppState>) -> Result<u64, String> {
    purge_unpinned_cache_impl(&state).await
}

pub(crate) async fn purge_unpinned_cache_impl(state: &AppState) -> Result<u64, String> {
    let unpinned = oldest_unpinned(&state.db, 10_000)
        .map_err(|e| sanitize_ipc_error("Query unpinned cache", e))?;
    let engine = state
        .snapshot_engine()
        .await
        .ok_or("Iroh engine not yet started")?;
    let our_node_id = engine.node_id().to_string();
    let store = engine.store;

    let sole_seeds: std::collections::HashSet<String> =
        crate::storage::blob_tracker::get_sole_seed_files(&state.db, &our_node_id)
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.hash)
            .collect();

    let blob_dir = state.db.resolve_blob_dir();
    let mut freed_bytes: u64 = 0;
    for blob in unpinned {
        if sole_seeds.contains(&blob.hash) {
            tracing::debug!(hash = %blob.hash, "Skipping sole-seed file during cache purge");
            continue;
        }
        let db_check = state.db.clone();
        let h_check = blob.hash.clone();
        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
            db_check.is_hash_referenced_in_other_workspaces(&h_check)
        })
        .await
        .unwrap_or(true);
        let _ = delete_blob(&state.db, &blob.hash);
        if !referenced_elsewhere {
            let _ = store.tags().delete(blob.hash.as_bytes()).await;
            if let Some(name) = &blob.name {
                let _ = store.tags().delete(name.as_bytes()).await;
            }
            let del_dir = blob_dir.clone();
            let del_hash = blob.hash.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::storage::path_utils::delete_blob_files_from_disk(&del_dir, &del_hash);
            })
            .await;
            freed_bytes += blob.size_bytes;
        }
    }

    // Also clean up any orphaned .data or .obao4 files not in local_blobs
    let cleanup_dir = blob_dir.clone();
    let cleanup_db = state.db.clone();
    if let Ok(Ok(orphaned_freed)) = tokio::task::spawn_blocking(move || {
        crate::storage::path_utils::cleanup_orphaned_disk_blobs(&cleanup_dir, &cleanup_db)
    })
    .await
    {
        freed_bytes += orphaned_freed;
    }

    state.disk_size_cache.mark_dirty();

    tracing::info!(freed_bytes, "Purged unpinned cache (preserving sole-seed files)");
    Ok(freed_bytes)
}

/// Open the local data storage folder in the system file manager.
#[tauri::command]
pub async fn open_data_dir(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| sanitize_ipc_error("Resolve app data directory", e))?;

    #[cfg(target_os = "windows")]
    {
        let explorer_exe = crate::storage::path_utils::resolve_windows_system_exe(&["explorer.exe"])
            .map_err(|e| sanitize_ipc_error("Resolve Windows Explorer", e))?;
        std::process::Command::new(explorer_exe)
            .arg(data_dir)
            .spawn()
            .map_err(|e| sanitize_ipc_error("Open data directory", e))?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(data_dir)
            .spawn()
            .map_err(|e| sanitize_ipc_error("Open data directory", e))?;
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(data_dir)
            .spawn()
            .map_err(|e| sanitize_ipc_error("Open data directory", e))?;
    }

    Ok(())
}


/// Explicit allowlist of non-sensitive settings readable from the WebView (AUDIT-03).
const ALLOWED_READ_SETTINGS: &[&str] = &[
    "onboarding_complete",
    "update_pending",
    "auto_host_public_files",
    "autostart_enabled",
    "bandwidth_cap",
    "battery_mode",
    "warn_metered",
    "theme",
];

/// Retrieve an allowlisted application setting by key.
#[tauri::command]
pub async fn get_setting(key: String, state: State<'_, AppState>) -> Result<Option<String>, String> {
    get_setting_impl(&state, key).await
}

pub(crate) async fn get_setting_impl(
    state: &AppState,
    key: String,
) -> Result<Option<String>, String> {
    if !ALLOWED_READ_SETTINGS.contains(&key.as_str()) {
        return Err(format!("Access denied: setting '{key}' is not readable via generic IPC"));
    }
    state
        .db
        .get_setting(&key)
        .map_err(|e| sanitize_ipc_error("Read application setting", e))
}

/// Check if application is configured to start on PC startup.
/// Works cross-platform on Windows (Registry Run), Linux (XDG Autostart .desktop), and macOS (LaunchAgent).
#[tauri::command]
pub async fn is_autostart_enabled(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch()
        .is_enabled()
        .map_err(|e| sanitize_ipc_error("Check autostart setting", e))
}

/// Enable or disable application start on PC startup.
/// Works cross-platform on Windows (Registry Run), Linux (XDG Autostart .desktop), and macOS (LaunchAgent).
#[tauri::command]
pub async fn set_autostart_enabled(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    if enabled {
        app.autolaunch()
            .enable()
            .map_err(|e| sanitize_ipc_error("Enable autostart", e))?;
        let _ = state.db.set_setting("autostart_enabled", "true");
    } else {
        app.autolaunch()
            .disable()
            .map_err(|e| sanitize_ipc_error("Disable autostart", e))?;
        let _ = state.db.set_setting("autostart_enabled", "false");
    }
    tracing::info!(enabled, "Updated autostart setting");
    Ok(())
}

/// Retrieve the active directory path where cached & seeded blobs are stored on disk.
#[tauri::command]
pub async fn get_cache_directory(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    use tauri::Manager;
    if let Ok(Some(custom)) = state.db.get_setting("custom_blob_dir") {
        if !custom.trim().is_empty() {
            return Ok(custom.trim().to_string());
        }
    }
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| sanitize_ipc_error("Resolve cache directory", e))?;
    Ok(data_dir.join("blobs").to_string_lossy().to_string())
}

/// Open a native OS folder picker to authorize a custom blob cache directory (AUDIT-34).
#[tauri::command]
pub async fn pick_cache_directory(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let handle = rfd::AsyncFileDialog::new()
        .set_title("Select Cache Storage Folder")
        .pick_folder()
        .await;
    if let Some(folder) = handle {
        let path_str = folder.path().to_string_lossy().to_string();
        state.approve_path_for(crate::ApprovalPurpose::WriteCacheDir, &path_str);
        Ok(Some(path_str))
    } else {
        Ok(None)
    }
}

#[cfg(unix)]
fn is_allowed_os_ancestor_symlink(path: &std::path::Path) -> bool {
    let Ok(target) = std::fs::read_link(path) else {
        return false;
    };
    let path_str = path.to_string_lossy();
    let target_str = target.to_string_lossy();
    let target_trimmed = target_str.trim_end_matches('/');
    matches!(
        (path_str.as_ref(), target_trimmed),
        ("/var", "private/var" | "/private/var")
            | ("/tmp", "private/tmp" | "/private/tmp")
            | ("/home", "var/home" | "/var/home")
    )
}

/// Validate a user-selected custom cache directory path (AUDIT-34, TRACK-4).
/// Normalizes with NFC, blocks null bytes, Bidi chars, UNC/SMB paths (including mixed slashes),
/// `..` traversal, user symlinks/junctions on the target or non-OS ancestors, and protected
/// system or credential directories.
pub(crate) fn validate_cache_directory_path(raw: &str) -> Result<std::path::PathBuf, String> {
    use unicode_normalization::UnicodeNormalization;
    let nfc: String = raw.trim().nfc().collect();
    let trimmed = nfc.as_str();
    if trimmed.contains('\0') {
        return Err("Path contains null byte".to_string());
    }
    if trimmed
        .chars()
        .any(|c| crate::storage::path_utils::BIDI_CONTROL_CHARS.contains(&c) || c.is_control())
    {
        return Err("Path contains forbidden control or bidirectional characters".to_string());
    }
    // Reject Windows UNC / extended device paths (`\\server\share`, `\\?\...`, `//server/share`,
    // and mixed-slash variants `\/server\share`, `/\server/share`) before touching the filesystem
    // to prevent outbound SMB/Net-NTLMv2 leaks.
    let slash_norm = trimmed.replace('\\', "/");
    if slash_norm.starts_with("//") {
        return Err(
            "Security restriction: Network/UNC paths are not permitted for cache storage"
                .to_string(),
        );
    }
    let dir = std::path::PathBuf::from(trimmed);
    if !dir.is_absolute() {
        return Err("Custom cache directory must be an absolute path".to_string());
    }
    if dir
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(
            "Directory traversal '..' is not permitted in cache directory path".to_string(),
        );
    }

    let is_canonical_unc = |candidate: &str| -> bool {
        let lower = candidate.to_ascii_lowercase().replace('\\', "/");
        if lower.starts_with("//?/unc/") {
            return true;
        }
        if let Some(rest) = lower.strip_prefix("//?/") {
            let bytes = rest.as_bytes();
            let is_local_drive = bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':';
            return !is_local_drive;
        }
        lower.starts_with("//")
    };

    let is_protected_path = |candidate: &str| -> bool {
        let lower = candidate.to_ascii_lowercase().replace('\\', "/");
        let lower_no_unc = lower.strip_prefix("//?/").unwrap_or(&lower);
        let lower_trimmed = lower_no_unc.trim_end_matches('/');
        let unix_check = if lower_trimmed.starts_with("/private/") {
            &lower_trimmed["/private".len()..]
        } else {
            lower_trimmed
        };
        let is_win_drive_root = lower_trimmed.len() == 2
            && lower_trimmed.as_bytes()[0].is_ascii_alphabetic()
            && lower_trimmed.as_bytes()[1] == b':';
        let win_rel = if lower_trimmed.len() >= 3
            && lower_trimmed.as_bytes()[0].is_ascii_alphabetic()
            && lower_trimmed.as_bytes()[1] == b':'
            && lower_trimmed.as_bytes()[2] == b'/'
        {
            &lower_trimmed[2..]
        } else {
            ""
        };
        const WIN_PROTECTED_SUBPATHS: &[&str] = &[
            "/windows",
            "/program files",
            "/program files (x86)",
            "/programdata",
        ];
        const PROTECTED_PREFIXES: &[&str] = &[
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/boot",
            "/sys",
            "/proc",
            "/dev",
            "/root",
            "/system",
            "/library",
            "/var",
            "/lib",
        ];
        const VAR_ALLOWED_SUBPREFIXES: &[&str] = &["/var/folders/", "/var/tmp/", "/var/home/"];
        let is_var_exempt = VAR_ALLOWED_SUBPREFIXES
            .iter()
            .any(|allowed| unix_check.starts_with(allowed));
        let matches_protected_prefix = PROTECTED_PREFIXES.iter().any(|p| {
            if *p == "/var" && is_var_exempt {
                return false;
            }
            unix_check == *p || unix_check.starts_with(&format!("{p}/"))
        });
        if lower_trimmed.is_empty()
            || is_win_drive_root
            || (!win_rel.is_empty()
                && WIN_PROTECTED_SUBPATHS
                    .iter()
                    .any(|p| win_rel == *p || win_rel.starts_with(&format!("{p}/"))))
            || matches_protected_prefix
            || lower_trimmed.contains("/.ssh")
            || lower_trimmed.contains("/.gnupg")
            || lower_trimmed.contains("/.aws")
        {
            return true;
        }
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            let sr = sys_root.to_ascii_lowercase().replace('\\', "/");
            let sr_trimmed = sr.trim_end_matches('/');
            if !sr_trimmed.is_empty()
                && (lower_trimmed == sr_trimmed
                    || lower_trimmed.starts_with(&format!("{sr_trimmed}/")))
            {
                return true;
            }
        }
        false
    };

    if is_protected_path(trimmed) {
        return Err(
            "Refusing to use a protected system or credential directory for blob cache storage"
                .to_string(),
        );
    }

    // Walk every existing ancestor from root down to `dir` to reject symlinks/junctions
    // (allowing only known OS-level ancestor symlinks on Unix) and verify the resolved
    // canonical path is neither a UNC path nor inside a protected system directory.
    let components: Vec<std::path::Component<'_>> = dir.components().collect();
    let mut cur = std::path::PathBuf::new();
    let mut deepest_existing: Option<(std::path::PathBuf, usize)> = None;
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_final = idx + 1 == components.len();
        if crate::storage::path_utils::is_symlink_or_junction(&cur) {
            let allowed_os_ancestor = {
                #[cfg(unix)]
                {
                    !is_final && is_allowed_os_ancestor_symlink(&cur)
                }
                #[cfg(not(unix))]
                {
                    let _ = is_final;
                    false
                }
            };
            if !allowed_os_ancestor {
                return Err(
                    "Security restriction: Symlinked cache directories are not permitted"
                        .to_string(),
                );
            }
        }
        if std::fs::symlink_metadata(&cur).is_ok() {
            deepest_existing = Some((cur.clone(), idx));
        }
    }
    if let Some((existing, existing_idx)) = deepest_existing {
        let canonical = match existing.canonicalize() {
            Ok(c) => c,
            Err(_) if crate::storage::path_utils::is_symlink_or_junction(&existing) => {
                return Err(
                    "Security restriction: Symlinked cache directories are not permitted"
                        .to_string(),
                );
            }
            Err(e) => {
                return Err(sanitize_ipc_error(
                    "Resolve cache directory ancestor path",
                    e,
                ));
            }
        };
        let canon_str = canonical.to_string_lossy();
        if is_canonical_unc(&canon_str) {
            return Err(
                "Security restriction: Network/UNC paths are not permitted for cache storage"
                    .to_string(),
            );
        }
        let mut resolved = canonical;
        for comp in &components[existing_idx + 1..] {
            resolved.push(comp.as_os_str());
        }
        let resolved_str = resolved.to_string_lossy();
        if is_protected_path(&resolved_str) {
            return Err(
                "Refusing to use a protected system or credential directory for blob cache storage"
                    .to_string(),
            );
        }
    }

    Ok(dir)
}

/// Configure a custom storage location for cache and seeded files (e.g. secondary drive or external SSD).
/// SECURITY (AUDIT-34): Requires native folder-picker approval, blocks UNC/network paths (preventing
/// outbound SMB/NTLM credential leaks), blocks symlinks, and blocks subdirectories of protected system paths.
#[tauri::command]
pub async fn set_cache_directory(
    path: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    set_cache_directory_impl(&state, path).await
}

pub(crate) async fn set_cache_directory_impl(
    state: &AppState,
    path: String,
) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        state
            .db
            .set_setting("custom_blob_dir", "")
            .map_err(|e| sanitize_ipc_error("Reset cache directory", e))?;
        state.disk_size_cache.mark_dirty();
        tracing::info!("Reset cache storage directory to default");
        return Ok("default".to_string());
    }
    if trimmed.contains('\0') {
        return Err("Path contains null byte".to_string());
    }
    // Reject UNC paths before even checking the allowlist.
    if trimmed.replace('\\', "/").starts_with("//") {
        return Err(
            "Security restriction: Network/UNC paths are not permitted for cache storage"
                .to_string(),
        );
    }
    if !state.consume_approved_path_for(crate::ApprovalPurpose::WriteCacheDir, trimmed) {
        return Err("Security restriction: Cache directory must be selected via the native folder picker.".to_string());
    }
    let dir = validate_cache_directory_path(trimmed)?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| sanitize_ipc_error("Create cache storage directory", e))?;
    state
        .db
        .set_setting("custom_blob_dir", trimmed)
        .map_err(|e| sanitize_ipc_error("Save cache storage directory", e))?;
    state.disk_size_cache.mark_dirty();
    tracing::info!(path = %trimmed, "Saved custom cache storage directory (will be used on next start)");
    Ok(trimmed.to_string())
}

/// Set custom relay server URL (AUDIT-45: enforces https:// and rejects private/loopback hosts).
#[tauri::command]
pub async fn set_relay_url(relay_url: String, state: State<'_, AppState>) -> Result<(), String> {
    set_relay_url_impl(&state, relay_url).await
}

pub(crate) async fn set_relay_url_impl(
    state: &AppState,
    relay_url: String,
) -> Result<(), String> {
    let valid_relay = validate_relay_setting(&relay_url)?;
    state
        .db
        .set_setting("relay_url", &valid_relay)
        .map_err(|e| sanitize_ipc_error("Save relay URL", e))?;
    tracing::info!(relay = %valid_relay, "Saved relay URL setting");
    Ok(())
}

/// Retrieve comprehensive swarm connectivity, peer counts, and relay status.
#[tauri::command]
pub async fn get_connection_status(state: State<'_, AppState>) -> Result<ConnectionStatus, String> {
    let (peer_count, iroh_relay_connected, _relay_url) = match state.snapshot_engine().await {
        Some(engine) => {
            let mut home_status = engine.endpoint.home_relay_status();
            let active_relays = home_status.get();
            let is_conn = active_relays.iter().any(|r| r.is_connected());
            let first_relay = active_relays.first().map(|r| r.url().to_string());
            let my_id = engine.node_id().to_string();
            let fifteen_mins_ago = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64 - 900;
            let count: i64 = {
                let conn = state.db.lock();
                conn.query_row(
                    "SELECT COUNT(DISTINCT peer_id) FROM (
                        SELECT peer_node_id AS peer_id, last_seen_at FROM file_seeds
                        UNION
                        SELECT node_id AS peer_id, last_seen_at FROM peer_versions
                    ) WHERE peer_id != ?1 AND last_seen_at >= ?2",
                    rusqlite::params![&my_id, fifteen_mins_ago],
                    |r| r.get(0),
                ).unwrap_or(0)
            };
            (count.max(0) as usize, is_conn, first_relay)
        }
        None => (0, false, None),
    };

    let effective_relay = Some(crate::p2p::relay::EU_RELAY_URL.to_string());

    // If Iroh's internal relay status is connected, or if TCP probe to EU relay succeeds
    let relay_connected = if iroh_relay_connected {
        true
    } else {
        matches!(
            tokio::time::timeout(
                std::time::Duration::from_millis(1500),
                tokio::net::TcpStream::connect("euc1-1.relay.n0.iroh.link:443"),
            )
            .await,
            Ok(Ok(_))
        )
    };

    let is_online = relay_connected || peer_count > 0;

    Ok(ConnectionStatus {
        is_online,
        peer_count,
        relay_connected,
        relay_url: effective_relay,
    })
}

/// Clear all file records from the currently active database.
#[tauri::command]
pub async fn clear_active_database(state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    clear_active_database_impl(&state).await?;
    let _ = app.emit("network-database-switched", ());
    Ok(())
}

pub(crate) async fn clear_active_database_impl(state: &AppState) -> Result<(), String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || db.clear_active_database())
        .await
        .map_err(|e| sanitize_ipc_error("Clear active database", e))?
        .map_err(|e| sanitize_ipc_error("Clear active database", e))?;
    state.disk_size_cache.mark_dirty();
    Ok(())
}

/// Minimize / hide the main application window to the system tray.
#[tauri::command]
pub async fn hide_main_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    Ok(())
}

/// List all known and on-disk network databases.
#[tauri::command]
pub async fn list_network_databases(
    state: State<'_, AppState>,
) -> Result<Vec<crate::storage::db::NetworkDatabaseInfo>, String> {
    list_network_databases_impl(&state).await
}

pub(crate) async fn list_network_databases_impl(
    state: &AppState,
) -> Result<Vec<crate::storage::db::NetworkDatabaseInfo>, String> {
    state
        .db
        .list_network_databases()
        .map_err(|e| sanitize_ipc_error("List network databases", e))
}

/// Switch the active network database and isolate workspace files.
#[tauri::command]
pub async fn switch_network_database(
    secret: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    switch_network_database_impl(&state, secret).await?;
    // SECURITY (AUDIT-57, MEDIUM-3): Never emit plaintext network_secret in event payloads.
    let _ = app.emit("network-database-switched", ());
    Ok(())
}

pub(crate) async fn switch_network_database_impl(
    state: &AppState,
    secret: String,
) -> Result<(), String> {
    let trimmed = secret.trim().to_string();
    let is_private = !trimmed.is_empty();
    let db_switch = state.db.clone();
    tokio::task::spawn_blocking(move || db_switch.switch_network(&trimmed))
        .await
        .map_err(|e| sanitize_ipc_error("Switch network database", e))?
        .map_err(|e| sanitize_ipc_error("Switch network database", e))?;

    // Pre-warm all enabled private workspace keys off async threads, then remount router (HIGH-4, HIGH-6)
    let precomputed = crate::p2p::engine::prewarm_enabled_workspace_keys(&state.db).await;
    {
        let mut guard = state.engine.write().await;
        if let Some(engine) = guard.as_mut() {
            engine
                .update_network_alpn_with_keys(state.db.clone(), &precomputed)
                .await;
        }
    }

    tracing::info!(is_private, "Switched network database");
    Ok(())
}

/// Transfer files between networks (only seedable cached/pinned files; this node becomes owner).
#[tauri::command]
pub async fn transfer_network_files(
    source_secret: String,
    target_secret: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<crate::storage::db::TransferSummary, String> {
    let summary = transfer_network_files_impl(&state, source_secret, target_secret).await?;
    let _ = app.emit("workspace-sync-updated", ());
    Ok(summary)
}

pub(crate) async fn transfer_network_files_impl(
    state: &AppState,
    source_secret: String,
    target_secret: String,
) -> Result<crate::storage::db::TransferSummary, String> {
    let our_node_id = match state.snapshot_engine().await {
        Some(e) => e.node_id().to_string(),
        None => "local_node".to_string(),
    };
    let db_transfer = state.db.clone();
    let summary = tokio::task::spawn_blocking(move || {
        db_transfer.transfer_files_to_network(&source_secret, &target_secret, &our_node_id)
    })
    .await
    .map_err(|e| sanitize_ipc_error("Transfer network files", e))?
    .map_err(|e| sanitize_ipc_error("Transfer network files", e))?;
    Ok(summary)
}

/// Enable or disable background P2P syncing for a specific workspace.
#[tauri::command]
pub async fn set_workspace_sync_enabled(
    secret: String,
    enabled: bool,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Vec<crate::storage::db::NetworkDatabaseInfo>, String> {
    let trimmed = secret.trim().to_string();
    let is_private = !trimmed.is_empty();
    let db_toggle = state.db.clone();
    tokio::task::spawn_blocking(move || db_toggle.set_workspace_sync_enabled(&trimmed, enabled))
        .await
        .map_err(|e| sanitize_ipc_error("Update workspace sync setting", e))?
        .map_err(|e| sanitize_ipc_error("Update workspace sync setting", e))?;

    // Refresh the running IrohEngine router so newly enabled/disabled workspaces take effect immediately.
    let precomputed = crate::p2p::engine::prewarm_enabled_workspace_keys(&state.db).await;
    {
        let mut guard = state.engine.write().await;
        if let Some(engine) = guard.as_mut() {
            engine
                .update_network_alpn_with_keys(state.db.clone(), &precomputed)
                .await;
        }
    }

    let _ = app.emit("workspace-sync-updated", ());
    tracing::info!(
        is_private,
        enabled,
        "Updated workspace background sync state"
    );
    let db_list = state.db.clone();
    tokio::task::spawn_blocking(move || db_list.list_network_databases())
        .await
        .map_err(|e| sanitize_ipc_error("List network databases", e))?
        .map_err(|e| sanitize_ipc_error("List network databases", e))
}

/// Assign or clear (when blank) a local friendly display name for a private workspace.
#[tauri::command]
pub async fn set_workspace_name(
    secret: String,
    name: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Vec<crate::storage::db::NetworkDatabaseInfo>, String> {
    let trimmed_secret = secret.trim().to_string();
    // Validate synchronously first so deterministic user-facing validation errors pass through cleanly.
    let validated = crate::storage::db::validate_workspace_name(&trimmed_secret, &name)
        .map_err(|e| e.to_string())?;
    let has_custom_name = validated.is_some();

    let db_rename = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db_rename.set_workspace_name(&trimmed_secret, &name)?;
        db_rename.list_network_databases()
    })
    .await
    .map_err(|e| sanitize_ipc_error("Update workspace name", e))?
    .map_err(|e| sanitize_ipc_error("Update workspace name", e))
    .inspect(|_| {
        let _ = app.emit("workspace-sync-updated", ());
        tracing::info!(has_custom_name, "Updated private workspace display name");
    })
}

/// Delete a non-active network database.
#[tauri::command]
pub async fn delete_network_database(
    secret: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let _ = delete_network_database_impl(&state, secret).await?;
    let _ = app.emit("workspace-sync-updated", ());
    Ok(())
}

pub(crate) async fn delete_network_database_impl(
    state: &AppState,
    secret: String,
) -> Result<bool, String> {
    let db_del = state.db.clone();
    let secret_del = secret.clone();
    let generation_bumped =
        tokio::task::spawn_blocking(move || db_del.delete_network_database(&secret_del))
            .await
            .map_err(|e| sanitize_ipc_error("Delete network database", e))?
            .map_err(|e| sanitize_ipc_error("Delete network database", e))?;
    if generation_bumped {
        let precomputed = crate::p2p::engine::prewarm_enabled_workspace_keys(&state.db).await;
        {
            let mut guard = state.engine.write().await;
            if let Some(engine) = guard.as_mut() {
                engine
                    .update_network_alpn_with_keys(state.db.clone(), &precomputed)
                    .await;
            }
        }
        // Retry file cleanup now that the old router has shut down and dropped in-flight DB handles (HIGH-5).
        let db_cleanup = state.db.clone();
        let _ = tokio::task::spawn_blocking(move || {
            db_cleanup.remove_network_database_files(&secret);
        })
        .await;
    }
    Ok(generation_bumped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_settings_debug_redacts_network_secret() {
        let settings = AppSettings {
            relay_url: "https://relay.example.com".to_string(),
            cache_limit_bytes: 5_000_000_000,
            full_mirror: false,
            node_id: Some("node123".to_string()),
            network_secret: "super-secret-passphrase-2026".to_string(),
            onboarding_complete: Some("true".to_string()),
            bandwidth_cap: None,
            battery_mode: Some("eco".to_string()),
            warn_metered: Some(true),
            auto_host_public_files: Some(false),
        };
        let debug_str = format!("{:?}", settings);
        assert!(!debug_str.contains("super-secret-passphrase-2026"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn cdc9eec_update_app_settings_switches_network_before_persisting() {
        let (state, _dir) = AppState::new_for_test().await;

        // Seed distinct initial settings in the default public network database.
        let initial = AppSettings {
            relay_url: "default".to_string(),
            cache_limit_bytes: 1_000_000_000,
            full_mirror: false,
            node_id: None,
            network_secret: String::new(),
            onboarding_complete: Some("true".to_string()),
            bandwidth_cap: Some("512kb".to_string()),
            battery_mode: Some("pause".to_string()),
            warn_metered: Some(true),
            auto_host_public_files: Some(false),
        };
        update_app_settings_impl(&state, initial).await.unwrap();

        // Switch to a private network while simultaneously updating settings.
        // Regression from cdc9eec: switch_network must happen BEFORE persisting settings
        // so values never split across the old and new databases.
        let private_settings = AppSettings {
            relay_url: "https://relay.example.org/".to_string(),
            cache_limit_bytes: 2_500_000_000,
            full_mirror: true,
            node_id: None,
            network_secret: "ku-leuven-private-cohort".to_string(),
            onboarding_complete: Some("true".to_string()),
            bandwidth_cap: Some("2mb".to_string()),
            battery_mode: Some("eco".to_string()),
            warn_metered: Some(false),
            auto_host_public_files: Some(true),
        };
        update_app_settings_impl(&state, private_settings)
            .await
            .unwrap();

        assert_eq!(state.db.active_network_secret(), "ku-leuven-private-cohort");
        let loaded_private = get_app_settings_impl(&state).await.unwrap();
        assert_eq!(loaded_private.relay_url, "https://relay.example.org/");
        assert_eq!(loaded_private.cache_limit_bytes, 2_500_000_000);
        assert!(loaded_private.full_mirror);
        assert_eq!(loaded_private.onboarding_complete.as_deref(), Some("true"));
        assert_eq!(loaded_private.bandwidth_cap.as_deref(), Some("2mb"));
        assert_eq!(loaded_private.battery_mode.as_deref(), Some("eco"));
        assert_eq!(loaded_private.warn_metered, Some(false));
        assert_eq!(loaded_private.auto_host_public_files, Some(true));

        // Switch back to the public network and verify its settings were untouched.
        state.db.switch_network("").unwrap();
        let loaded_public = get_app_settings_impl(&state).await.unwrap();
        assert_eq!(loaded_public.relay_url, "default");
        assert_eq!(loaded_public.cache_limit_bytes, 1_000_000_000);
        assert!(!loaded_public.full_mirror);
        assert_eq!(loaded_public.bandwidth_cap.as_deref(), Some("512kb"));
        assert_eq!(loaded_public.battery_mode.as_deref(), Some("pause"));
        assert_eq!(loaded_public.warn_metered, Some(true));
        assert_eq!(loaded_public.auto_host_public_files, Some(false));
    }

    #[tokio::test]
    async fn update_app_settings_rejects_invalid_relay_without_switching_network() {
        let (state, _dir) = AppState::new_for_test().await;

        let bad = AppSettings {
            relay_url: "http://127.0.0.1:8080".to_string(),
            cache_limit_bytes: 5_000_000_000,
            full_mirror: true,
            node_id: None,
            network_secret: "should-not-switch".to_string(),
            onboarding_complete: Some("true".to_string()),
            bandwidth_cap: None,
            battery_mode: None,
            warn_metered: None,
            auto_host_public_files: None,
        };
        let err = update_app_settings_impl(&state, bad).await.unwrap_err();
        assert!(err.contains("Invalid relay URL"), "unexpected error: {err}");
        assert_eq!(state.db.active_network_secret(), "");
    }

    #[tokio::test]
    async fn onboarding_complete_persists_across_private_workspace_switch_and_restart() {
        let (state, dir) = AppState::new_for_test().await;

        // Fresh install reports onboarding_complete = "false"
        let fresh = get_app_settings_impl(&state).await.unwrap();
        assert_eq!(fresh.onboarding_complete.as_deref(), Some("false"));

        // Complete onboarding in the default public workspace
        let completed = AppSettings {
            relay_url: "default".to_string(),
            cache_limit_bytes: 5_000_000_000,
            full_mirror: false,
            node_id: None,
            network_secret: String::new(),
            onboarding_complete: Some("true".to_string()),
            bandwidth_cap: Some("512kb".to_string()),
            battery_mode: Some("pause".to_string()),
            warn_metered: Some(true),
            auto_host_public_files: Some(false),
        };
        update_app_settings_impl(&state, completed).await.unwrap();

        // Switch to a brand-new private workspace (same operation as set_network_secret / switch_network_database)
        state.db.switch_network("private-cohort-98").unwrap();
        let after_switch = get_app_settings_impl(&state).await.unwrap();
        assert_eq!(after_switch.network_secret, "private-cohort-98");
        assert_eq!(after_switch.onboarding_complete.as_deref(), Some("true"));

        // Simulate app restart by reopening Database on the same data_dir
        let reopened_db = crate::storage::db::Database::open(dir.path()).unwrap();
        assert_eq!(reopened_db.active_network_secret(), "private-cohort-98");
        assert_eq!(
            reopened_db
                .get_setting("onboarding_complete")
                .unwrap()
                .as_deref(),
            Some("true")
        );
    }

    #[test]
    fn track4_cache_directory_validation_blocks_unc_mixed_slashes_and_system_dirs() {
        for bad in [
            r"\\attacker\share\blobs",
            "//attacker/share/blobs",
            r"\/attacker\share\blobs",
            r"/\attacker/share/blobs",
            r"\\?\C:\Windows\Temp",
            r"C:\Windows\System32",
            r"C:\Program Files\App",
            r"C:\Program Files (x86)\App",
            r"D:\Program Files\App",
            r"D:\ProgramData\App",
            r"D:\",
            r"C:\Users\alice\.ssh\blobs",
            "/etc/p2pstud",
            "/private/etc",
            "/private/etc/p2pstud",
            "/var",
            "/private/var",
            "/var/log",
            "/var/log/p2pstud",
            "/private/var/log/p2pstud",
            "/var/db/p2pstud",
            "/var/root/blobs",
            "/var/folders/ab/cd/.ssh/blobs",
            "/root/blobs",
            "relative/path",
            r"C:\data\..\Windows",
        ] {
            assert!(
                validate_cache_directory_path(bad).is_err(),
                "validate_cache_directory_path must reject: {bad}"
            );
        }

        // Valid absolute temp directory is accepted (including macOS `/var/folders/...` and `/tmp/...`)
        let tmp = tempfile::tempdir().unwrap();
        let ok_path = tmp.path().join("custom_blobs");
        assert!(
            validate_cache_directory_path(&ok_path.to_string_lossy()).is_ok(),
            "validate_cache_directory_path must accept tempdir child: {}",
            ok_path.display()
        );

        // Defense-in-depth: Database::resolve_blob_dir ignores stored UNC or traversal custom_blob_dir
        let db = crate::storage::db::Database::open(&tmp.path().join("p2pstud.db")).unwrap();
        db.set_setting("custom_blob_dir", r"\\attacker\smb\leak").unwrap();
        assert_eq!(db.resolve_blob_dir(), tmp.path().join("blobs"));
        db.set_setting("custom_blob_dir", r"\/attacker\smb\leak").unwrap();
        assert_eq!(db.resolve_blob_dir(), tmp.path().join("blobs"));
    }

    #[cfg(unix)]
    #[test]
    fn cache_directory_validation_allows_var_exempt_and_tmp_paths() {
        for ok in [
            "/var/folders/ab/cd/T/p2pstud_custom_blobs",
            "/private/var/folders/ab/cd/T/p2pstud_custom_blobs",
            "/var/tmp/p2pstud_custom_blobs",
            "/private/var/tmp/p2pstud_custom_blobs",
            "/var/home/alice/p2pstud_custom_blobs",
            "/tmp/p2pstud_custom_blobs",
        ] {
            assert!(
                validate_cache_directory_path(ok).is_ok(),
                "validate_cache_directory_path must accept allowed Unix path: {ok}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_directory_validation_blocks_user_leaf_ancestor_and_dangling_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real_target = tmp.path().join("real_target");
        std::fs::create_dir(&real_target).unwrap();

        // User-created leaf symlink pointing to a valid directory
        let leaf_link = tmp.path().join("leaf_link");
        std::os::unix::fs::symlink(&real_target, &leaf_link).unwrap();
        assert!(
            validate_cache_directory_path(&leaf_link.to_string_lossy()).is_err(),
            "leaf symlink must be rejected"
        );

        // User-created ancestor symlink pointing to a valid directory
        let under_ancestor_link = leaf_link.join("custom_blobs");
        assert!(
            validate_cache_directory_path(&under_ancestor_link.to_string_lossy()).is_err(),
            "non-OS ancestor symlink must be rejected"
        );

        // User-created symlink pointing to protected /etc
        let etc_link = tmp.path().join("etc_link");
        std::os::unix::fs::symlink("/etc", &etc_link).unwrap();
        assert!(
            validate_cache_directory_path(&etc_link.to_string_lossy()).is_err(),
            "symlink to /etc must be rejected"
        );
        assert!(
            validate_cache_directory_path(&etc_link.join("p2pstud").to_string_lossy()).is_err(),
            "child of symlink to /etc must be rejected"
        );

        // Dangling symlink at leaf and as ancestor
        let dangling_link = tmp.path().join("dangling_link");
        std::os::unix::fs::symlink(tmp.path().join("does_not_exist"), &dangling_link).unwrap();
        assert!(
            validate_cache_directory_path(&dangling_link.to_string_lossy()).is_err(),
            "dangling leaf symlink must be rejected"
        );
        assert!(
            validate_cache_directory_path(&dangling_link.join("custom_blobs").to_string_lossy())
                .is_err(),
            "dangling ancestor symlink must be rejected"
        );
    }

    #[tokio::test]
    async fn purge_unpinned_cache_errors_when_engine_not_started() {
        let (state, _dir) = AppState::new_for_test().await;
        let err = purge_unpinned_cache_impl(&state).await.unwrap_err();
        assert!(
            err.contains("Iroh engine not yet started"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn purge_unpinned_cache_preserves_pinned_and_sole_seed_and_deletes_multi_seed_and_orphans() {
        let (state, dir) = AppState::new_for_test().await;
        let blob_dir = state.db.resolve_blob_dir();
        let store = state.snapshot_store().await.expect("test store");
        let engine = crate::p2p::engine::IrohEngine::start_for_test(
            dir.path(),
            state.db.clone(),
            store.clone(),
        )
        .await
        .expect("start test engine");
        let our_node_id = engine.node_id().to_string();
        *state.engine.write().await = Some(engine);

        let data_dir = blob_dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let seed_blob = |payload: &'static [u8], name: &'static str, is_pinned: bool| {
            let store = store.clone();
            let db = state.db.clone();
            let data_dir = data_dir.clone();
            async move {
                let outcome = store.blobs().add_bytes(payload.to_vec()).await.unwrap();
                let hash = outcome.hash.to_string();
                let haf = outcome.hash_and_format();
                store.tags().set(hash.as_bytes(), haf).await.unwrap();
                store.tags().set(name.as_bytes(), haf).await.unwrap();
                std::fs::write(data_dir.join(format!("{hash}.data")), payload).unwrap();
                crate::storage::blob_tracker::upsert_blob(
                    &db,
                    &hash,
                    Some(name),
                    payload.len() as u64,
                    is_pinned,
                    None,
                )
                .unwrap();
                hash
            }
        };

        // 1. Pinned blob (multi-seed, must survive)
        let pinned_hash = seed_blob(b"pinned-keep-me", "pinned.pdf", true).await;
        crate::storage::blob_tracker::record_peer_seed(&state.db, &pinned_hash, "remote_peer_1")
            .unwrap();

        // 2. Unpinned sole-seed blob (only local node seeds it -> must survive AUDIT-53)
        let sole_hash = seed_blob(b"sole-seed-keep-me", "sole.pdf", false).await;
        crate::storage::blob_tracker::record_peer_seed(&state.db, &sole_hash, &our_node_id)
            .unwrap();

        // 3. Unpinned multi-seed blob (must be deleted from SQLite, iroh-blobs tags, and disk)
        let evict_payload = b"unpinned-multi-seed-delete-me";
        let evict_hash = seed_blob(evict_payload, "evict.pdf", false).await;
        crate::storage::blob_tracker::record_peer_seed(&state.db, &evict_hash, "remote_peer_1")
            .unwrap();

        // 4. Orphaned physical .data file on disk (not in local_blobs -> must be cleaned up)
        let orphan_hash = format!("{:064x}", 0xcafebabeu64);
        let orphan_payload = b"orphaned-disk-blob-bytes";
        let orphan_path = data_dir.join(format!("{orphan_hash}.data"));
        std::fs::write(&orphan_path, orphan_payload).unwrap();

        // Mark disk_size_cache clean before purging to verify mark_dirty() is invoked.
        state.disk_size_cache.refresh_now(blob_dir.clone()).await;
        assert!(!state.disk_size_cache.is_dirty());

        let freed = purge_unpinned_cache_impl(&state).await.unwrap();
        assert_eq!(
            freed,
            (evict_payload.len() + orphan_payload.len()) as u64,
            "freed bytes should include multi-seed unpinned blob + orphaned disk file"
        );
        assert!(
            state.disk_size_cache.is_dirty(),
            "purge_unpinned_cache_impl must mark disk_size_cache dirty"
        );

        // Multi-seed unpinned blob removed from SQLite, iroh-blobs tags (hash + name), and disk.
        assert!(crate::storage::blob_tracker::get_blob(&state.db, &evict_hash)
            .unwrap()
            .is_none());
        assert!(store
            .tags()
            .get(evict_hash.as_bytes())
            .await
            .unwrap()
            .is_none());
        assert!(store
            .tags()
            .get(b"evict.pdf".as_slice())
            .await
            .unwrap()
            .is_none());
        assert!(!data_dir.join(format!("{evict_hash}.data")).exists());

        // Orphaned disk file removed.
        assert!(!orphan_path.exists());

        // Pinned and sole-seed blobs survived in SQLite, tags, and disk.
        for (h, name) in [(&pinned_hash, "pinned.pdf"), (&sole_hash, "sole.pdf")] {
            assert!(
                crate::storage::blob_tracker::get_blob(&state.db, h)
                    .unwrap()
                    .is_some(),
                "{name} must survive purge"
            );
            assert!(
                store.tags().get(h.as_bytes()).await.unwrap().is_some(),
                "{name} hash tag must survive purge"
            );
            assert!(
                data_dir.join(format!("{h}.data")).exists(),
                "{name} disk file must survive purge"
            );
        }
    }

    #[tokio::test]
    async fn get_setting_allowlist_permits_8_keys_and_denies_sensitive_keys() {
        let (state, _dir) = AppState::new_for_test().await;

        // Seed all 8 allowlisted keys + sensitive keys directly in SQLite.
        assert_eq!(ALLOWED_READ_SETTINGS.len(), 8);
        for key in ALLOWED_READ_SETTINGS {
            state
                .db
                .set_setting(key, &format!("val_{key}"))
                .unwrap();
        }
        state.db.set_setting("network_secret", "top-secret").unwrap();
        state
            .db
            .set_setting("update_installer_sig", "deadbeefsig")
            .unwrap();
        state
            .db
            .set_setting("custom_blob_dir", "/tmp/secret_blobs")
            .unwrap();

        // All 8 allowlisted keys succeed.
        for key in ALLOWED_READ_SETTINGS {
            let val = get_setting_impl(&state, (*key).to_string()).await.unwrap();
            assert_eq!(
                val.as_deref(),
                Some(format!("val_{key}").as_str()),
                "allowlisted key '{key}' should be readable"
            );
        }

        // Sensitive and non-allowlisted keys are denied.
        for denied in [
            "network_secret",
            "update_installer_sig",
            "custom_blob_dir",
            "relay_url",
            "unknown_key",
        ] {
            let err = get_setting_impl(&state, denied.to_string())
                .await
                .unwrap_err();
            assert!(
                err.contains("Access denied"),
                "expected access denied for '{denied}', got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn set_cache_directory_requires_single_use_approval_and_supports_default_reset() {
        let (state, _dir) = AppState::new_for_test().await;
        let target_root = tempfile::tempdir().unwrap();
        let custom_dir = target_root.path().join("approved_cache_dir");
        let custom_dir_str = custom_dir.to_string_lossy().to_string();

        // 1. Unapproved path is rejected.
        let err = set_cache_directory_impl(&state, custom_dir_str.clone())
            .await
            .unwrap_err();
        assert!(
            err.contains("native folder picker"),
            "expected folder picker error, got: {err}"
        );
        assert!(!custom_dir.exists());

        // 2. Approved path succeeds once, creates directory, persists setting, and marks cache dirty.
        state
            .disk_size_cache
            .refresh_now(state.db.resolve_blob_dir())
            .await;
        assert!(!state.disk_size_cache.is_dirty());
        state.approve_path_for(crate::ApprovalPurpose::WriteCacheDir, &custom_dir_str);

        let saved = set_cache_directory_impl(&state, custom_dir_str.clone())
            .await
            .unwrap();
        assert_eq!(saved, custom_dir_str);
        assert!(custom_dir.is_dir(), "approved cache directory must be created");
        assert_eq!(
            state.db.get_setting("custom_blob_dir").unwrap().as_deref(),
            Some(custom_dir_str.as_str())
        );
        assert!(state.disk_size_cache.is_dirty());

        // 3. Replaying the same path without a fresh picker approval fails (single-use consumption).
        let replay_err = set_cache_directory_impl(&state, custom_dir_str.clone())
            .await
            .unwrap_err();
        assert!(
            replay_err.contains("native folder picker"),
            "replayed path must be rejected, got: {replay_err}"
        );

        // 4. Empty string resets custom_blob_dir to "" and returns "default", marking cache dirty.
        state
            .disk_size_cache
            .refresh_now(state.db.resolve_blob_dir())
            .await;
        assert!(!state.disk_size_cache.is_dirty());
        let reset = set_cache_directory_impl(&state, "   ".to_string())
            .await
            .unwrap();
        assert_eq!(reset, "default");
        assert_eq!(
            state.db.get_setting("custom_blob_dir").unwrap().as_deref(),
            Some("")
        );
        assert!(state.disk_size_cache.is_dirty());
    }

    #[tokio::test]
    async fn clear_active_database_impl_clears_catalog_and_orphans_and_marks_cache_dirty() {
        let (state, _dir) = AppState::new_for_test().await;
        let blob_dir = state.db.resolve_blob_dir();
        let data_dir = blob_dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let active_hash = format!("{:064x}", 0xaaaau64);
        let other_hash = format!("{:064x}", 0xbbbbu64);
        let active_file = data_dir.join(format!("{active_hash}.data"));
        let other_file = data_dir.join(format!("{other_hash}.data"));

        // Populate another private workspace first.
        switch_network_database_impl(&state, "isolated-workspace".to_string())
            .await
            .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &other_hash,
            Some("other.pdf"),
            100,
            false,
            None,
        )
        .unwrap();
        std::fs::write(&other_file, b"other-bytes").unwrap();

        // Switch back to public workspace and populate catalog + settings + disk file.
        switch_network_database_impl(&state, String::new())
            .await
            .unwrap();
        state.db.set_setting("theme", "midnight").unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &active_hash,
            Some("active.pdf"),
            200,
            false,
            None,
        )
        .unwrap();
        std::fs::write(&active_file, b"active-bytes").unwrap();

        state.disk_size_cache.refresh_now(blob_dir.clone()).await;
        assert!(!state.disk_size_cache.is_dirty());

        clear_active_database_impl(&state).await.unwrap();

        assert!(
            state.disk_size_cache.is_dirty(),
            "clear_active_database_impl must mark disk_size_cache dirty"
        );
        assert!(crate::storage::blob_tracker::get_blob(&state.db, &active_hash)
            .unwrap()
            .is_none());
        assert!(!active_file.exists());
        assert_eq!(
            state.db.get_setting("theme").unwrap().as_deref(),
            Some("midnight")
        );

        // Isolated workspace and its disk blob remain intact.
        assert!(other_file.exists());
        switch_network_database_impl(&state, "isolated-workspace".to_string())
            .await
            .unwrap();
        assert!(crate::storage::blob_tracker::get_blob(&state.db, &other_hash)
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn settings_impl_handlers_persist_and_validate_inputs() {
        let (state, _dir) = AppState::new_for_test().await;

        // set_cache_limit_impl (bytes only, full_mirror only, both)
        set_cache_limit_impl(&state, Some(123_456), None)
            .await
            .unwrap();
        assert_eq!(
            state.db.get_setting("cache_limit_bytes").unwrap().as_deref(),
            Some("123456")
        );
        set_cache_limit_impl(&state, None, Some(true))
            .await
            .unwrap();
        assert_eq!(
            state.db.get_setting("full_mirror").unwrap().as_deref(),
            Some("true")
        );
        set_cache_limit_impl(&state, Some(654_321), Some(false))
            .await
            .unwrap();
        assert_eq!(
            state.db.get_setting("cache_limit_bytes").unwrap().as_deref(),
            Some("654321")
        );
        assert_eq!(
            state.db.get_setting("full_mirror").unwrap().as_deref(),
            Some("false")
        );

        // set_full_mirror_impl
        set_full_mirror_impl(&state, true).await.unwrap();
        assert_eq!(
            state.db.get_setting("full_mirror").unwrap().as_deref(),
            Some("true")
        );

        // set_battery_mode_impl + normalize_battery_mode
        assert_eq!(normalize_battery_mode("  ECO  ").unwrap(), "eco");
        assert_eq!(normalize_battery_mode("Pause").unwrap(), "pause");
        assert_eq!(normalize_battery_mode("NORMAL").unwrap(), "normal");
        assert!(normalize_battery_mode("turbo").is_err());

        set_battery_mode_impl(&state, "  Eco ".to_string())
            .await
            .unwrap();
        assert_eq!(
            state.db.get_setting("battery_mode").unwrap().as_deref(),
            Some("eco")
        );
        let bad_mode_err = set_battery_mode_impl(&state, "invalid_mode".to_string())
            .await
            .unwrap_err();
        assert!(
            bad_mode_err.contains("Unknown battery mode"),
            "unexpected error: {bad_mode_err}"
        );

        // set_bandwidth_cap_impl
        set_bandwidth_cap_impl(&state, "  2mb  ".to_string())
            .await
            .unwrap();
        assert_eq!(
            state.db.get_setting("bandwidth_cap").unwrap().as_deref(),
            Some("2mb")
        );

        // set_warn_metered_impl
        set_warn_metered_impl(&state, false).await.unwrap();
        assert_eq!(
            state.db.get_setting("warn_metered").unwrap().as_deref(),
            Some("false")
        );

        // set_auto_host_public_files_impl
        set_auto_host_public_files_impl(&state, true)
            .await
            .unwrap();
        assert_eq!(
            state
                .db
                .get_setting("auto_host_public_files")
                .unwrap()
                .as_deref(),
            Some("true")
        );

        // set_relay_url_impl (allowed keywords, valid https URL, and rejected invalid URLs)
        for valid in ["", "default", "global", "eu", "https://relay.example.org/"] {
            set_relay_url_impl(&state, valid.to_string()).await.unwrap();
            assert_eq!(
                state.db.get_setting("relay_url").unwrap().as_deref(),
                Some(valid)
            );
        }
        for invalid in [
            "http://relay.example.org/",
            "https://127.0.0.1/",
            "https://localhost/",
            "ftp://relay.example.org/",
        ] {
            let err = set_relay_url_impl(&state, invalid.to_string())
                .await
                .unwrap_err();
            assert!(
                err.contains("Invalid relay URL"),
                "expected Invalid relay URL for '{invalid}', got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn network_database_impl_handlers_list_switch_transfer_and_delete() {
        let (state, _dir) = AppState::new_for_test().await;

        // Switch to private workspace A and seed a transferable blob.
        switch_network_database_impl(&state, "  ws-alpha  ".to_string())
            .await
            .unwrap();
        assert_eq!(state.db.active_network_secret(), "ws-alpha");

        let hash = format!("{:064x}", 0x123456u64);
        crate::storage::blob_tracker::upsert_blob(
            &state.db,
            &hash,
            Some("notes.pdf"),
            512,
            true,
            None,
        )
        .unwrap();

        // Transfer from ws-alpha to default public workspace ("").
        let summary = transfer_network_files_impl(&state, "ws-alpha".to_string(), String::new())
            .await
            .unwrap();
        assert_eq!(summary.transferred_count, 1);

        // List network databases must include both "" and "ws-alpha".
        let list = list_network_databases_impl(&state).await.unwrap();
        assert!(list.iter().any(|n| n.network_secret.is_empty()));
        assert!(list.iter().any(|n| n.network_secret == "ws-alpha"));

        // Deleting the currently active workspace ("ws-alpha") must fail.
        assert!(
            delete_network_database_impl(&state, "ws-alpha".to_string())
                .await
                .is_err()
        );

        // Switch back to public workspace; verify transferred blob arrived.
        switch_network_database_impl(&state, String::new())
            .await
            .unwrap();
        assert!(crate::storage::blob_tracker::get_blob(&state.db, &hash)
            .unwrap()
            .is_some());

        // Now deleting inactive "ws-alpha" succeeds.
        delete_network_database_impl(&state, "ws-alpha".to_string())
            .await
            .unwrap();
        let list_after = list_network_databases_impl(&state).await.unwrap();
        assert!(!list_after.iter().any(|n| n.network_secret == "ws-alpha"));
    }
}
