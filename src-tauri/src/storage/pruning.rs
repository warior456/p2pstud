// src-tauri/src/storage/pruning.rs
// Catalog Lifecycle Pruning background worker.
// Purges dead files (0 seeds for >= 2 years) and deprioritizes old files (> 5 years).
// Pinned files are strictly immune from pruning.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rand::RngExt;
use tokio::sync::RwLock;

use crate::p2p::engine::IrohEngine;
use crate::p2p::sync::{broadcast_catalog_event_with_db, SyncMessage};
use crate::storage::path_utils::DiskSizeCache;
use crate::storage::blob_tracker::{
    delete_blob, prune_expired_seeding_receipts, prune_stale_empty_remote_virtual_folders,
    prune_stale_file_seeds, prune_stale_peer_versions,
};
use crate::storage::db::{sweep_orphaned_blob_metadata_in_conn, Database};

pub const TWO_YEARS_SECS: i64 = 63_072_000;
pub const FIVE_YEARS_SECS: i64 = 157_766_400;
/// Retention window for remote (non-local-origin) deletion tombstones (90 days).
pub const REMOTE_TOMBSTONE_TTL_SECS: i64 = 90 * 86_400;

/// Prune expired remote deletion tombstones older than [`REMOTE_TOMBSTONE_TTL_SECS`],
/// strictly preserving all local-origin tombstones (`is_local_origin = 1`).
pub fn prune_expired_remote_tombstones(db: &Database, now: i64) -> Result<usize> {
    let cutoff = now.saturating_sub(REMOTE_TOMBSTONE_TTL_SECS);
    let conn = db.lock();
    let deleted = conn.execute(
        "DELETE FROM deleted_blobs WHERE is_local_origin = 0 AND deleted_at < ?1",
        rusqlite::params![cutoff],
    )?;
    if deleted > 0 {
        tracing::info!(deleted, cutoff, "Pruned expired remote deletion tombstones");
    }
    Ok(deleted)
}

/// Run a single lifecycle pruning pass.
/// Returns the list of purged blob hashes.
pub async fn run_lifecycle_pruning_pass(
    db: &Arc<Database>,
    engine: Option<&IrohEngine>,
) -> Result<Vec<String>> {
    let start_gen = db.network_generation();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    type PruningCandidates = (std::path::PathBuf, Vec<(String, Option<String>)>);

    // Step A & B: Refresh last_any_seed_seen_at, snapshot blob_dir, and identify dead unpinned files
    // under `start_gen` so a concurrent workspace switch never mixes catalogs.
    let Some(init_res) = db.run_for_generation(
        start_gen,
        || -> Result<PruningCandidates> {
            let dead_candidates = {
                let conn = db.lock();
                let _ = conn.execute(
                    "UPDATE local_blobs SET last_any_seed_seen_at = ?1
                     WHERE hash IN (
                         SELECT DISTINCT hash FROM file_seeds WHERE last_seen_at > ?1 - 3600
                     )",
                    rusqlite::params![now],
                );

                let mut stmt = conn.prepare(
                    "SELECT hash, name FROM local_blobs
                     WHERE is_pinned = 0
                       AND (
                         last_any_seed_seen_at < ?1 - ?2
                         OR (last_any_seed_seen_at IS NULL AND catalog_first_seen_at < ?1 - ?2)
                       )",
                )?;
                let rows = stmt.query_map(rusqlite::params![now, TWO_YEARS_SECS], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                list
            };
            let blob_dir = db.resolve_blob_dir();
            Ok((blob_dir, dead_candidates))
        },
    ) else {
        return Ok(Vec::new());
    };
    let (blob_dir, dead_candidates) = init_res?;

    let mut purged = Vec::new();
    for (hash_str, name) in dead_candidates {
        if db.network_generation() != start_gen {
            return Ok(purged);
        }
        tracing::info!(hash = %hash_str, name = ?name, "Pruning dead file — 0 seeds for 2+ years");

        // Double check pin status for absolute safety under `start_gen`
        let Some(is_pinned) = db.with_conn_for_gen(start_gen, |conn| {
            conn.query_row(
                "SELECT is_pinned FROM local_blobs WHERE hash = ?1",
                rusqlite::params![&hash_str],
                |r| r.get::<_, i64>(0).map(|v| v != 0),
            )
            .unwrap_or(false)
        }) else {
            return Ok(purged);
        };

        if is_pinned {
            continue; // Pinned files are strictly immune to pruning
        }

        // Check whether any other workspace references this hash before purging shared FsStore bytes (HIGH-1)
        let db_check = Arc::clone(db);
        let hash_check = hash_str.clone();
        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
            db_check.is_hash_referenced_in_other_workspaces(&hash_check)
        })
        .await
        .unwrap_or(true);

        if db.network_generation() != start_gen {
            return Ok(purged);
        }

        // Delete from SQLite first (guarded by `start_gen`) so a concurrent workspace switch
        // never removes shared FsStore tags or disk files for the wrong workspace.
        let Some(del_res) = db.run_for_generation(start_gen, || delete_blob(db, &hash_str)) else {
            return Ok(purged);
        };
        if del_res.is_ok() {
            if !referenced_elsewhere {
                // Delete from local blob store tags if present
                if let Some(eng) = engine {
                    let _ = eng.store.tags().delete(hash_str.as_bytes()).await;
                    if let Some(n) = &name {
                        let _ = eng.store.tags().delete(n.as_bytes()).await;
                    }
                }

                // Physically remove files (.data, .obao4, etc.) from disk on a blocking thread
                let del_dir = blob_dir.clone();
                let hash_owned = hash_str.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::storage::path_utils::delete_blob_files_from_disk(&del_dir, &hash_owned);
                })
                .await;
            }

            purged.push(hash_str.clone());

            // Broadcast deletion to peers if engine is running and active workspace is unchanged
            if db.network_generation() != start_gen {
                return Ok(purged);
            }
            if let Some(eng) = engine {
                let our_id = eng.node_id().to_string();
                broadcast_catalog_event_with_db(
                    &eng.endpoint,
                    db,
                    &eng.sync_alpn,
                    SyncMessage::FileDeleted {
                        hash: hash_str,
                        deleter_node_id: our_id,
                    },
                )
                .await;
            }
        }
    }

    // Step C: Prune expired remote deletion tombstones, expired seeding receipts, stale
    // peer_versions, stale file_seeds, stale empty remote virtual folders, and sweep any
    // orphaned sync metadata rows (SQLite DoS defense).
    let local_node_id = engine.map(|e| e.node_id().to_string());
    if let Some(res) = db.run_for_generation(start_gen, || -> Result<()> {
        let _ = prune_expired_remote_tombstones(db, now)?;
        let _ = prune_expired_seeding_receipts(db, now)?;
        let _ = prune_stale_peer_versions(db, now)?;
        let _ = prune_stale_file_seeds(db, now)?;
        let _ = prune_stale_empty_remote_virtual_folders(db, now, local_node_id.as_deref())?;
        {
            let conn = db.lock();
            sweep_orphaned_blob_metadata_in_conn(&conn)?;
        }
        Ok(())
    }) {
        res?;
    }

    Ok(purged)
}

/// Spawns the daily lifecycle pruning worker.
pub fn spawn_lifecycle_pruning_worker(
    db: Arc<Database>,
    engine_lock: Arc<RwLock<Option<IrohEngine>>>,
    disk_size_cache: Arc<DiskSizeCache>,
) {
    tokio::spawn(async move {
        // Jitter initial start between 0 and 3600 seconds to stagger swarm nodes
        let jitter_secs = rand::rng().random_range(10..=60);
        tokio::time::sleep(Duration::from_secs(jitter_secs)).await;

        let mut interval = tokio::time::interval(Duration::from_secs(86400));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut consecutive_errors: u32 = 0;
        loop {
            interval.tick().await;

            let engine_opt = {
                let guard = engine_lock.read().await;
                guard.clone()
            };
            match run_lifecycle_pruning_pass(&db, engine_opt.as_ref()).await {
                Ok(purged) => {
                    consecutive_errors = 0;
                    if !purged.is_empty() {
                        disk_size_cache.mark_dirty();
                    }
                }
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_secs = (10u64.saturating_mul(1u64 << consecutive_errors.min(5))).min(600);
                    tracing::warn!(consecutive_errors, backoff_secs, "Lifecycle pruning pass error: {err:#}");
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

    fn make_test_db() -> (TempDir, Arc<Database>) {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        (dir, db)
    }

    #[tokio::test]
    async fn test_dead_file_purged_after_two_years() {
        let (_dir, db) = make_test_db();
        let now = 100_000_000i64;
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        // Insert unpinned file with 0 seeds for 3 years
        upsert_blob(&db, "dead_blob", Some("old_notes.pdf"), 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = 'dead_blob'",
                rusqlite::params![three_years_ago],
            ).unwrap();
        }

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert!(purged.contains(&"dead_blob".to_string()));
        assert!(get_blob(&db, "dead_blob").unwrap().is_none());
    }

    #[tokio::test]
    async fn test_pinned_file_survives_lifecycle_pruning() {
        let (_dir, db) = make_test_db();
        let now = 100_000_000i64;
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        // Insert PINNED file with 0 seeds for 3 years
        upsert_blob(&db, "pinned_dead_blob", Some("essential.pdf"), 500, true, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = 'pinned_dead_blob'",
                rusqlite::params![three_years_ago],
            ).unwrap();
        }

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert!(!purged.contains(&"pinned_dead_blob".to_string()));
        assert!(get_blob(&db, "pinned_dead_blob").unwrap().is_some());
    }

    fn current_unix_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[tokio::test]
    async fn test_recent_file_seed_refreshes_last_any_seed_seen_at_and_prevents_pruning() {
        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        upsert_blob(&db, "revived_blob", Some("active.pdf"), 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = 'revived_blob'",
                rusqlite::params![three_years_ago],
            )
            .unwrap();
            // Recent seed seen within last 3600 seconds must refresh last_any_seed_seen_at
            conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES ('revived_blob', 'peer_recent', ?1)",
                rusqlite::params![now - 60],
            )
            .unwrap();
        }

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert!(!purged.contains(&"revived_blob".to_string()));

        let rec = get_blob(&db, "revived_blob").unwrap().expect("Revived blob must survive");
        assert!(
            rec.last_any_seed_seen_at.unwrap_or(0) >= now - 5,
            "last_any_seed_seen_at should be refreshed to current timestamp"
        );
    }

    #[tokio::test]
    async fn test_stale_file_seed_does_not_refresh_and_blob_is_purged() {
        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        upsert_blob(&db, "stale_seed_blob", Some("stale.pdf"), 500, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = 'stale_seed_blob'",
                rusqlite::params![three_years_ago],
            )
            .unwrap();
            // Stale seed older than 3600 seconds must NOT refresh last_any_seed_seen_at
            conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES ('stale_seed_blob', 'peer_stale', ?1)",
                rusqlite::params![now - 7200],
            )
            .unwrap();
        }

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert!(purged.contains(&"stale_seed_blob".to_string()));
        assert!(get_blob(&db, "stale_seed_blob").unwrap().is_none());
    }

    #[tokio::test]
    async fn test_null_last_any_seed_seen_at_uses_catalog_first_seen_at_fallback() {
        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        // Old blob with last_any_seed_seen_at IS NULL -> must be purged via catalog_first_seen_at fallback
        upsert_blob(&db, "null_seed_old", Some("old_null.pdf"), 500, false, None).unwrap();
        // Recent blob with last_any_seed_seen_at IS NULL -> must survive
        upsert_blob(&db, "null_seed_recent", Some("new_null.pdf"), 500, false, None).unwrap();

        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = NULL WHERE hash = 'null_seed_old'",
                rusqlite::params![three_years_ago],
            )
            .unwrap();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = NULL WHERE hash = 'null_seed_recent'",
                rusqlite::params![now - 1000],
            )
            .unwrap();
        }

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert!(purged.contains(&"null_seed_old".to_string()));
        assert!(!purged.contains(&"null_seed_recent".to_string()));
        assert!(get_blob(&db, "null_seed_old").unwrap().is_none());
        assert!(get_blob(&db, "null_seed_recent").unwrap().is_some());
    }

    #[tokio::test]
    async fn test_pruning_deletes_physical_blob_files_from_disk() {
        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let three_years_ago = now - (TWO_YEARS_SECS + 10_000);

        // Use valid 64-character hex BLAKE3 digests (required by delete_blob_files_from_disk)
        let dead_hash = iroh_blobs::Hash::new(b"dead-disk-blob").to_hex().to_string();
        let alive_hash = iroh_blobs::Hash::new(b"alive-disk-blob").to_hex().to_string();

        upsert_blob(&db, &dead_hash, Some("dead_disk.pdf"), 1024, false, None).unwrap();
        upsert_blob(&db, &alive_hash, Some("alive_disk.pdf"), 1024, false, None).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = ?2",
                rusqlite::params![three_years_ago, &dead_hash],
            )
            .unwrap();
            conn.execute(
                "UPDATE local_blobs SET catalog_first_seen_at = ?1, last_any_seed_seen_at = ?1 WHERE hash = ?2",
                rusqlite::params![now - 100, &alive_hash],
            )
            .unwrap();
        }

        let blob_data_dir = db.resolve_blob_dir().join("data");
        std::fs::create_dir_all(&blob_data_dir).unwrap();
        let dead_data = blob_data_dir.join(format!("{dead_hash}.data"));
        let dead_obao = blob_data_dir.join(format!("{dead_hash}.obao4"));
        let dead_sizes = blob_data_dir.join(format!("{dead_hash}.sizes4"));
        let alive_data = blob_data_dir.join(format!("{alive_hash}.data"));

        std::fs::write(&dead_data, b"dead payload").unwrap();
        std::fs::write(&dead_obao, b"dead obao").unwrap();
        std::fs::write(&dead_sizes, b"dead sizes").unwrap();
        std::fs::write(&alive_data, b"alive payload").unwrap();

        let purged = run_lifecycle_pruning_pass(&db, None).await.unwrap();
        assert_eq!(purged, vec![dead_hash.clone()]);
        assert!(!dead_data.exists(), "Purged blob .data file must be deleted");
        assert!(!dead_obao.exists(), "Purged blob .obao4 file must be deleted");
        assert!(!dead_sizes.exists(), "Purged blob .sizes4 file must be deleted");
        assert!(alive_data.exists(), "Surviving blob .data file must remain intact");
    }

    #[tokio::test]
    async fn test_pruning_expires_old_remote_tombstones_and_preserves_local_origin() {
        use crate::storage::blob_tracker::{
            is_blob_tombstoned, record_deletion_tombstone, record_deletion_tombstone_local,
            DeletionTombstone,
        };

        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let expired_ts = now - REMOTE_TOMBSTONE_TTL_SECS - 3600;
        let fresh_ts = now - 3600;

        let remote_key = iroh::SecretKey::generate();
        let remote_id = remote_key.public().to_string();
        let local_key = iroh::SecretKey::generate();
        let local_id = local_key.public().to_string();

        let expired_remote_hash = iroh_blobs::Hash::new(b"expired-remote-tombstone").to_hex().to_string();
        let fresh_remote_hash = iroh_blobs::Hash::new(b"fresh-remote-tombstone").to_hex().to_string();
        let expired_local_hash = iroh_blobs::Hash::new(b"expired-local-tombstone").to_hex().to_string();

        upsert_blob(&db, &expired_remote_hash, Some("old_remote.pdf"), 128, false, Some(&remote_id)).unwrap();
        upsert_blob(&db, &fresh_remote_hash, Some("new_remote.pdf"), 128, false, Some(&remote_id)).unwrap();
        upsert_blob(&db, &expired_local_hash, Some("old_local.pdf"), 128, false, Some(&local_id)).unwrap();

        let t_expired_remote = DeletionTombstone::create_signed(
            expired_remote_hash.clone(),
            remote_id.clone(),
            expired_ts,
            &remote_key,
        );
        let t_fresh_remote = DeletionTombstone::create_signed(
            fresh_remote_hash.clone(),
            remote_id.clone(),
            fresh_ts,
            &remote_key,
        );
        let t_expired_local = DeletionTombstone::create_signed(
            expired_local_hash.clone(),
            local_id.clone(),
            expired_ts,
            &local_key,
        );

        assert!(record_deletion_tombstone(&db, &t_expired_remote).unwrap());
        assert!(record_deletion_tombstone(&db, &t_fresh_remote).unwrap());
        assert!(record_deletion_tombstone_local(&db, &t_expired_local).unwrap());

        run_lifecycle_pruning_pass(&db, None).await.unwrap();

        assert!(
            !is_blob_tombstoned(&db, &expired_remote_hash).unwrap(),
            "Expired remote tombstone must be pruned after REMOTE_TOMBSTONE_TTL_SECS"
        );
        assert!(
            is_blob_tombstoned(&db, &fresh_remote_hash).unwrap(),
            "Recent remote tombstone must be retained"
        );
        assert!(
            is_blob_tombstoned(&db, &expired_local_hash).unwrap(),
            "Expired local-origin tombstone must never be pruned"
        );
    }

    #[tokio::test]
    async fn test_pruning_sweeps_orphaned_metadata_and_expires_receipts_versions_seeds_and_remote_folders() {
        use crate::storage::blob_tracker::{
            create_virtual_folder_with_limits, list_virtual_folders,
            EMPTY_REMOTE_FOLDER_TTL_SECS, PEER_VERSION_ACTIVE_WINDOW_SECS,
            SEEDING_RECEIPT_TTL_SECS, STALE_FILE_SEED_TTL_SECS,
        };

        let (_dir, db) = make_test_db();
        let now = current_unix_secs();
        let alive_hash = iroh_blobs::Hash::new(b"alive-pruning-meta").to_hex().to_string();
        let orphan_hash = iroh_blobs::Hash::new(b"orphan-pruning-meta").to_hex().to_string();
        let remote_peer = iroh::SecretKey::generate().public().to_string();

        upsert_blob(&db, &alive_hash, Some("KeepDir/doc.pdf"), 512, false, Some(&remote_peer)).unwrap();
        create_virtual_folder_with_limits(&db, "LocalEmpty", None, None, None).unwrap();
        create_virtual_folder_with_limits(&db, "RemoteStaleEmpty/Nested", Some(&remote_peer), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "KeepDir", Some(&remote_peer), None, None).unwrap();

        {
            let conn = db.lock();
            // Backdate remote empty folder tree past EMPTY_REMOTE_FOLDER_TTL_SECS (and local empty too).
            let old_folder_ts = now - EMPTY_REMOTE_FOLDER_TTL_SECS - 3600;
            conn.execute("UPDATE virtual_folders SET created_at = ?1", rusqlite::params![old_folder_ts]).unwrap();

            // Orphaned seeding_receipts & catalog_entry_senders for non-existent hash.
            conn.execute(
                "INSERT INTO seeding_receipts(hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
                 VALUES(?1, 's1', 'r1', 100, ?2, 'sig_orphan')",
                rusqlite::params![&orphan_hash, now],
            ).unwrap();
            conn.execute(
                "INSERT INTO catalog_entry_senders(hash, sender_peer_id)
                 VALUES(?1, 's1')",
                rusqlite::params![&orphan_hash],
            ).unwrap();

            // Expired seeding receipt for alive hash.
            conn.execute(
                "INSERT INTO seeding_receipts(hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
                 VALUES(?1, 's1', 'r2', 100, ?2, 'sig_old')",
                rusqlite::params![&alive_hash, now - SEEDING_RECEIPT_TTL_SECS - 3600],
            ).unwrap();

            // Stale peer_versions & stale file_seeds.
            conn.execute(
                "INSERT INTO peer_versions(node_id, app_version, last_seen_at) VALUES('old_peer', '0.3.0', ?1)",
                rusqlite::params![now - PEER_VERSION_ACTIVE_WINDOW_SECS - 3600],
            ).unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES(?1, 'old_seeder', ?2)",
                rusqlite::params![&alive_hash, now - STALE_FILE_SEED_TTL_SECS - 3600],
            ).unwrap();
        }

        run_lifecycle_pruning_pass(&db, None).await.unwrap();

        let conn = db.lock();
        let receipts_left: i64 = conn.query_row("SELECT COUNT(*) FROM seeding_receipts", [], |r| r.get(0)).unwrap();
        let senders_left: i64 = conn.query_row("SELECT COUNT(*) FROM catalog_entry_senders WHERE hash = ?1", rusqlite::params![&orphan_hash], |r| r.get(0)).unwrap();
        let versions_left: i64 = conn.query_row("SELECT COUNT(*) FROM peer_versions", [], |r| r.get(0)).unwrap();
        let seeds_left: i64 = conn.query_row("SELECT COUNT(*) FROM file_seeds", [], |r| r.get(0)).unwrap();
        drop(conn);

        assert_eq!(receipts_left, 0, "orphaned and expired seeding_receipts must be pruned");
        assert_eq!(senders_left, 0, "orphaned catalog_entry_senders must be swept");
        assert_eq!(versions_left, 0, "stale peer_versions must be pruned");
        assert_eq!(seeds_left, 0, "stale file_seeds must be pruned");

        let folders = list_virtual_folders(&db).unwrap();
        assert!(folders.contains(&"LocalEmpty".to_string()), "local empty folder must be preserved");
        assert!(folders.contains(&"KeepDir".to_string()), "non-empty remote folder must be preserved");
        assert!(!folders.contains(&"RemoteStaleEmpty".to_string()), "stale empty remote folder tree must be pruned");
        assert!(!folders.contains(&"RemoteStaleEmpty/Nested".to_string()));
    }
}

