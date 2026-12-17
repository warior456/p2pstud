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
use crate::p2p::sync::{broadcast_catalog_event, SyncMessage};
use crate::storage::blob_tracker::{list_all_blobs_for_node, touch_blob};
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

/// Perform one auto-fill pass. Downloads un-cached workspace files from connected peers
/// until the local cache reaches ~80% of quota.
pub async fn run_hosting_fill_pass(
    db: &Arc<Database>,
    engine: &IrohEngine,
    bandwidth: Option<&Arc<BandwidthTracker>>,
) -> Result<usize> {
    if !is_auto_hosting_allowed(db) {
        tracing::debug!("Auto-fill hosting pass skipped: auto-hosting public files is disabled");
        return Ok(0);
    }

    if crate::p2p::network_profile::should_pause_on_battery(db) {
        tracing::debug!("Auto-fill hosting pass skipped: running on battery power");
        return Ok(0);
    }

    // Eco mode only allows narrow scarcity replication, never general auto-fill.
    if crate::p2p::network_profile::is_battery_eco_mode(db) {
        tracing::debug!("Auto-fill hosting pass skipped: battery eco mode");
        return Ok(0);
    }

    let target_bytes = get_target_hosting_bytes(db)?;
    let my_node_id = engine.node_id().to_string();
    let all_records = list_all_blobs_for_node(db, Some(&my_node_id))?;

    // Calculate current locally cached bytes
    let mut current_cached_bytes = 0u64;
    let mut missing_blobs = Vec::new();

    for record in &all_records {
        if let Ok(parsed_hash) = record.hash.parse::<iroh_blobs::Hash>() {
            if let Some(actual_size) = get_cached_blob_size(&engine.store, &parsed_hash).await {
                // AUDIT-13: Account quota using actual stored bytes rather than untrusted catalog size_bytes
                current_cached_bytes = current_cached_bytes.saturating_add(actual_size);
            } else {
                missing_blobs.push(record.clone());
            }
        }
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
            if owner != &my_node_id {
                candidate_seeders.push(owner.clone());
            }
        }
        {
            let conn = db.lock();
            let seed_res: Result<Vec<String>, rusqlite::Error> = (|| {
                let mut stmt = conn.prepare(
                    "SELECT peer_node_id FROM file_seeds WHERE hash = ?1 AND peer_node_id != ?2 ORDER BY last_seen_at DESC",
                )?;
                let rows = stmt.query_map(rusqlite::params![&missing.hash, &my_node_id], |r| r.get(0))?;
                let mut list = Vec::new();
                for r in rows.flatten() {
                    list.push(r);
                }
                Ok(list)
            })();
            if let Ok(list) = seed_res {
                for r in list {
                    if !candidate_seeders.contains(&r) {
                        candidate_seeders.push(r);
                    }
                }
            }
        }

        let mut actual_downloaded_size: Option<u64> = None;

        for seeder in candidate_seeders {
            if let Ok(seeder_id) = seeder.parse::<iroh::EndpointId>() {
                crate::p2p::sync::ensure_private_swarm_auth(&engine.endpoint, db, seeder_id).await;
                let downloader = engine.store.downloader(&engine.endpoint);
                if matches!(
                    tokio::time::timeout(
                        Duration::from_secs(120),
                        downloader.download(parsed_hash, vec![seeder_id]),
                    )
                    .await,
                    Ok(Ok(_))
                ) {
                    if let Some(actual_size) = get_cached_blob_size(&engine.store, &parsed_hash).await {
                        actual_downloaded_size = Some(actual_size);
                        break;
                    }
                }
            }
        }

        if let Some(actual_size) = actual_downloaded_size {
            // AUDIT-13 & AUDIT-38: If actual downloaded size exceeds remaining target quota (e.g. peer
            // advertised size_bytes = 0), persist true size_bytes and evict immediately so quota
            // cannot be bypassed and the worker never re-downloads it in an infinite SSD wear loop.
            if target_bytes < u64::MAX && current_cached_bytes.saturating_add(actual_size) > target_bytes {
                tracing::warn!(
                    hash = %missing.hash,
                    reported_size = missing.size_bytes,
                    actual_size,
                    target_bytes,
                    "Auto-hosted blob actual size exceeds target quota — evicting"
                );
                {
                    let conn = db.lock();
                    let _ = conn.execute(
                        "UPDATE local_blobs SET size_bytes = ?1 WHERE hash = ?2",
                        rusqlite::params![actual_size as i64, &missing.hash],
                    );
                }
                let _ = engine.store.tags().delete(missing.hash.as_bytes()).await;
                if let Some(name) = &missing.name {
                    let _ = engine.store.tags().delete(name.as_bytes()).await;
                }
                let blob_dir = db.resolve_blob_dir();
                crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, &missing.hash);
                continue;
            }

            current_cached_bytes = current_cached_bytes.saturating_add(actual_size);
            downloaded_count += 1;
            let _ = touch_blob(db, &missing.hash);
            if let Some(bw) = bandwidth {
                bw.record_download(actual_size);
            }

            // Broadcast to the swarm that this node is now actively seeding this blob!
            broadcast_catalog_event(
                &engine.endpoint,
                &engine.sync_alpn,
                SyncMessage::FileSeeded {
                    hash: missing.hash.clone(),
                    seeder_node_id: my_node_id.clone(),
                },
            )
            .await;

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
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(HOSTING_CHECK_INTERVAL_SECS));
        loop {
            interval.tick().await;

            // SECURITY (AUDIT-38): Clone IrohEngine and drop the RwLock read guard before downloading.
            let engine_opt = {
                let guard = engine_lock.read().await;
                guard.clone()
            };
            if let Some(engine) = engine_opt {
                if let Err(e) = run_hosting_fill_pass(&db, &engine, Some(&bandwidth)).await {
                    tracing::debug!("Hosting worker pass note: {:#}", e);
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
}
