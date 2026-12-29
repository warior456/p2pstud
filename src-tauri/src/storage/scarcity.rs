// src-tauri/src/storage/scarcity.rs
// Smart Scarcity Replication & SSD Wear Defense background worker.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Local;
use tauri::{AppHandle, Emitter};
use tokio::sync::RwLock;

use crate::p2p::bandwidth::BandwidthTracker;
use crate::p2p::engine::IrohEngine;
use crate::p2p::network_profile::{
    get_background_bandwidth_limit, is_current_lecture_hours, resolve_network_profile,
};
use crate::storage::blob_tracker::{
    add_or_update_resume_queue, add_to_today_write_budget, get_today_write_budget,
    remove_resume_queue, BlobRecord,
};
use crate::storage::db::Database;

pub const DEFAULT_DAILY_WRITE_BUDGET_BYTES: u64 = 3 * 1024 * 1024 * 1024; // 3 GB
pub const SCARCITY_CHECK_INTERVAL_SECS: u64 = 600; // 10 minutes
/// Hard cap used while the device is on battery in Eco mode.
pub const ECO_MAX_BYTES_PER_SEC: u64 = 128 * 1024; // 128 KB/s
/// Minimum spacing between eco-mode replications (one file every 90 seconds).
pub const ECO_MIN_INTERVAL_SECS: u64 = 90;

/// Scarcity replication event emitted to the frontend UI for toast notification.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScarcityReplicatedEvent {
    pub hash: String,
    pub name: Option<String>,
    pub size_bytes: u64,
}

/// Find the most endangered blob in the catalog that is NOT stored locally.
/// Returns Ok(None) if no candidates exist or if all candidates are sufficiently seeded.
pub async fn find_endangered_blob(
    db: &Database,
    engine: &IrohEngine,
) -> Result<Option<BlobRecord>> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let our_node_id = engine.node_id().to_string();
    find_endangered_blob_with_store(db, &engine.store, &our_node_id, now).await
}

/// Deterministic helper for `find_endangered_blob` accepting an explicit `FsStore`,
/// local node ID, and Unix timestamp.
async fn find_endangered_blob_with_store(
    db: &Database,
    store: &iroh_blobs::store::fs::FsStore,
    our_node_id: &str,
    now: i64,
) -> Result<Option<BlobRecord>> {
    if !crate::storage::hosting_worker::is_auto_hosting_allowed(db) {
        tracing::debug!("Scarcity replication skipped: auto-hosting public files is disabled");
        return Ok(None);
    }

    let threshold = now - 300; // Active seeds seen in the last 5 minutes

    let all_blobs = crate::storage::blob_tracker::list_all_blobs(db)?;
    let mut candidates = Vec::new();

    for blob in all_blobs {
        let hash_str = &blob.hash;

        // 1. Skip if already cached locally in the iroh-blobs store
        if let Ok(hash) = hash_str.parse::<iroh_blobs::Hash>() {
            if crate::storage::hosting_worker::is_blob_cached(store, &hash).await {
                continue;
            }
        }

        // 2. Count active online remote seeds
        let online_seeds: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT COUNT(DISTINCT peer_node_id) FROM file_seeds
                 WHERE hash = ?1 AND peer_node_id != ?2 AND last_seen_at > ?3",
                rusqlite::params![hash_str, our_node_id, threshold],
                |r| r.get(0),
            )
            .unwrap_or(0)
        };

        // A file is endangered if exactly 1 peer is online seeding it
        if online_seeds == 1 {
            // Quality penalty (Step 38): Net rating <= -3 is heavily deprioritized
            let is_downvoted = blob.net_rating <= -3;

            // Aging penalty (Step 41): Older than 5 years (`FIVE_YEARS_SECS`) is deprioritized
            let is_ancient = blob
                .catalog_first_seen_at
                .map(|t| now - t > crate::storage::pruning::FIVE_YEARS_SECS)
                .unwrap_or(false);

            let priority_tier = if is_downvoted || is_ancient { 1 } else { 0 };

            candidates.push((priority_tier, online_seeds, blob.size_bytes, blob));
        }
    }

    // Sort: normal priority first, lowest seeds first, smallest file size first as tiebreaker
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    Ok(candidates.into_iter().next().map(|(_, _, _, b)| b))
}

/// Returns `true` when eco mode is active and the minimum 90-second spacing
/// since the last eco-mode replication has not elapsed yet.
fn should_skip_eco_pass(eco_mode: bool, elapsed_since_last: Option<Duration>) -> bool {
    if !eco_mode {
        return false;
    }
    matches!(elapsed_since_last, Some(elapsed) if elapsed < Duration::from_secs(ECO_MIN_INTERVAL_SECS))
}

/// Compute effective background bandwidth cap, clamping to `ECO_MAX_BYTES_PER_SEC` in eco mode.
fn effective_bandwidth_cap(profile_cap: Option<u64>, eco_mode: bool) -> Option<u64> {
    if eco_mode {
        Some(profile_cap.unwrap_or(u64::MAX).min(ECO_MAX_BYTES_PER_SEC))
    } else {
        profile_cap
    }
}

/// Read the configured daily SSD write budget in bytes, falling back to `DEFAULT_DAILY_WRITE_BUDGET_BYTES`.
fn get_daily_write_budget(db: &Database) -> u64 {
    db.get_setting("daily_write_budget_bytes")
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_DAILY_WRITE_BUDGET_BYTES)
}

/// Check whether writing `blob_size` bytes would exceed `daily_budget` given `current_written`.
fn would_exceed_daily_budget(current_written: u64, blob_size: u64, daily_budget: u64) -> bool {
    current_written.saturating_add(blob_size) > daily_budget
}

/// Finalize a completed scarcity download: remove from resume queue, account actual verified
/// bytes against today's SSD write budget, and evict if actual bytes exceed `daily_budget`
/// (e.g. a peer spoofed `size_bytes = 0`). Returns `true` if kept, `false` if evicted.
async fn finalize_scarcity_download(
    db: &Database,
    store: &iroh_blobs::store::fs::FsStore,
    target_blob: &BlobRecord,
    today_key: &str,
    current_written: u64,
    actual_size: u64,
    daily_budget: u64,
) -> bool {
    let _ = remove_resume_queue(db, &target_blob.hash);
    // AUDIT-13: Account daily SSD write budget with actual verified bytes.
    let _ = add_to_today_write_budget(db, today_key, actual_size);
    if would_exceed_daily_budget(current_written, actual_size, daily_budget) {
        tracing::warn!(
            hash = %target_blob.hash,
            reported_size = target_blob.size_bytes,
            actual_size,
            daily_budget,
            "Auto-replicated blob actual size exceeded daily SSD write budget — evicting"
        );
        // SECURITY (AUDIT-38): Persist true verified size_bytes so a peer advertising
        // size_bytes = 0 cannot trigger infinite re-download SSD wear loops.
        {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE local_blobs SET size_bytes = ?1 WHERE hash = ?2",
                rusqlite::params![actual_size as i64, &target_blob.hash],
            );
        }
        let referenced_elsewhere = db.is_hash_referenced_in_other_workspaces(&target_blob.hash);
        if !referenced_elsewhere {
            let _ = store.tags().delete(target_blob.hash.as_bytes()).await;
            if let Some(name) = &target_blob.name {
                let _ = store.tags().delete(name.as_bytes()).await;
            }
            let blob_dir = db.resolve_blob_dir();
            let hash_owned = target_blob.hash.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, &hash_owned);
            })
            .await;
        }
        return false;
    }
    true
}

/// Spawns the Smart Scarcity Replication & SSD Wear Defense background worker.
pub fn spawn_scarcity_worker(
    db: Arc<Database>,
    engine_lock: Arc<RwLock<Option<IrohEngine>>>,
    bandwidth: Arc<BandwidthTracker>,
    app: AppHandle,
    disk_size_cache: Arc<crate::storage::path_utils::DiskSizeCache>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(SCARCITY_CHECK_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_eco_replication: Option<std::time::Instant> = None;
        let mut consecutive_errors: u32 = 0;

        loop {
            interval.tick().await;

            // SECURITY (AUDIT-38): Clone IrohEngine and drop the RwLock read guard immediately
            // so network switches (`engine_lock.write().await`) are never starved by downloads or sleeps.
            let engine = {
                let guard = engine_lock.read().await;
                match guard.as_ref() {
                    Some(e) => e.clone(),
                    None => continue,
                }
            };

            // 0. Battery power check
            if crate::p2p::network_profile::should_pause_on_battery(&db) {
                tracing::debug!("Scarcity worker pass skipped: running on battery power");
                continue;
            }

            // Eco mode keeps protecting scarcity, but only one file at a time and
            // never more than once per 90 seconds at ≤128 KB/s.
            let eco_mode = crate::p2p::network_profile::is_battery_eco_mode(&db);
            if should_skip_eco_pass(eco_mode, last_eco_replication.map(|last| last.elapsed())) {
                tracing::debug!(
                    "Scarcity worker eco pass skipped: waiting for the 90s replication window"
                );
                continue;
            }

            // 1. Network Profile check: Always work, but throttle bandwidth during campus hours on campus networks
            // Offload blocking OS SSID detection (`netsh`/`iwgetid`) to blocking pool (Track 8)
            let db_for_profile = db.clone();
            let (profile, profile_cap) = tokio::task::spawn_blocking(move || {
                let ssid = crate::p2p::network_profile::get_cached_or_detect_ssid();
                let (profile, _) = resolve_network_profile(&db_for_profile, ssid.as_deref());
                let cap = get_background_bandwidth_limit(&db_for_profile, profile);
                (profile, cap)
            })
            .await
            .unwrap_or((
                crate::p2p::network_profile::NetworkProfile::Campus,
                Some(crate::p2p::network_profile::MAX_CAMPUS_BACKGROUND_BPS),
            ));
            // Eco mode clamps the cap further to protect battery life.
            let bandwidth_cap = effective_bandwidth_cap(profile_cap, eco_mode);
            if let Some(cap) = bandwidth_cap {
                tracing::info!(
                    profile = profile.as_str(),
                    is_lecture = is_current_lecture_hours(),
                    cap_kbps = cap / 1024,
                    "Smart scarcity worker active with background bandwidth throttle"
                );
            }

            // 2. Find endangered 1-seed blob
            let target_blob = match find_endangered_blob(&db, &engine).await {
                Ok(Some(blob)) => blob,
                Ok(None) => continue,
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs = (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                    tracing::warn!(consecutive_errors, backoff_secs, "Error inspecting endangered blobs: {err:#}");
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    continue;
                }
            };

            // 3. Daily SSD write budget check
            let today_key = Local::now().format("%Y-%m-%d").to_string();
            let daily_budget = get_daily_write_budget(&db);

            let current_written = get_today_write_budget(&db, &today_key).unwrap_or(0);
            if would_exceed_daily_budget(current_written, target_blob.size_bytes, daily_budget) {
                tracing::warn!(
                    current_written,
                    daily_budget,
                    file_size = target_blob.size_bytes,
                    "Daily SSD write budget reached — skipping auto-replication"
                );
                continue;
            }

            // 4. Peer availability check
            let threshold = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                - 300;

            let seeder_peer_id: Option<String> = {
                let conn = db.lock();
                conn.query_row(
                    "SELECT peer_node_id FROM file_seeds
                     WHERE hash = ?1 AND peer_node_id != ?2 AND last_seen_at > ?3
                     LIMIT 1",
                    rusqlite::params![target_blob.hash, engine.node_id().to_string(), threshold],
                    |r| r.get(0),
                )
                .ok()
            };

            let Some(peer_str) = seeder_peer_id else {
                continue; // No online peer available to download from
            };

            let Ok(seeder_node_id) = peer_str.parse::<iroh::EndpointId>() else {
                continue;
            };

            let Ok(target_hash) = target_blob.hash.parse::<iroh_blobs::Hash>() else {
                continue;
            };

            // Eco mode: remember this attempt so the next one waits at least 90 s.
            if eco_mode {
                last_eco_replication = Some(std::time::Instant::now());
            }

            tracing::info!(
                hash = %target_blob.hash,
                name = ?target_blob.name,
                seeder = %seeder_node_id,
                size = target_blob.size_bytes,
                "Auto-replicating endangered 1-seed course file to protect scarcity"
            );

            // 5. Track in Transfer Resume Queue
            let _ = add_or_update_resume_queue(
                &db,
                &target_blob.hash,
                target_blob.name.as_deref(),
                target_blob.size_bytes,
                0,
                Some(&peer_str),
            );

            // 6. Streaming download with Bao/BLAKE3 verification and bandwidth throttling.
            // AUDIT-13: Avoid buffering the full blob into RAM via get_bytes() (prevents OOM),
            // and measure actual stored bytes from FsStore status rather than trusting catalog size_bytes.
            let download_res = async {
                let start_time = tokio::time::Instant::now();
                crate::p2p::sync::ensure_private_swarm_auth(&engine.endpoint, &db, seeder_node_id).await;
                let downloader = engine.store.downloader(&engine.endpoint);
                tokio::time::timeout(
                    Duration::from_secs(120),
                    downloader.download(target_hash, vec![seeder_node_id]),
                )
                .await
                .map_err(|_| anyhow::anyhow!("Scarcity download timed out"))??;

                let actual_size = crate::storage::hosting_worker::get_cached_blob_size(
                    &engine.store,
                    &target_hash,
                )
                .await
                .ok_or_else(|| anyhow::anyhow!("Auto-replicated blob not complete in local store"))?;

                // If bandwidth cap is active (e.g. 128 KB/s on campus during lecture hours),
                // throttle pace to enforce average rate limit.
                if let Some(cap_bps) = bandwidth_cap {
                    if cap_bps > 0 {
                        let total_bytes = actual_size;
                        let target_duration = Duration::from_secs_f64(total_bytes as f64 / cap_bps as f64);
                        let elapsed = start_time.elapsed();
                        if elapsed < target_duration {
                            let remaining = target_duration - elapsed;
                            let steps = 10.max((remaining.as_millis() / 100) as usize);
                            let sleep_step = remaining / (steps as u32);
                            let bytes_per_step = total_bytes / (steps as u64);
                            let mut remaining_bytes = total_bytes;

                            for _ in 0..steps {
                                let chunk = bytes_per_step.min(remaining_bytes);
                                bandwidth.record_download(chunk);
                                remaining_bytes = remaining_bytes.saturating_sub(chunk);
                                tokio::time::sleep(sleep_step).await;
                            }
                            if remaining_bytes > 0 {
                                bandwidth.record_download(remaining_bytes);
                            }
                        } else {
                            bandwidth.record_download(actual_size);
                        }
                    } else {
                        bandwidth.record_download(actual_size);
                    }
                } else {
                    bandwidth.record_download(actual_size);
                }

                Ok::<u64, anyhow::Error>(actual_size)
            }
            .await;

            match download_res {
                Ok(actual_size) => {
                    if !finalize_scarcity_download(
                        &db,
                        &engine.store,
                        &target_blob,
                        &today_key,
                        current_written,
                        actual_size,
                        daily_budget,
                    )
                    .await
                    {
                        disk_size_cache.mark_dirty();
                        continue;
                    }
                    disk_size_cache.mark_dirty();

                    // Emit toast event to frontend
                    let _ = app.emit(
                        "scarcity-replicated",
                        ScarcityReplicatedEvent {
                            hash: target_blob.hash.clone(),
                            name: target_blob.name.clone(),
                            size_bytes: target_blob.size_bytes,
                        },
                    );

                    consecutive_errors = 0;
                    tracing::info!(
                        hash = %target_blob.hash,
                        name = ?target_blob.name,
                        "Successfully replicated endangered blob — swarm scarcity strengthened"
                    );
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs = (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                    tracing::warn!(hash = %target_blob.hash, consecutive_errors, backoff_secs, "Scarcity replication failed: {e:#}");
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::blob_tracker::{get_blob, upsert_blob};
    use tempfile::TempDir;

    async fn make_test_env() -> (TempDir, Database, iroh_blobs::store::fs::FsStore) {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test_scarcity.db")).unwrap();
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();
        (dir, db, store)
    }

    fn insert_seed(db: &Database, hash: &str, peer_node_id: &str, last_seen_at: i64) {
        let conn = db.lock();
        conn.execute(
            "INSERT OR REPLACE INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![hash, peer_node_id, last_seen_at],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn test_find_endangered_blob_selects_one_seed_and_skips_cached_or_multi_seed() {
        let (_dir, db, store) = make_test_env().await;
        let now = 2_000_000_000i64;
        let our_node_id = "our_local_node";

        // Public swarm without opt-in must skip scarcity replication
        let hash_one_small = iroh_blobs::Hash::new(b"one-seed-small").to_hex().to_string();
        upsert_blob(&db, &hash_one_small, Some("small.pdf"), 1_000, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_one_small, "peer_1", now - 30);
        assert!(
            find_endangered_blob_with_store(&db, &store, our_node_id, now)
                .await
                .unwrap()
                .is_none(),
            "Auto-hosting disabled in public swarm must return None"
        );

        // Enable auto-hosting via private cohort secret
        db.set_setting("network_secret", "cs101-cohort").unwrap();

        // Add a cached 1-seed blob (already in FsStore — must be skipped even though smaller)
        let cached_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(b"tiny"))
            .await
            .unwrap();
        let hash_cached = cached_tag.hash.to_hex().to_string();
        upsert_blob(&db, &hash_cached, Some("cached.pdf"), 4, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_cached, "peer_1", now - 10);

        // Add a 0-seed blob (stale seed older than 300s — not endangered/downloadable)
        let hash_stale = iroh_blobs::Hash::new(b"stale-seed").to_hex().to_string();
        upsert_blob(&db, &hash_stale, Some("stale.pdf"), 50, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_stale, "peer_1", now - 600);

        // Add a 2-seed blob (healthy — must be skipped)
        let hash_two_seeds = iroh_blobs::Hash::new(b"two-seeds").to_hex().to_string();
        upsert_blob(&db, &hash_two_seeds, Some("healthy.pdf"), 100, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_two_seeds, "peer_1", now - 20);
        insert_seed(&db, &hash_two_seeds, "peer_2", now - 20);

        // Add a larger 1-seed blob (should lose size tiebreaker to hash_one_small)
        let hash_one_large = iroh_blobs::Hash::new(b"one-seed-large").to_hex().to_string();
        upsert_blob(&db, &hash_one_large, Some("large.pdf"), 5_000, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_one_large, "peer_1", now - 20);
        // Self-seed must not count as a remote seed
        insert_seed(&db, &hash_one_large, our_node_id, now - 5);

        let selected = find_endangered_blob_with_store(&db, &store, our_node_id, now)
            .await
            .unwrap()
            .expect("Expected 1-seed endangered blob");
        assert_eq!(selected.hash, hash_one_small);
    }

    #[tokio::test]
    async fn test_find_endangered_blob_deprioritizes_downvoted_and_ancient() {
        let (_dir, db, store) = make_test_env().await;
        db.set_setting("auto_host_public_files", "true").unwrap();
        let now = 2_000_000_000i64;
        let our_node_id = "our_local_node";

        // Smallest blob, but heavily downvoted (net_rating = -3) -> priority tier 1
        let hash_downvoted = iroh_blobs::Hash::new(b"downvoted").to_hex().to_string();
        upsert_blob(&db, &hash_downvoted, Some("bad.pdf"), 100, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_downvoted, "peer_1", now - 10);
        {
            let conn = db.lock();
            for i in 0..3 {
                conn.execute(
                    "INSERT INTO file_ratings (hash, voter_node_id, rating, voted_at) VALUES (?1, ?2, -1, ?3)",
                    rusqlite::params![&hash_downvoted, format!("voter_{i}"), now - 10],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1 WHERE hash = ?2",
                rusqlite::params![now - 100, &hash_downvoted],
            )
            .unwrap();
        }

        // Second smallest blob, but ancient (> 5 years = 157,766,400s) -> priority tier 1
        let hash_ancient = iroh_blobs::Hash::new(b"ancient").to_hex().to_string();
        upsert_blob(&db, &hash_ancient, Some("old.pdf"), 200, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_ancient, "peer_1", now - 10);
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1 WHERE hash = ?2",
                rusqlite::params![now - 157_766_401, &hash_ancient],
            )
            .unwrap();
        }

        // Larger normal blob (rating 0, recent) -> priority tier 0 (must win over smaller penalized blobs)
        let hash_normal = iroh_blobs::Hash::new(b"normal").to_hex().to_string();
        upsert_blob(&db, &hash_normal, Some("fresh.pdf"), 10_000, false, Some("peer_1")).unwrap();
        insert_seed(&db, &hash_normal, "peer_1", now - 10);
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1 WHERE hash = ?2",
                rusqlite::params![now - 100, &hash_normal],
            )
            .unwrap();
        }

        let selected = find_endangered_blob_with_store(&db, &store, our_node_id, now)
            .await
            .unwrap()
            .expect("Expected normal-priority blob");
        assert_eq!(selected.hash, hash_normal);

        // Once normal blob is no longer 1-seed (gains a second seed), fallback selects smallest tier-1 blob
        insert_seed(&db, &hash_normal, "peer_2", now - 5);
        let fallback = find_endangered_blob_with_store(&db, &store, our_node_id, now)
            .await
            .unwrap()
            .expect("Expected deprioritized fallback blob");
        assert_eq!(fallback.hash, hash_downvoted);
    }

    #[test]
    fn test_eco_mode_throttling_and_bandwidth_cap() {
        // Non-eco mode never skips regardless of elapsed duration
        assert!(!should_skip_eco_pass(false, None));
        assert!(!should_skip_eco_pass(false, Some(Duration::from_secs(1))));

        // Eco mode allows first run (None) and runs >= 90s, skips < 90s
        assert!(!should_skip_eco_pass(true, None));
        assert!(should_skip_eco_pass(true, Some(Duration::from_secs(0))));
        assert!(should_skip_eco_pass(
            true,
            Some(Duration::from_secs(ECO_MIN_INTERVAL_SECS - 1))
        ));
        assert!(!should_skip_eco_pass(
            true,
            Some(Duration::from_secs(ECO_MIN_INTERVAL_SECS))
        ));

        // Bandwidth cap clamping in eco mode
        assert_eq!(effective_bandwidth_cap(None, false), None);
        assert_eq!(effective_bandwidth_cap(Some(512 * 1024), false), Some(512 * 1024));
        assert_eq!(
            effective_bandwidth_cap(None, true),
            Some(ECO_MAX_BYTES_PER_SEC)
        );
        assert_eq!(
            effective_bandwidth_cap(Some(512 * 1024), true),
            Some(ECO_MAX_BYTES_PER_SEC)
        );
        assert_eq!(
            effective_bandwidth_cap(Some(64 * 1024), true),
            Some(64 * 1024)
        );
    }

    #[test]
    fn test_daily_write_budget_limits() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test_budget.db")).unwrap();

        // Default 3 GB
        assert_eq!(get_daily_write_budget(&db), DEFAULT_DAILY_WRITE_BUDGET_BYTES);

        // Custom setting
        db.set_setting("daily_write_budget_bytes", "1048576").unwrap();
        assert_eq!(get_daily_write_budget(&db), 1_048_576);

        // Invalid setting falls back to default
        db.set_setting("daily_write_budget_bytes", "not-a-number").unwrap();
        assert_eq!(get_daily_write_budget(&db), DEFAULT_DAILY_WRITE_BUDGET_BYTES);

        // Boundary and saturating overflow checks
        assert!(!would_exceed_daily_budget(500, 500, 1000));
        assert!(would_exceed_daily_budget(500, 501, 1000));
        assert!(would_exceed_daily_budget(u64::MAX, 10, u64::MAX - 1));
    }

    #[tokio::test]
    async fn test_finalize_scarcity_download_evicts_spoofed_zero_size_over_budget() {
        let (_dir, db, store) = make_test_env().await;
        let today_key = "2026-12-17";

        // Store a real blob and create matching physical disk files in db.resolve_blob_dir()
        let payload = vec![0xABu8; 4096];
        let tag_info = store
            .blobs()
            .add_bytes(bytes::Bytes::from(payload.clone()))
            .await
            .unwrap();
        let hash_and_fmt = iroh_blobs::HashAndFormat::raw(tag_info.hash);
        let hash = tag_info.hash.to_hex().to_string();
        let _ = store.tags().set(hash.as_bytes(), hash_and_fmt).await;
        let _ = store.tags().set("spoofed.pdf".as_bytes(), hash_and_fmt).await;

        let blob_data_dir = db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).unwrap();
        let disk_data = blob_data_dir.join(format!("{hash}.data"));
        let disk_obao = blob_data_dir.join(format!("{hash}.obao4"));
        std::fs::write(&disk_data, &payload).unwrap();
        std::fs::write(&disk_obao, b"outboard").unwrap();

        // Peer advertised spoofed size_bytes = 0 in catalog
        upsert_blob(&db, &hash, Some("spoofed.pdf"), 0, false, Some("evil_peer")).unwrap();
        add_or_update_resume_queue(&db, &hash, Some("spoofed.pdf"), 0, 0, Some("evil_peer")).unwrap();
        let target_blob = get_blob(&db, &hash).unwrap().unwrap();

        // Budget is 2048 bytes, current_written = 0, actual_size = 4096 -> must evict
        let kept = finalize_scarcity_download(&db, &store, &target_blob, today_key, 0, 4096, 2048).await;
        assert!(!kept, "Spoofed size_bytes=0 blob exceeding daily budget must be evicted");

        // True verified size must be persisted in local_blobs to block infinite re-download loops
        let updated = get_blob(&db, &hash).unwrap().unwrap();
        assert_eq!(updated.size_bytes, 4096);

        // Write budget must record the actual verified bytes written
        assert_eq!(get_today_write_budget(&db, today_key).unwrap(), 4096);

        // Physical blob files must be removed from disk
        assert!(!disk_data.exists(), ".data file must be deleted on eviction");
        assert!(!disk_obao.exists(), ".obao4 file must be deleted on eviction");

        // Resume queue entry must be removed
        let resume_count: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM transfer_resume_queue WHERE hash = ?1",
                rusqlite::params![&hash],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(resume_count, 0);

        // Within-budget download must be kept and leave files intact
        let ok_hash = iroh_blobs::Hash::new(b"within-budget").to_hex().to_string();
        let ok_disk = blob_data_dir.join(format!("{ok_hash}.data"));
        std::fs::write(&ok_disk, b"small").unwrap();
        upsert_blob(&db, &ok_hash, Some("ok.pdf"), 512, false, Some("good_peer")).unwrap();
        let ok_blob = get_blob(&db, &ok_hash).unwrap().unwrap();

        let kept_ok =
            finalize_scarcity_download(&db, &store, &ok_blob, today_key, 4096, 512, 10_000).await;
        assert!(kept_ok, "Within-budget blob must be kept");
        assert!(ok_disk.exists(), "Within-budget disk file must remain intact");
        assert_eq!(get_today_write_budget(&db, today_key).unwrap(), 4608);
    }
}
