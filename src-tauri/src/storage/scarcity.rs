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
use crate::p2p::sync::{broadcast_catalog_event_with_db, SyncMessage};
use crate::storage::blob_tracker::{
    add_or_update_resume_queue, add_to_today_write_budget, get_today_write_budget,
    mark_blob_local, remove_resume_queue, BlobRecord,
};
use crate::storage::db::Database;

pub const DEFAULT_DAILY_WRITE_BUDGET_BYTES: u64 = 3 * 1024 * 1024 * 1024; // 3 GB
pub const SCARCITY_CHECK_INTERVAL_SECS: u64 = 600; // 10 minutes
/// Hard cap used while the device is on battery in Eco mode.
pub const ECO_MAX_BYTES_PER_SEC: u64 = 128 * 1024; // 128 KB/s
/// Minimum spacing between eco-mode replications (one file every 90 seconds).
pub const ECO_MIN_INTERVAL_SECS: u64 = 90;
/// Maximum duration for any single post-download bandwidth pacing sleep (60 seconds).
pub const MAX_SCARCITY_THROTTLE_SLEEP_SECS: u64 = 60;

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
    let start_gen = db.network_generation();
    let (blob, _) =
        find_endangered_blob_and_cached_bytes(db, store, our_node_id, now, start_gen).await?;
    Ok(blob)
}

/// Find the most endangered 1-seed blob while also summing verified cached bytes in `store`
/// for the active workspace (guarded by `start_gen`).
async fn find_endangered_blob_and_cached_bytes(
    db: &Database,
    store: &iroh_blobs::store::fs::FsStore,
    our_node_id: &str,
    now: i64,
    start_gen: u64,
) -> Result<(Option<BlobRecord>, u64)> {
    let Some(blobs_res) = db.run_for_generation(start_gen, || -> Result<Option<Vec<BlobRecord>>> {
        if !crate::storage::hosting_worker::is_auto_hosting_allowed(db) {
            return Ok(None);
        }
        Ok(Some(crate::storage::blob_tracker::list_all_blobs(db)?))
    }) else {
        return Ok((None, 0));
    };

    let Some(all_blobs) = blobs_res? else {
        tracing::debug!("Scarcity replication skipped: auto-hosting public files is disabled");
        return Ok((None, 0));
    };

    let threshold = now - 300; // Active seeds seen in the last 5 minutes
    let mut current_cached_bytes = 0u64;
    let mut uncached_blobs = Vec::new();

    for blob in all_blobs {
        if db.network_generation() != start_gen {
            return Ok((None, 0));
        }
        // 1. Skip if already cached locally in the iroh-blobs store, accounting verified bytes
        if let Ok(hash) = blob.hash.parse::<iroh_blobs::Hash>() {
            if let Some(actual_size) =
                crate::storage::hosting_worker::get_cached_blob_size(store, &hash).await
            {
                current_cached_bytes = current_cached_bytes.saturating_add(actual_size);
                continue;
            }
        }
        uncached_blobs.push(blob);
    }

    if uncached_blobs.is_empty() {
        return Ok((None, current_cached_bytes));
    }

    if db.network_generation() != start_gen {
        return Ok((None, 0));
    }

    // 2. Count active online remote seeds for all blobs in a single grouped SQL query (eliminates N+1 scans).
    let Some(online_seeds_by_hash) = db.with_conn_for_gen(start_gen, |conn| {
        let mut counts = std::collections::HashMap::<String, i64>::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT hash, COUNT(DISTINCT peer_node_id) FROM file_seeds
             WHERE peer_node_id != ?1 AND last_seen_at > ?2
             GROUP BY hash",
        ) {
            if let Ok(rows) = stmt.query_map(rusqlite::params![our_node_id, threshold], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for (hash, count) in rows.flatten() {
                    counts.insert(hash, count);
                }
            }
        }
        counts
    }) else {
        return Ok((None, 0));
    };

    let mut candidates = Vec::new();
    for blob in uncached_blobs {
        let online_seeds = online_seeds_by_hash.get(&blob.hash).copied().unwrap_or(0);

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

    Ok((
        candidates.into_iter().next().map(|(_, _, _, b)| b),
        current_cached_bytes,
    ))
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

/// Read the configured cache quota in bytes for scarcity replication.
/// Returns `u64::MAX` when `full_mirror` mode is enabled.
fn get_scarcity_cache_limit(db: &Database) -> u64 {
    let full_mirror = db
        .get_setting("full_mirror")
        .ok()
        .flatten()
        .unwrap_or_default()
        .eq_ignore_ascii_case("true");
    if full_mirror {
        return u64::MAX;
    }
    db.get_setting("cache_limit_bytes")
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_368_709_120) // 5 GB default
}

/// Check whether storing `blob_size` bytes would exceed `cache_limit` when not in full-mirror mode.
fn would_exceed_cache_limit(current_cached_bytes: u64, blob_size: u64, cache_limit: u64) -> bool {
    cache_limit < u64::MAX && current_cached_bytes.saturating_add(blob_size) > cache_limit
}

struct ScarcityQuotaSnapshot<'a> {
    today_key: &'a str,
    current_written: u64,
    daily_budget: u64,
    current_cached_bytes: u64,
    cache_limit: u64,
}

/// Finalize a completed scarcity download: remove from resume queue, account actual verified
/// bytes against today's SSD write budget, enforce both daily write budget and `cache_limit_bytes`,
/// and when kept mark the blob local (`written_at`), persist verified `size_bytes`, and remove
/// `catalog_entry_senders`. Returns `true` if kept, `false` if evicted or aborted on workspace switch.
async fn finalize_scarcity_download(
    db: &Arc<Database>,
    start_gen: u64,
    store: &iroh_blobs::store::fs::FsStore,
    target_blob: &BlobRecord,
    actual_size: u64,
    quota: ScarcityQuotaSnapshot<'_>,
) -> bool {
    if db.network_generation() != start_gen {
        return false;
    }
    let hash_lower = target_blob.hash.to_ascii_lowercase();

    let accounted = db.run_for_generation(start_gen, || {
        let _ = remove_resume_queue(db, &hash_lower);
        // AUDIT-13: Account daily SSD write budget with actual verified bytes.
        let _ = add_to_today_write_budget(db, quota.today_key, actual_size);
    });
    if accounted.is_none() {
        return false;
    }

    let exceeds_daily =
        would_exceed_daily_budget(quota.current_written, actual_size, quota.daily_budget);
    let exceeds_cache =
        would_exceed_cache_limit(quota.current_cached_bytes, actual_size, quota.cache_limit);

    if exceeds_daily || exceeds_cache {
        tracing::warn!(
            hash = %target_blob.hash,
            reported_size = target_blob.size_bytes,
            actual_size,
            daily_budget = quota.daily_budget,
            cache_limit = quota.cache_limit,
            exceeds_daily,
            exceeds_cache,
            "Auto-replicated blob actual size exceeded daily SSD write budget or cache quota — evicting"
        );
        // SECURITY (AUDIT-38): Persist true verified size_bytes so a peer advertising
        // size_bytes = 0 cannot trigger infinite re-download SSD wear loops.
        let Some(blob_dir) = db.run_for_generation(start_gen, || {
            {
                let conn = db.lock();
                let _ = conn.execute(
                    "UPDATE local_blobs SET size_bytes = ?1 WHERE hash = ?2",
                    rusqlite::params![actual_size as i64, &hash_lower],
                );
            }
            db.resolve_blob_dir()
        }) else {
            return false;
        };

        let db_check = Arc::clone(db);
        let hash_check = hash_lower.clone();
        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
            db_check.is_hash_referenced_in_other_workspaces(&hash_check)
        })
        .await
        .unwrap_or(true);

        if db.network_generation() != start_gen {
            return false;
        }
        if !referenced_elsewhere {
            let _ = store.tags().delete(target_blob.hash.as_bytes()).await;
            if let Some(name) = &target_blob.name {
                let _ = store.tags().delete(name.as_bytes()).await;
            }
            let hash_owned = hash_lower;
            let _ = tokio::task::spawn_blocking(move || {
                crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, &hash_owned);
            })
            .await;
        }
        return false;
    }

    // Kept: mark blob locally present (`written_at > 0`), persist verified `size_bytes`,
    // and remove any `catalog_entry_senders` row so eviction/seeding accounting stays accurate.
    let recorded = db.run_for_generation(start_gen, || {
        let _ = mark_blob_local(db, &hash_lower);
        let conn = db.lock();
        if actual_size > 0 {
            let _ = conn.execute(
                "UPDATE local_blobs SET size_bytes = ?1 WHERE hash = ?2",
                rusqlite::params![actual_size as i64, &hash_lower],
            );
        }
        let _ = conn.execute(
            "DELETE FROM catalog_entry_senders WHERE hash = ?1",
            rusqlite::params![&hash_lower],
        );
    });
    recorded.is_some()
}

/// Apply post-download bandwidth pacing capped at [`MAX_SCARCITY_THROTTLE_SLEEP_SECS`],
/// aborting early if the active workspace switches (`network_generation` changes).
async fn pace_scarcity_bandwidth(
    db: &Database,
    start_gen: u64,
    bandwidth: &BandwidthTracker,
    actual_size: u64,
    bandwidth_cap: Option<u64>,
    elapsed: Duration,
) {
    let Some(cap_bps) = bandwidth_cap.filter(|&c| c > 0) else {
        bandwidth.record_download(actual_size);
        return;
    };

    let target_duration = Duration::from_secs_f64(actual_size as f64 / cap_bps as f64);
    if elapsed >= target_duration {
        bandwidth.record_download(actual_size);
        return;
    }

    let remaining =
        (target_duration - elapsed).min(Duration::from_secs(MAX_SCARCITY_THROTTLE_SLEEP_SECS));
    let steps = 10.max((remaining.as_millis() / 100) as usize);
    let sleep_step = remaining / (steps as u32);
    let bytes_per_step = actual_size / (steps as u64);
    let mut remaining_bytes = actual_size;

    for _ in 0..steps {
        if db.network_generation() != start_gen {
            break;
        }
        let chunk = bytes_per_step.min(remaining_bytes);
        bandwidth.record_download(chunk);
        remaining_bytes = remaining_bytes.saturating_sub(chunk);
        tokio::time::sleep(sleep_step).await;
    }
    if remaining_bytes > 0 {
        bandwidth.record_download(remaining_bytes);
    }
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
            let start_gen = db.network_generation();

            // SECURITY (AUDIT-38): Clone IrohEngine and drop the RwLock read guard immediately
            // so network switches (`engine_lock.write().await`) are never starved by downloads or sleeps.
            let engine = {
                let guard = engine_lock.read().await;
                match guard.as_ref() {
                    Some(e) => e.clone(),
                    None => continue,
                }
            };
            if db.network_generation() != start_gen {
                continue;
            }

            // 0. Battery power check (offloaded off Tokio worker pool)
            let db_power = db.clone();
            let (paused_on_battery, eco_mode) = tokio::task::spawn_blocking(move || {
                (
                    crate::p2p::network_profile::should_pause_on_battery(&db_power),
                    crate::p2p::network_profile::is_battery_eco_mode(&db_power),
                )
            })
            .await
            .unwrap_or((false, false));

            if paused_on_battery {
                tracing::debug!("Scarcity worker pass skipped: running on battery power");
                continue;
            }

            // Eco mode keeps protecting scarcity, but only one file at a time and
            // never more than once per 90 seconds at ≤128 KB/s.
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
            if db.network_generation() != start_gen {
                continue;
            }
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

            // 2. Find endangered 1-seed blob and measure current locally cached bytes
            let now_ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let our_node_id = engine.node_id().to_string();
            let (target_blob, current_cached_bytes) = match find_endangered_blob_and_cached_bytes(
                &db,
                &engine.store,
                &our_node_id,
                now_ts,
                start_gen,
            )
            .await
            {
                Ok((Some(blob), cached_bytes)) => (blob, cached_bytes),
                Ok((None, _)) => continue,
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs =
                        (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                    tracing::warn!(
                        consecutive_errors,
                        backoff_secs,
                        "Error inspecting endangered blobs: {err:#}"
                    );
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    continue;
                }
            };
            if db.network_generation() != start_gen {
                continue;
            }

            // 3. Daily SSD write budget & cache quota check
            let today_key = Local::now().format("%Y-%m-%d").to_string();
            let Some((daily_budget, current_written, cache_limit)) =
                db.run_for_generation(start_gen, || {
                    let daily_budget = get_daily_write_budget(&db);
                    let current_written = get_today_write_budget(&db, &today_key).unwrap_or(0);
                    let cache_limit = get_scarcity_cache_limit(&db);
                    (daily_budget, current_written, cache_limit)
                })
            else {
                continue;
            };

            if would_exceed_daily_budget(current_written, target_blob.size_bytes, daily_budget) {
                tracing::warn!(
                    current_written,
                    daily_budget,
                    file_size = target_blob.size_bytes,
                    "Daily SSD write budget reached — skipping auto-replication"
                );
                continue;
            }
            if would_exceed_cache_limit(current_cached_bytes, target_blob.size_bytes, cache_limit) {
                tracing::warn!(
                    current_cached_bytes,
                    cache_limit,
                    file_size = target_blob.size_bytes,
                    "Cache quota limit reached — skipping scarcity auto-replication"
                );
                continue;
            }

            // 4. Peer availability check
            let threshold = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                - 300;

            let Some(seeder_peer_id) = db.with_conn_for_gen(start_gen, |conn| {
                conn.query_row(
                    "SELECT peer_node_id FROM file_seeds
                     WHERE hash = ?1 AND peer_node_id != ?2 AND last_seen_at > ?3
                     LIMIT 1",
                    rusqlite::params![target_blob.hash, our_node_id, threshold],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            }) else {
                continue;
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

            // 5. Track in Transfer Resume Queue (guarded by start_gen)
            if db
                .run_for_generation(start_gen, || {
                    let _ = add_or_update_resume_queue(
                        &db,
                        &target_blob.hash,
                        target_blob.name.as_deref(),
                        target_blob.size_bytes,
                        0,
                        Some(&peer_str),
                    );
                })
                .is_none()
            {
                continue;
            }

            // 6. Streaming download with Bao/BLAKE3 verification.
            // AUDIT-13: Avoid buffering the full blob into RAM via get_bytes() (prevents OOM),
            // and measure actual stored bytes from FsStore status rather than trusting catalog size_bytes.
            let start_time = tokio::time::Instant::now();
            let download_res = async {
                crate::p2p::sync::ensure_private_swarm_auth(&engine.endpoint, &db, seeder_node_id)
                    .await;
                if db.network_generation() != start_gen {
                    anyhow::bail!("Workspace switched during scarcity auth");
                }
                let downloader = engine.store.downloader(&engine.endpoint);
                tokio::time::timeout(
                    Duration::from_secs(120),
                    downloader.download(target_hash, vec![seeder_node_id]),
                )
                .await
                .map_err(|_| anyhow::anyhow!("Scarcity download timed out"))??;

                if db.network_generation() != start_gen {
                    anyhow::bail!("Workspace switched during scarcity download");
                }

                let actual_size = crate::storage::hosting_worker::get_cached_blob_size(
                    &engine.store,
                    &target_hash,
                )
                .await
                .ok_or_else(|| anyhow::anyhow!("Auto-replicated blob not complete in local store"))?;

                Ok::<u64, anyhow::Error>(actual_size)
            }
            .await;

            if db.network_generation() != start_gen {
                continue;
            }

            match download_res {
                Ok(actual_size) => {
                    // Run finalize_scarcity_download BEFORE post-download bandwidth pacing sleep
                    // so an over-budget or spoofed-size blob is evicted immediately without sleeping.
                    let kept = finalize_scarcity_download(
                        &db,
                        start_gen,
                        &engine.store,
                        &target_blob,
                        actual_size,
                        ScarcityQuotaSnapshot {
                            today_key: &today_key,
                            current_written,
                            daily_budget,
                            current_cached_bytes,
                            cache_limit,
                        },
                    )
                    .await;
                    if !kept {
                        bandwidth.record_download(actual_size);
                        disk_size_cache.mark_dirty();
                        continue;
                    }
                    disk_size_cache.mark_dirty();

                    // Broadcast to the swarm that this node is now actively seeding this blob
                    if db.network_generation() == start_gen {
                        broadcast_catalog_event_with_db(
                            &engine.endpoint,
                            &db,
                            &engine.sync_alpn,
                            SyncMessage::FileSeeded {
                                hash: target_blob.hash.clone(),
                                seeder_node_id: our_node_id,
                            },
                        )
                        .await;
                    }

                    // Emit toast event to frontend if still in the same workspace
                    if db.network_generation() == start_gen {
                        let _ = app.emit(
                            "scarcity-replicated",
                            ScarcityReplicatedEvent {
                                hash: target_blob.hash.clone(),
                                name: target_blob.name.clone(),
                                size_bytes: actual_size,
                            },
                        );
                    }

                    // Post-download bandwidth pacing (capped at 60s, aborts on workspace switch)
                    pace_scarcity_bandwidth(
                        &db,
                        start_gen,
                        &bandwidth,
                        actual_size,
                        bandwidth_cap,
                        start_time.elapsed(),
                    )
                    .await;

                    consecutive_errors = 0;
                    tracing::info!(
                        hash = %target_blob.hash,
                        name = ?target_blob.name,
                        actual_size,
                        "Successfully replicated endangered blob — swarm scarcity strengthened"
                    );
                }
                Err(e) => {
                    if db.network_generation() != start_gen {
                        continue;
                    }
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs =
                        (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                    tracing::warn!(
                        hash = %target_blob.hash,
                        consecutive_errors,
                        backoff_secs,
                        "Scarcity replication failed: {e:#}"
                    );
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

    async fn make_test_env() -> (TempDir, Arc<Database>, iroh_blobs::store::fs::FsStore) {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test_scarcity.db")).unwrap());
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
        let start_gen = db.network_generation();
        let kept = finalize_scarcity_download(
            &db,
            start_gen,
            &store,
            &target_blob,
            4096,
            ScarcityQuotaSnapshot {
                today_key,
                current_written: 0,
                daily_budget: 2048,
                current_cached_bytes: 0,
                cache_limit: u64::MAX,
            },
        )
        .await;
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

        // Within-budget remote catalog download must be kept, marked local (written_at > 0),
        // persist verified actual_size, and clear catalog_entry_senders
        let owner_id = iroh::SecretKey::generate().public().to_string();
        let ok_hash = iroh_blobs::Hash::new(b"within-budget").to_hex().to_string();
        let ok_disk = blob_data_dir.join(format!("{ok_hash}.data"));
        std::fs::write(&ok_disk, b"small").unwrap();
        crate::storage::blob_tracker::upsert_remote_catalog_blob(
            &db,
            &ok_hash,
            Some("ok.pdf"),
            10, // Untrusted peer-advertised size
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        let ok_blob = get_blob(&db, &ok_hash).unwrap().unwrap();
        assert_eq!(ok_blob.written_at.unwrap_or(0), 0);

        let kept_ok = finalize_scarcity_download(
            &db,
            start_gen,
            &store,
            &ok_blob,
            512,
            ScarcityQuotaSnapshot {
                today_key,
                current_written: 4096,
                daily_budget: 10_000,
                current_cached_bytes: 0,
                cache_limit: 4096,
            },
        )
        .await;
        assert!(kept_ok, "Within-budget blob must be kept");
        assert!(ok_disk.exists(), "Within-budget disk file must remain intact");
        assert_eq!(get_today_write_budget(&db, today_key).unwrap(), 4608);

        let kept_rec = get_blob(&db, &ok_hash).unwrap().unwrap();
        assert!(
            kept_rec.written_at.unwrap_or(0) > 0,
            "kept scarcity blob must be marked local (written_at > 0)"
        );
        assert_eq!(
            kept_rec.size_bytes, 512,
            "kept scarcity blob must persist verified actual_size"
        );
        let senders_left: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM catalog_entry_senders WHERE hash = ?1",
                rusqlite::params![&ok_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            senders_left, 0,
            "kept scarcity blob must clear catalog_entry_senders row"
        );
    }

    #[tokio::test]
    async fn test_scarcity_enforces_cache_limit_and_aborts_on_generation_change() {
        let (_dir, db, store) = make_test_env().await;
        let today_key = "2026-12-18";

        // Verify cache limit respects full_mirror flag
        db.set_setting("cache_limit_bytes", "2000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();
        assert_eq!(get_scarcity_cache_limit(&db), 2000);
        assert!(would_exceed_cache_limit(1500, 600, 2000));
        assert!(!would_exceed_cache_limit(1500, 500, 2000));

        db.set_setting("full_mirror", "true").unwrap();
        assert_eq!(get_scarcity_cache_limit(&db), u64::MAX);
        assert!(!would_exceed_cache_limit(1500, 600, u64::MAX));

        // Evict blob that fits daily_write_budget but exceeds cache_limit_bytes
        let blob_data_dir = db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).unwrap();
        let over_quota_hash = iroh_blobs::Hash::new(b"over-cache-quota")
            .to_hex()
            .to_string();
        let over_quota_disk = blob_data_dir.join(format!("{over_quota_hash}.data"));
        std::fs::write(&over_quota_disk, vec![0xCDu8; 1000]).unwrap();
        upsert_blob(
            &db,
            &over_quota_hash,
            Some("quota.pdf"),
            0,
            false,
            Some("peer_1"),
        )
        .unwrap();
        let over_blob = get_blob(&db, &over_quota_hash).unwrap().unwrap();

        let start_gen = db.network_generation();
        let kept = finalize_scarcity_download(
            &db,
            start_gen,
            &store,
            &over_blob,
            1000,
            ScarcityQuotaSnapshot {
                today_key,
                current_written: 0,
                daily_budget: 100_000,
                current_cached_bytes: 1500,
                cache_limit: 2000,
            },
        )
        .await;
        assert!(
            !kept,
            "blob exceeding cache_limit_bytes must be evicted even when within daily_write_budget"
        );
        assert!(
            !over_quota_disk.exists(),
            "evicted over-cache-quota blob must be deleted from disk"
        );
        assert_eq!(
            get_blob(&db, &over_quota_hash).unwrap().unwrap().size_bytes,
            1000
        );

        // Stale generation must abort immediately without mutating active DB
        let gen_hash = iroh_blobs::Hash::new(b"stale-gen-scarcity")
            .to_hex()
            .to_string();
        let owner_id = iroh::SecretKey::generate().public().to_string();
        crate::storage::blob_tracker::upsert_remote_catalog_blob(
            &db,
            &gen_hash,
            Some("stale.pdf"),
            10,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        let gen_blob = get_blob(&db, &gen_hash).unwrap().unwrap();
        let stale_gen = db.network_generation().wrapping_add(1);
        let kept_stale = finalize_scarcity_download(
            &db,
            stale_gen,
            &store,
            &gen_blob,
            256,
            ScarcityQuotaSnapshot {
                today_key,
                current_written: 0,
                daily_budget: 100_000,
                current_cached_bytes: 0,
                cache_limit: 100_000,
            },
        )
        .await;
        assert!(!kept_stale, "stale network generation must abort finalize");
        let unchanged = get_blob(&db, &gen_hash).unwrap().unwrap();
        assert_eq!(unchanged.written_at.unwrap_or(0), 0);
        assert_eq!(unchanged.size_bytes, 10);

        // pace_scarcity_bandwidth aborts immediately when generation already changed
        let bw = BandwidthTracker::new();
        let t0 = std::time::Instant::now();
        pace_scarcity_bandwidth(&db, stale_gen, &bw, 10_000_000, Some(1024), Duration::ZERO).await;
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "bandwidth pacing sleep must abort immediately on workspace generation mismatch"
        );
    }
}
