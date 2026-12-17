// src-tauri/src/storage/blob_tracker.rs
// CRUD operations on the local_blobs SQLite table and file_delete_votes table.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::storage::db::Database;

/// Number of community delete votes required to trigger deletion grace period.
pub const DELETE_VOTE_QUORUM: usize = 3;

/// Required delete vote ratio (86% of total cast votes: D / (D + K) >= 0.86).
pub const DELETE_VOTE_RATIO_THRESHOLD: f64 = 0.86;

/// Grace period in seconds before community deletion is finalized (24 hours).
pub const DELETION_GRACE_PERIOD_SECS: i64 = 86400;

/// Status resulting from evaluating a blob's deletion votes against quorum and ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionScheduleStatus {
    Safe,
    Scheduled(i64),
    ExpiredAndDeleted,
}

/// A cryptographically signed deletion tombstone proving that the genuine owner authorized file deletion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletionTombstone {
    pub hash: String,
    pub owner_node_id: String,
    pub deleted_at: i64,
    pub signature: String,
}

impl DeletionTombstone {
    /// Create and cryptographically sign a deletion tombstone using the owner's SecretKey
    /// bound to the default open-swarm domain.
    pub fn create_signed(
        hash: String,
        owner_node_id: String,
        deleted_at: i64,
        secret_key: &iroh::SecretKey,
    ) -> Self {
        Self::create_signed_for_network(
            hash,
            owner_node_id,
            deleted_at,
            "/p2pstud/sync/1",
            secret_key,
        )
    }

    /// Create and cryptographically sign a deletion tombstone domain-separated by `network_id` (AUDIT-18).
    pub fn create_signed_for_network(
        hash: String,
        owner_node_id: String,
        deleted_at: i64,
        network_id: &str,
        secret_key: &iroh::SecretKey,
    ) -> Self {
        let payload = format!("DELETE:{network_id}:{hash}:{deleted_at}");
        let sig = secret_key.sign(payload.as_bytes());
        let signature = hex::encode(sig.to_bytes());
        Self {
            hash,
            owner_node_id,
            deleted_at,
            signature,
        }
    }

    /// Verify that the tombstone signature is cryptographically valid for the default open-swarm domain.
    pub fn verify(&self) -> bool {
        self.verify_for_network("/p2pstud/sync/1")
    }

    /// Verify that the tombstone signature is cryptographically valid and bound to `network_id` (AUDIT-18).
    pub fn verify_for_network(&self, network_id: &str) -> bool {
        let Ok(pk) = self.owner_node_id.parse::<iroh::PublicKey>() else {
            return false;
        };
        let payload = format!("DELETE:{}:{}:{}", network_id, self.hash, self.deleted_at);
        let Ok(sig_bytes) = hex::decode(&self.signature) else {
            return false;
        };
        if sig_bytes.len() != 64 {
            return false;
        }
        let mut arr = [0u8; 64];
        arr.copy_from_slice(&sig_bytes);
        let sig = iroh::Signature::from_bytes(&arr);
        pk.verify(payload.as_bytes(), &sig).is_ok()
    }
}

/// Retrieve a deletion tombstone for a specific blob hash if present.
pub fn get_tombstone(db: &Database, hash: &str) -> Result<Option<DeletionTombstone>> {
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT hash, owner_node_id, deleted_at, signature FROM deleted_blobs WHERE hash = ?1 LIMIT 1",
    )?;
    let mut rows = stmt.query(params![hash])?;
    if let Some(row) = rows.next()? {
        Ok(Some(DeletionTombstone {
            hash: row.get(0)?,
            owner_node_id: row.get(1)?,
            deleted_at: row.get(2)?,
            signature: row.get(3)?,
        }))
    } else {
        Ok(None)
    }
}

/// Check if a blob has an active deletion tombstone.
pub fn is_blob_tombstoned(db: &Database, hash: &str) -> Result<bool> {
    let conn = db.lock();
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM deleted_blobs WHERE hash = ?1 LIMIT 1",
            params![hash],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(exists)
}

/// Retrieve all recorded deletion tombstones.
pub fn list_all_tombstones(db: &Database) -> Result<Vec<DeletionTombstone>> {
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT hash, owner_node_id, deleted_at, signature FROM deleted_blobs ORDER BY deleted_at DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(DeletionTombstone {
            hash: r.get(0)?,
            owner_node_id: r.get(1)?,
            deleted_at: r.get(2)?,
            signature: r.get(3)?,
        })
    })?;
    let mut tombstones = Vec::new();
    for row in rows {
        tombstones.push(row?);
    }
    Ok(tombstones)
}

/// Remove a tombstone (e.g. if the owner deliberately re-uploads the file).
pub fn remove_deletion_tombstone(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute("DELETE FROM deleted_blobs WHERE hash = ?1", params![hash])?;
    Ok(())
}

/// Check if a blob has been locally blocked by the user.
pub fn is_blob_blocked(db: &Database, hash: &str) -> Result<bool> {
    let conn = db.lock();
    let exists = conn
        .query_row(
            "SELECT 1 FROM blocked_blobs WHERE hash = ?1 LIMIT 1",
            params![hash],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(exists)
}

/// Block a blob locally, purge it from local_blobs, and delete its physical files from disk.
pub fn block_blob(db: &Database, hash: &str, reason: Option<&str>) -> Result<()> {
    if !crate::storage::path_utils::is_valid_blob_hash(hash) {
        anyhow::bail!("Invalid blob hash: expected 64-character hex BLAKE3 digest");
    }
    let now = now_unix();
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, ?3)
             ON CONFLICT(hash) DO UPDATE SET blocked_at = excluded.blocked_at, reason = excluded.reason",
            params![hash, now, reason],
        )?;
    }

    // Remove from local metadata
    let _ = delete_blob(db, hash);

    // Physically delete any cached files from disk
    let blob_dir = db.resolve_blob_dir();
    crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, hash);
    Ok(())
}

/// Unblock a previously blocked blob.
pub fn unblock_blob(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute("DELETE FROM blocked_blobs WHERE hash = ?1", params![hash])?;
    Ok(())
}

/// Detailed record of a locally blocked blob.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedBlobRecord {
    pub hash: String,
    pub blocked_at: i64,
    pub reason: Option<String>,
}

/// Retrieve all hashes blocked locally by the user.
pub fn list_blocked_blobs(db: &Database) -> Result<Vec<String>> {
    let conn = db.lock();
    let mut stmt = conn.prepare("SELECT hash FROM blocked_blobs ORDER BY blocked_at DESC")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut hashes = Vec::new();
    for row in rows {
        hashes.push(row?);
    }
    Ok(hashes)
}

/// Retrieve detailed records of all blobs blocked locally by the user.
pub fn list_blocked_blobs_detailed(db: &Database) -> Result<Vec<BlockedBlobRecord>> {
    let conn = db.lock();
    let mut stmt =
        conn.prepare("SELECT hash, blocked_at, reason FROM blocked_blobs ORDER BY blocked_at DESC")?;
    let rows = stmt.query_map([], |r| {
        Ok(BlockedBlobRecord {
            hash: r.get(0)?,
            blocked_at: r.get(1)?,
            reason: r.get(2)?,
        })
    })?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row?);
    }
    Ok(records)
}

/// Validate and apply an incoming deletion tombstone.
/// Ensures the cryptographic signature verifies and that the signer matches the known owner.
pub fn record_deletion_tombstone(db: &Database, tombstone: &DeletionTombstone) -> Result<bool> {
    record_deletion_tombstone_ext(db, tombstone, false)
}

/// Record a locally initiated deletion tombstone. Always persists locally to prevent
/// peer sync resurrection even if the local node was not the original uploader.
pub fn record_deletion_tombstone_local(db: &Database, tombstone: &DeletionTombstone) -> Result<bool> {
    record_deletion_tombstone_ext(db, tombstone, true)
}

pub fn record_deletion_tombstone_ext(db: &Database, tombstone: &DeletionTombstone, is_local_origin: bool) -> Result<bool> {
    // 0. Validate hash is strictly a 64-char hex BLAKE3 digest (prevents path traversal / arbitrary file deletion, AUDIT-01)
    if !crate::storage::path_utils::is_valid_blob_hash(&tombstone.hash) {
        tracing::warn!(
            hash = %tombstone.hash,
            "Rejected deletion tombstone with invalid blob hash"
        );
        return Ok(false);
    }

    // 1. Verify cryptographic Ed25519 signature bound to the active network/swarm domain (AUDIT-18)
    let net_domain = crate::p2p::sync::get_network_domain(db);
    if !tombstone.verify_for_network(&net_domain) {
        tracing::warn!(
            hash = %tombstone.hash,
            owner = %tombstone.owner_node_id,
            "Rejected deletion tombstone with invalid or cross-network cryptographic signature"
        );
        return Ok(false);
    }

    // SECURITY (AUDIT-28): Reject remote tombstones with future timestamps (> now + 300s)
    // to prevent i64::MAX tombstone eclipse attacks, and cap remote tombstones per signer.
    if !is_local_origin {
        let now = now_unix();
        if tombstone.deleted_at > now.saturating_add(300) {
            tracing::warn!(
                hash = %tombstone.hash,
                deleted_at = tombstone.deleted_at,
                now,
                "Rejected remote deletion tombstone with future timestamp"
            );
            return Ok(false);
        }
        let owner_tombstone_count: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM deleted_blobs WHERE owner_node_id = ?1",
                params![tombstone.owner_node_id],
                |r| r.get(0),
            )
            .unwrap_or(0)
        };
        if owner_tombstone_count >= 200 {
            tracing::warn!(
                owner = %tombstone.owner_node_id,
                "Rejected remote deletion tombstone: per-peer tombstone cap reached"
            );
            return Ok(false);
        }
    }

    // 2. If the file is known locally and this is a remote tombstone from the network,
    // verify pinned immunity and that the tombstone owner matches the known non-null owner.
    let mut had_local_blob = false;
    if !is_local_origin {
        if let Ok(Some(existing)) = get_blob(db, &tombstone.hash) {
            had_local_blob = true;
            if existing.is_pinned {
                tracing::warn!(
                    hash = %tombstone.hash,
                    signer = %tombstone.owner_node_id,
                    "Rejected remote deletion tombstone: blob is locally pinned"
                );
                return Ok(false);
            }
            match existing.owner_node_id {
                Some(ref known_owner) => {
                    if !crate::storage::db::is_matching_node_id(known_owner, &tombstone.owner_node_id) {
                        tracing::warn!(
                            hash = %tombstone.hash,
                            known_owner = %known_owner,
                            signer = %tombstone.owner_node_id,
                            "Rejected deletion tombstone: signer is not the registered owner of this file"
                        );
                        return Ok(false);
                    }
                }
                None => {
                    tracing::warn!(
                        hash = %tombstone.hash,
                        signer = %tombstone.owner_node_id,
                        "Rejected remote deletion tombstone: blob has no registered owner"
                    );
                    return Ok(false);
                }
            }
        }
    }

    // 3. Persist verified tombstone in SQLite
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(hash) DO UPDATE SET
                 owner_node_id = excluded.owner_node_id,
                 deleted_at    = MAX(deleted_blobs.deleted_at, excluded.deleted_at),
                 signature     = excluded.signature",
            params![
                tombstone.hash,
                tombstone.owner_node_id,
                tombstone.deleted_at,
                tombstone.signature,
            ],
        )?;
    }

    // 4. Remove blob metadata from local_blobs tracker
    delete_blob(db, &tombstone.hash)?;

    // 5. Physically delete cached files from disk only for local origin or previously known local blobs
    if is_local_origin || had_local_blob {
        let blob_dir = db.resolve_blob_dir();
        crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, &tombstone.hash);
    }

    tracing::info!(hash = %tombstone.hash, owner = %tombstone.owner_node_id, "Applied verified deletion tombstone");
    Ok(true)
}

/// A row from the local_blobs table with associated community delete votes, keep votes, seed count, ratings, and quarantine status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobRecord {
    pub hash: String,
    pub name: Option<String>,
    pub size_bytes: u64,
    pub last_accessed_at: i64,
    pub is_pinned: bool,
    pub owner_node_id: Option<String>,
    #[serde(default)]
    pub delete_votes: Vec<String>,
    #[serde(default)]
    pub keep_votes: Vec<String>,
    #[serde(default)]
    pub deletion_scheduled_at: Option<i64>,
    #[serde(default = "default_seed_count")]
    pub seed_count: usize,
    #[serde(default)]
    pub is_cached: bool,
    #[serde(default)]
    pub written_at: Option<i64>,
    #[serde(default)]
    pub is_quarantined: bool,
    #[serde(default)]
    pub quarantine_expires_at: Option<i64>,
    #[serde(default)]
    pub quarantine_report_count: u32,
    #[serde(default)]
    pub upvotes: usize,
    #[serde(default)]
    pub downvotes: usize,
    #[serde(default)]
    pub net_rating: i64,
    #[serde(default)]
    pub is_starred: bool,
    #[serde(default)]
    pub catalog_first_seen_at: Option<i64>,
    #[serde(default)]
    pub last_any_seed_seen_at: Option<i64>,
}

impl Default for BlobRecord {
    fn default() -> Self {
        let now = now_unix();
        Self {
            hash: String::new(),
            name: None,
            size_bytes: 0,
            last_accessed_at: now,
            is_pinned: false,
            owner_node_id: None,
            delete_votes: Vec::new(),
            keep_votes: Vec::new(),
            deletion_scheduled_at: None,
            seed_count: 1,
            is_cached: false,
            written_at: Some(now),
            is_quarantined: false,
            quarantine_expires_at: None,
            quarantine_report_count: 0,
            upvotes: 0,
            downvotes: 0,
            net_rating: 0,
            is_starred: false,
            catalog_first_seen_at: Some(now),
            last_any_seed_seen_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineStatus {
    pub is_quarantined: bool,
    pub report_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferQueueItem {
    pub hash: String,
    pub name: Option<String>,
    pub total_bytes: u64,
    pub received_bytes: u64,
    pub source_peer: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoleSeedFile {
    pub hash: String,
    pub name: Option<String>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedingReceipt {
    pub hash: String,
    pub seeder_node_id: String,
    pub recipient_node_id: String,
    pub bytes_transferred: u64,
    pub issued_at: i64,
    pub signature: String,
}

fn default_seed_count() -> usize {
    1
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX_EPOCH")
        .as_secs() as i64
}

/// Retrieve all voter Node IDs who marked this file for deletion.
pub fn get_delete_votes(db: &Database, hash: &str) -> Result<Vec<String>> {
    let conn = db.lock();
    let mut stmt = conn.prepare("SELECT voter_node_id FROM file_delete_votes WHERE hash = ?1")?;
    let rows = stmt.query_map(params![hash], |r| r.get(0))?;
    let mut votes = Vec::new();
    for v in rows {
        votes.push(v?);
    }
    Ok(votes)
}

/// Retrieve all voter Node IDs who voted to KEEP/DEFEND this file against deletion.
pub fn get_keep_votes(db: &Database, hash: &str) -> Result<Vec<String>> {
    let conn = db.lock();
    let mut stmt = conn.prepare("SELECT voter_node_id FROM file_keep_votes WHERE hash = ?1")?;
    let rows = stmt.query_map(params![hash], |r| r.get(0))?;
    let mut votes = Vec::new();
    for v in rows {
        votes.push(v?);
    }
    Ok(votes)
}

/// Evaluates community delete and keep votes for a blob.
/// If Delete Quorum >= 3 AND Delete / (Delete + Keep) >= 86%:
///   - Schedules deletion grace period (24 hours) if not yet scheduled.
///   - If grace period has elapsed, purges the blob and returns `ExpiredAndDeleted`.
///
/// If votes drop below 86% or quorum:
///   - Clears any scheduled deletion (cancels grace period) and returns `Safe`.
pub fn evaluate_deletion_schedule(db: &Database, hash: &str) -> Result<DeletionScheduleStatus> {
    let d_votes = get_delete_votes(db, hash)?.len();
    let k_votes = get_keep_votes(db, hash)?.len();
    let total_votes = d_votes + k_votes;

    let (scheduled_at, is_pinned): (Option<i64>, bool) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT deletion_scheduled_at, is_pinned FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1).unwrap_or(0) == 1)),
        )
        .unwrap_or((None, false))
    };

    // Anti-Censorship & Public Safety: Pinned / locally protected files must NEVER
    // be purged by external peer votes.
    if is_pinned {
        if scheduled_at.is_some() {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE local_blobs SET deletion_scheduled_at = NULL WHERE hash = ?1",
                params![hash],
            );
        }
        return Ok(DeletionScheduleStatus::Safe);
    }

    let ratio = if total_votes > 0 {
        d_votes as f64 / total_votes as f64
    } else {
        0.0
    };

    let now = now_unix();
    if d_votes >= DELETE_VOTE_QUORUM && ratio >= DELETE_VOTE_RATIO_THRESHOLD {
        match scheduled_at {
            Some(sched) => {
                if now >= sched {
                    delete_blob(db, hash)?;
                    Ok(DeletionScheduleStatus::ExpiredAndDeleted)
                } else {
                    Ok(DeletionScheduleStatus::Scheduled(sched))
                }
            }
            None => {
                let sched = now + DELETION_GRACE_PERIOD_SECS;
                let conn = db.lock();
                let _ = conn.execute(
                    "UPDATE local_blobs SET deletion_scheduled_at = ?1 WHERE hash = ?2",
                    params![sched, hash],
                );
                Ok(DeletionScheduleStatus::Scheduled(sched))
            }
        }
    } else {
        if scheduled_at.is_some() {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE local_blobs SET deletion_scheduled_at = NULL WHERE hash = ?1",
                params![hash],
            );
        }
        Ok(DeletionScheduleStatus::Safe)
    }
}

/// Cast a vote to delete a file. Automatically triggers schedule evaluation.
pub fn cast_delete_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    let canon_voter = crate::storage::db::to_canonical_node_id(voter_node_id);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT OR IGNORE INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)",
            params![hash, canon_voter, now_unix()],
        )?;
    }
    let _ = evaluate_deletion_schedule(db, hash);
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1",
        params![hash],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

/// Retract a delete vote. Automatically recalculates deletion schedule.
pub fn remove_delete_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    let canon_voter = crate::storage::db::to_canonical_node_id(voter_node_id);
    {
        let conn = db.lock();
        conn.execute(
            "DELETE FROM file_delete_votes WHERE hash = ?1 AND voter_node_id = ?2",
            params![hash, canon_voter],
        )?;
    }
    let _ = evaluate_deletion_schedule(db, hash);
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1",
        params![hash],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

/// Cast a vote to KEEP / DEFEND a file against deletion. Automatically triggers schedule evaluation.
pub fn cast_keep_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    let canon_voter = crate::storage::db::to_canonical_node_id(voter_node_id);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT OR IGNORE INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)",
            params![hash, canon_voter, now_unix()],
        )?;
    }
    let _ = evaluate_deletion_schedule(db, hash);
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1",
        params![hash],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

/// Retract a keep vote. Automatically recalculates deletion schedule.
pub fn remove_keep_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    let canon_voter = crate::storage::db::to_canonical_node_id(voter_node_id);
    {
        let conn = db.lock();
        conn.execute(
            "DELETE FROM file_keep_votes WHERE hash = ?1 AND voter_node_id = ?2",
            params![hash, canon_voter],
        )?;
    }
    let _ = evaluate_deletion_schedule(db, hash);
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1",
        params![hash],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

/// Record that a peer node holds / is actively seeding a blob.
pub fn record_peer_seed(db: &Database, hash: &str, peer_node_id: &str) -> Result<()> {
    let conn = db.lock();
    let last_seen: Option<i64> = conn
        .query_row(
            "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
            params![hash, peer_node_id],
            |r| r.get(0),
        )
        .optional()?;

    let now = now_unix();
    if let Some(prev) = last_seen {
        if now - prev < 180 {
            // Already updated recently: avoid continuous WAL writes during sync cycles
            return Ok(());
        }
    }

    conn.execute(
        "INSERT OR REPLACE INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES(?1, ?2, ?3)",
        params![hash, peer_node_id, now],
    )?;
    Ok(())
}

/// Remove a peer seed entry (e.g. if peer evicted or deleted the file).
pub fn remove_peer_seed(db: &Database, hash: &str, peer_node_id: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "DELETE FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
        params![hash, peer_node_id],
    )?;
    Ok(())
}

/// Calculate active seed count for a blob across the swarm.
/// Peers seen within the last 30 minutes are considered active seeders.
/// Excludes local_node_id from peer seeds to avoid double-counting the local node.
pub fn get_seed_count(
    db: &Database,
    hash: &str,
    local_node_id: Option<&str>,
    is_locally_cached: bool,
) -> Result<usize> {
    let conn = db.lock();
    let threshold = now_unix() - 1800; // 30 minutes
    let mut stmt = conn.prepare(
        "SELECT DISTINCT peer_node_id FROM file_seeds WHERE hash = ?1 AND last_seen_at >= ?2",
    )?;
    let rows = stmt.query_map(params![hash, threshold], |r| r.get::<_, String>(0))?;
    let mut peer_seeds = 0;
    for row in rows.flatten() {
        if let Some(my_id) = local_node_id {
            if crate::storage::db::is_matching_node_id(&row, my_id) {
                continue;
            }
        }
        peer_seeds += 1;
    }

    let mut total = peer_seeds;
    if is_locally_cached {
        total += 1;
    }
    Ok(total)
}

/// Insert or replace a blob record that is locally present (upsert).
/// Enforces path collision protection: duplicate path with a different hash returns an error.
pub fn upsert_blob(
    db: &Database,
    hash: &str,
    name: Option<&str>,
    size_bytes: u64,
    is_pinned: bool,
    owner_node_id: Option<&str>,
) -> Result<()> {
    upsert_blob_internal(db, hash, name, size_bytes, is_pinned, owner_node_id, true, None)
}

/// Insert or update a blob that exists only in the remote catalog.
///
/// Unlike [`upsert_blob`], this never marks the blob as locally present, so
/// catalog-only files are not reported as cached, are not counted in local
/// storage usage, and cannot be mistaken for a sole seed.
pub fn upsert_catalog_blob(
    db: &Database,
    hash: &str,
    name: Option<&str>,
    size_bytes: u64,
    is_pinned: bool,
    owner_node_id: Option<&str>,
) -> Result<()> {
    upsert_blob_internal(db, hash, name, size_bytes, is_pinned, owner_node_id, false, None)
}

/// Insert or update a remote catalog blob with authenticated `sender_peer_id` enforcement (AUDIT-05).
/// Existing `name`, `size_bytes`, and `owner_node_id` are never overwritten by non-owners.
pub fn upsert_remote_catalog_blob(
    db: &Database,
    hash: &str,
    name: Option<&str>,
    size_bytes: u64,
    owner_node_id: Option<&str>,
    sender_peer_id: Option<&str>,
) -> Result<()> {
    upsert_blob_internal(db, hash, name, size_bytes, false, owner_node_id, false, sender_peer_id)
}

#[allow(clippy::too_many_arguments)]
fn upsert_blob_internal(
    db: &Database,
    hash: &str,
    name: Option<&str>,
    size_bytes: u64,
    is_pinned: bool,
    owner_node_id: Option<&str>,
    locally_present: bool,
    sender_peer_id: Option<&str>,
) -> Result<()> {
    // If this file has been locally blocked by the user, ignore all upsert attempts
    if is_blob_blocked(db, hash)? {
        tracing::debug!(hash = %hash, "Skipping upsert for locally blocked blob");
        return Ok(());
    }

    // If this file has an active deletion tombstone, ensure it was legitimately signed by the file owner.
    // An attacker cannot preemptively censor/delete a file by signing a tombstone with an attacker key.
    if let Some(tombstone) = get_tombstone(db, hash)? {
        if let Some(owner) = owner_node_id {
            if !crate::storage::db::is_matching_node_id(&tombstone.owner_node_id, owner) {
                tracing::warn!(
                    hash = %hash,
                    tombstone_owner = %tombstone.owner_node_id,
                    file_owner = %owner,
                    "Purging invalid/unauthorized tombstone signed by non-owner"
                );
                let conn = db.lock();
                let _ = conn.execute("DELETE FROM deleted_blobs WHERE hash = ?1", params![hash]);
            } else {
                tracing::debug!(hash = %hash, "Skipping upsert for legitimately tombstoned blob");
                return Ok(());
            }
        } else {
            tracing::debug!(hash = %hash, "Skipping upsert for tombstoned (deleted) blob");
            return Ok(());
        }
    }

    let now = now_unix();
    let conn = db.lock();

    // Check if the virtual path is already taken by a different hash
    if let Some(target_name) = name {
        let existing_hash: Option<String> = conn
            .query_row(
                "SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1",
                params![target_name],
                |r| r.get(0),
            )
            .optional()?;

        if let Some(existing) = existing_hash {
            if existing != hash {
                anyhow::bail!("Path already occupied by a different file. Delete the existing file first.");
            }
        }
    }

    // Performance optimization: Check if blob already exists with identical attributes.
    // If unchanged, skip writing to disk to avoid continuous WAL churning during peer catalog sync.
    // (name, size_bytes, is_pinned, owner_node_id, written_at)
    type BlobSnapshot = (Option<String>, i64, i64, Option<String>, Option<i64>);
    let existing_info: Option<BlobSnapshot> = conn
        .query_row(
            "SELECT name, size_bytes, is_pinned, owner_node_id, written_at FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;

    if let Some((existing_name, existing_size, existing_pinned, existing_owner, existing_written)) = existing_info {
        // SECURITY (AUDIT-05): For remote catalog sync writes, never allow a non-owner peer
        // to rename an existing blob, corrupt its size_bytes, or claim a NULL owner_node_id.
        if !locally_present {
            let sender_is_existing_owner = match (sender_peer_id, existing_owner.as_deref()) {
                (Some(s), Some(eo)) => crate::storage::db::is_matching_node_id(s, eo),
                _ => false,
            };
            if !sender_is_existing_owner {
                return Ok(());
            }
        }

        let name_matches = match (name, existing_name.as_deref()) {
            (None, _) => true,
            (Some(n), Some(en)) => n == en,
            (Some(_), None) => false,
        };
        let owner_matches = match (owner_node_id, existing_owner.as_deref()) {
            (None, _) => true,
            (Some(o), Some(eo)) => crate::storage::db::is_matching_node_id(o, eo),
            (Some(_), None) => false,
        };
        let pinned_matches = !is_pinned || (existing_pinned != 0);
        let size_matches = existing_size == size_bytes as i64;
        // A local write must always clear the "catalog-only" state.
        let presence_matches = !locally_present
            || existing_written.map(|w| w > 0).unwrap_or(false);

        if name_matches && owner_matches && pinned_matches && size_matches && presence_matches {
            // Already completely synchronized and identical. Skip SQLite write.
            return Ok(());
        }
    } else if !locally_present {
        // SECURITY (AUDIT-29): Cap uncached catalog inserts per remote owner to prevent
        // catalog flooding and path squatting from a single peer.
        const MAX_UNCACHED_PER_OWNER: i64 = 500;
        if let Some(owner) = owner_node_id.or(sender_peer_id) {
            let existing_uncached: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1 AND (written_at IS NULL OR written_at = 0)",
                    params![owner],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if existing_uncached >= MAX_UNCACHED_PER_OWNER {
                tracing::warn!(owner = %owner, "Rejected remote catalog insert: per-owner uncached cap reached");
                return Ok(());
            }
        }
    }

    let written_at = if locally_present { now } else { 0 };

    conn.execute(
        "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(hash) DO UPDATE SET
             name             = COALESCE(excluded.name, local_blobs.name),
             size_bytes       = excluded.size_bytes,
             last_accessed_at = excluded.last_accessed_at,
             owner_node_id    = COALESCE(local_blobs.owner_node_id, excluded.owner_node_id),
             written_at       = CASE
                                    WHEN excluded.written_at > 0 THEN excluded.written_at
                                    ELSE local_blobs.written_at
                                END",
        params![
            hash,
            name,
            size_bytes as i64,
            now,
            is_pinned as i64,
            owner_node_id,
            written_at,
            now,
        ],
    )?;
    Ok(())
}

/// Maximum number of sync records committed per SQLite transaction so UI reads/writes
/// can interleave without waiting behind a single long write transaction.
pub const SYNC_BATCH_CHUNK_SIZE: usize = 100;

fn delete_blob_tx(tx: &rusqlite::Transaction<'_>, hash: &str) -> Result<()> {
    let _ = tx
        .prepare_cached("DELETE FROM file_delete_votes WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM file_keep_votes WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM file_seeds WHERE hash = ?1")?
        .execute(params![hash]);
    tx.prepare_cached("DELETE FROM local_blobs WHERE hash = ?1")?
        .execute(params![hash])?;
    Ok(())
}

fn evaluate_deletion_schedule_tx(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    now: i64,
) -> Result<DeletionScheduleStatus> {
    let d_votes: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1")?
        .query_row(params![hash], |r| r.get(0))?;
    let k_votes: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1")?
        .query_row(params![hash], |r| r.get(0))?;
    let d_votes = d_votes.max(0) as usize;
    let k_votes = k_votes.max(0) as usize;
    let total_votes = d_votes + k_votes;

    let (scheduled_at, is_pinned): (Option<i64>, bool) = tx
        .prepare_cached("SELECT deletion_scheduled_at, is_pinned FROM local_blobs WHERE hash = ?1")?
        .query_row(params![hash], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1).unwrap_or(0) == 1))
        })
        .unwrap_or((None, false));

    // Anti-Censorship & Public Safety: Pinned / locally protected files must NEVER
    // be purged by external peer votes.
    if is_pinned {
        if scheduled_at.is_some() {
            let _ = tx
                .prepare_cached("UPDATE local_blobs SET deletion_scheduled_at = NULL WHERE hash = ?1")?
                .execute(params![hash]);
        }
        return Ok(DeletionScheduleStatus::Safe);
    }

    let ratio = if total_votes > 0 {
        d_votes as f64 / total_votes as f64
    } else {
        0.0
    };

    if d_votes >= DELETE_VOTE_QUORUM && ratio >= DELETE_VOTE_RATIO_THRESHOLD {
        match scheduled_at {
            Some(sched) => {
                if now >= sched {
                    delete_blob_tx(tx, hash)?;
                    Ok(DeletionScheduleStatus::ExpiredAndDeleted)
                } else {
                    Ok(DeletionScheduleStatus::Scheduled(sched))
                }
            }
            None => {
                let sched = now + DELETION_GRACE_PERIOD_SECS;
                let _ = tx
                    .prepare_cached("UPDATE local_blobs SET deletion_scheduled_at = ?1 WHERE hash = ?2")?
                    .execute(params![sched, hash]);
                Ok(DeletionScheduleStatus::Scheduled(sched))
            }
        }
    } else {
        if scheduled_at.is_some() {
            let _ = tx
                .prepare_cached("UPDATE local_blobs SET deletion_scheduled_at = NULL WHERE hash = ?1")?
                .execute(params![hash]);
        }
        Ok(DeletionScheduleStatus::Safe)
    }
}

/// Ingest a batch of remote `CatalogDump` records using bounded SQLite transactions
/// (at most [`SYNC_BATCH_CHUNK_SIZE`] records per transaction) and cached prepared statements.
///
/// Performs hash validation, path sanitization, size capping, and canonical vote attribution
/// before acquiring `db.lock()`. Preserves all security checks from `upsert_remote_catalog_blob`,
/// `cast_delete_vote`, `cast_keep_vote`, `record_peer_seed`, and `remove_peer_seed`.
pub fn ingest_remote_catalog_batch(
    db: &Database,
    records: Vec<BlobRecord>,
    sender_peer_id: Option<&str>,
) -> Result<()> {
    struct PreparedCatalogRecord {
        hash: String,
        clean_name: Option<String>,
        capped_size: u64,
        owner_node_id: Option<String>,
        has_delete_vote: bool,
        has_keep_vote: bool,
        is_cached: bool,
    }

    const MAX_REMOTE_BLOB_SIZE: u64 = 10 * 1024 * 1024 * 1024;
    const MAX_UNCACHED_PER_OWNER: i64 = 500;

    let canon_sender = sender_peer_id.map(crate::storage::db::to_canonical_node_id);

    // Pre-validate and sanitize all records outside the SQLite mutex.
    let mut prepared = Vec::with_capacity(records.len());
    for r in records {
        if !crate::storage::path_utils::is_valid_blob_hash(&r.hash)
            || r.hash.parse::<iroh_blobs::Hash>().is_err()
        {
            continue;
        }
        let clean_name = r
            .name
            .as_deref()
            .and_then(|n| crate::storage::path_utils::sanitize_virtual_path(n).ok());
        let (has_delete_vote, has_keep_vote) = if let Some(peer_id) = sender_peer_id {
            let d = r
                .delete_votes
                .iter()
                .take(64)
                .any(|voter| crate::storage::db::is_matching_node_id(peer_id, voter));
            let k = r
                .keep_votes
                .iter()
                .take(64)
                .any(|voter| crate::storage::db::is_matching_node_id(peer_id, voter));
            (d, k)
        } else {
            (false, false)
        };
        prepared.push(PreparedCatalogRecord {
            hash: r.hash,
            clean_name,
            capped_size: r.size_bytes.min(MAX_REMOTE_BLOB_SIZE),
            owner_node_id: r.owner_node_id,
            has_delete_vote,
            has_keep_vote,
            is_cached: r.is_cached,
        });
    }

    if prepared.is_empty() {
        return Ok(());
    }

    type BlobSnapshot = (Option<String>, i64, i64, Option<String>, Option<i64>);

    for chunk in prepared.chunks(SYNC_BATCH_CHUNK_SIZE) {
        let now = now_unix();
        let mut conn = db.lock();
        let tx = conn.transaction()?;

        for rec in chunk {
            let hash = rec.hash.as_str();
            let name = rec.clean_name.as_deref();
            let owner_node_id = rec.owner_node_id.as_deref();

            // 1. Remote catalog upsert (mirrors upsert_remote_catalog_blob).
            // Errors such as path collisions skip only the upsert for this record,
            // matching `let _ = upsert_remote_catalog_blob(...)` in sync handlers.
            let should_upsert = 'upsert_guard: {
                // Blocklist check
                let is_blocked: bool = tx
                    .prepare_cached("SELECT 1 FROM blocked_blobs WHERE hash = ?1 LIMIT 1")?
                    .query_row(params![hash], |_| Ok(true))
                    .optional()?
                    .unwrap_or(false);
                if is_blocked {
                    tracing::debug!(hash = %hash, "Skipping upsert for locally blocked blob");
                    break 'upsert_guard false;
                }

                // Tombstone validation & unauthorized tombstone purging (AUDIT-28)
                let tombstone_owner: Option<String> = tx
                    .prepare_cached("SELECT owner_node_id FROM deleted_blobs WHERE hash = ?1 LIMIT 1")?
                    .query_row(params![hash], |r| r.get(0))
                    .optional()?;
                if let Some(t_owner) = tombstone_owner {
                    if let Some(owner) = owner_node_id {
                        if !crate::storage::db::is_matching_node_id(&t_owner, owner) {
                            tracing::warn!(
                                hash = %hash,
                                tombstone_owner = %t_owner,
                                file_owner = %owner,
                                "Purging invalid/unauthorized tombstone signed by non-owner"
                            );
                            let _ = tx
                                .prepare_cached("DELETE FROM deleted_blobs WHERE hash = ?1")?
                                .execute(params![hash]);
                        } else {
                            tracing::debug!(hash = %hash, "Skipping upsert for legitimately tombstoned blob");
                            break 'upsert_guard false;
                        }
                    } else {
                        tracing::debug!(hash = %hash, "Skipping upsert for tombstoned (deleted) blob");
                        break 'upsert_guard false;
                    }
                }

                // Name-collision check (uses idx_local_blobs_name)
                if let Some(target_name) = name {
                    let existing_hash: Option<String> = tx
                        .prepare_cached("SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1")?
                        .query_row(params![target_name], |r| r.get(0))
                        .optional()?;
                    if let Some(existing) = existing_hash {
                        if existing != hash {
                            break 'upsert_guard false;
                        }
                    }
                }

                // Existing blob snapshot & non-owner overwrite protection (AUDIT-05)
                let existing_info: Option<BlobSnapshot> = tx
                    .prepare_cached(
                        "SELECT name, size_bytes, is_pinned, owner_node_id, written_at FROM local_blobs WHERE hash = ?1",
                    )?
                    .query_row(params![hash], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .optional()?;

                if let Some((existing_name, existing_size, _existing_pinned, existing_owner, _existing_written)) =
                    existing_info
                {
                    let sender_is_existing_owner = match (sender_peer_id, existing_owner.as_deref()) {
                        (Some(s), Some(eo)) => crate::storage::db::is_matching_node_id(s, eo),
                        _ => false,
                    };
                    if !sender_is_existing_owner {
                        break 'upsert_guard false;
                    }

                    let name_matches = match (name, existing_name.as_deref()) {
                        (None, _) => true,
                        (Some(n), Some(en)) => n == en,
                        (Some(_), None) => false,
                    };
                    let owner_matches = match (owner_node_id, existing_owner.as_deref()) {
                        (None, _) => true,
                        (Some(o), Some(eo)) => crate::storage::db::is_matching_node_id(o, eo),
                        (Some(_), None) => false,
                    };
                    let size_matches = existing_size == rec.capped_size as i64;
                    if name_matches && owner_matches && size_matches {
                        break 'upsert_guard false;
                    }
                } else {
                    // Per-owner uncached insert cap (AUDIT-29)
                    if let Some(owner) = owner_node_id.or(sender_peer_id) {
                        let existing_uncached: i64 = tx
                            .prepare_cached(
                                "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1 AND (written_at IS NULL OR written_at = 0)",
                            )?
                            .query_row(params![owner], |r| r.get(0))
                            .unwrap_or(0);
                        if existing_uncached >= MAX_UNCACHED_PER_OWNER {
                            tracing::warn!(owner = %owner, "Rejected remote catalog insert: per-owner uncached cap reached");
                            break 'upsert_guard false;
                        }
                    }
                }

                true
            };

            if should_upsert {
                tx.prepare_cached(
                    "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(hash) DO UPDATE SET
                         name             = COALESCE(excluded.name, local_blobs.name),
                         size_bytes       = excluded.size_bytes,
                         last_accessed_at = excluded.last_accessed_at,
                         owner_node_id    = COALESCE(local_blobs.owner_node_id, excluded.owner_node_id),
                         written_at       = CASE
                                                WHEN excluded.written_at > 0 THEN excluded.written_at
                                                ELSE local_blobs.written_at
                                            END",
                )?
                .execute(params![
                    hash,
                    name,
                    rec.capped_size as i64,
                    now,
                    0i64,
                    owner_node_id,
                    0i64,
                    now,
                ])?;
            }

            // 2. Canonical vote attribution + deletion schedule evaluation + peer seed update
            if let (Some(peer_id), Some(canon_voter)) = (sender_peer_id, canon_sender.as_deref()) {
                if rec.has_delete_vote {
                    tx.prepare_cached(
                        "INSERT OR IGNORE INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)",
                    )?
                    .execute(params![hash, canon_voter, now])?;
                    let _ = evaluate_deletion_schedule_tx(&tx, hash, now);
                }

                if rec.has_keep_vote {
                    tx.prepare_cached(
                        "INSERT OR IGNORE INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)",
                    )?
                    .execute(params![hash, canon_voter, now])?;
                    let _ = evaluate_deletion_schedule_tx(&tx, hash, now);
                }

                if rec.is_cached {
                    let last_seen: Option<i64> = tx
                        .prepare_cached(
                            "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                        )?
                        .query_row(params![hash, peer_id], |r| r.get(0))
                        .optional()?;
                    let recently_updated = last_seen.map(|prev| now - prev < 180).unwrap_or(false);
                    if !recently_updated {
                        tx.prepare_cached(
                            "INSERT OR REPLACE INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES(?1, ?2, ?3)",
                        )?
                        .execute(params![hash, peer_id, now])?;
                    }
                } else {
                    tx.prepare_cached(
                        "DELETE FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                    )?
                    .execute(params![hash, peer_id])?;
                }
            }
        }

        tx.commit()?;
    }

    Ok(())
}

/// Ingest a batch of remote `TombstoneDump` entries using bounded SQLite transactions
/// (at most [`SYNC_BATCH_CHUNK_SIZE`] tombstones per transaction).
///
/// Computes the network domain and verifies all Ed25519 signatures, hash formats, and timestamp
/// bounds **before** acquiring `db.lock()`. Returns the list of accepted tombstone hashes so
/// async callers can delete Iroh blob tags after releasing the database lock.
pub fn ingest_remote_tombstones_batch(
    db: &Database,
    tombstones: Vec<DeletionTombstone>,
) -> Result<Vec<String>> {
    if tombstones.is_empty() {
        return Ok(Vec::new());
    }

    // Compute network domain and verify cryptographic signatures BEFORE acquiring db.lock().
    let net_domain = crate::p2p::sync::get_network_domain(db);
    let now = now_unix();

    let mut verified = Vec::with_capacity(tombstones.len());
    for t in tombstones {
        if !crate::storage::path_utils::is_valid_blob_hash(&t.hash)
            || t.hash.parse::<iroh_blobs::Hash>().is_err()
        {
            tracing::warn!(
                hash = %t.hash,
                "Rejected deletion tombstone with invalid blob hash"
            );
            continue;
        }
        if !t.verify_for_network(&net_domain) {
            tracing::warn!(
                hash = %t.hash,
                owner = %t.owner_node_id,
                "Rejected deletion tombstone with invalid or cross-network cryptographic signature"
            );
            continue;
        }
        // SECURITY (AUDIT-28): Reject remote tombstones with future timestamps (> now + 300s)
        if t.deleted_at > now.saturating_add(300) {
            tracing::warn!(
                hash = %t.hash,
                deleted_at = t.deleted_at,
                now,
                "Rejected remote deletion tombstone with future timestamp"
            );
            continue;
        }
        verified.push(t);
    }

    if verified.is_empty() {
        return Ok(Vec::new());
    }

    let mut accepted_hashes = Vec::new();
    let mut disk_purge_hashes = Vec::new();

    for chunk in verified.chunks(SYNC_BATCH_CHUNK_SIZE) {
        let mut conn = db.lock();
        let tx = conn.transaction()?;

        for t in chunk {
            // Per-peer tombstone cap (AUDIT-28)
            let owner_tombstone_count: i64 = tx
                .prepare_cached("SELECT COUNT(*) FROM deleted_blobs WHERE owner_node_id = ?1")?
                .query_row(params![t.owner_node_id], |r| r.get(0))
                .unwrap_or(0);
            if owner_tombstone_count >= 200 {
                tracing::warn!(
                    owner = %t.owner_node_id,
                    "Rejected remote deletion tombstone: per-peer tombstone cap reached"
                );
                continue;
            }

            // Check local blob pinned immunity and owner authorization (AUDIT-01)
            let existing: Option<(i64, Option<String>)> = tx
                .prepare_cached("SELECT is_pinned, owner_node_id FROM local_blobs WHERE hash = ?1")?
                .query_row(params![t.hash], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;

            let mut had_local_blob = false;
            if let Some((is_pinned_int, existing_owner)) = existing {
                had_local_blob = true;
                if is_pinned_int != 0 {
                    tracing::warn!(
                        hash = %t.hash,
                        signer = %t.owner_node_id,
                        "Rejected remote deletion tombstone: blob is locally pinned"
                    );
                    continue;
                }
                match existing_owner {
                    Some(ref known_owner) => {
                        if !crate::storage::db::is_matching_node_id(known_owner, &t.owner_node_id) {
                            tracing::warn!(
                                hash = %t.hash,
                                known_owner = %known_owner,
                                signer = %t.owner_node_id,
                                "Rejected deletion tombstone: signer is not the registered owner of this file"
                            );
                            continue;
                        }
                    }
                    None => {
                        tracing::warn!(
                            hash = %t.hash,
                            signer = %t.owner_node_id,
                            "Rejected remote deletion tombstone: blob has no registered owner"
                        );
                        continue;
                    }
                }
            }

            // Persist verified tombstone
            tx.prepare_cached(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature)
                 VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(hash) DO UPDATE SET
                     owner_node_id = excluded.owner_node_id,
                     deleted_at    = MAX(deleted_blobs.deleted_at, excluded.deleted_at),
                     signature     = excluded.signature",
            )?
            .execute(params![
                t.hash,
                t.owner_node_id,
                t.deleted_at,
                t.signature,
            ])?;

            // Remove blob metadata from local_blobs and related tables
            delete_blob_tx(&tx, &t.hash)?;

            tracing::info!(hash = %t.hash, owner = %t.owner_node_id, "Applied verified deletion tombstone");
            accepted_hashes.push(t.hash.clone());
            if had_local_blob {
                disk_purge_hashes.push(t.hash.clone());
            }
        }

        tx.commit()?;
    }

    // Physically delete cached files from disk after releasing db.lock().
    if !disk_purge_hashes.is_empty() {
        let blob_dir = db.resolve_blob_dir();
        for hash in &disk_purge_hashes {
            crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, hash);
        }
    }

    Ok(accepted_hashes)
}

/// Mark a catalog blob as locally present after it has been written to the store.
pub fn mark_blob_local(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET written_at = ?1 WHERE hash = ?2",
        params![now_unix(), hash],
    )?;
    Ok(())
}

/// Mark a catalog blob as remote / not locally present on disk or in the blob store.
pub fn mark_blob_remote(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET written_at = 0 WHERE hash = ?1",
        params![hash],
    )?;
    Ok(())
}

/// Update last_accessed_at to now (called when a blob is read/opened).
/// Debounced so repeated chunk access within 60s does not cause constant WAL writes.
pub fn touch_blob(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    let now = now_unix();
    conn.execute(
        "UPDATE local_blobs SET last_accessed_at = ?1 WHERE hash = ?2 AND (?1 - last_accessed_at > 60)",
        params![now, hash],
    )?;
    Ok(())
}

/// Rename or move a blob to a new workspace path.
pub fn rename_blob(db: &Database, hash: &str, new_name: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET name = ?1 WHERE hash = ?2",
        params![new_name, hash],
    )?;
    Ok(())
}

/// Set or clear the pinned flag on a blob.
pub fn set_pinned(db: &Database, hash: &str, pinned: bool) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET is_pinned = ?1 WHERE hash = ?2",
        params![pinned as i64, hash],
    )?;
    Ok(())
}

/// Delete a blob record and all its associated delete votes, keep votes, and seed records.
pub fn delete_blob(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    let _ = conn.execute("DELETE FROM file_delete_votes WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM file_keep_votes WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM file_seeds WHERE hash = ?1", params![hash]);
    conn.execute("DELETE FROM local_blobs WHERE hash = ?1", params![hash])?;
    Ok(())
}

/// Return the total bytes used by all locally present unpinned blobs.
pub fn total_unpinned_bytes(db: &Database) -> Result<u64> {
    let conn = db.lock();
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM local_blobs
         WHERE is_pinned = 0 AND written_at IS NOT NULL AND written_at > 0",
        [],
        |r| r.get(0),
    )?;
    Ok(bytes as u64)
}

/// Return the total bytes used by all locally present blobs (pinned + unpinned).
/// Catalog-only rows are excluded so the number reflects real cache usage.
pub fn total_bytes(db: &Database) -> Result<u64> {
    let conn = db.lock();
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM local_blobs
         WHERE written_at IS NOT NULL AND written_at > 0",
        [],
        |r| r.get(0),
    )?;
    Ok(bytes as u64)
}

/// Return total bytes used by locally present pinned blobs only.
pub fn total_pinned_bytes(db: &Database) -> Result<u64> {
    let conn = db.lock();
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM local_blobs
         WHERE is_pinned = 1 AND written_at IS NOT NULL AND written_at > 0",
        [],
        |r| r.get(0),
    )?;
    Ok(bytes as u64)
}

/// Return unpinned blobs ordered oldest-first (for eviction).
pub fn oldest_unpinned(db: &Database, limit: usize) -> Result<Vec<BlobRecord>> {
    let mut records = {
        let conn = db.lock();
        let mut stmt = conn.prepare(
            "SELECT hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                    written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at
             FROM local_blobs
             WHERE is_pinned = 0 AND written_at IS NOT NULL AND written_at > 0
             ORDER BY last_accessed_at ASC
             LIMIT ?1",
        )?;
        let raw_rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)? != 0,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<i64>>(11)?,
            ))
        })?;

        let mut list = Vec::new();
        for r in raw_rows {
            let (hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                 written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at) = r?;
            list.push(BlobRecord {
                hash,
                name,
                size_bytes,
                last_accessed_at,
                is_pinned,
                owner_node_id,
                delete_votes: Vec::new(),
                keep_votes: Vec::new(),
                deletion_scheduled_at,
                seed_count: 1,
                is_cached: false,
                written_at,
                is_quarantined,
                quarantine_expires_at,
                quarantine_report_count: 0,
                upvotes: 0,
                downvotes: 0,
                net_rating: 0,
                is_starred: false,
                catalog_first_seen_at,
                last_any_seed_seen_at,
            });
        }
        list
    };

    for r in &mut records {
        r.delete_votes = get_delete_votes(db, &r.hash).unwrap_or_default();
        r.keep_votes = get_keep_votes(db, &r.hash).unwrap_or_default();
        r.seed_count = get_seed_count(db, &r.hash, None, false).unwrap_or(1);
        let (up, down, net) = get_file_ratings(db, &r.hash).unwrap_or((0, 0, 0));
        r.upvotes = up;
        r.downvotes = down;
        r.net_rating = net;
        r.is_starred = is_starred(db, &r.hash).unwrap_or(false);
        r.quarantine_report_count = get_quarantine_report_count(db, &r.hash).unwrap_or(0);
    }

    Ok(records)
}

/// Look up a single blob by hash.
pub fn get_blob(db: &Database, hash: &str) -> Result<Option<BlobRecord>> {
    let result = {
        let conn = db.lock();
        conn.query_row(
            "SELECT hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                    written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at
             FROM local_blobs WHERE hash = ?1",
            params![hash],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)? != 0,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                    row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                ))
            },
        )
    };

    let (hash_val, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
         written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at) = match result {
        Ok(vals) => vals,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let delete_votes = get_delete_votes(db, &hash_val).unwrap_or_default();
    let keep_votes = get_keep_votes(db, &hash_val).unwrap_or_default();
    let seed_count = get_seed_count(db, &hash_val, None, false).unwrap_or(1);
    let (upvotes, downvotes, net_rating) = get_file_ratings(db, &hash_val).unwrap_or((0, 0, 0));
    let is_starred_val = is_starred(db, &hash_val).unwrap_or(false);
    let quarantine_report_count = get_quarantine_report_count(db, &hash_val).unwrap_or(0);

    Ok(Some(BlobRecord {
        hash: hash_val,
        name,
        size_bytes,
        last_accessed_at,
        is_pinned,
        owner_node_id,
        delete_votes,
        keep_votes,
        deletion_scheduled_at,
        seed_count,
        is_cached: false,
        written_at,
        is_quarantined,
        quarantine_expires_at,
        quarantine_report_count,
        upvotes,
        downvotes,
        net_rating,
        is_starred: is_starred_val,
        catalog_first_seen_at,
        last_any_seed_seen_at,
    }))
}

/// Return all blobs in the database ordered by last_accessed_at descending (excluding quarantined files by default).
pub fn list_all_blobs(db: &Database) -> Result<Vec<BlobRecord>> {
    list_all_blobs_filtered(db, false)
}

/// Return blobs in the database, with option to include quarantined items.
pub fn list_all_blobs_filtered(db: &Database, include_quarantined: bool) -> Result<Vec<BlobRecord>> {
    let now = now_unix();
    // Auto-expire any quarantines that have exceeded their duration (7 days)
    {
        let conn = db.lock();
        let _ = conn.execute(
            "UPDATE local_blobs
             SET is_quarantined = 0, quarantine_expires_at = NULL
             WHERE is_quarantined = 1 AND quarantine_expires_at IS NOT NULL AND quarantine_expires_at <= ?1",
            params![now],
        );
    }

    let mut records = {
        let conn = db.lock();
        let sql = if include_quarantined {
            "SELECT hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                    written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at
             FROM local_blobs
             WHERE hash NOT IN (SELECT hash FROM deleted_blobs)
               AND hash NOT IN (SELECT hash FROM blocked_blobs)
             ORDER BY last_accessed_at DESC"
        } else {
            "SELECT hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                    written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at
             FROM local_blobs
             WHERE (is_quarantined = 0 OR is_quarantined IS NULL)
               AND hash NOT IN (SELECT hash FROM deleted_blobs)
               AND hash NOT IN (SELECT hash FROM blocked_blobs)
             ORDER BY last_accessed_at DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let raw_rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)? != 0,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<i64>>(11)?,
            ))
        })?;

        let mut list = Vec::new();
        for r in raw_rows {
            let (hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at,
                 written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at) = r?;
            list.push(BlobRecord {
                hash,
                name,
                size_bytes,
                last_accessed_at,
                is_pinned,
                owner_node_id,
                delete_votes: Vec::new(),
                keep_votes: Vec::new(),
                deletion_scheduled_at,
                seed_count: 1,
                is_cached: false,
                written_at,
                is_quarantined,
                quarantine_expires_at,
                quarantine_report_count: 0,
                upvotes: 0,
                downvotes: 0,
                net_rating: 0,
                is_starred: false,
                catalog_first_seen_at,
                last_any_seed_seen_at,
            });
        }
        list
    };

    for r in &mut records {
        r.delete_votes = get_delete_votes(db, &r.hash).unwrap_or_default();
        r.keep_votes = get_keep_votes(db, &r.hash).unwrap_or_default();
        r.seed_count = get_seed_count(db, &r.hash, None, false).unwrap_or(1);
        let (up, down, net) = get_file_ratings(db, &r.hash).unwrap_or((0, 0, 0));
        r.upvotes = up;
        r.downvotes = down;
        r.net_rating = net;
        r.is_starred = is_starred(db, &r.hash).unwrap_or(false);
        r.quarantine_report_count = get_quarantine_report_count(db, &r.hash).unwrap_or(0);
    }

    Ok(records)
}

// ---------------------------------------------------------------------------
// Step 38: Study Ratings, Bookmarks, and Emergency Quarantine
// ---------------------------------------------------------------------------

/// Cast an upvote (+1), downvote (-1), or neutral (0) rating on a file.
pub fn rate_file(db: &Database, hash: &str, voter_node_id: &str, rating: i8) -> Result<()> {
    if ![-1, 0, 1].contains(&rating) {
        anyhow::bail!("Rating must be -1, 0, or 1");
    }
    let canon_voter = crate::storage::db::to_canonical_node_id(voter_node_id);
    let now = now_unix();
    let conn = db.lock();
    if rating == 0 {
        conn.execute(
            "DELETE FROM file_ratings WHERE hash = ?1 AND voter_node_id = ?2",
            params![hash, canon_voter],
        )?;
    } else {
        conn.execute(
            "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(hash, voter_node_id) DO UPDATE SET rating = excluded.rating, voted_at = excluded.voted_at",
            params![hash, canon_voter, rating, now],
        )?;
    }

    // Check if quarantined file can be cleared by >= 80% clear votes
    let is_quar: bool = conn
        .query_row(
            "SELECT is_quarantined FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, Option<i64>>(0).map(|v| v.unwrap_or(0) != 0),
        )
        .unwrap_or(false);

    if is_quar {
        let clear_votes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1 AND rating = 1",
                params![hash],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let report_votes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let total = clear_votes + report_votes;
        if total > 0 && (clear_votes as f64 / total as f64) >= 0.80 {
            let _ = conn.execute(
                "UPDATE local_blobs SET is_quarantined = 0, quarantine_expires_at = NULL WHERE hash = ?1",
                params![hash],
            );
        }
    }
    Ok(())
}

/// Retrieve ratings count (upvotes, downvotes, net score).
pub fn get_file_ratings(db: &Database, hash: &str) -> Result<(usize, usize, i64)> {
    let conn = db.lock();
    let upvotes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1 AND rating = 1",
            params![hash],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let downvotes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1 AND rating = -1",
            params![hash],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let net = upvotes - downvotes;
    Ok((upvotes as usize, downvotes as usize, net))
}

/// Toggle bookmark / star state for a file (stored locally, not synced to peers).
pub fn toggle_star(db: &Database, hash: &str) -> Result<bool> {
    let conn = db.lock();
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM file_stars WHERE hash = ?1",
            params![hash],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    if exists {
        conn.execute("DELETE FROM file_stars WHERE hash = ?1", params![hash])?;
        Ok(false)
    } else {
        conn.execute(
            "INSERT INTO file_stars(hash, starred_at) VALUES(?1, ?2)",
            params![hash, now_unix()],
        )?;
        Ok(true)
    }
}

/// Check if a file is starred.
pub fn is_starred(db: &Database, hash: &str) -> Result<bool> {
    let conn = db.lock();
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM file_stars WHERE hash = ?1",
            params![hash],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(exists)
}

/// Report a file as dangerous. Triggers emergency quarantine if quorum of reports arrives in 1 hour.
pub fn report_dangerous(
    db: &Database,
    hash: &str,
    reporter_node_id: &str,
    reason: Option<&str>,
) -> Result<QuarantineStatus> {
    let canon_reporter = crate::storage::db::to_canonical_node_id(reporter_node_id);
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT OR REPLACE INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES(?1, ?2, ?3, ?4)",
        params![hash, canon_reporter, now, reason],
    )?;

    // Check distinct reports within the last 1 hour (3600 seconds)
    let count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT reporter_node_id) FROM quarantine_reports WHERE hash = ?1 AND reported_at > (?2 - 3600)",
        params![hash, now],
        |r| r.get(0),
    )?;

    // SECURITY (AUDIT-04): Locally pinned files are immune to remote quarantine lockout.
    let is_pinned: bool = conn
        .query_row(
            "SELECT is_pinned FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, i64>(0).map(|v| v != 0),
        )
        .unwrap_or(false);
    if is_pinned {
        return Ok(QuarantineStatus {
            is_quarantined: false,
            report_count: count as u32,
        });
    }

    // Anti-Sybil Defense (VULN-03): Check existing community keep votes or stars
    let keep_votes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1",
            params![hash],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // If community nodes actively voted to keep the file, require higher quorum to prevent censorship
    let required_threshold = 5 + keep_votes;

    let is_quarantined = if count >= required_threshold {
        let expires_at = now + 604800; // 7 days
        conn.execute(
            "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
            params![expires_at, hash],
        )?;
        true
    } else {
        conn.query_row(
            "SELECT is_quarantined FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, Option<i64>>(0).map(|v| v.unwrap_or(0) != 0),
        )
        .unwrap_or(false)
    };

    Ok(QuarantineStatus {
        is_quarantined,
        report_count: count as u32,
    })
}

/// Check if a file is currently under quarantine.
pub fn is_quarantined(db: &Database, hash: &str) -> Result<bool> {
    let now = now_unix();
    let conn = db.lock();
    // Auto-expire quarantine if duration has passed
    let _ = conn.execute(
        "UPDATE local_blobs SET is_quarantined = 0, quarantine_expires_at = NULL
         WHERE is_quarantined = 1 AND quarantine_expires_at IS NOT NULL AND quarantine_expires_at <= ?1",
        params![now],
    );
    let is_quar: bool = conn
        .query_row(
            "SELECT is_quarantined FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, Option<i64>>(0).map(|v| v.unwrap_or(0) != 0),
        )
        .unwrap_or(false);
    Ok(is_quar)
}

/// Get number of distinct reports within the last hour for a file.
pub fn get_quarantine_report_count(db: &Database, hash: &str) -> Result<u32> {
    let now = now_unix();
    let conn = db.lock();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT reporter_node_id) FROM quarantine_reports WHERE hash = ?1 AND reported_at > (?2 - 3600)",
            params![hash, now],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(count as u32)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineInfo {
    pub is_quarantined: bool,
    pub report_count: u32,
    pub reasons: Vec<String>,
}

/// Retrieve comprehensive quarantine status and reported reasons.
pub fn get_quarantine_info(db: &Database, hash: &str) -> Result<QuarantineInfo> {
    let is_quar = is_quarantined(db, hash)?;
    let count = get_quarantine_report_count(db, hash)?;
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT DISTINCT reason FROM quarantine_reports WHERE hash = ?1 AND reason IS NOT NULL AND reason != ''",
    )?;
    let reasons: Vec<String> = stmt
        .query_map(params![hash], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .collect();

    Ok(QuarantineInfo {
        is_quarantined: is_quar,
        report_count: count,
        reasons,
    })
}

/// Escape SQLite `LIKE` wildcards (`\`, `%`, `_`) for use with `ESCAPE '\'` (AUDIT-06).
fn escape_sql_like(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Verify folder is empty before deletion.
pub fn check_folder_empty(db: &Database, virtual_path: &str) -> Result<()> {
    let conn = db.lock();
    let clean = virtual_path.trim().trim_matches('/').replace('\\', "/");
    let prefix = format!("{}/%", escape_sql_like(&clean));
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM local_blobs WHERE name LIKE ?1 ESCAPE '\\'",
        params![prefix],
        |r| r.get(0),
    )?;
    if count > 0 {
        anyhow::bail!("Cannot delete a folder that still contains files. Remove all files first.");
    }
    Ok(())
}

/// Create and persist a virtual folder, along with its parent segments.
pub fn create_virtual_folder(db: &Database, virtual_path: &str) -> Result<()> {
    let clean = crate::storage::path_utils::sanitize_virtual_path(virtual_path)?;
    let parts: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }

    let conn = db.lock();
    let now = now_unix();
    let mut current = String::new();

    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            current.push('/');
        }
        current.push_str(part);
        conn.execute(
            "INSERT OR IGNORE INTO virtual_folders (path, created_at) VALUES (?1, ?2)",
            params![current, now],
        )?;
    }
    Ok(())
}

/// List all explicitly persisted virtual folders.
pub fn list_virtual_folders(db: &Database) -> Result<Vec<String>> {
    let conn = db.lock();
    let mut stmt = conn.prepare("SELECT path FROM virtual_folders ORDER BY path ASC")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut folders = Vec::new();
    for f in rows.flatten() {
        folders.push(f);
    }
    Ok(folders)
}

/// Delete an empty virtual folder and any empty subfolders from persistence.
pub fn delete_virtual_folder(db: &Database, virtual_path: &str) -> Result<()> {
    check_folder_empty(db, virtual_path)?;
    delete_virtual_folder_cascade(db, virtual_path)
}

/// Unconditionally remove a virtual folder and any of its child subfolders from the virtual_folders index.
pub fn delete_virtual_folder_cascade(db: &Database, virtual_path: &str) -> Result<()> {
    let clean = virtual_path.trim().trim_matches('/').replace('\\', "/");
    let conn = db.lock();
    let subfolder_prefix = format!("{}/%", escape_sql_like(&clean));
    conn.execute(
        "DELETE FROM virtual_folders WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
        params![clean, subfolder_prefix],
    )?;
    Ok(())
}

/// Delete a virtual folder and all its contents (contained files, subfolders, tombstones for owned files).
/// Returns a tuple of (deleted_hashes, created_tombstones).
pub fn delete_virtual_folder_recursive(
    db: &Database,
    virtual_path: &str,
    our_node_id: Option<&str>,
    secret_key: Option<&iroh::SecretKey>,
) -> Result<(Vec<String>, Vec<DeletionTombstone>)> {
    let clean = virtual_path.trim().trim_matches('/').replace('\\', "/");
    let exact_match = clean.clone();
    let subfolder_prefix = format!("{}/%", escape_sql_like(&clean));

    let mut deleted_hashes = Vec::new();
    let mut tombstones = Vec::new();
    let mut foreign_files: Vec<String> = Vec::new();

    // SECURITY (AUDIT-25): Compute network domain BEFORE acquiring `db.lock()` to prevent
    // a guaranteed non-reentrant std::sync::Mutex deadlock when signing tombstones.
    let net_domain = crate::p2p::sync::get_network_domain(db);

    {
        let conn = db.lock();
        let mut stmt = conn.prepare(
            "SELECT hash, name, owner_node_id FROM local_blobs WHERE name = ?1 OR name LIKE ?2 ESCAPE '\\'",
        )?;
        let rows = stmt.query_map(params![exact_match, subfolder_prefix], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;

        for row in rows.flatten() {
            let (hash, name, owner_id) = row;
            // Never allow a client to erase catalog entries uploaded by other peers.
            // Rows without an owner are legacy local uploads and remain deletable.
            let owned_by_us = match owner_id.as_deref() {
                None | Some("") => true,
                Some(owner) => our_node_id
                    .map(|our_id| crate::storage::db::is_matching_node_id(owner, our_id))
                    .unwrap_or(false),
            };
            if !owned_by_us {
                foreign_files.push(name.unwrap_or_else(|| hash.clone()));
                continue;
            }
            deleted_hashes.push(hash.clone());

            // Generate a signed tombstone for every deleted file so this node never re-accepts it
            if let (Some(our_id), Some(sk)) = (our_node_id, secret_key) {
                let tombstone = DeletionTombstone::create_signed_for_network(
                    hash.clone(),
                    our_id.to_string(),
                    now_unix(),
                    &net_domain,
                    sk,
                );
                tombstones.push(tombstone);
            }
        }
    }

    if !foreign_files.is_empty() {
        let mut preview: Vec<String> = foreign_files.iter().take(3).cloned().collect();
        if foreign_files.len() > preview.len() {
            preview.push(format!("…and {} more", foreign_files.len() - preview.len()));
        }
        return Err(anyhow::anyhow!(
            "Refusing to delete folder '{}': it contains {} file(s) uploaded by other peers ({}). \
             Only the uploader can remove those files; delete your own files individually instead.",
            clean,
            foreign_files.len(),
            preview.join(", ")
        ));
    }

    // Persist all generated tombstones locally to prevent peer resurrection
    for t in &tombstones {
        let _ = record_deletion_tombstone_local(db, t);
    }

    // Now delete from local_blobs, file_seeds, and virtual_folders (AUDIT-26: include ESCAPE '\\')
    let conn = db.lock();
    conn.execute(
        "DELETE FROM local_blobs WHERE name = ?1 OR name LIKE ?2 ESCAPE '\\'",
        params![exact_match, subfolder_prefix],
    )?;
    for hash in &deleted_hashes {
        let _ = conn.execute("DELETE FROM file_seeds WHERE hash = ?1", params![hash]);
    }
    conn.execute(
        "DELETE FROM virtual_folders WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
        params![exact_match, subfolder_prefix],
    )?;

    Ok((deleted_hashes, tombstones))
}

// ---------------------------------------------------------------------------
// Step 36: Sole Seed Files Discovery
// ---------------------------------------------------------------------------

/// Return files for which this node is the only known seeder in the swarm.
pub fn get_sole_seed_files(db: &Database, our_node_id: &str) -> Result<Vec<SoleSeedFile>> {
    let now = now_unix();
    let threshold = now - 300; // 5 minutes
    let conn = db.lock();

    let mut stmt = conn.prepare(
        "SELECT b.hash, b.name, b.size_bytes,
                (SELECT GROUP_CONCAT(DISTINCT s.peer_node_id) FROM file_seeds s
                 WHERE s.hash = b.hash AND s.last_seen_at > ?1) AS seeders
         FROM local_blobs b
         WHERE (b.is_quarantined = 0 OR b.is_quarantined IS NULL)
           AND b.written_at IS NOT NULL AND b.written_at > 0",
    )?;

    let rows = stmt.query_map(params![threshold], |r| {
        let hash: String = r.get(0)?;
        let name: Option<String> = r.get(1)?;
        let size_bytes: i64 = r.get(2)?;
        let seeders_str: Option<String> = r.get(3)?;
        Ok((hash, name, size_bytes as u64, seeders_str))
    })?;

    let mut files = Vec::new();
    for row in rows {
        let (hash, name, size_bytes, seeders_str) = row?;
        let mut has_remote_seed = false;
        if let Some(s_str) = seeders_str {
            for seeder in s_str.split(',') {
                let trimmed = seeder.trim();
                if !trimmed.is_empty() && !crate::storage::db::is_matching_node_id(trimmed, our_node_id) {
                    has_remote_seed = true;
                    break;
                }
            }
        }
        if !has_remote_seed {
            files.push(SoleSeedFile {
                hash,
                name,
                size_bytes,
            });
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Step 39: Transfer Resume Queue CRUD
// ---------------------------------------------------------------------------

pub fn add_or_update_resume_queue(
    db: &Database,
    hash: &str,
    name: Option<&str>,
    total_bytes: u64,
    received_bytes: u64,
    source_peer: Option<&str>,
) -> Result<()> {
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO transfer_resume_queue(hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(hash) DO UPDATE SET
             name = COALESCE(excluded.name, transfer_resume_queue.name),
             received_bytes = excluded.received_bytes,
             source_peer = COALESCE(excluded.source_peer, transfer_resume_queue.source_peer),
             updated_at = excluded.updated_at",
        params![hash, name, total_bytes as i64, received_bytes as i64, source_peer, now, now],
    )?;
    Ok(())
}

pub fn update_resume_progress(db: &Database, hash: &str, received_bytes: u64) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "UPDATE transfer_resume_queue SET received_bytes = ?1, updated_at = ?2 WHERE hash = ?3",
        params![received_bytes as i64, now_unix(), hash],
    )?;
    Ok(())
}

pub fn remove_resume_queue(db: &Database, hash: &str) -> Result<()> {
    let conn = db.lock();
    conn.execute("DELETE FROM transfer_resume_queue WHERE hash = ?1", params![hash])?;
    Ok(())
}

pub fn list_resume_queue(db: &Database) -> Result<Vec<TransferQueueItem>> {
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at
         FROM transfer_resume_queue ORDER BY created_at ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TransferQueueItem {
            hash: r.get(0)?,
            name: r.get(1)?,
            total_bytes: r.get::<_, i64>(2)? as u64,
            received_bytes: r.get::<_, i64>(3)? as u64,
            source_peer: r.get(4)?,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
        })
    })?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row?);
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// Step 35: Daily SSD Write Budget Tracker
// ---------------------------------------------------------------------------

pub fn get_today_write_budget(db: &Database, date_key: &str) -> Result<u64> {
    let conn = db.lock();
    let bytes: i64 = conn
        .query_row(
            "SELECT bytes_written FROM write_budget WHERE date_key = ?1",
            params![date_key],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    Ok(bytes as u64)
}

pub fn add_to_today_write_budget(db: &Database, date_key: &str, bytes: u64) -> Result<()> {
    let conn = db.lock();
    conn.execute(
        "INSERT INTO write_budget(date_key, bytes_written) VALUES(?1, ?2)
         ON CONFLICT(date_key) DO UPDATE SET bytes_written = write_budget.bytes_written + excluded.bytes_written",
        params![date_key, bytes as i64],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Step 41: Bilateral Seeding Receipts
// ---------------------------------------------------------------------------

pub fn store_seeding_receipt(
    db: &Database,
    hash: &str,
    seeder_node_id: &str,
    recipient_node_id: &str,
    bytes_transferred: u64,
    issued_at: i64,
    signature: &str,
) -> Result<()> {
    // AUDIT-18: Canonicalize node IDs and reject self-dealing regardless of encoding/case
    if crate::storage::db::is_matching_node_id(seeder_node_id, recipient_node_id) {
        return Ok(());
    }
    let canonical_seeder = crate::storage::db::to_canonical_node_id(seeder_node_id);
    let canonical_recipient = crate::storage::db::to_canonical_node_id(recipient_node_id);
    let conn = db.lock();
    conn.execute(
        "INSERT OR IGNORE INTO seeding_receipts(hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![hash, canonical_seeder, canonical_recipient, bytes_transferred as i64, issued_at, signature],
    )?;
    Ok(())
}

pub fn count_verified_receipts_for_seeder(
    db: &Database,
    seeder_node_id: &str,
    since_timestamp: i64,
) -> Result<usize> {
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM seeding_receipts
         WHERE seeder_node_id = ?1
           AND issued_at > ?2
           AND recipient_node_id != seeder_node_id",
        params![seeder_node_id, since_timestamp],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

// ---------------------------------------------------------------------------
// Step 41: Peer Version Tracking & Swarm Median Version
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmVersionInfo {
    pub local_version: String,
    pub median_version: String,
    pub peer_count: usize,
    pub peer_versions: Vec<String>,
}

/// Record or update an announced application version for a swarm peer.
pub fn record_peer_version(db: &Database, node_id: &str, app_version: &str) -> Result<()> {
    let now = now_unix();
    let conn = db.lock();
    let existing: Option<(String, i64)> = conn
        .query_row(
            "SELECT app_version, last_seen_at FROM peer_versions WHERE node_id = ?1",
            params![node_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    if let Some((ref ver, last_seen)) = existing {
        if ver == app_version && now - last_seen < 60 {
            return Ok(());
        }
    }

    conn.execute(
        "INSERT INTO peer_versions (node_id, app_version, last_seen_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(node_id) DO UPDATE SET
             app_version  = excluded.app_version,
             last_seen_at = excluded.last_seen_at",
        params![node_id, app_version, now],
    )?;
    Ok(())
}

/// Retrieve all active peer versions (seen in the last 30 minutes).
pub fn get_active_peer_versions(db: &Database) -> Result<Vec<String>> {
    let threshold = now_unix() - 1800; // 30 minutes
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT app_version FROM peer_versions WHERE last_seen_at >= ?1 ORDER BY app_version ASC"
    )?;
    let rows = stmt.query_map(params![threshold], |r| r.get(0))?;
    let mut versions = Vec::new();
    for v in rows.flatten() {
        versions.push(v);
    }
    Ok(versions)
}

/// Calculate the true median version across the swarm (active peers + local node).
pub fn calculate_swarm_median_version(db: &Database, local_version: &str) -> SwarmVersionInfo {
    let mut all_versions = get_active_peer_versions(db).unwrap_or_default();
    let peer_count = all_versions.len();
    all_versions.push(local_version.to_string());

    // Sort versions using semver if valid, falling back to lexicographical order
    all_versions.sort_by(|a, b| {
        let clean_a = a.trim_start_matches('v');
        let clean_b = b.trim_start_matches('v');
        match (semver::Version::parse(clean_a), semver::Version::parse(clean_b)) {
            (Ok(va), Ok(vb)) => va.cmp(&vb),
            _ => a.cmp(b),
        }
    });

    let median_version = if all_versions.is_empty() {
        local_version.to_string()
    } else {
        let mid = all_versions.len() / 2;
        all_versions[mid].clone()
    };

    SwarmVersionInfo {
        local_version: local_version.to_string(),
        median_version,
        peer_count,
        peer_versions: all_versions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db::Database;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn make_db() -> (TempDir, Arc<Database>) {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        (dir, db)
    }

    #[test]
    fn upsert_and_touch() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "hash1", Some("test.pdf"), 1024, false, Some("node1")).unwrap();
        let before = get_blob(&db, "hash1").unwrap().unwrap();
        assert_eq!(before.name.as_deref(), Some("test.pdf"));
        assert_eq!(before.owner_node_id.as_deref(), Some("node1"));
        assert!(before.delete_votes.is_empty());
        std::thread::sleep(std::time::Duration::from_secs(1));
        touch_blob(&db, "hash1").unwrap();
        let after = get_blob(&db, "hash1").unwrap().unwrap();
        assert!(after.last_accessed_at >= before.last_accessed_at);
    }

    #[test]
    fn voting_to_delete_accumulates() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "target_file", Some("file.pdf"), 100, false, Some("creator")).unwrap();
        assert_eq!(cast_delete_vote(&db, "target_file", "peer1").unwrap(), 1);
        assert_eq!(cast_delete_vote(&db, "target_file", "peer2").unwrap(), 2);
        // Duplicate vote from peer2 shouldn't increment
        assert_eq!(cast_delete_vote(&db, "target_file", "peer2").unwrap(), 2);

        let votes = get_delete_votes(&db, "target_file").unwrap();
        assert_eq!(votes.len(), 2);
        assert!(votes.contains(&"peer1".to_string()));
        assert!(votes.contains(&"peer2".to_string()));

        // Remove vote
        assert_eq!(remove_delete_vote(&db, "target_file", "peer1").unwrap(), 1);
        let votes_after = get_delete_votes(&db, "target_file").unwrap();
        assert_eq!(votes_after.len(), 1);
    }

    #[test]
    fn pin_protects_from_listing() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "pinned", None, 100, true, None).unwrap();
        upsert_blob(&db, "unpinned", None, 100, false, None).unwrap();
        let evictable = oldest_unpinned(&db, 100).unwrap();
        assert!(evictable.iter().all(|b| b.hash != "pinned"));
    }

    #[test]
    fn totals_are_correct() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "a", None, 500, false, None).unwrap();
        upsert_blob(&db, "b", None, 300, true, None).unwrap();
        assert_eq!(total_unpinned_bytes(&db).unwrap(), 500);
        assert_eq!(total_pinned_bytes(&db).unwrap(), 300);
        assert_eq!(total_bytes(&db).unwrap(), 800);
    }

    #[test]
    fn catalog_only_rows_are_not_counted_as_local() {
        let (_dir, db) = make_db();
        // A remote catalog row contains metadata only and no local bytes.
        upsert_catalog_blob(&db, "remote_hash", Some("cloud.pdf"), 900, false, Some("peer")).unwrap();

        assert_eq!(total_bytes(&db).unwrap(), 0, "catalog-only row must not count as cache usage");
        assert_eq!(total_unpinned_bytes(&db).unwrap(), 0);
        assert!(
            oldest_unpinned(&db, 10).unwrap().is_empty(),
            "catalog-only row must never become an eviction candidate"
        );
        assert!(
            get_sole_seed_files(&db, "my_node").unwrap().is_empty(),
            "catalog-only row must never be reported as a sole seed"
        );

        // If the file is downloaded and marked local, it starts counting.
        mark_blob_local(&db, "remote_hash").unwrap();
        assert_eq!(total_bytes(&db).unwrap(), 900);
        assert_eq!(oldest_unpinned(&db, 10).unwrap().len(), 1);
        assert_eq!(get_sole_seed_files(&db, "my_node").unwrap().len(), 1);
    }

    #[test]
    fn catalog_upsert_preserves_existing_local_presence() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "local_hash", Some("notes.md"), 100, false, Some("me")).unwrap();
        assert_eq!(total_bytes(&db).unwrap(), 100);

        // A later remote catalog sync for the same hash must not clear presence.
        upsert_catalog_blob(&db, "local_hash", Some("notes.md"), 100, false, Some("me")).unwrap();
        assert_eq!(total_bytes(&db).unwrap(), 100);
        assert_eq!(get_sole_seed_files(&db, "me").unwrap().len(), 1);
    }

    #[test]
    fn rename_blob_moves_path() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "hash_move", Some("OldFolder/notes.txt"), 100, false, None).unwrap();
        let before = get_blob(&db, "hash_move").unwrap().unwrap();
        assert_eq!(before.name.as_deref(), Some("OldFolder/notes.txt"));

        rename_blob(&db, "hash_move", "NewFolder/notes.txt").unwrap();
        let after = get_blob(&db, "hash_move").unwrap().unwrap();
        assert_eq!(after.name.as_deref(), Some("NewFolder/notes.txt"));
    }

    #[test]
    fn seed_count_tracks_peer_and_sole_seeds() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "hash_seeds", Some("file.pdf"), 200, false, None).unwrap();

        // No peers yet: sole seed = 0 remote seeds, but 1 total if local
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), false).unwrap(), 0);
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), true).unwrap(), 1);

        // Record peer seed
        record_peer_seed(&db, "hash_seeds", "peer_node_1").unwrap();
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), false).unwrap(), 1);
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), true).unwrap(), 2);

        // Record local node seed - should be excluded from peer count to prevent double counting
        record_peer_seed(&db, "hash_seeds", "my_node_id").unwrap();
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), false).unwrap(), 1);
        assert_eq!(get_seed_count(&db, "hash_seeds", Some("my_node_id"), true).unwrap(), 2);
    }

    #[test]
    fn keep_votes_and_grace_period_evaluation() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "target_vote", Some("document.pdf"), 500, false, Some("creator")).unwrap();

        // 1 delete vote: under quorum of 3 -> Safe
        cast_delete_vote(&db, "target_vote", "p1").unwrap();
        let b1 = get_blob(&db, "target_vote").unwrap().unwrap();
        assert_eq!(b1.delete_votes.len(), 1);
        assert_eq!(b1.deletion_scheduled_at, None);

        // 2 delete votes: still under quorum -> Safe
        cast_delete_vote(&db, "target_vote", "p2").unwrap();
        let b2 = get_blob(&db, "target_vote").unwrap().unwrap();
        assert_eq!(b2.deletion_scheduled_at, None);

        // 3 delete votes, 0 keep votes -> 100% delete ratio (>= 86%), triggers grace period!
        cast_delete_vote(&db, "target_vote", "p3").unwrap();
        let b3 = get_blob(&db, "target_vote").unwrap().unwrap();
        assert!(b3.deletion_scheduled_at.is_some());

        // Cast 1 keep vote: now 3 delete, 1 keep -> 3/4 = 75% delete ratio (< 86%) -> Grace period cancelled!
        cast_keep_vote(&db, "target_vote", "defender1").unwrap();
        let b4 = get_blob(&db, "target_vote").unwrap().unwrap();
        assert_eq!(b4.keep_votes.len(), 1);
        assert_eq!(b4.deletion_scheduled_at, None);

        // Defender retracts keep vote -> 3 delete, 0 keep -> 100% -> Grace period re-triggers!
        remove_keep_vote(&db, "target_vote", "defender1").unwrap();
        let b5 = get_blob(&db, "target_vote").unwrap().unwrap();
        assert!(b5.deletion_scheduled_at.is_some());
    }

    #[test]
    fn pinned_blob_immune_to_community_deletion() {
        let (_dir, db) = make_db();
        // Insert pinned blob
        upsert_blob(&db, "pinned_doc", Some("important.pdf"), 500, true, Some("me")).unwrap();

        // Cast 5 delete votes from different peers
        for i in 1..=5 {
            cast_delete_vote(&db, "pinned_doc", &format!("hostile_peer_{i}")).unwrap();
        }

        let b = get_blob(&db, "pinned_doc").unwrap().unwrap();
        assert_eq!(b.delete_votes.len(), 5);
        // Must remain Safe and never schedule deletion
        assert_eq!(b.deletion_scheduled_at, None);
        assert!(matches!(
            evaluate_deletion_schedule(&db, "pinned_doc").unwrap(),
            DeletionScheduleStatus::Safe
        ));
    }

    #[test]
    fn path_conflict_enforcement() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "hash_a", Some("docs/lecture1.pdf"), 100, false, None).unwrap();

        // Same path, different hash -> Err
        let err = upsert_blob(&db, "hash_b", Some("docs/lecture1.pdf"), 200, false, None);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("already occupied"));

        // Same path, identical hash -> Ok(())
        let ok = upsert_blob(&db, "hash_a", Some("docs/lecture1.pdf"), 100, false, None);
        assert!(ok.is_ok());
    }

    #[test]
    fn ratings_and_stars_and_quarantine() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "hash_q", Some("suspicious.pdf"), 500, false, None).unwrap();

        // Stars
        assert!(!is_starred(&db, "hash_q").unwrap());
        assert!(toggle_star(&db, "hash_q").unwrap());
        assert!(is_starred(&db, "hash_q").unwrap());
        assert!(!toggle_star(&db, "hash_q").unwrap());
        assert!(!is_starred(&db, "hash_q").unwrap());

        // Ratings
        rate_file(&db, "hash_q", "student1", 1).unwrap();
        rate_file(&db, "hash_q", "student2", 1).unwrap();
        rate_file(&db, "hash_q", "student3", -1).unwrap();
        let (up, down, net) = get_file_ratings(&db, "hash_q").unwrap();
        assert_eq!(up, 2);
        assert_eq!(down, 1);
        assert_eq!(net, 1);

        // Quarantine reports
        // 4 reports in 1 hour -> not quarantined
        for i in 1..=4 {
            let res = report_dangerous(&db, "hash_q", &format!("reporter_{i}"), Some("malware payload")).unwrap();
            assert_eq!(res.report_count, i);
            assert!(!res.is_quarantined);
        }
        let unquar_blobs = list_all_blobs(&db).unwrap();
        assert_eq!(unquar_blobs.len(), 1);

        // 5th report -> triggers quarantine!
        let res5 = report_dangerous(&db, "hash_q", "reporter_5", Some("trojan")).unwrap();
        assert_eq!(res5.report_count, 5);
        assert!(res5.is_quarantined);

        // Check get_quarantine_info
        let q_info = get_quarantine_info(&db, "hash_q").unwrap();
        assert!(q_info.is_quarantined);
        assert_eq!(q_info.report_count, 5);
        assert!(q_info.reasons.contains(&"malware payload".to_string()));
        assert!(q_info.reasons.contains(&"trojan".to_string()));

        // Filtered list_all_blobs hides quarantined file
        let regular_blobs = list_all_blobs(&db).unwrap();
        assert!(regular_blobs.is_empty());

        // But list_all_blobs_filtered(include_quarantined = true) shows it with report count
        let all_blobs = list_all_blobs_filtered(&db, true).unwrap();
        assert_eq!(all_blobs.len(), 1);
        assert!(all_blobs[0].is_quarantined);
        assert_eq!(all_blobs[0].quarantine_report_count, 5);
    }

    #[test]
    fn folder_empty_check() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "file_inside", Some("Math101/Calculus/lecture1.pdf"), 100, false, None).unwrap();

        // Math101 is non-empty -> Err
        assert!(check_folder_empty(&db, "Math101").is_err());
        assert!(check_folder_empty(&db, "Math101/Calculus").is_err());

        // Physics is empty -> Ok(())
        assert!(check_folder_empty(&db, "Physics").is_ok());
    }

    #[test]
    fn virtual_folders_crud_and_persistence() {
        let (_dir, db) = make_db();

        // Create nested empty folder: "CS50/Lectures/Week1"
        create_virtual_folder(&db, "CS50/Lectures/Week1").unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        // Should create CS50, CS50/Lectures, and CS50/Lectures/Week1
        assert!(folders.contains(&"CS50".to_string()));
        assert!(folders.contains(&"CS50/Lectures".to_string()));
        assert!(folders.contains(&"CS50/Lectures/Week1".to_string()));

        // Delete empty folder
        delete_virtual_folder(&db, "CS50/Lectures/Week1").unwrap();
        let after_delete = list_virtual_folders(&db).unwrap();
        assert!(!after_delete.contains(&"CS50/Lectures/Week1".to_string()));
        assert!(after_delete.contains(&"CS50/Lectures".to_string()));

        // Place a file inside CS50/Lectures
        upsert_blob(&db, "f_hash", Some("CS50/Lectures/slide.pdf"), 200, false, None).unwrap();

        // Attempting to delete CS50/Lectures should now fail because it's non-empty
        assert!(delete_virtual_folder(&db, "CS50/Lectures").is_err());

        // But recursive deletion succeeds, removes files and folder, and issues tombstones for owned files
        let (deleted, tombstones) = delete_virtual_folder_recursive(&db, "CS50", None, None).unwrap();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0], "f_hash");
        assert!(tombstones.is_empty()); // No key passed
        assert!(get_blob(&db, "f_hash").unwrap().is_none());
        assert!(!list_virtual_folders(&db).unwrap().contains(&"CS50".to_string()));
    }

    #[test]
    fn recursive_folder_delete_rejects_foreign_owned_files() {
        let (_dir, db) = make_db();
        upsert_blob(&db, "owned_hash", Some("Shared/mine.pdf"), 10, false, Some("node_a")).unwrap();
        upsert_blob(&db, "foreign_hash", Some("Shared/theirs.pdf"), 10, false, Some("node_b")).unwrap();

        let err = delete_virtual_folder_recursive(&db, "Shared", Some("node_a"), None)
            .expect_err("deleting a folder containing another peer's file must be refused");
        assert!(err.to_string().contains("other peers"));

        // The refusal must be atomic: nothing was deleted locally.
        assert!(get_blob(&db, "owned_hash").unwrap().is_some());
        assert!(get_blob(&db, "foreign_hash").unwrap().is_some());
    }

    #[test]
    fn transfer_queue_and_receipts_and_budget() {
        let (_dir, db) = make_db();

        // Write budget
        assert_eq!(get_today_write_budget(&db, "2026-11-04").unwrap(), 0);
        add_to_today_write_budget(&db, "2026-11-04", 1024).unwrap();
        assert_eq!(get_today_write_budget(&db, "2026-11-04").unwrap(), 1024);

        // Transfer queue
        add_or_update_resume_queue(&db, "resume_hash", Some("large.iso"), 1000, 200, Some("peer_a")).unwrap();
        let items = list_resume_queue(&db).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].received_bytes, 200);

        update_resume_progress(&db, "resume_hash", 600).unwrap();
        let items_updated = list_resume_queue(&db).unwrap();
        assert_eq!(items_updated[0].received_bytes, 600);

        remove_resume_queue(&db, "resume_hash").unwrap();
        assert!(list_resume_queue(&db).unwrap().is_empty());

        // Seeding receipts
        store_seeding_receipt(&db, "receipt_blob", "seeder_1", "recipient_2", 5000, 1000, "sig123").unwrap();
        let count = count_verified_receipts_for_seeder(&db, "seeder_1", 500).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_swarm_median_version() {
        let (_dir, db) = make_db();
        // Record multiple peer versions
        record_peer_version(&db, "peer_old", "0.1.9").unwrap();
        record_peer_version(&db, "peer_new1", "0.1.12").unwrap();
        record_peer_version(&db, "peer_new2", "0.2.0").unwrap();

        // Local version is 0.1.11. Sorted list: [0.1.9, 0.1.11, 0.1.12, 0.2.0]
        // Mid index is 4 / 2 = 2 -> 0.1.12
        let info = calculate_swarm_median_version(&db, "0.1.11");
        assert_eq!(info.median_version, "0.1.12");
        assert_eq!(info.peer_count, 3);
    }

    #[test]
    fn test_deletion_tombstone_prevents_resurrection_and_rejects_spoofed_owner() {
        let (_dir, db) = make_db();

        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();

        let attacker_sk = iroh::SecretKey::generate();
        let attacker_id = attacker_sk.public().to_string();

        let hash = "deadbeef000102030405060708090a0b0c0d0e0f101112131415161718191a1b";

        // 1. Owner adds file
        upsert_blob(&db, hash, Some("important_lecture.pdf"), 4096, false, Some(&owner_id)).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());

        // 2. Attacker Alice attempts to spoof deletion with attacker's key under owner's ID
        let mut forged_tombstone = DeletionTombstone::create_signed(
            hash.to_string(),
            attacker_id.clone(),
            now_unix(),
            &attacker_sk,
        );
        // Attacker claims the tombstone belongs to owner
        forged_tombstone.owner_node_id = owner_id.clone();
        assert!(!forged_tombstone.verify(), "Forged signature under another node_id must fail verification");
        assert!(!record_deletion_tombstone(&db, &forged_tombstone).unwrap(), "Database must reject forged tombstone");
        assert!(get_blob(&db, hash).unwrap().is_some(), "File must still be present");

        // 3. Attacker signs with attacker's key under attacker's own ID and tries to delete Bob's file
        let unauthorized_tombstone = DeletionTombstone::create_signed(
            hash.to_string(),
            attacker_id.clone(),
            now_unix(),
            &attacker_sk,
        );
        assert!(unauthorized_tombstone.verify(), "Valid signature for attacker");
        assert!(!record_deletion_tombstone(&db, &unauthorized_tombstone).unwrap(), "Database must reject non-owner deletion");
        assert!(get_blob(&db, hash).unwrap().is_some(), "File must still be present");

        // 4. Genuine owner signs deletion tombstone
        let genuine_tombstone = DeletionTombstone::create_signed(
            hash.to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_sk,
        );
        assert!(genuine_tombstone.verify());
        assert!(record_deletion_tombstone(&db, &genuine_tombstone).unwrap(), "Owner tombstone must be accepted");
        assert!(get_blob(&db, hash).unwrap().is_none(), "File must be deleted from tracker");
        assert!(is_blob_tombstoned(&db, hash).unwrap(), "Hash must be marked tombstoned");

        // 5. Another peer sends a CatalogDump or FileAdded containing the deleted file
        upsert_blob(&db, hash, Some("important_lecture.pdf"), 4096, false, Some(&owner_id)).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_none(), "Tombstone must strictly prevent resurrection");
    }

    #[test]
    fn test_block_and_unblock_blob() {
        let (_dir, db) = make_db();
        let hash = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

        // 1. Initially upsert a file
        upsert_blob(&db, hash, Some("suspicious_file.pdf"), 2048, false, Some("node1")).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());
        assert!(!is_blob_blocked(&db, hash).unwrap());

        // 2. Block the blob
        block_blob(&db, hash, Some("malicious content")).unwrap();
        assert!(is_blob_blocked(&db, hash).unwrap());
        assert!(get_blob(&db, hash).unwrap().is_none());
        assert!(list_all_blobs(&db).unwrap().is_empty());
        assert_eq!(list_blocked_blobs(&db).unwrap(), vec![hash.to_string()]);
        let detailed = list_blocked_blobs_detailed(&db).unwrap();
        assert_eq!(detailed.len(), 1);
        assert_eq!(detailed[0].hash, hash);
        assert_eq!(detailed[0].reason.as_deref(), Some("malicious content"));
        assert!(detailed[0].blocked_at > 0);

        // 3. Upsert attempt while blocked must be rejected
        upsert_blob(&db, hash, Some("suspicious_file.pdf"), 2048, false, Some("node1")).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_none(), "Blocked blob must not be resurrected");

        // 4. Unblock
        unblock_blob(&db, hash).unwrap();
        assert!(!is_blob_blocked(&db, hash).unwrap());
        assert!(list_blocked_blobs(&db).unwrap().is_empty());

        // 5. Upsert works after unblock
        upsert_blob(&db, hash, Some("reinstated_file.pdf"), 2048, false, Some("node1")).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());

        // AUDIT-01: Invalid / traversal hash must be rejected by block_blob
        assert!(block_blob(&db, "../escape", None).is_err());
    }

    #[test]
    fn audit_01_tombstone_rejects_traversal_pinned_and_ownerless() {
        let (_dir, db) = make_db();
        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();

        // 1. Traversal hash rejected even with valid signature
        let bad_t = DeletionTombstone::create_signed(
            "../../etc/passwd".to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_sk,
        );
        assert!(bad_t.verify());
        assert!(!record_deletion_tombstone(&db, &bad_t).unwrap());

        // 2. Pinned blob is immune to remote tombstones
        let pinned_hash = "1111111111111111111111111111111111111111111111111111111111111111";
        upsert_blob(&db, pinned_hash, Some("pinned.pdf"), 100, true, Some(&owner_id)).unwrap();
        let pinned_t = DeletionTombstone::create_signed(
            pinned_hash.to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_sk,
        );
        assert!(!record_deletion_tombstone(&db, &pinned_t).unwrap());
        assert!(get_blob(&db, pinned_hash).unwrap().is_some());

        // 3. Ownerless blob cannot be deleted by remote tombstone
        let ownerless_hash = "2222222222222222222222222222222222222222222222222222222222222222";
        upsert_blob(&db, ownerless_hash, Some("legacy.pdf"), 100, false, None).unwrap();
        let ownerless_t = DeletionTombstone::create_signed(
            ownerless_hash.to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_sk,
        );
        assert!(!record_deletion_tombstone(&db, &ownerless_t).unwrap());
        assert!(get_blob(&db, ownerless_hash).unwrap().is_some());
    }

    #[test]
    fn audit_04_canonical_votes_and_pinned_quarantine_immunity() {
        let (_dir, db) = make_db();
        let hash = "3333333333333333333333333333333333333333333333333333333333333333";
        upsert_blob(&db, hash, Some("exam.pdf"), 1024, true, Some("owner1")).unwrap();

        // Case/whitespace variants of the same voter must deduplicate to 1 vote
        assert_eq!(cast_delete_vote(&db, hash, "VoterA").unwrap(), 1);
        assert_eq!(cast_delete_vote(&db, hash, "votera").unwrap(), 1);
        assert_eq!(cast_delete_vote(&db, hash, "  VOTERA  ").unwrap(), 1);

        // Pinned file must not be quarantined even with 5 distinct reports
        for i in 0..6 {
            let st = report_dangerous(&db, hash, &format!("peer_{i}"), Some("spam")).unwrap();
            assert!(!st.is_quarantined, "Pinned blob must be immune to quarantine");
        }
    }

    #[test]
    fn audit_05_remote_upsert_blocks_non_owner_overwrite() {
        let (_dir, db) = make_db();
        let hash = "4444444444444444444444444444444444444444444444444444444444444444";
        upsert_blob(&db, hash, Some("original.pdf"), 500, false, Some("owner_a")).unwrap();

        // Non-owner attempts rename + size inflation via remote catalog sync
        upsert_remote_catalog_blob(&db, hash, Some("hijacked.pdf"), 999_999_999, Some("attacker"), Some("attacker")).unwrap();
        let rec = get_blob(&db, hash).unwrap().unwrap();
        assert_eq!(rec.name.as_deref(), Some("original.pdf"));
        assert_eq!(rec.size_bytes, 500);
        assert_eq!(rec.owner_node_id.as_deref(), Some("owner_a"));

        // Legacy ownerless blob cannot be claimed by a remote peer
        let legacy_hash = "5555555555555555555555555555555555555555555555555555555555555555";
        upsert_blob(&db, legacy_hash, Some("legacy.pdf"), 200, false, None).unwrap();
        upsert_remote_catalog_blob(&db, legacy_hash, Some("claimed.pdf"), 200, Some("attacker"), Some("attacker")).unwrap();
        let legacy = get_blob(&db, legacy_hash).unwrap().unwrap();
        assert_eq!(legacy.name.as_deref(), Some("legacy.pdf"));
        assert!(legacy.owner_node_id.is_none());
    }

    #[test]
    fn audit_06_sql_like_wildcard_escaped_in_folder_ops() {
        let (_dir, db) = make_db();
        create_virtual_folder(&db, "Math/Week1").unwrap();
        create_virtual_folder(&db, "Physics/Lab1").unwrap();

        // Deleting folder named "%" must NOT wipe Math or Physics via SQL LIKE wildcard
        delete_virtual_folder_cascade(&db, "%").unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(folders.contains(&"Math/Week1".to_string()));
        assert!(folders.contains(&"Physics/Lab1".to_string()));

        // Bidi/traversal rejected in create_virtual_folder
        assert!(create_virtual_folder(&db, "../evil").is_err());
        assert!(create_virtual_folder(&db, "dir_\u{202E}evil").is_err());
    }

    #[test]
    fn audit_18_cross_network_tombstone_and_receipt_replay_rejected() {
        let (_dir, db) = make_db();
        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();
        let hash = "6666666666666666666666666666666666666666666666666666666666666666";

        // Configure private network A
        db.set_setting("network_secret", "private-swarm-A").unwrap();
        upsert_blob(&db, hash, Some("secret.pdf"), 2048, false, Some(&owner_id)).unwrap();

        // Tombstone signed for private-swarm-B must be rejected on private-swarm-A
        let cross_net_tombstone = DeletionTombstone::create_signed_for_network(
            hash.to_string(),
            owner_id.clone(),
            now_unix(),
            "/p2pstud/sync/1/different_swarm",
            &owner_sk,
        );
        assert!(!record_deletion_tombstone(&db, &cross_net_tombstone).unwrap());
        assert!(get_blob(&db, hash).unwrap().is_some());

        // Seeding receipt: duplicate signature is ignored (UNIQUE constraint) and case-variant self-dealing rejected
        let peer_sk = iroh::SecretKey::generate();
        let peer_id = peer_sk.public().to_string();
        let ts = now_unix();
        store_seeding_receipt(&db, hash, &owner_id, &owner_id.to_uppercase(), 1024, ts, "sig_self").unwrap();
        assert_eq!(count_verified_receipts_for_seeder(&db, &owner_id, ts - 10).unwrap(), 0);

        store_seeding_receipt(&db, hash, &owner_id, &peer_id, 1024, ts, "sig_unique_1").unwrap();
        store_seeding_receipt(&db, hash, &owner_id, &peer_id, 1024, ts, "sig_unique_1").unwrap();
        assert_eq!(count_verified_receipts_for_seeder(&db, &owner_id, ts - 10).unwrap(), 1);
    }
}
