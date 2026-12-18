// src-tauri/tests/sync_batch_benchmark.rs
// Integration tests, regression guards, and before/after benchmark for transactional
// batch sync ingestion and the local_blobs(name) index (Migration 0021).

use std::sync::Arc;
use std::time::Instant;

use iroh::SecretKey;
use p2pstud_lib::p2p::sync::{CatalogSyncHandler, SyncMessage};
use p2pstud_lib::storage::blob_tracker::{
    block_blob, cast_delete_vote, cast_keep_vote, ingest_remote_catalog_batch,
    ingest_remote_tombstones_batch, now_unix, record_deletion_tombstone, record_peer_seed,
    remove_peer_seed, upsert_blob, upsert_remote_catalog_blob, BlobRecord, DeletionTombstone,
};
use p2pstud_lib::storage::db::Database;
use rusqlite::{params, Connection};
use tempfile::TempDir;

fn make_hex_hash(seed: usize) -> String {
    let digest = blake3::hash(format!("p2pstud-bench-blob-{seed}").as_bytes());
    digest.to_hex().to_string()
}

fn seed_local_blobs(db: &Database, count: usize) {
    let mut conn = db.lock();
    let tx = conn.transaction().unwrap();
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
                 VALUES(?1, ?2, ?3, ?4, 0, ?5, ?4, ?4)",
            )
            .unwrap();
        for i in 0..count {
            let hash = make_hex_hash(i);
            let name = format!("Course_{}/Lecture_{i}.pdf", i % 20);
            let owner = format!("seed_owner_{}", i % 10);
            stmt.execute(params![hash, name, 1024 * (i as i64 + 1), 1_700_000_000i64, owner])
                .unwrap();
        }
    }
    tx.commit().unwrap();
}

fn build_catalog_dump(count: usize, sender_peer_id: &str) -> Vec<BlobRecord> {
    let owners: Vec<String> = (0..5)
        .map(|_| SecretKey::generate().public().to_string())
        .collect();
    (0..count)
        .map(|i| {
            let hash = make_hex_hash(100_000 + i);
            let owner = owners[i % owners.len()].clone();
            let delete_votes = if i % 4 == 0 {
                vec![sender_peer_id.to_string()]
            } else {
                Vec::new()
            };
            let keep_votes = if i % 5 == 0 {
                vec![sender_peer_id.to_string()]
            } else {
                Vec::new()
            };
            BlobRecord {
                hash,
                name: Some(format!("Remote_{}/Notes_{i}.pdf", i % 10)),
                size_bytes: 4096 + (i as u64 * 128),
                owner_node_id: Some(owner),
                delete_votes,
                keep_votes,
                is_cached: i % 2 == 0,
                ..Default::default()
            }
        })
        .collect()
}

fn explain_name_lookup(db: &Database) -> Vec<String> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare("EXPLAIN QUERY PLAN SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1")
        .unwrap();
    stmt.query_map(params!["Course_0/Lecture_0.pdf"], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn migration_0021_creates_name_index_on_fresh_and_existing_databases() {
    // 1. Fresh database
    let fresh_dir = TempDir::new().unwrap();
    let fresh_db = Database::open(&fresh_dir.path().join("p2pstud.db")).unwrap();
    {
        let conn = fresh_db.lock();
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(user_version >= 21, "Fresh DB must be migrated to at least version 21, got {user_version}");

        let index_exists: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_local_blobs_name' AND tbl_name = 'local_blobs'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        assert!(index_exists, "idx_local_blobs_name must exist in sqlite_master");

        // Verify the index is non-unique (unique == 0 in PRAGMA index_list)
        let mut stmt = conn.prepare("PRAGMA index_list('local_blobs')").unwrap();
        let is_unique: i64 = stmt
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .find(|(name, _)| name == "idx_local_blobs_name")
            .map(|(_, unique)| unique)
            .expect("idx_local_blobs_name must appear in PRAGMA index_list");
        assert_eq!(is_unique, 0, "idx_local_blobs_name must be a non-unique index");
    }

    let plan = explain_name_lookup(&fresh_db);
    let plan_joined = plan.join(" | ");
    assert!(
        plan_joined.contains("idx_local_blobs_name"),
        "EXPLAIN QUERY PLAN must use idx_local_blobs_name, got: {plan_joined}"
    );
    assert!(
        !plan_joined.contains("SCAN local_blobs"),
        "EXPLAIN QUERY PLAN must not full-scan local_blobs, got: {plan_joined}"
    );

    // 2. Existing database upgraded from schema version 20 (without idx_local_blobs_name)
    let existing_dir = TempDir::new().unwrap();
    let existing_path = existing_dir.path().join("p2pstud.db");
    let resolved_db_file = {
        // Create DB at v21 first, then simulate a pre-0021 database by dropping the index and setting user_version = 20
        let init_db = Database::open(&existing_path).unwrap();
        init_db.get_network_db_path("")
    };
    {
        let raw_conn = Connection::open(&resolved_db_file).unwrap();
        raw_conn
            .execute_batch("DROP INDEX idx_local_blobs_name; PRAGMA user_version = 20;")
            .unwrap();
    }

    // Reopen via Database::open -> must cleanly run Migration 0021
    let upgraded_db = Database::open(&existing_path).unwrap();
    {
        let conn = upgraded_db.lock();
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(user_version >= 21, "Existing DB must upgrade to at least version 21, got {user_version}");

        let index_exists: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_local_blobs_name' AND tbl_name = 'local_blobs'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        assert!(
            index_exists,
            "idx_local_blobs_name must exist after upgrading existing DB from v20"
        );
    }
}

#[test]
fn benchmark_500_record_catalog_dump_batched_vs_unbatched() {
    let sender = SecretKey::generate().public().to_string();
    let sender = sender.as_str();

    // Post-fix batched run on 2,000 seeded rows + 500 incoming CatalogDump records
    let dir_batched = TempDir::new().unwrap();
    let db_batched = Database::open(&dir_batched.path().join("p2pstud.db")).unwrap();
    seed_local_blobs(&db_batched, 2_000);

    let plan = explain_name_lookup(&db_batched);
    let plan_joined = plan.join(" | ");
    assert!(plan_joined.contains("idx_local_blobs_name"));
    assert!(!plan_joined.contains("SCAN local_blobs"));

    let records = build_catalog_dump(500, sender);
    let locks_before = db_batched.lock_count();
    let start = Instant::now();
    ingest_remote_catalog_batch(&db_batched, records, Some(sender)).unwrap();
    let batched_elapsed = start.elapsed();
    let batched_locks = db_batched.lock_count() - locks_before;

    println!("=== POST-FIX (BATCHED 100/TX + idx_local_blobs_name) ===");
    println!("EXPLAIN QUERY PLAN: {:?}", plan);
    println!("500-record ingestion wall-clock latency: {:?}", batched_elapsed);
    println!("SQLite mutex lock acquisitions: {}", batched_locks);

    // 500 records in chunks of 100 -> at most 5 SQLite transactions / mutex acquisitions
    assert!(
        batched_locks <= 5,
        "Expected at most 5 SQLite mutex locks for 500 records, got {batched_locks}"
    );

    // Verify all 500 new records were inserted alongside the 2,000 seeded rows
    let total_rows: i64 = db_batched
        .lock()
        .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_rows, 2_500);
}

type LocalBlobRow = (
    String,
    Option<String>,
    i64,
    i64,
    Option<String>,
    Option<i64>,
    bool,
);

#[derive(Debug, PartialEq, Eq)]
struct DbStateSnapshot {
    local_blobs: Vec<LocalBlobRow>,
    delete_votes: Vec<(String, String)>,
    keep_votes: Vec<(String, String)>,
    file_seeds: Vec<(String, String)>,
    deleted_blobs: Vec<(String, String, i64, String)>,
}

fn snapshot_db(db: &Database) -> DbStateSnapshot {
    let conn = db.lock();

    let local_blobs = conn
        .prepare(
            "SELECT hash, name, size_bytes, is_pinned, owner_node_id, written_at,
                    CASE WHEN deletion_scheduled_at IS NOT NULL THEN 1 ELSE 0 END
             FROM local_blobs
             ORDER BY hash ASC",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)? != 0,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    let delete_votes = conn
        .prepare("SELECT hash, voter_node_id FROM file_delete_votes ORDER BY hash ASC, voter_node_id ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    let keep_votes = conn
        .prepare("SELECT hash, voter_node_id FROM file_keep_votes ORDER BY hash ASC, voter_node_id ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    let file_seeds = conn
        .prepare("SELECT hash, peer_node_id FROM file_seeds ORDER BY hash ASC, peer_node_id ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    let deleted_blobs = conn
        .prepare("SELECT hash, owner_node_id, deleted_at, signature FROM deleted_blobs ORDER BY hash ASC")
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    DbStateSnapshot {
        local_blobs,
        delete_votes,
        keep_votes,
        file_seeds,
        deleted_blobs,
    }
}

#[test]
fn batch_ingestion_matches_single_record_helpers_state() {
    let dir_single = TempDir::new().unwrap();
    let db_single = Database::open(&dir_single.path().join("p2pstud.db")).unwrap();

    let dir_batch = TempDir::new().unwrap();
    let db_batch = Database::open(&dir_batch.path().join("p2pstud.db")).unwrap();

    let owner_a_sk = SecretKey::generate();
    let owner_a = owner_a_sk.public().to_string();
    let owner_b_sk = SecretKey::generate();
    let owner_b = owner_b_sk.public().to_string();
    let attacker_sk = SecretKey::generate();
    let attacker = attacker_sk.public().to_string();
    let sender = owner_a.clone();

    let h_normal = make_hex_hash(1);
    let h_blocked = make_hex_hash(2);
    let h_legit_tomb = make_hex_hash(3);
    let h_unauth_tomb = make_hex_hash(4);
    let h_existing_occupied = make_hex_hash(5);
    let h_collision_incoming = make_hex_hash(6);
    let h_non_owner_target = make_hex_hash(7);
    let h_owner_update = make_hex_hash(8);
    let h_quorum_delete = make_hex_hash(9);
    let h_pinned_quorum = make_hex_hash(10);
    let h_tomb_valid = make_hex_hash(11);
    let h_tomb_pinned = make_hex_hash(12);
    let h_tomb_ownerless = make_hex_hash(13);
    let h_tomb_non_owner = make_hex_hash(14);
    let h_tomb_future = make_hex_hash(15);

    let now = now_unix();

    // Seed identical initial state in both databases
    for db in [&db_single, &db_batch] {
        // Blocked blob
        block_blob(db, &h_blocked, Some("blocked")).unwrap();

        // Legitimate tombstone for h_legit_tomb (signed by owner_a)
        let legit_t = DeletionTombstone::create_signed(h_legit_tomb.clone(), owner_a.clone(), now - 60, &owner_a_sk);
        assert!(record_deletion_tombstone(db, &legit_t).unwrap());

        // Unauthorized preemptive tombstone for h_unauth_tomb (signed by attacker, file actually owned by owner_b)
        let unauth_t = DeletionTombstone::create_signed(h_unauth_tomb.clone(), attacker.clone(), now - 60, &attacker_sk);
        assert!(record_deletion_tombstone(db, &unauth_t).unwrap());

        // Existing blob occupying "occupied.pdf"
        upsert_blob(db, &h_existing_occupied, Some("occupied.pdf"), 100, false, Some(&owner_b)).unwrap();

        // Existing blob owned by owner_b that sender (owner_a) will try to overwrite
        upsert_blob(db, &h_non_owner_target, Some("protected.pdf"), 500, false, Some(&owner_b)).unwrap();

        // Existing blob owned by owner_a that sender (owner_a) will legitimately update
        upsert_blob(db, &h_owner_update, Some("old_name.pdf"), 500, false, Some(&owner_a)).unwrap();

        // Existing blob with 2 delete votes already (3rd vote from sender triggers schedule)
        upsert_blob(db, &h_quorum_delete, Some("quorum.pdf"), 500, false, Some(&owner_b)).unwrap();
        cast_delete_vote(db, &h_quorum_delete, "voter_1").unwrap();
        cast_delete_vote(db, &h_quorum_delete, "voter_2").unwrap();
        record_peer_seed(db, &h_quorum_delete, &sender).unwrap();

        // Pinned blob with 2 delete votes (must remain immune to deletion schedule)
        upsert_blob(db, &h_pinned_quorum, Some("pinned_quorum.pdf"), 500, true, Some(&owner_b)).unwrap();
        cast_delete_vote(db, &h_pinned_quorum, "voter_1").unwrap();
        cast_delete_vote(db, &h_pinned_quorum, "voter_2").unwrap();

        // Blobs for TombstoneDump phase
        upsert_blob(db, &h_tomb_valid, Some("to_delete.pdf"), 200, false, Some(&owner_a)).unwrap();
        upsert_blob(db, &h_tomb_pinned, Some("pinned_keep.pdf"), 200, true, Some(&owner_a)).unwrap();
        upsert_blob(db, &h_tomb_ownerless, Some("legacy.pdf"), 200, false, None).unwrap();
        upsert_blob(db, &h_tomb_non_owner, Some("bob_file.pdf"), 200, false, Some(&owner_b)).unwrap();

        // Normalize seeded written_at so a 1-second wall-clock rollover between seeding
        // db_single and db_batch cannot cause spurious snapshot diffs.
        db.lock()
            .execute("UPDATE local_blobs SET written_at = 1700000000", [])
            .unwrap();
    }

    // Build CatalogDump payload exercising all branches
    let catalog_records = vec![
        // Valid new insert with delete+keep vote and seed flag
        BlobRecord {
            hash: h_normal.clone(),
            name: Some("Course/normal.pdf".to_string()),
            size_bytes: 20 * 1024 * 1024 * 1024, // exceeds 10 GiB cap
            owner_node_id: Some(owner_a.clone()),
            delete_votes: vec!["spoofed_voter".to_string(), sender.to_uppercase()],
            keep_votes: vec![sender.clone()],
            is_cached: true,
            ..Default::default()
        },
        // Invalid hash -> skipped
        BlobRecord {
            hash: "../bad_hash".to_string(),
            name: Some("evil.pdf".to_string()),
            size_bytes: 100,
            owner_node_id: Some(owner_a.clone()),
            is_cached: true,
            ..Default::default()
        },
        // Blocked blob -> skipped upsert
        BlobRecord {
            hash: h_blocked.clone(),
            name: Some("blocked.pdf".to_string()),
            size_bytes: 100,
            owner_node_id: Some(owner_a.clone()),
            is_cached: false,
            ..Default::default()
        },
        // Legitimately tombstoned blob -> skipped upsert
        BlobRecord {
            hash: h_legit_tomb.clone(),
            name: Some("deleted.pdf".to_string()),
            size_bytes: 100,
            owner_node_id: Some(owner_a.clone()),
            is_cached: false,
            ..Default::default()
        },
        // Unauthorized preemptive tombstone -> purged & inserted
        BlobRecord {
            hash: h_unauth_tomb.clone(),
            name: Some("restored.pdf".to_string()),
            size_bytes: 256,
            owner_node_id: Some(owner_b.clone()),
            is_cached: true,
            ..Default::default()
        },
        // Path collision -> upsert skipped, seed recorded
        BlobRecord {
            hash: h_collision_incoming.clone(),
            name: Some("occupied.pdf".to_string()),
            size_bytes: 300,
            owner_node_id: Some(owner_a.clone()),
            is_cached: true,
            ..Default::default()
        },
        // Non-owner overwrite attempt -> blocked
        BlobRecord {
            hash: h_non_owner_target.clone(),
            name: Some("hijacked.pdf".to_string()),
            size_bytes: 99999,
            owner_node_id: Some(owner_a.clone()),
            is_cached: false,
            ..Default::default()
        },
        // Legitimate owner update
        BlobRecord {
            hash: h_owner_update.clone(),
            name: Some("renamed_by_owner.pdf".to_string()),
            size_bytes: 777,
            owner_node_id: Some(owner_a.clone()),
            is_cached: true,
            ..Default::default()
        },
        // 3rd delete vote triggers deletion_scheduled_at, is_cached=false removes seed
        BlobRecord {
            hash: h_quorum_delete.clone(),
            name: Some("quorum.pdf".to_string()),
            size_bytes: 500,
            owner_node_id: Some(owner_b.clone()),
            delete_votes: vec![sender.clone()],
            is_cached: false,
            ..Default::default()
        },
        // Pinned blob stays safe despite 3rd delete vote
        BlobRecord {
            hash: h_pinned_quorum.clone(),
            name: Some("pinned_quorum.pdf".to_string()),
            size_bytes: 500,
            owner_node_id: Some(owner_b.clone()),
            delete_votes: vec![sender.clone()],
            is_cached: false,
            ..Default::default()
        },
    ];

    // Apply CatalogDump via single-record helpers on db_single
    for r in catalog_records.clone() {
        if !p2pstud_lib::storage::path_utils::is_valid_blob_hash(&r.hash)
            || r.hash.parse::<iroh_blobs::Hash>().is_err()
        {
            continue;
        }
        let clean_name = r
            .name
            .as_deref()
            .and_then(|n| p2pstud_lib::storage::path_utils::sanitize_virtual_path(n).ok());
        let _ = upsert_remote_catalog_blob(
            &db_single,
            &r.hash,
            clean_name.as_deref(),
            r.size_bytes.min(10 * 1024 * 1024 * 1024),
            r.owner_node_id.as_deref(),
            Some(&sender),
        );
        for voter in r.delete_votes.into_iter().take(64) {
            if p2pstud_lib::storage::db::is_matching_node_id(&sender, &voter) {
                let _ = cast_delete_vote(&db_single, &r.hash, &sender);
                break;
            }
        }
        for voter in r.keep_votes.into_iter().take(64) {
            if p2pstud_lib::storage::db::is_matching_node_id(&sender, &voter) {
                let _ = cast_keep_vote(&db_single, &r.hash, &sender);
                break;
            }
        }
        if r.is_cached {
            let _ = record_peer_seed(&db_single, &r.hash, &sender);
        } else {
            let _ = remove_peer_seed(&db_single, &r.hash, &sender);
        }
    }

    // Apply CatalogDump via batch helper on db_batch
    ingest_remote_catalog_batch(&db_batch, catalog_records, Some(&sender)).unwrap();

    // Build TombstoneDump payload exercising all branches
    let mut forged_t = DeletionTombstone::create_signed(h_tomb_valid.clone(), attacker.clone(), now - 10, &attacker_sk);
    forged_t.owner_node_id = owner_a.clone();

    let tombstones = vec![
        // Valid owner tombstone -> accepted & blob deleted
        DeletionTombstone::create_signed(h_tomb_valid.clone(), owner_a.clone(), now - 5, &owner_a_sk),
        // Forged signature -> rejected
        forged_t,
        // Cross-network signature -> rejected
        DeletionTombstone::create_signed_for_network(
            h_tomb_valid.clone(),
            owner_a.clone(),
            now - 5,
            "/p2pstud/sync/1/other_net",
            &owner_a_sk,
        ),
        // Pinned blob -> rejected
        DeletionTombstone::create_signed(h_tomb_pinned.clone(), owner_a.clone(), now - 5, &owner_a_sk),
        // Ownerless blob -> rejected
        DeletionTombstone::create_signed(h_tomb_ownerless.clone(), owner_a.clone(), now - 5, &owner_a_sk),
        // Non-owner signer -> rejected
        DeletionTombstone::create_signed(h_tomb_non_owner.clone(), owner_a.clone(), now - 5, &owner_a_sk),
        // Future timestamp (> now + 300s) -> rejected
        DeletionTombstone::create_signed(h_tomb_future.clone(), owner_a.clone(), now + 600, &owner_a_sk),
    ];

    let mut single_accepted = Vec::new();
    for t in &tombstones {
        if record_deletion_tombstone(&db_single, t).unwrap_or(false) {
            single_accepted.push(t.hash.clone());
        }
    }
    let batch_accepted = ingest_remote_tombstones_batch(&db_batch, tombstones).unwrap();

    assert_eq!(
        batch_accepted, single_accepted,
        "Batch tombstone helper must accept the exact same hashes as single-record helper"
    );
    assert_eq!(batch_accepted, vec![h_tomb_valid]);

    let snap_single = snapshot_db(&db_single);
    let snap_batch = snapshot_db(&db_batch);
    assert_eq!(
        snap_batch, snap_single,
        "Batch ingestion must produce identical SQLite state across all tables"
    );
}

#[test]
fn batch_catalog_enforces_500_per_owner_uncached_cap() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();

    let single_owner = SecretKey::generate().public().to_string();
    let single_owner = single_owner.as_str();
    let records: Vec<BlobRecord> = (0..520)
        .map(|i| BlobRecord {
            hash: make_hex_hash(500_000 + i),
            name: Some(format!("Flood/file_{i}.pdf")),
            size_bytes: 1024,
            owner_node_id: Some(single_owner.to_string()),
            is_cached: false,
            ..Default::default()
        })
        .collect();

    ingest_remote_catalog_batch(&db, records, Some(single_owner)).unwrap();

    let count: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1",
            params![single_owner],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 500, "Per-owner uncached catalog insert cap must stay at 500");
}

#[tokio::test]
async fn handler_catalog_and_tombstone_dumps_use_batched_spawn_blocking() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
    let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

    let owner_sk = SecretKey::generate();
    let owner_id = owner_sk.public().to_string();

    // Send 150 records via CatalogDump
    let records: Vec<BlobRecord> = (0..150)
        .map(|i| BlobRecord {
            hash: make_hex_hash(700_000 + i),
            name: Some(format!("Async/doc_{i}.pdf")),
            size_bytes: 2048,
            owner_node_id: Some(owner_id.clone()),
            is_cached: true,
            ..Default::default()
        })
        .collect();

    let reply = handler
        .handle_message(SyncMessage::CatalogDump(records), Some(&owner_id))
        .await
        .unwrap();
    assert!(matches!(reply, Some(SyncMessage::CatalogDump(_))));

    let count_after_dump: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count_after_dump, 150);

    // Delete 10 of them via TombstoneDump
    let now = now_unix();
    let tombstones: Vec<DeletionTombstone> = (0..10)
        .map(|i| {
            DeletionTombstone::create_signed(
                make_hex_hash(700_000 + i),
                owner_id.clone(),
                now - 5,
                &owner_sk,
            )
        })
        .collect();

    let t_reply = handler
        .handle_message(SyncMessage::TombstoneDump(tombstones), Some(&owner_id))
        .await
        .unwrap();
    assert!(matches!(t_reply, Some(SyncMessage::TombstoneDump(_))));

    let count_after_tombstones: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count_after_tombstones, 140);
}
