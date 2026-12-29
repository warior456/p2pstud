// src-tauri/src/storage/eviction.rs
// LRU eviction background worker.
//
// Algorithm:
//   Every EVICTION_INTERVAL_SECS seconds (and triggered on every blob write),
//   check total unpinned blob usage. If > 90% of quota, delete oldest-first
//   until usage drops below 80%. Pinned blobs are NEVER evicted.
//   In full-mirror mode the worker exits immediately without evicting anything.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use crate::p2p::engine::IrohEngine;
use crate::storage::blob_tracker::{
    delete_blob, oldest_unpinned_for_node, total_unpinned_bytes, BlobRecord,
};
use crate::storage::db::Database;
use crate::storage::path_utils::DiskSizeCache;

const EVICTION_INTERVAL_SECS: u64 = 60;

/// Fraction of quota at which eviction is triggered.
const EVICTION_HIGH_WATERMARK: f64 = 0.90;
/// Fraction of quota that eviction drives usage down to.
const EVICTION_LOW_WATERMARK: f64 = 0.80;
/// Hard-cap fraction of quota at which the 24h dwell-time guard is relaxed
/// to prevent permanent disk-reclamation deadlock.
const EVICTION_EMERGENCY_WATERMARK: f64 = 0.95;
/// Seed count threshold separating abundant files (evicted first by oldest LRU)
/// from rare files.
const ABUNDANT_SEED_THRESHOLD: usize = 3;

/// Select and sort eviction candidates according to Step 35 rules:
/// 1. Dwell time guard: Skip blobs written < 24h ago.
/// 2. Sole-seed hard block: Skip blobs with 0 remote seeds.
/// 3. Seed-count-first order: Sort by (remote_seeds DESC, last_accessed_at ASC).
pub fn select_eviction_candidates(
    db: &Database,
    local_node_id: Option<&str>,
    now: i64,
) -> Result<Vec<BlobRecord>> {
    select_eviction_candidates_ext(db, local_node_id, now, false)
}

/// Select and sort eviction candidates with optional dwell time guard relaxation for emergency eviction.
pub fn select_eviction_candidates_ext(
    db: &Database,
    local_node_id: Option<&str>,
    now: i64,
    relax_dwell: bool,
) -> Result<Vec<BlobRecord>> {
    let unpinned = oldest_unpinned_for_node(db, 100_000, local_node_id)?;
    let mut eligible = Vec::new();

    for blob in unpinned {
        // Rule 1: Dwell time guard (24 hours = 86400 seconds)
        if !relax_dwell {
            let written = blob.written_at.unwrap_or(blob.last_accessed_at);
            if now.saturating_sub(written) < 86400 {
                continue;
            }
        }

        // Rule 2: Sole-seed hard block (remote seeds must be >= 1)
        if blob.seed_count == 0 {
            continue;
        }

        eligible.push(blob);
    }

    // Rule 3: Evict abundant files (seed_count >= 3) by oldest LRU first,
    // then rare files (1..=2 remote seeds) by seed_count DESC, last_accessed_at ASC.
    eligible.sort_by(|blob_a, blob_b| {
        let a_abundant = blob_a.seed_count >= ABUNDANT_SEED_THRESHOLD;
        let b_abundant = blob_b.seed_count >= ABUNDANT_SEED_THRESHOLD;
        b_abundant
            .cmp(&a_abundant)
            .then_with(|| {
                if a_abundant && b_abundant {
                    blob_a.last_accessed_at.cmp(&blob_b.last_accessed_at)
                } else {
                    blob_b
                        .seed_count
                        .cmp(&blob_a.seed_count)
                        .then_with(|| blob_a.last_accessed_at.cmp(&blob_b.last_accessed_at))
                }
            })
    });

    Ok(eligible)
}

/// Read the cache quota from the settings table.
/// Returns `None` if full-mirror mode is enabled.
fn quota_bytes(db: &Database) -> Result<Option<u64>> {
    let full_mirror = db
        .get_setting("full_mirror")?
        .unwrap_or_default()
        .eq_ignore_ascii_case("true");

    if full_mirror {
        return Ok(None);
    }

    let bytes: u64 = db
        .get_setting("cache_limit_bytes")?
        .unwrap_or_else(|| "5368709120".to_string())
        .parse()
        .unwrap_or(5_368_709_120); // 5 GB default

    Ok(Some(bytes))
}

/// Run one eviction pass. Returns the number of blobs deleted.
///
/// This is `pub` so tests can call it directly.
pub async fn run_eviction_pass(db: &Arc<Database>, engine: &IrohEngine) -> Result<usize> {
    run_eviction_pass_with_cache(db, engine, None).await
}

/// Run one eviction pass and update the shared `DiskSizeCache` when provided.
pub async fn run_eviction_pass_with_cache(
    db: &Arc<Database>,
    engine: &IrohEngine,
    disk_size_cache: Option<&Arc<DiskSizeCache>>,
) -> Result<usize> {
    let start_gen = db.network_generation();
    let Some(quota_res) = db.run_for_generation(start_gen, || quota_bytes(db)) else {
        return Ok(0);
    };
    let Some(quota) = quota_res? else {
        tracing::debug!("Full-mirror mode — skipping eviction");
        return Ok(0);
    };

    let high_mark = (quota as f64 * EVICTION_HIGH_WATERMARK) as u64;
    let low_mark = (quota as f64 * EVICTION_LOW_WATERMARK) as u64;

    let Some(blob_dir) = db.run_for_generation(start_gen, || db.resolve_blob_dir()) else {
        return Ok(0);
    };
    let scan_gen = disk_size_cache.map(|c| c.generation());
    let scan_dir = blob_dir.clone();
    let disk_bytes = tokio::task::spawn_blocking(move || {
        crate::storage::path_utils::calculate_dir_size(&scan_dir)
    })
    .await
    .map_err(|e| anyhow::anyhow!("calculate_dir_size blocking task failed: {e}"))?;

    if db.network_generation() != start_gen {
        return Ok(0);
    }
    let Some(db_bytes_res) = db.run_for_generation(start_gen, || total_unpinned_bytes(db)) else {
        return Ok(0);
    };
    let db_bytes = db_bytes_res?;

    // If total disk usage exceeds high watermark, prune orphaned files on disk first.
    let mut orphans_freed = 0u64;
    if disk_bytes > high_mark {
        let cleanup_dir = blob_dir.clone();
        let cleanup_db = db.clone();
        if let Ok(Ok(freed)) = tokio::task::spawn_blocking(move || {
            crate::storage::path_utils::cleanup_orphaned_disk_blobs(&cleanup_dir, &cleanup_db)
        })
        .await
        {
            if freed > 0 {
                orphans_freed = freed;
                if let Some(cache) = disk_size_cache {
                    cache.mark_dirty();
                }
                tracing::info!(freed, "Cleaned up orphaned blobs from disk during eviction");
            }
        }
        if db.network_generation() != start_gen {
            return Ok(0);
        }
    }

    // SECURITY (AUDIT-53): Drive unpinned eviction strictly from active-network unpinned DB bytes
    // so pinned files and other-network blobs in the shared blob directory cannot cause over-eviction.
    let mut used = db_bytes;

    if used <= high_mark {
        if let Some(cache) = disk_size_cache {
            if orphans_freed > 0 {
                cache.refresh_now(blob_dir).await;
            } else if let Some(expected_gen) = scan_gen {
                cache.update_if_current(blob_dir, disk_bytes, expected_gen);
            } else {
                cache.update(blob_dir, disk_bytes);
            }
        }
        return Ok(0);
    }

    tracing::info!(
        used_bytes = used,
        quota_bytes = quota,
        high_mark,
        low_mark,
        "Cache above 90% — starting eviction"
    );

    let mut deleted = 0usize;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let my_node_id = engine.node_id().to_string();
    let emergency_mark = (quota as f64 * EVICTION_EMERGENCY_WATERMARK) as u64;

    while used > low_mark {
        if db.network_generation() != start_gen {
            return Ok(deleted);
        }
        let relax_dwell = used >= emergency_mark;
        let Some(candidates_res) = db.run_for_generation(start_gen, || {
            select_eviction_candidates_ext(db, Some(&my_node_id), now, relax_dwell)
        }) else {
            return Ok(deleted);
        };
        let candidates = candidates_res?;
        if candidates.is_empty() {
            tracing::warn!(
                used_bytes = used,
                emergency_mark,
                relax_dwell,
                "No eligible unpinned blobs left to evict (protected by dwell guard or sole-seed) but still above low watermark"
            );
            break;
        }

        let mut progress = false;
        for blob in candidates {
            if used <= low_mark {
                break;
            }
            if db.network_generation() != start_gen {
                return Ok(deleted);
            }
            let hash_str = &blob.hash;

            // Validate BLAKE3 hash from hex string.
            let Ok(_hash) = hash_str.parse::<iroh_blobs::Hash>() else {
                tracing::warn!(hash = %hash_str, "invalid hash in DB, skipping eviction of this entry");
                let Some(del_res) = db.run_for_generation(start_gen, || delete_blob(db, hash_str))
                else {
                    return Ok(deleted);
                };
                del_res?;
                used = used.saturating_sub(blob.size_bytes);
                progress = true;
                continue;
            };

            // Check whether any other workspace still references this hash before purging shared FsStore bytes (HIGH-1).
            let db_check = db.clone();
            let h_check = hash_str.to_string();
            let referenced_elsewhere = tokio::task::spawn_blocking(move || {
                db_check.is_hash_referenced_in_other_workspaces(&h_check)
            })
            .await
            .unwrap_or(true);

            if db.network_generation() != start_gen {
                return Ok(deleted);
            }

            // Remove from our SQLite tracker (guarded by start_gen so a concurrent workspace
            // switch can never delete a row from the newly active workspace).
            let Some(del_res) = db.run_for_generation(start_gen, || delete_blob(db, hash_str))
            else {
                return Ok(deleted);
            };
            del_res?;

            if !referenced_elsewhere {
                // Remove from iroh-blobs store tags (un-tag so data can be garbage collected).
                let _ = engine.store.tags().delete(hash_str.as_bytes()).await;
                if let Some(name) = &blob.name {
                    let _ = engine.store.tags().delete(name.as_bytes()).await;
                }
                let del_dir = blob_dir.clone();
                let del_hash = hash_str.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::storage::path_utils::delete_blob_files_from_disk(&del_dir, &del_hash);
                })
                .await;
            }
            if let Some(cache) = disk_size_cache {
                cache.mark_dirty();
            }
            used = used.saturating_sub(blob.size_bytes);
            deleted += 1;
            progress = true;

            tracing::debug!(hash = %hash_str, size = blob.size_bytes, "Evicted blob");
        }

        // Break if no forward progress was made in this pass to prevent infinite looping
        if !progress {
            break;
        }
    }

    if db.network_generation() != start_gen {
        return Ok(deleted);
    }

    if let Some(cache) = disk_size_cache {
        if deleted > 0 || orphans_freed > 0 {
            cache.refresh_now(blob_dir).await;
        } else if let Some(expected_gen) = scan_gen {
            cache.update_if_current(blob_dir, disk_bytes, expected_gen);
        } else {
            cache.update(blob_dir, disk_bytes);
        }
    }

    tracing::info!(deleted, remaining_bytes = used, "Eviction pass complete");
    Ok(deleted)
}

/// Spawn a background tokio task that runs eviction on a periodic timer.
/// Returns a channel sender that can be used to trigger an immediate pass.
pub fn spawn_eviction_worker(
    db: Arc<Database>,
    engine_lock: Arc<tokio::sync::RwLock<Option<IrohEngine>>>,
    disk_size_cache: Arc<DiskSizeCache>,
) -> tokio::sync::mpsc::Sender<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(4);

    tokio::spawn(async move {
        let interval = Duration::from_secs(EVICTION_INTERVAL_SECS);
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rx_open = true;
        let mut consecutive_errors: u32 = 0;

        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                msg = rx.recv(), if rx_open => {
                    if msg.is_none() {
                        // Trigger sender was dropped; keep periodic eviction alive instead of exiting silently.
                        rx_open = false;
                        continue;
                    }
                }
            }

            let engine_opt = {
                let guard = engine_lock.read().await;
                guard.clone()
            };
            let Some(engine) = engine_opt else {
                continue; // Iroh not yet started
            };

            match run_eviction_pass_with_cache(&db, &engine, Some(&disk_size_cache)).await {
                Ok(_) => {
                    consecutive_errors = 0;
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs = (5u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(300);
                    tracing::error!(
                        consecutive_errors,
                        backoff_secs,
                        "Eviction worker error: {e:#}"
                    );
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                }
            }
        }
    });

    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::blob_tracker::{oldest_unpinned, total_bytes, upsert_blob};
    use crate::storage::db::Database;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// Build an in-memory-like DB for tests (temp file on disk).
    fn make_db() -> (TempDir, Arc<Database>) {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        (dir, db)
    }

    /// Sets quota to `quota` bytes, inserts `n` blobs each of `blob_size` bytes
    /// (oldest inserted first so LRU order matches insertion order).
    fn fill_db(db: &Arc<Database>, quota: u64, n: usize, blob_size: u64) {
        db.set_setting("cache_limit_bytes", &quota.to_string())
            .unwrap();
        db.set_setting("full_mirror", "false").unwrap();
        for i in 0..n {
            let hash = format!("{:064x}", i); // fake 64-char hex hash
            upsert_blob(db, &hash, None, blob_size, false, None).unwrap();
            // Ensure strictly increasing last_accessed_at by sleeping 10ms.
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // The sync tests below verify candidate selection and watermark math directly.
    // Full end-to-end eviction (including iroh-blobs tag deletion, SQLite record
    // removal, disk file deletion, and DiskSizeCache refresh) is covered by the
    // async tests at the bottom of this module using `IrohEngine::start_for_test`.

    #[test]
    fn eviction_target_is_80_percent() {
        let (_dir, db) = make_db();
        // Quota: 1000 bytes. High mark = 900, Low mark = 800.
        // Insert 10 blobs × 100 bytes = 1000 bytes (> 900 → triggers eviction).
        fill_db(&db, 1000, 10, 100);
        assert_eq!(total_bytes(&db).unwrap(), 1000);

        // The target is 800 bytes. With 100-byte blobs we need to delete 2.
        // We can verify the logic by checking that after deleting 2 blobs,
        // total would be 800 (= 80%). We verify the quota constants directly.
        let quota = 1000u64;
        let low = (quota as f64 * EVICTION_LOW_WATERMARK) as u64;
        assert_eq!(low, 800);
    }

    #[test]
    fn pinned_blobs_survive_eviction() {
        let (_dir, db) = make_db();
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();

        // Insert one pinned blob.
        upsert_blob(
            &db,
            "pinned_hash_000000000000000000000000000000000000000000000000000000",
            None,
            500,
            true,
            None,
        )
        .unwrap();
        // Insert enough unpinned to trigger eviction.
        for i in 1..=6 {
            let hash = format!("{:064}", i);
            upsert_blob(&db, &hash, None, 100, false, None).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Oldest-unpinned list must not contain the pinned blob.
        let evictable = oldest_unpinned(&db, 100).unwrap();
        assert!(evictable.iter().all(|b| !b.is_pinned));
        assert!(evictable.iter().all(|b| !b.hash.starts_with("pinned")));
    }

    #[test]
    fn full_mirror_skips_eviction() {
        let (_dir, db) = make_db();
        db.set_setting("cache_limit_bytes", "100").unwrap();
        db.set_setting("full_mirror", "true").unwrap();
        assert!(quota_bytes(&db).unwrap().is_none());
    }

    #[test]
    fn eviction_removes_oldest_first() {
        let (_dir, db) = make_db();
        // Oldest = hash "0000...0", newest = hash "0000...9"
        fill_db(&db, 1000, 10, 100); // all 10 inserted, oldest first
        let candidates = oldest_unpinned(&db, 3).unwrap();
        // The 3 oldest should be returned.
        assert_eq!(candidates.len(), 3);
        assert!(candidates[0].last_accessed_at <= candidates[1].last_accessed_at);
        assert!(candidates[1].last_accessed_at <= candidates[2].last_accessed_at);
    }

    #[test]
    fn dwell_time_guard_skips_recent_blobs() {
        let (_dir, db) = make_db();
        let now = 1_000_000i64;

        // Insert 3 blobs written "now"
        for i in 1..=3 {
            let hash = format!("recent_{i}");
            upsert_blob(&db, &hash, None, 500, false, None).unwrap();
            crate::storage::blob_tracker::record_peer_seed(&db, &hash, "peer1").unwrap();
        }

        // With now = current timestamp, now - written_at < 86400 -> select_eviction_candidates skips ALL 3
        let candidates = select_eviction_candidates(&db, Some("my_node"), now).unwrap();
        assert!(candidates.is_empty(), "All blobs within 24h dwell time must be skipped");
    }

    #[test]
    fn seed_count_first_eviction_order() {
        let (_dir, db) = make_db();
        let now = 2_000_000i64;
        let old_time = now - 100_000; // > 24 hours ago

        // Blob A: accessed long ago (timestamp 100), but only 1 remote seed
        upsert_blob(&db, "blob_rare", None, 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = 'blob_rare'",
                rusqlite::params![old_time, 100i64],
            ).unwrap();
        }
        crate::storage::blob_tracker::record_peer_seed(&db, "blob_rare", "peer1").unwrap();

        // Blob B: accessed recently (timestamp 500), but has 5 remote seeds (abundant)
        upsert_blob(&db, "blob_abundant", None, 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = 'blob_abundant'",
                rusqlite::params![old_time, 500i64],
            ).unwrap();
        }
        for p in 1..=5 {
            crate::storage::blob_tracker::record_peer_seed(&db, "blob_abundant", &format!("peer_{p}")).unwrap();
        }

        let candidates = select_eviction_candidates(&db, Some("my_node"), now).unwrap();
        assert_eq!(candidates.len(), 2);
        // Abundant blob (5 seeds) MUST be evicted before rare blob (1 seed), even though accessed more recently
        assert_eq!(candidates[0].hash, "blob_abundant");
        assert_eq!(candidates[1].hash, "blob_rare");
    }

    #[test]
    fn sole_seed_hard_block_never_evicted() {
        let (_dir, db) = make_db();
        let now = 2_000_000i64;
        let old_time = now - 100_000; // > 24 hours ago

        // Blob with 0 remote seeds (we are sole seed)
        upsert_blob(&db, "sole_seed_blob", None, 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = 'sole_seed_blob'",
                rusqlite::params![old_time, 50i64],
            ).unwrap();
        }

        let candidates = select_eviction_candidates(&db, Some("my_node"), now).unwrap();
        assert!(candidates.is_empty(), "Sole seed blob (0 remote seeds) must NEVER be evicted");
    }

    #[test]
    fn track4_abundant_files_evicted_by_oldest_lru_before_rare_and_emergency_relax_dwell() {
        let (_dir, db) = make_db();
        let now = 2_000_000i64;
        let old_time = now - 100_000;

        // Rare blob (1 seed, oldest LRU=50)
        upsert_blob(&db, "rare_1", None, 500, false, None).unwrap();
        // Abundant blob A (3 seeds, older LRU=100)
        upsert_blob(&db, "abundant_old", None, 500, false, None).unwrap();
        // Abundant blob B (5 seeds, newer LRU=900)
        upsert_blob(&db, "abundant_new", None, 500, false, None).unwrap();
        // Recent abundant blob (4 seeds, within 24h dwell guard)
        upsert_blob(&db, "recent_abundant", None, 500, false, None).unwrap();

        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = 50 WHERE hash = 'rare_1'",
                rusqlite::params![old_time],
            )
            .unwrap();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = 100 WHERE hash = 'abundant_old'",
                rusqlite::params![old_time],
            )
            .unwrap();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = 900 WHERE hash = 'abundant_new'",
                rusqlite::params![old_time],
            )
            .unwrap();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?1 WHERE hash = 'recent_abundant'",
                rusqlite::params![now - 60],
            )
            .unwrap();
        }

        crate::storage::blob_tracker::record_peer_seed(&db, "rare_1", "p1").unwrap();
        for p in 1..=3 {
            crate::storage::blob_tracker::record_peer_seed(&db, "abundant_old", &format!("p{p}")).unwrap();
        }
        for p in 1..=5 {
            crate::storage::blob_tracker::record_peer_seed(&db, "abundant_new", &format!("p{p}")).unwrap();
        }
        for p in 1..=4 {
            crate::storage::blob_tracker::record_peer_seed(&db, "recent_abundant", &format!("p{p}")).unwrap();
        }

        // Normal pass (relax_dwell = false): abundant oldest LRU first, then abundant newer, then rare; recent skipped.
        let normal = select_eviction_candidates_ext(&db, Some("my_node"), now, false).unwrap();
        let hashes: Vec<&str> = normal.iter().map(|b| b.hash.as_str()).collect();
        assert_eq!(hashes, vec!["abundant_old", "abundant_new", "rare_1"]);

        // Emergency pass (>= 95% hard cap -> relax_dwell = true): recent abundant blob is now eligible.
        assert!((EVICTION_EMERGENCY_WATERMARK - 0.95).abs() < f64::EPSILON);
        let emergency = select_eviction_candidates_ext(&db, Some("my_node"), now, true).unwrap();
        assert!(emergency.iter().any(|b| b.hash == "recent_abundant"));
    }

    #[tokio::test]
    async fn eviction_worker_releases_engine_lock_before_pass() {
        let (dir, db) = make_db();
        let store = IrohEngine::load_store(&dir.path().join("blobs"))
            .await
            .expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let engine_lock = Arc::new(tokio::sync::RwLock::new(Some(engine)));

        let tx = spawn_eviction_worker(
            db.clone(),
            engine_lock.clone(),
            Arc::new(DiskSizeCache::new()),
        );
        tx.send(()).await.expect("trigger eviction pass");

        // Give the worker a tick to start the pass, then verify write + read locks stay fast
        tokio::task::yield_now().await;
        let start = std::time::Instant::now();
        {
            let _w = engine_lock.write().await;
        }
        {
            let _r = engine_lock.read().await;
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "engine_lock write+read stalled during eviction worker pass: {:?}",
            elapsed
        );
        drop(tx);
    }

    #[tokio::test]
    async fn track8_concurrent_db_and_engine_locks_have_no_deadlock_cycle() {
        let _sync_test_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        let (dir, db) = make_db();
        let store = IrohEngine::load_store(&dir.path().join("blobs"))
            .await
            .expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let engine_lock = Arc::new(tokio::sync::RwLock::new(Some(engine)));

        // Drop the returned trigger handle immediately (mirrors lib.rs startup) and verify
        // concurrent network switches + DB reads/writes complete without deadlock.
        let _dropped_tx = spawn_eviction_worker(
            db.clone(),
            engine_lock.clone(),
            Arc::new(DiskSizeCache::new()),
        );
        drop(_dropped_tx);

        let mut tasks = Vec::new();
        for i in 0..8 {
            let db_c = db.clone();
            let eng_c = engine_lock.clone();
            tasks.push(tokio::spawn(async move {
                for j in 0..5 {
                    let secret = if (i + j) % 2 == 0 { "" } else { "test-cohort" };
                    db_c.switch_network(secret).expect("switch_network");
                    {
                        let mut guard = eng_c.write().await;
                        if let Some(e) = guard.as_mut() {
                            e.update_network_alpn(db_c.clone()).await;
                        }
                    }
                    let _ = db_c.get_setting("network_secret");
                    let _snap = eng_c.read().await.clone();
                }
            }));
        }

        tokio::time::timeout(Duration::from_secs(30), async move {
            for t in tasks {
                t.await.expect("task must not panic");
            }
        })
        .await
        .expect("concurrent engine_lock + db lock operations must not deadlock");
    }

    /// Seed a real blob into `FsStore` (with hash + name tags), write a physical
    /// `.data` file under `blob_dir/data/`, insert into `local_blobs` with explicit
    /// `written_at`/`last_accessed_at`, and record `remote_seeds` peer seeds.
    #[allow(clippy::too_many_arguments)]
    async fn seed_eviction_blob(
        db: &Arc<Database>,
        engine: &IrohEngine,
        blob_dir: &std::path::Path,
        payload: &[u8],
        name: &str,
        size_bytes: u64,
        is_pinned: bool,
        written_at: i64,
        last_accessed_at: i64,
        remote_seeds: usize,
    ) -> String {
        let outcome = engine
            .store
            .blobs()
            .add_bytes(payload.to_vec())
            .await
            .expect("add_bytes to test FsStore");
        let hash = outcome.hash.to_string();
        let hash_and_fmt = outcome.hash_and_format();
        engine
            .store
            .tags()
            .set(hash.as_bytes(), hash_and_fmt)
            .await
            .expect("set hash tag");
        engine
            .store
            .tags()
            .set(name.as_bytes(), hash_and_fmt)
            .await
            .expect("set name tag");

        let data_dir = blob_dir.join("data");
        std::fs::create_dir_all(&data_dir).expect("create blob data dir");
        std::fs::write(data_dir.join(format!("{hash}.data")), payload)
            .expect("write physical .data file");

        upsert_blob(db, &hash, Some(name), size_bytes, is_pinned, None).expect("upsert_blob");
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = ?3",
                rusqlite::params![written_at, last_accessed_at, &hash],
            )
            .expect("update blob timestamps");
        }
        for p in 1..=remote_seeds {
            crate::storage::blob_tracker::record_peer_seed(db, &hash, &format!("remote_peer_{p}"))
                .expect("record_peer_seed");
        }
        hash
    }

    #[tokio::test]
    async fn eviction_pass_normal_evicts_above_90_to_80_preserving_pinned_and_sole_seed() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let blob_dir = db.resolve_blob_dir();
        let store = IrohEngine::load_store(&blob_dir).await.expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let cache = Arc::new(DiskSizeCache::new());

        // Quota = 1000B -> high = 900B, low = 800B, emergency = 950B.
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let old_ts = now - 100_000; // > 24h ago
        let recent_ts = now - 60; // within 24h dwell guard

        // Pinned blob (500B) — must never be evicted or count toward unpinned usage.
        let pinned_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"pinned-payload-data",
            "pinned.pdf",
            500,
            true,
            old_ts,
            old_ts,
            5,
        )
        .await;

        // Four unpinned blobs of 235B each = 940B (> 900 high_mark, < 950 emergency_mark):
        // 1. Sole-seed (0 remote seeds, old) — protected by sole-seed hard block
        let sole_seed_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"sole-seed-payload-data",
            "sole_seed.pdf",
            235,
            false,
            old_ts,
            old_ts - 500,
            0,
        )
        .await;
        // 2. Old abundant (4 remote seeds, oldest LRU) — MUST be evicted first
        let evict_target_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"old-abundant-payload-data",
            "old_abundant.pdf",
            235,
            false,
            old_ts,
            old_ts - 200,
            4,
        )
        .await;
        // 3. Old rare (1 remote seed) — survives because evicting #2 drops used to 705 <= 800
        let old_rare_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"old-rare-payload-data",
            "old_rare.pdf",
            235,
            false,
            old_ts,
            old_ts - 100,
            1,
        )
        .await;
        // 4. Recent abundant (5 remote seeds, <24h) — protected by dwell guard in normal pass
        let recent_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"recent-abundant-payload-data",
            "recent_abundant.pdf",
            235,
            false,
            recent_ts,
            recent_ts,
            5,
        )
        .await;

        assert_eq!(total_unpinned_bytes(&db).unwrap(), 940);

        let deleted = run_eviction_pass_with_cache(&db, &engine, Some(&cache))
            .await
            .expect("normal eviction pass");
        assert_eq!(deleted, 1, "should evict exactly 1 blob to drop from 940B to 705B <= 800B");
        assert_eq!(total_unpinned_bytes(&db).unwrap(), 705);

        let data_dir = blob_dir.join("data");
        // Evicted blob is gone from SQLite, iroh-blobs tags (hash + name), and disk.
        assert!(crate::storage::blob_tracker::get_blob(&db, &evict_target_hash)
            .unwrap()
            .is_none());
        assert!(engine
            .store
            .tags()
            .get(evict_target_hash.as_bytes())
            .await
            .unwrap()
            .is_none());
        assert!(engine
            .store
            .tags()
            .get(b"old_abundant.pdf".as_slice())
            .await
            .unwrap()
            .is_none());
        assert!(!data_dir.join(format!("{evict_target_hash}.data")).exists());

        // Pinned, sole-seed, old rare, and recent blobs all survive in SQLite, tags, and disk.
        for (h, name) in [
            (&pinned_hash, "pinned.pdf"),
            (&sole_seed_hash, "sole_seed.pdf"),
            (&old_rare_hash, "old_rare.pdf"),
            (&recent_hash, "recent_abundant.pdf"),
        ] {
            assert!(
                crate::storage::blob_tracker::get_blob(&db, h)
                    .unwrap()
                    .is_some(),
                "expected {name} to remain in SQLite"
            );
            assert!(
                engine.store.tags().get(h.as_bytes()).await.unwrap().is_some(),
                "expected {name} hash tag to remain"
            );
            assert!(
                data_dir.join(format!("{h}.data")).exists(),
                "expected {name} disk file to remain"
            );
        }

        // DiskSizeCache was refreshed post-eviction and reflects current disk size.
        assert!(!cache.is_dirty(), "DiskSizeCache must be clean after eviction refresh");
        let actual_disk_bytes = crate::storage::path_utils::calculate_dir_size(&blob_dir);
        assert_eq!(cache.get_cached(), actual_disk_bytes);
    }

    #[tokio::test]
    async fn eviction_pass_emergency_95_relaxes_dwell_guard_and_preserves_sole_seed() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let blob_dir = db.resolve_blob_dir();
        let store = IrohEngine::load_store(&blob_dir).await.expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let cache = Arc::new(DiskSizeCache::new());

        // Quota = 1000B -> emergency = 950B, low = 800B.
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let recent_ts = now - 60; // within 24h dwell guard

        // Sole-seed recent blob (200B, 0 remote seeds) — must still survive emergency pass.
        let sole_seed_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"emergency-sole-seed",
            "emergency_sole.pdf",
            200,
            false,
            recent_ts,
            recent_ts - 50,
            0,
        )
        .await;

        // Four recent multi-seed blobs (200B each) -> total unpinned = 1000B >= 950B emergency mark.
        let recent_oldest_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"emergency-recent-1",
            "emergency_1.pdf",
            200,
            false,
            recent_ts,
            recent_ts - 40,
            4,
        )
        .await;
        let recent_second_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"emergency-recent-2",
            "emergency_2.pdf",
            200,
            false,
            recent_ts,
            recent_ts - 30,
            4,
        )
        .await;
        let recent_third_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"emergency-recent-3",
            "emergency_3.pdf",
            200,
            false,
            recent_ts,
            recent_ts - 20,
            4,
        )
        .await;
        let recent_fourth_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"emergency-recent-4",
            "emergency_4.pdf",
            200,
            false,
            recent_ts,
            recent_ts - 10,
            4,
        )
        .await;

        assert_eq!(total_unpinned_bytes(&db).unwrap(), 1000);

        let deleted = run_eviction_pass_with_cache(&db, &engine, Some(&cache))
            .await
            .expect("emergency eviction pass");
        assert_eq!(deleted, 1, "evicting one 200B blob drops 1000B to 800B <= low_mark");
        assert_eq!(total_unpinned_bytes(&db).unwrap(), 800);

        let data_dir = blob_dir.join("data");
        // Oldest recent abundant blob evicted from SQLite, tags, and disk.
        assert!(crate::storage::blob_tracker::get_blob(&db, &recent_oldest_hash)
            .unwrap()
            .is_none());
        assert!(engine
            .store
            .tags()
            .get(recent_oldest_hash.as_bytes())
            .await
            .unwrap()
            .is_none());
        assert!(engine
            .store
            .tags()
            .get(b"emergency_1.pdf".as_slice())
            .await
            .unwrap()
            .is_none());
        assert!(!data_dir.join(format!("{recent_oldest_hash}.data")).exists());

        // Sole-seed and remaining recent blobs survive.
        for h in [
            &sole_seed_hash,
            &recent_second_hash,
            &recent_third_hash,
            &recent_fourth_hash,
        ] {
            assert!(crate::storage::blob_tracker::get_blob(&db, h).unwrap().is_some());
            assert!(data_dir.join(format!("{h}.data")).exists());
        }

        assert!(!cache.is_dirty());
        assert_eq!(
            cache.get_cached(),
            crate::storage::path_utils::calculate_dir_size(&blob_dir)
        );
    }

    #[tokio::test]
    async fn eviction_pass_cleans_invalid_hash_rows_and_orphaned_disk_blobs() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let blob_dir = db.resolve_blob_dir();
        let store = IrohEngine::load_store(&blob_dir).await.expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let cache = Arc::new(DiskSizeCache::new());

        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let old_ts = now - 100_000;

        // Invalid BLAKE3 hash row in SQLite (150B; removing it drops used to 850B > 800B low_mark
        // so valid_hash must still be evicted to bring usage below low_mark).
        let bad_hash = "not-a-valid-blake3-hash";
        upsert_blob(&db, bad_hash, Some("corrupt.bin"), 150, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = ?3",
                rusqlite::params![old_ts, old_ts - 500, bad_hash],
            )
            .unwrap();
        }
        for p in 1..=5 {
            crate::storage::blob_tracker::record_peer_seed(&db, bad_hash, &format!("p{p}"))
                .unwrap();
        }

        // Valid eligible unpinned blob (850B) -> total unpinned = 1000B > 900B high_mark.
        let valid_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"valid-evictable-payload",
            "valid.pdf",
            850,
            false,
            old_ts,
            old_ts - 100,
            3,
        )
        .await;

        // Orphaned physical .data file on disk (> 1000B so disk_bytes > high_mark triggers orphan cleanup).
        let orphan_hash = format!("{:064x}", 0xdeadbeefu64);
        let orphan_path = blob_dir.join("data").join(format!("{orphan_hash}.data"));
        std::fs::write(&orphan_path, vec![0xABu8; 2048]).unwrap();
        assert!(orphan_path.exists());

        let deleted = run_eviction_pass_with_cache(&db, &engine, Some(&cache))
            .await
            .expect("eviction pass with invalid hash and orphan");
        assert_eq!(deleted, 1, "only valid evicted blob increments deleted count");

        // Invalid hash row was cleaned up from SQLite.
        assert!(crate::storage::blob_tracker::get_blob(&db, bad_hash)
            .unwrap()
            .is_none());
        // Valid blob was evicted from SQLite, tags, and disk.
        assert!(crate::storage::blob_tracker::get_blob(&db, &valid_hash)
            .unwrap()
            .is_none());
        assert!(!blob_dir
            .join("data")
            .join(format!("{valid_hash}.data"))
            .exists());
        // Orphaned disk file was pruned.
        assert!(!orphan_path.exists(), "orphaned disk blob must be deleted");

        assert!(!cache.is_dirty());
        assert_eq!(
            cache.get_cached(),
            crate::storage::path_utils::calculate_dir_size(&blob_dir)
        );
    }

    #[tokio::test]
    async fn eviction_pass_full_mirror_skips_eviction_and_preserves_blobs() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let blob_dir = db.resolve_blob_dir();
        let store = IrohEngine::load_store(&blob_dir).await.expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");
        let cache = Arc::new(DiskSizeCache::new());

        db.set_setting("cache_limit_bytes", "100").unwrap();
        db.set_setting("full_mirror", "true").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let old_ts = now - 100_000;

        let blob_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"full-mirror-payload",
            "mirror.pdf",
            500,
            false,
            old_ts,
            old_ts,
            5,
        )
        .await;

        let deleted = run_eviction_pass_with_cache(&db, &engine, Some(&cache))
            .await
            .expect("full-mirror eviction pass");
        assert_eq!(deleted, 0);
        assert!(crate::storage::blob_tracker::get_blob(&db, &blob_hash)
            .unwrap()
            .is_some());
        assert!(engine
            .store
            .tags()
            .get(blob_hash.as_bytes())
            .await
            .unwrap()
            .is_some());
        assert!(blob_dir
            .join("data")
            .join(format!("{blob_hash}.data"))
            .exists());
    }

    #[tokio::test]
    async fn eviction_pass_invalid_hash_decrements_used_and_avoids_over_eviction() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let blob_dir = db.resolve_blob_dir();
        let store = IrohEngine::load_store(&blob_dir).await.expect("load store");
        let engine = IrohEngine::start_for_test(dir.path(), db.clone(), store)
            .await
            .expect("start test engine");

        // Quota = 1000B -> high_mark = 900B, low_mark = 800B.
        db.set_setting("cache_limit_bytes", "1000").unwrap();
        db.set_setting("full_mirror", "false").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let old_ts = now - 100_000;

        // Invalid hash row of 400B + valid blob of 600B = 1000B (> 900B high_mark).
        // Deleting the invalid row drops `used` to 600B <= 800B low_mark, so `valid_hash` must survive!
        let bad_hash = "corrupt-invalid-hash-accounting";
        upsert_blob(&db, bad_hash, Some("corrupt.bin"), 400, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET written_at = ?1, last_accessed_at = ?2 WHERE hash = ?3",
                rusqlite::params![old_ts, old_ts - 500, bad_hash],
            )
            .unwrap();
        }
        for p in 1..=5 {
            crate::storage::blob_tracker::record_peer_seed(&db, bad_hash, &format!("p{p}"))
                .unwrap();
        }

        let valid_hash = seed_eviction_blob(
            &db,
            &engine,
            &blob_dir,
            b"valid-must-survive-payload",
            "survive.pdf",
            600,
            false,
            old_ts,
            old_ts - 100,
            3,
        )
        .await;

        let deleted = run_eviction_pass_with_cache(&db, &engine, None)
            .await
            .expect("eviction pass");
        assert_eq!(
            deleted, 0,
            "deleting invalid-hash row dropped usage below low_mark; valid blob must not be over-evicted"
        );
        assert!(crate::storage::blob_tracker::get_blob(&db, bad_hash)
            .unwrap()
            .is_none());
        assert!(crate::storage::blob_tracker::get_blob(&db, &valid_hash)
            .unwrap()
            .is_some());
        assert!(blob_dir
            .join("data")
            .join(format!("{valid_hash}.data"))
            .exists());
    }
}
