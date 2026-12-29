// src-tauri/src/storage/hosting_worker.rs
// Cooperative Host-to-Play Cache Auto-Fill background worker.
// Actively downloads and hosts workspace files up to ~80% of the cache quota
// so that course materials are redundantly seeded across the P2P campus swarm.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::RwLock;

use crate::p2p::bandwidth::BandwidthTracker;
use crate::p2p::engine::IrohEngine;
use crate::p2p::sync::{broadcast_catalog_event_with_db, SyncMessage};
use crate::storage::path_utils::DiskSizeCache;
use crate::storage::blob_tracker::{
    list_all_blobs_for_node, mark_blob_local, touch_blob, BlobRecord,
};
use crate::storage::db::Database;

/// Interval between cache fill evaluations.
const HOSTING_CHECK_INTERVAL_SECS: u64 = 20;

/// Target fill fraction (80% of cache quota).
const TARGET_FILL_RATIO: f64 = 0.80;

/// Return the exact verified byte size of a completely cached blob in the local store,
/// or `None` if the blob is not completely cached (AUDIT-13: avoids trusting peer-reported sizes
/// and avoids loading entire blobs into RAM).
pub async fn get_cached_blob_size(
    store: &iroh_blobs::store::fs::FsStore,
    hash: &iroh_blobs::Hash,
) -> Option<u64> {
    match store.blobs().status(*hash).await {
        Ok(iroh_blobs::api::blobs::BlobStatus::Complete { size }) => Some(size),
        _ => None,
    }
}

/// Check if a blob is already completely present in the local blob store.
pub async fn is_blob_cached(store: &iroh_blobs::store::fs::FsStore, hash: &iroh_blobs::Hash) -> bool {
    get_cached_blob_size(store, hash).await.is_some()
}

/// Calculate current local storage quota and target fill size in bytes.
pub fn get_target_hosting_bytes(db: &Database) -> Result<u64> {
    let full_mirror = db
        .get_setting("full_mirror")?
        .unwrap_or_default()
        .eq_ignore_ascii_case("true");

    if full_mirror {
        return Ok(u64::MAX);
    }

    let quota: u64 = db
        .get_setting("cache_limit_bytes")?
        .unwrap_or_else(|| "5368709120".to_string())
        .parse()
        .unwrap_or(5_368_709_120); // 5 GB default

    Ok((quota as f64 * TARGET_FILL_RATIO) as u64)
}

/// Check if auto-fill should be allowed for the current network.
/// In public swarms (no network secret configured), auto-fill is blocked unless the user explicitly
/// opted in via `auto_host_public_files = true` to protect against liability from unvetted content.
pub fn is_auto_hosting_allowed(db: &Database) -> bool {
    let has_secret = db
        .get_setting("network_secret")
        .ok()
        .flatten()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    if has_secret {
        // In private networks with a shared passphrase, peers are within a trusted cohort.
        return true;
    }

    // In public swarms, require explicit user opt-in
    db.get_setting("auto_host_public_files")
        .ok()
        .flatten()
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Enforce post-download cache quota for an auto-hosted blob (AUDIT-13 & AUDIT-38).
/// If `actual_size` would push `current_cached_bytes` above `target_bytes` (e.g. a peer advertised
/// `size_bytes = 0`), persists the verified `actual_size` in SQLite, deletes store tags and physical
/// files from disk, and returns `false` (evicted). Returns `true` when the blob fits within quota.
async fn enforce_post_download_quota(
    db: &Arc<Database>,
    start_gen: u64,
    store: &iroh_blobs::store::fs::FsStore,
    missing: &BlobRecord,
    current_cached_bytes: u64,
    actual_size: u64,
    target_bytes: u64,
) -> bool {
    if db.network_generation() != start_gen {
        return false;
    }
    if target_bytes < u64::MAX && current_cached_bytes.saturating_add(actual_size) > target_bytes {
        tracing::warn!(
            hash = %missing.hash,
            reported_size = missing.size_bytes,
            actual_size,
            target_bytes,
            "Auto-hosted blob actual size exceeds target quota — evicting"
        );
        let hash_lower = missing.hash.to_ascii_lowercase();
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
            let _ = store.tags().delete(missing.hash.as_bytes()).await;
            if let Some(name) = &missing.name {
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
    true
}

/// Perform one auto-fill pass. Downloads un-cached workspace files from connected peers
/// until the local cache reaches ~80% of quota.
pub async fn run_hosting_fill_pass(
    db: &Arc<Database>,
    engine: &IrohEngine,
    bandwidth: Option<&Arc<BandwidthTracker>>,
) -> Result<usize> {
    let start_gen = db.network_generation();
    let paused_on_battery = crate::p2p::network_profile::should_pause_on_battery(db);
    let eco_mode = crate::p2p::network_profile::is_battery_eco_mode(db);
    let my_node_id = engine.node_id().to_string();

    run_hosting_fill_pass_with_store(
        db,
        &engine.store,
        &my_node_id,
        paused_on_battery,
        eco_mode,
        bandwidth,
        |parsed_hash, candidate_seeders| {
            let db = Arc::clone(db);
            let engine = engine.clone();
            async move {
                for seeder in candidate_seeders {
                    if db.network_generation() != start_gen {
                        return None;
                    }
                    if let Ok(seeder_id) = seeder.parse::<iroh::EndpointId>() {
                        crate::p2p::sync::ensure_private_swarm_auth(
                            &engine.endpoint,
                            &db,
                            seeder_id,
                        )
                        .await;
                        if db.network_generation() != start_gen {
                            return None;
                        }
                        let downloader = engine.store.downloader(&engine.endpoint);
                        if matches!(
                            tokio::time::timeout(
                                Duration::from_secs(120),
                                downloader.download(parsed_hash, vec![seeder_id]),
                            )
                            .await,
                            Ok(Ok(_))
                        ) {
                            if db.network_generation() != start_gen {
                                return None;
                            }
                            if let Some(actual_size) =
                                get_cached_blob_size(&engine.store, &parsed_hash).await
                            {
                                return Some(actual_size);
                            }
                        }
                    }
                }
                None
            }
        },
        |hash| {
            let engine = engine.clone();
            let db = db.clone();
            let my_node_id = my_node_id.clone();
            async move {
                if db.network_generation() != start_gen {
                    return;
                }
                broadcast_catalog_event_with_db(
                    &engine.endpoint,
                    &db,
                    &engine.sync_alpn,
                    SyncMessage::FileSeeded {
                        hash,
                        seeder_node_id: my_node_id,
                    },
                )
                .await;
            }
        },
    )
    .await
}

/// Internal deterministic implementation of `run_hosting_fill_pass` parameterized over
/// `FsStore`, battery/eco flags, and download/broadcast callbacks.
#[allow(clippy::too_many_arguments)]
async fn run_hosting_fill_pass_with_store<D, DFut, B, BFut>(
    db: &Arc<Database>,
    store: &iroh_blobs::store::fs::FsStore,
    my_node_id: &str,
    paused_on_battery: bool,
    eco_mode: bool,
    bandwidth: Option<&Arc<BandwidthTracker>>,
    mut download_blob: D,
    mut on_seeded: B,
) -> Result<usize>
where
    D: FnMut(iroh_blobs::Hash, Vec<String>) -> DFut,
    DFut: std::future::Future<Output = Option<u64>>,
    B: FnMut(String) -> BFut,
    BFut: std::future::Future<Output = ()>,
{
    let start_gen = db.network_generation();

    if paused_on_battery {
        tracing::debug!("Auto-fill hosting pass skipped: running on battery power");
        return Ok(0);
    }

    // Eco mode only allows narrow scarcity replication, never general auto-fill.
    if eco_mode {
        tracing::debug!("Auto-fill hosting pass skipped: battery eco mode");
        return Ok(0);
    }

    let Some(init_res) = db.run_for_generation(start_gen, || -> Result<Option<(u64, Vec<BlobRecord>)>> {
        if !is_auto_hosting_allowed(db) {
            return Ok(None);
        }
        let target_bytes = get_target_hosting_bytes(db)?;
        let all_records = list_all_blobs_for_node(db, Some(my_node_id))?;
        Ok(Some((target_bytes, all_records)))
    }) else {
        return Ok(0);
    };

    let Some((target_bytes, all_records)) = init_res? else {
        tracing::debug!("Auto-fill hosting pass skipped: auto-hosting public files is disabled");
        return Ok(0);
    };

    // Calculate current locally cached bytes
    let mut current_cached_bytes = 0u64;
    let mut missing_blobs = Vec::new();

    for record in &all_records {
        if db.network_generation() != start_gen {
            return Ok(0);
        }
        if let Ok(parsed_hash) = record.hash.parse::<iroh_blobs::Hash>() {
            if let Some(actual_size) = get_cached_blob_size(store, &parsed_hash).await {
                // AUDIT-13: Account quota using actual stored bytes rather than untrusted catalog size_bytes
                current_cached_bytes = current_cached_bytes.saturating_add(actual_size);
            } else {
                missing_blobs.push(record.clone());
            }
        }
    }

    if db.network_generation() != start_gen {
        return Ok(0);
    }

    // If cache is already at or above target quota (80% or 100% in mirror), nothing to fetch
    if current_cached_bytes >= target_bytes || missing_blobs.is_empty() {
        return Ok(0);
    }

    // Smart Cache Prioritization: Sort missing files by least seeds first!
    // Rare/endangered files with fewest seeders across the swarm are replicated first,
    // ensuring files with only 1 seed never disappear from the campus network.
    missing_blobs.sort_by(|a, b| {
        a.seed_count
            .cmp(&b.seed_count)
            .then_with(|| a.size_bytes.cmp(&b.size_bytes))
    });

    let mut downloaded_count = 0;

    for missing in missing_blobs {
        if db.network_generation() != start_gen {
            break;
        }
        let seeds = missing.seed_count;
        if current_cached_bytes >= target_bytes {
            break;
        }

        let parsed_hash = match missing.hash.parse::<iroh_blobs::Hash>() {
            Ok(h) => h,
            Err(_) => continue,
        };

        let mut candidate_seeders = Vec::new();
        if let Some(owner) = &missing.owner_node_id {
            if owner != my_node_id {
                candidate_seeders.push(owner.clone());
            }
        }
        let Some(seed_res) = db.with_conn_for_gen(start_gen, |conn| {
            let mut stmt = conn.prepare(
                "SELECT peer_node_id FROM file_seeds WHERE hash = ?1 AND peer_node_id != ?2 ORDER BY last_seen_at DESC",
            )?;
            let rows =
                stmt.query_map(rusqlite::params![&missing.hash, my_node_id], |r| r.get(0))?;
            let mut list = Vec::new();
            for r in rows.flatten() {
                list.push(r);
            }
            Ok::<Vec<String>, rusqlite::Error>(list)
        }) else {
            break;
        };
        if let Ok(list) = seed_res {
            for r in list {
                if !candidate_seeders.contains(&r) {
                    candidate_seeders.push(r);
                }
            }
        }

        let actual_downloaded_size = download_blob(parsed_hash, candidate_seeders).await;
        if db.network_generation() != start_gen {
            break;
        }

        if let Some(actual_size) = actual_downloaded_size {
            if !enforce_post_download_quota(
                db,
                start_gen,
                store,
                &missing,
                current_cached_bytes,
                actual_size,
                target_bytes,
            )
            .await
            {
                if db.network_generation() != start_gen {
                    break;
                }
                continue;
            }

            let hash_lower = missing.hash.to_ascii_lowercase();
            let recorded = db.run_for_generation(start_gen, || {
                let _ = mark_blob_local(db, &hash_lower);
                let _ = touch_blob(db, &hash_lower);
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
            if recorded.is_none() {
                break;
            }

            current_cached_bytes = current_cached_bytes.saturating_add(actual_size);
            downloaded_count += 1;
            if let Some(bw) = bandwidth {
                bw.record_download(actual_size);
            }

            // Broadcast to the swarm that this node is now actively seeding this blob!
            if db.network_generation() != start_gen {
                break;
            }
            on_seeded(missing.hash.clone()).await;

            tracing::info!(
                hash = %missing.hash,
                name = ?missing.name,
                size = actual_size,
                seeds = seeds,
                "Pre-fetched rare workspace file (least seeds first) to actively host in P2P swarm"
            );
        }
    }

    Ok(downloaded_count)
}

/// Background worker loop that periodically keeps the cache filled to ~80% for swarm hosting.
pub fn spawn_hosting_worker(
    db: Arc<Database>,
    engine_lock: Arc<RwLock<Option<IrohEngine>>>,
    bandwidth: Arc<BandwidthTracker>,
    disk_size_cache: Arc<DiskSizeCache>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(HOSTING_CHECK_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut consecutive_errors: u32 = 0;
        loop {
            interval.tick().await;

            // SECURITY (AUDIT-38): Clone IrohEngine and drop the RwLock read guard before downloading.
            let engine_opt = {
                let guard = engine_lock.read().await;
                guard.clone()
            };
            if let Some(engine) = engine_opt {
                match run_hosting_fill_pass(&db, &engine, Some(&bandwidth)).await {
                    Ok(downloaded) => {
                        consecutive_errors = 0;
                        if downloaded > 0 {
                            disk_size_cache.mark_dirty();
                        }
                    }
                    Err(e) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        let backoff_secs = (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                        tracing::debug!(consecutive_errors, backoff_secs, "Hosting worker pass note: {:#}", e);
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_is_auto_hosting_allowed_public_vs_private() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test_hosting.db")).unwrap();

        // Public swarm (no network_secret): disabled by default (Zero-Trust Guard)
        assert!(!is_auto_hosting_allowed(&db));

        // Explicit opt-in enables auto-hosting in public swarm
        db.set_setting("auto_host_public_files", "true").unwrap();
        assert!(is_auto_hosting_allowed(&db));

        // Reset opt-in to false; switching to a private passphrase cohort enables auto-hosting
        db.set_setting("auto_host_public_files", "false").unwrap();
        assert!(!is_auto_hosting_allowed(&db));
        db.set_setting("network_secret", "math-101-cohort").unwrap();
        assert!(is_auto_hosting_allowed(&db));
    }

    #[test]
    fn test_get_target_hosting_bytes_defaults_custom_invalid_and_full_mirror() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test_quota.db")).unwrap();

        // Default 5 GB cache limit -> 80% target fill (4 GiB)
        let expected_default = (5_368_709_120_f64 * TARGET_FILL_RATIO) as u64;
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), expected_default);

        // Custom cache limit -> 80% of custom limit
        db.set_setting("cache_limit_bytes", "10000000").unwrap();
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), 8_000_000);

        // Invalid cache limit setting falls back to default 5 GB * 80%
        db.set_setting("cache_limit_bytes", "invalid_bytes").unwrap();
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), expected_default);

        // Full mirror mode returns u64::MAX regardless of cache_limit_bytes
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "true").unwrap();
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), u64::MAX);

        // Case-insensitive full_mirror
        db.set_setting("full_mirror", "TRUE").unwrap();
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), u64::MAX);

        db.set_setting("full_mirror", "false").unwrap();
        assert_eq!(get_target_hosting_bytes(&db).unwrap(), 800);
    }

    #[tokio::test]
    async fn test_run_hosting_fill_pass_guards_and_cached_accounting() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test_fill_guards.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        let missing_hash = iroh_blobs::Hash::new(b"missing-blob").to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            &missing_hash,
            Some("missing.pdf"),
            100,
            false,
            Some("owner_peer"),
        )
        .unwrap();

        // 1. Auto-hosting disabled in public swarm -> returns 0 without attempting downloads
        let mut attempted = 0usize;
        let count = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            None,
            |_, _| {
                attempted += 1;
                async { Some(100) }
            },
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!(count, 0);
        assert_eq!(attempted, 0);

        // Enable auto-hosting
        db.set_setting("network_secret", "cohort-1").unwrap();

        // 2. Battery pause guard -> returns 0
        let count_paused = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            true,
            false,
            None,
            |_, _| {
                attempted += 1;
                async { Some(100) }
            },
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!(count_paused, 0);
        assert_eq!(attempted, 0);

        // 3. Eco mode guard -> returns 0
        let count_eco = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            true,
            None,
            |_, _| {
                attempted += 1;
                async { Some(100) }
            },
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!(count_eco, 0);
        assert_eq!(attempted, 0);

        // 4. Cached-byte accounting against temporary FsStore:
        // Set cache_limit_bytes = 1000 -> target = 800 bytes.
        // Store an 800-byte blob in FsStore whose DB record claims size_bytes = 10 (verifying actual store bytes are used).
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        let cached_tag = store
            .blobs()
            .add_bytes(bytes::Bytes::from(vec![0x5Au8; 800]))
            .await
            .unwrap();
        let cached_hash = cached_tag.hash.to_hex().to_string();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            &cached_hash,
            Some("already_cached.pdf"),
            10,
            false,
            Some("local_node"),
        )
        .unwrap();

        let count_full = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            None,
            |_, _| {
                attempted += 1;
                async { Some(100) }
            },
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!(count_full, 0, "Cache already at 80% target must not download");
        assert_eq!(attempted, 0);
    }

    #[tokio::test]
    async fn test_run_hosting_fill_pass_least_seeds_order_and_quota_stop() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test_fill_order.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        db.set_setting("auto_host_public_files", "true").unwrap();
        // Cache limit 1000 -> 80% target = 800 bytes
        db.set_setting("cache_limit_bytes", "1000").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let hash_rare = iroh_blobs::Hash::new(b"rare-1-seed").to_hex().to_string();
        let hash_medium = iroh_blobs::Hash::new(b"medium-2-seeds").to_hex().to_string();
        let hash_common = iroh_blobs::Hash::new(b"common-3-seeds").to_hex().to_string();

        crate::storage::blob_tracker::upsert_blob(
            &db,
            &hash_rare,
            Some("rare.pdf"),
            500,
            false,
            Some("peer_a"),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            &hash_medium,
            Some("medium.pdf"),
            300,
            false,
            Some("peer_a"),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            &hash_common,
            Some("common.pdf"),
            100,
            false,
            Some("peer_a"),
        )
        .unwrap();

        {
            let conn = db.lock();
            // rare: 1 remote seed
            conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, 'peer_1', ?2)",
                rusqlite::params![&hash_rare, now - 10],
            )
            .unwrap();
            // medium: 2 remote seeds
            for p in ["peer_1", "peer_2"] {
                conn.execute(
                    "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![&hash_medium, p, now - 10],
                )
                .unwrap();
            }
            // common: 3 remote seeds
            for p in ["peer_1", "peer_2", "peer_3"] {
                conn.execute(
                    "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![&hash_common, p, now - 10],
                )
                .unwrap();
            }
        }

        let mut download_order: Vec<String> = Vec::new();
        let mut seeded_broadcasts: Vec<String> = Vec::new();
        let bw = Arc::new(BandwidthTracker::new());

        let rare_clone = hash_rare.clone();
        let medium_clone = hash_medium.clone();
        let downloaded = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            Some(&bw),
            |parsed_hash, _seeders| {
                let h = parsed_hash.to_hex().to_string();
                download_order.push(h.clone());
                let size = if h == rare_clone {
                    500
                } else if h == medium_clone {
                    300
                } else {
                    100
                };
                async move { Some(size) }
            },
            |h| {
                seeded_broadcasts.push(h);
                async {}
            },
        )
        .await
        .unwrap();

        // rare (500) + medium (300) = 800 == target_bytes -> stops before downloading common
        assert_eq!(downloaded, 2);
        assert_eq!(download_order, vec![hash_rare.clone(), hash_medium.clone()]);
        assert_eq!(seeded_broadcasts, vec![hash_rare, hash_medium]);
    }

    #[tokio::test]
    async fn test_run_hosting_fill_pass_evicts_spoofed_zero_size_blob() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test_fill_spoof.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        db.set_setting("network_secret", "private-swarm").unwrap();
        // Cache limit 1000 -> 80% target = 800 bytes
        db.set_setting("cache_limit_bytes", "1000").unwrap();

        let spoofed_hash = iroh_blobs::Hash::new(b"spoofed-hosting-blob")
            .to_hex()
            .to_string();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            &spoofed_hash,
            Some("spoofed_big.pdf"),
            0, // Peer advertises 0 bytes
            false,
            Some("evil_peer"),
        )
        .unwrap();

        // Create physical files in db.resolve_blob_dir() to verify disk eviction
        let blob_data_dir = db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).unwrap();
        let disk_data = blob_data_dir.join(format!("{spoofed_hash}.data"));
        let disk_obao = blob_data_dir.join(format!("{spoofed_hash}.obao4"));
        std::fs::write(&disk_data, vec![1u8; 2000]).unwrap();
        std::fs::write(&disk_obao, b"outboard").unwrap();

        let mut seeded_broadcasts: Vec<String> = Vec::new();
        let downloaded = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            None,
            |_parsed_hash, _seeders| async { Some(2000) }, // Actual size 2000 > target 800
            |h| {
                seeded_broadcasts.push(h);
                async {}
            },
        )
        .await
        .unwrap();

        assert_eq!(downloaded, 0, "Evicted spoofed blob must not increment downloaded_count");
        assert!(
            seeded_broadcasts.is_empty(),
            "Evicted blob must not broadcast FileSeeded"
        );
        assert!(!disk_data.exists(), ".data file must be removed from disk");
        assert!(!disk_obao.exists(), ".obao4 file must be removed from disk");

        // Verified actual size must be persisted in local_blobs
        let rec = crate::storage::blob_tracker::get_blob(&db, &spoofed_hash)
            .unwrap()
            .unwrap();
        assert_eq!(rec.size_bytes, 2000);
    }

    #[tokio::test]
    async fn test_run_hosting_fill_pass_kept_blob_marks_local_updates_size_and_clears_sender() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test_fill_accounting.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        db.set_setting("network_secret", "private-accounting").unwrap();
        db.set_setting("cache_limit_bytes", "10000").unwrap();

        let owner_id = iroh::SecretKey::generate().public().to_string();
        let hash = iroh_blobs::Hash::new(b"kept-hosting-blob")
            .to_hex()
            .to_string();
        crate::storage::blob_tracker::upsert_remote_catalog_blob(
            &db,
            &hash,
            Some("course/notes.pdf"),
            10, // Untrusted peer-advertised size
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();

        // Confirm initial state: catalog-only (written_at == 0) and tracked in catalog_entry_senders
        let before = crate::storage::blob_tracker::get_blob(&db, &hash)
            .unwrap()
            .unwrap();
        assert_eq!(before.written_at.unwrap_or(0), 0);
        let senders_before: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM catalog_entry_senders WHERE hash = ?1",
                rusqlite::params![&hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(senders_before, 1);

        let downloaded = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            None,
            |_parsed_hash, _seeders| async { Some(4096) },
            |_h| async {},
        )
        .await
        .unwrap();
        assert_eq!(downloaded, 1);

        let after = crate::storage::blob_tracker::get_blob(&db, &hash)
            .unwrap()
            .unwrap();
        assert!(
            after.written_at.unwrap_or(0) > 0,
            "kept auto-hosted blob must be marked local (written_at > 0)"
        );
        assert_eq!(
            after.size_bytes, 4096,
            "kept auto-hosted blob must persist verified actual_size"
        );
        let senders_after: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM catalog_entry_senders WHERE hash = ?1",
                rusqlite::params![&hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            senders_after, 0,
            "kept auto-hosted blob must clear its catalog_entry_senders row"
        );
    }

    #[tokio::test]
    async fn test_run_hosting_fill_pass_aborts_on_workspace_switch_mid_download() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        db.set_setting("auto_host_public_files", "true").unwrap();
        db.set_setting("cache_limit_bytes", "10000").unwrap();

        let owner_id = iroh::SecretKey::generate().public().to_string();
        let hash = iroh_blobs::Hash::new(b"switch-mid-hosting")
            .to_hex()
            .to_string();
        crate::storage::blob_tracker::upsert_remote_catalog_blob(
            &db,
            &hash,
            Some("ws_a/file.pdf"),
            100,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();

        let mut broadcasts = 0usize;
        let db_for_dl = Arc::clone(&db);
        let downloaded = run_hosting_fill_pass_with_store(
            &db,
            &store,
            "local_node",
            false,
            false,
            None,
            move |_parsed_hash, _seeders| {
                let db_switch = Arc::clone(&db_for_dl);
                async move {
                    // Simulate user switching workspace while download is in-flight
                    db_switch.switch_network("workspace-b-switch").unwrap();
                    Some(100)
                }
            },
            |_h| {
                broadcasts += 1;
                async {}
            },
        )
        .await
        .unwrap();

        assert_eq!(downloaded, 0, "pass must abort after workspace switch");
        assert_eq!(broadcasts, 0, "must not broadcast FileSeeded into new workspace");
    }
}
