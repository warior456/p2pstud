// src-tauri/src/storage/blob_tracker.rs
// CRUD operations on the local_blobs SQLite table and file_delete_votes table.

use std::collections::{HashMap, HashSet};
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

/// Maximum uncached (catalog-only) rows permitted per canonical owner node ID.
pub const MAX_UNCACHED_PER_OWNER: i64 = 500;

/// Maximum uncached (catalog-only) rows attributable to a single remote sender peer
/// (including relayed entries where `owner_node_id != sender_peer_id`).
pub const MAX_UNCACHED_PER_SENDER: i64 = 500;

/// Maximum total uncached (catalog-only) rows permitted globally across all owners.
pub const MAX_UNCACHED_TOTAL: i64 = 5000;

/// Maximum remote deletion tombstones permitted per canonical owner node ID.
pub const MAX_REMOTE_TOMBSTONES_PER_OWNER: i64 = 200;

/// Maximum total remote (non-local-origin) deletion tombstones permitted globally.
pub const MAX_REMOTE_TOMBSTONES_TOTAL: i64 = 5000;

/// Rolling time window (in seconds) during which quarantine reports remain active (1 hour).
pub const QUARANTINE_REPORT_WINDOW_SECS: i64 = 3600;

/// Duration (in seconds) of an emergency quarantine (7 days).
pub const QUARANTINE_DURATION_SECS: i64 = 7 * 86_400;

/// Minimum number of post-quarantine clear upvotes required before a quarantine can be cleared.
pub const QUARANTINE_CLEAR_MIN_VOTES: i64 = 5;

/// Maximum active quarantine reports stored per catalog hash.
pub const MAX_QUARANTINE_REPORTS_PER_HASH: i64 = 128;

/// Maximum active quarantine reports stored globally across all hashes.
pub const MAX_QUARANTINE_REPORTS_GLOBAL: i64 = 4096;

/// Maximum file rating rows stored per catalog hash.
pub const MAX_FILE_RATINGS_PER_HASH: i64 = 256;

/// Maximum file rating rows stored globally across all hashes.
pub const MAX_FILE_RATINGS_GLOBAL: i64 = 10_000;

/// Maximum distinct reasons returned by `get_quarantine_info`.
pub const MAX_QUARANTINE_INFO_REASONS: i64 = 20;

/// Parse and canonicalize a remote node ID as a valid `iroh::PublicKey`.
/// Returns `None` if missing, empty, or not a valid `iroh::PublicKey`.
pub(crate) fn canonicalize_valid_public_key(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<iroh::PublicKey>().ok())
        .map(|pk| pk.to_string())
}

/// Resolve and validate `(effective_owner, effective_sender)` for a remote catalog insert.
///
/// - If `owner_node_id` is present (non-empty), it must parse as a valid `iroh::PublicKey`.
///   Invalid non-empty values are rejected (`None`) rather than silently rewritten.
/// - If `owner_node_id` is omitted (`None` or empty), it falls back to `sender_peer_id`.
/// - If `sender_peer_id` is present (non-empty), it must also parse as a valid `iroh::PublicKey`.
///   If omitted, `effective_sender` defaults to `effective_owner`.
fn resolve_remote_owner_and_sender(
    owner_node_id: Option<&str>,
    sender_peer_id: Option<&str>,
) -> Option<(String, String)> {
    let raw_sender = sender_peer_id.map(str::trim).filter(|s| !s.is_empty());
    let canon_sender = match raw_sender {
        Some(s) => Some(s.parse::<iroh::PublicKey>().ok()?.to_string()),
        None => None,
    };

    let raw_owner = owner_node_id.map(str::trim).filter(|s| !s.is_empty());
    let effective_owner = match raw_owner {
        Some(o) => o.parse::<iroh::PublicKey>().ok()?.to_string(),
        None => canon_sender.clone()?,
    };

    let effective_sender = canon_sender.unwrap_or_else(|| effective_owner.clone());
    Some((effective_owner, effective_sender))
}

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
    let hash = hash.to_ascii_lowercase();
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
    let hash = hash.to_ascii_lowercase();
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

/// Retrieve at most `limit` deletion tombstones directly in SQL for catalog synchronization.
pub fn list_tombstones_limited(db: &Database, limit: usize) -> Result<Vec<DeletionTombstone>> {
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT hash, owner_node_id, deleted_at, signature
         FROM deleted_blobs
         ORDER BY deleted_at DESC, hash ASC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], |r| {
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
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    conn.execute("DELETE FROM deleted_blobs WHERE hash = ?1", params![hash])?;
    Ok(())
}

/// Check if a blob has been locally blocked by the user.
pub fn is_blob_blocked(db: &Database, hash: &str) -> Result<bool> {
    let hash = hash.to_ascii_lowercase();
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
    let hash = hash.to_ascii_lowercase();
    if !crate::storage::path_utils::is_valid_blob_hash(&hash) {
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

    // Remove from local metadata in the active workspace
    let _ = delete_blob(db, &hash);

    // Only physically delete shared cached bytes from disk when no other workspace references this hash.
    if !db.is_hash_referenced_in_other_workspaces(&hash) {
        let blob_dir = db.resolve_blob_dir();
        crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, &hash);
    }
    Ok(())
}

/// Unblock a previously blocked blob.
pub fn unblock_blob(db: &Database, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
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

    let canon_owner = crate::storage::db::to_canonical_node_id(&tombstone.owner_node_id);

    // SECURITY (AUDIT-28): Reject remote tombstones with future timestamps (> now + 300s)
    // to prevent i64::MAX tombstone eclipse attacks, and cap remote tombstones per signer.
    let mut has_same_owner_tombstone = false;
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
        let (owner_tombstone_count, remote_tombstone_count, existing_tombstone_owner): (i64, i64, Option<String>) = {
            let conn = db.lock();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM deleted_blobs WHERE owner_node_id = ?1",
                    params![canon_owner],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let remote_total: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM deleted_blobs WHERE is_local_origin = 0",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let existing_owner: Option<String> = conn
                .query_row(
                    "SELECT owner_node_id FROM deleted_blobs WHERE hash = ?1 LIMIT 1",
                    params![tombstone.hash],
                    |r| r.get(0),
                )
                .optional()
                .unwrap_or(None);
            (count, remote_total, existing_owner)
        };
        if let Some(ref existing_owner) = existing_tombstone_owner {
            if !crate::storage::db::is_matching_node_id(existing_owner, &canon_owner) {
                tracing::warn!(
                    hash = %tombstone.hash,
                    existing_owner = %existing_owner,
                    signer = %canon_owner,
                    "Rejected remote deletion tombstone: cannot overwrite existing tombstone owned by another peer"
                );
                return Ok(false);
            }
            has_same_owner_tombstone = true;
        }
        if existing_tombstone_owner.is_none() {
            if remote_tombstone_count >= MAX_REMOTE_TOMBSTONES_TOTAL {
                tracing::warn!(
                    remote_tombstone_count,
                    "Rejected remote deletion tombstone: global remote tombstone cap reached"
                );
                return Ok(false);
            }
            if owner_tombstone_count >= MAX_REMOTE_TOMBSTONES_PER_OWNER {
                tracing::warn!(
                    owner = %canon_owner,
                    "Rejected remote deletion tombstone: per-peer tombstone cap reached"
                );
                return Ok(false);
            }
        }
    }

    // 2. For remote tombstones, require the blob to exist locally with a matching non-null owner
    // and not be locally pinned (unless updating an existing verified tombstone from the same
    // owner whose local_blobs row was already removed). Rejecting remote tombstones for unknown
    // hashes prevents an attacker from preemptively censoring another owner's future upload
    // without allowing unauthenticated catalog messages to erase signed tombstones.
    let mut had_local_blob = false;
    if !is_local_origin {
        if let Some(existing) = get_blob(db, &tombstone.hash)? {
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
        } else if !has_same_owner_tombstone {
            tracing::debug!(
                hash = %tombstone.hash,
                signer = %tombstone.owner_node_id,
                "Rejected remote deletion tombstone: blob is not known in local catalog"
            );
            return Ok(false);
        }
    }

    // 3. Persist verified tombstone in SQLite (keep deleted_at and signature atomic;
    // never let a remote tombstone overwrite another owner's tombstone, downgrade a newer signature,
    // or clear local-origin protection).
    {
        let conn = db.lock();
        if is_local_origin {
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature, is_local_origin)
                 VALUES(?1, ?2, ?3, ?4, 1)
                 ON CONFLICT(hash) DO UPDATE SET
                     owner_node_id = CASE
                         WHEN excluded.deleted_at > deleted_blobs.deleted_at
                           OR deleted_blobs.owner_node_id != excluded.owner_node_id
                         THEN excluded.owner_node_id
                         ELSE deleted_blobs.owner_node_id
                     END,
                     deleted_at = CASE
                         WHEN excluded.deleted_at > deleted_blobs.deleted_at
                           OR deleted_blobs.owner_node_id != excluded.owner_node_id
                         THEN excluded.deleted_at
                         ELSE deleted_blobs.deleted_at
                     END,
                     signature = CASE
                         WHEN excluded.deleted_at > deleted_blobs.deleted_at
                           OR deleted_blobs.owner_node_id != excluded.owner_node_id
                         THEN excluded.signature
                         ELSE deleted_blobs.signature
                     END,
                     is_local_origin = 1",
                params![
                    tombstone.hash,
                    canon_owner,
                    tombstone.deleted_at,
                    tombstone.signature.to_ascii_lowercase(),
                ],
            )?;
        } else {
            // Re-verify global and per-peer caps inside the write lock for new hashes to
            // prevent concurrent remote tombstone calls from overshooting the limits.
            if !has_same_owner_tombstone {
                let exists_now: bool = conn
                    .query_row(
                        "SELECT 1 FROM deleted_blobs WHERE hash = ?1 LIMIT 1",
                        params![tombstone.hash],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !exists_now {
                    let remote_total: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM deleted_blobs WHERE is_local_origin = 0",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if remote_total >= MAX_REMOTE_TOMBSTONES_TOTAL {
                        tracing::warn!(
                            remote_tombstone_count = remote_total,
                            "Rejected remote deletion tombstone: global remote tombstone cap reached"
                        );
                        return Ok(false);
                    }
                    let owner_count: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM deleted_blobs WHERE owner_node_id = ?1",
                            params![canon_owner],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if owner_count >= MAX_REMOTE_TOMBSTONES_PER_OWNER {
                        tracing::warn!(
                            owner = %canon_owner,
                            "Rejected remote deletion tombstone: per-peer tombstone cap reached"
                        );
                        return Ok(false);
                    }
                }
            }
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature, is_local_origin)
                 VALUES(?1, ?2, ?3, ?4, 0)
                 ON CONFLICT(hash) DO UPDATE SET
                     deleted_at = excluded.deleted_at,
                     signature  = excluded.signature
                 WHERE deleted_blobs.owner_node_id = excluded.owner_node_id
                   AND excluded.deleted_at > deleted_blobs.deleted_at",
                params![
                    tombstone.hash,
                    canon_owner,
                    tombstone.deleted_at,
                    tombstone.signature.to_ascii_lowercase(),
                ],
            )?;
        }
    }

    // 4. Remove blob metadata from local_blobs tracker
    delete_blob(db, &tombstone.hash)?;

    // 5. Physically delete cached files from disk only if no other workspace references the hash (HIGH-1)
    if (is_local_origin || had_local_blob) && !db.is_hash_referenced_in_other_workspaces(&tombstone.hash) {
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
    pub user_rating: Option<i8>,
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
            user_rating: None,
            is_starred: false,
            catalog_first_seen_at: Some(now),
            last_any_seed_seen_at: None,
        }
    }
}

/// Lean catalog entry carrying only the 7 fields consumed by P2P sync receivers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactCatalogEntry {
    pub hash: String,
    pub name: Option<String>,
    pub size_bytes: u64,
    pub owner_node_id: Option<String>,
    #[serde(default)]
    pub is_cached: bool,
    #[serde(default)]
    pub voted_delete: bool,
    #[serde(default)]
    pub voted_keep: bool,
}

impl CompactCatalogEntry {
    /// Convert into a legacy `BlobRecord` for wire compatibility with older peers,
    /// populating only the 7 fields consumed by sync receivers and leaving others at defaults.
    pub fn into_legacy_blob_record(self, sender_node_id: &str) -> BlobRecord {
        let delete_votes = if self.voted_delete {
            vec![sender_node_id.to_string()]
        } else {
            Vec::new()
        };
        let keep_votes = if self.voted_keep {
            vec![sender_node_id.to_string()]
        } else {
            Vec::new()
        };
        BlobRecord {
            hash: self.hash,
            name: self.name,
            size_bytes: self.size_bytes,
            owner_node_id: self.owner_node_id,
            is_cached: self.is_cached,
            delete_votes,
            keep_votes,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineStatus {
    pub is_quarantined: bool,
    pub report_count: u32,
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

/// Maximum number of community delete or keep votes tracked per blob hash (SQLite DoS defense).
pub const MAX_VOTES_PER_HASH: i64 = 128;
/// Maximum global rows permitted in `file_delete_votes` or `file_keep_votes`.
pub const MAX_VOTES_GLOBAL: i64 = 20_000;
/// Maximum number of active seeders tracked per blob hash in `file_seeds`.
pub const MAX_SEEDS_PER_HASH: i64 = 128;
/// Maximum global rows permitted in `file_seeds`.
pub const MAX_SEEDS_GLOBAL: i64 = 50_000;
/// Seed entries older than 1 hour are considered stale and evicted first when `file_seeds` hits cap.
const ACTIVE_FILE_SEED_PRUNE_WINDOW_SECS: i64 = 3600;
/// Retention window for historical `file_seeds` rows during lifecycle pruning (7 days).
pub const STALE_FILE_SEED_TTL_SECS: i64 = 7 * 86_400;
/// Maximum verified bilateral seeding receipts stored per blob hash.
pub const MAX_SEEDING_RECEIPTS_PER_HASH: i64 = 64;
/// Maximum verified bilateral seeding receipts stored per seeder node.
pub const MAX_SEEDING_RECEIPTS_PER_SEEDER: i64 = 512;
/// Maximum global rows permitted in `seeding_receipts`.
pub const MAX_SEEDING_RECEIPTS_GLOBAL: i64 = 10_000;
/// Retention window for `seeding_receipts` matching sync receipt validity (14 days).
pub const SEEDING_RECEIPT_TTL_SECS: i64 = 14 * 86_400;
/// Active window for `peer_versions` entries (30 minutes).
pub const PEER_VERSION_ACTIVE_WINDOW_SECS: i64 = 1800;
/// Maximum global rows permitted in `peer_versions`.
pub const MAX_PEER_VERSIONS_ROWS: i64 = 1024;
/// Retention window for stale empty remote virtual folders during lifecycle pruning (7 days).
pub const EMPTY_REMOTE_FOLDER_TTL_SECS: i64 = 7 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoteKind {
    Delete,
    Keep,
}

impl VoteKind {
    fn table_name(self) -> &'static str {
        match self {
            Self::Delete => "file_delete_votes",
            Self::Keep => "file_keep_votes",
        }
    }

    fn select_voters_sql(self) -> &'static str {
        match self {
            Self::Delete => "SELECT voter_node_id FROM file_delete_votes WHERE hash = ?1",
            Self::Keep => "SELECT voter_node_id FROM file_keep_votes WHERE hash = ?1",
        }
    }

    fn exists_voter_sql(self) -> &'static str {
        match self {
            Self::Delete => {
                "SELECT 1 FROM file_delete_votes WHERE hash = ?1 AND voter_node_id = ?2 LIMIT 1"
            }
            Self::Keep => {
                "SELECT 1 FROM file_keep_votes WHERE hash = ?1 AND voter_node_id = ?2 LIMIT 1"
            }
        }
    }

    fn insert_sql(self) -> &'static str {
        match self {
            Self::Delete => {
                "INSERT OR IGNORE INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)"
            }
            Self::Keep => {
                "INSERT OR IGNORE INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES(?1, ?2, ?3)"
            }
        }
    }

    fn delete_sql(self) -> &'static str {
        match self {
            Self::Delete => "DELETE FROM file_delete_votes WHERE hash = ?1 AND voter_node_id = ?2",
            Self::Keep => "DELETE FROM file_keep_votes WHERE hash = ?1 AND voter_node_id = ?2",
        }
    }

    fn count_sql(self) -> &'static str {
        match self {
            Self::Delete => "SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1",
            Self::Keep => "SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1",
        }
    }

    fn global_count_sql(self) -> &'static str {
        match self {
            Self::Delete => "SELECT COUNT(*) FROM file_delete_votes",
            Self::Keep => "SELECT COUNT(*) FROM file_keep_votes",
        }
    }

    fn evict_per_hash_sql(self) -> &'static str {
        match self {
            Self::Delete => {
                "DELETE FROM file_delete_votes WHERE rowid IN (
                     SELECT rowid FROM file_delete_votes
                     WHERE hash = ?1 AND voter_node_id != ?2
                     ORDER BY voted_at ASC, rowid ASC
                     LIMIT ?3
                 )"
            }
            Self::Keep => {
                "DELETE FROM file_keep_votes WHERE rowid IN (
                     SELECT rowid FROM file_keep_votes
                     WHERE hash = ?1 AND voter_node_id != ?2
                     ORDER BY voted_at ASC, rowid ASC
                     LIMIT ?3
                 )"
            }
        }
    }

    fn evict_global_sql(self) -> &'static str {
        match self {
            Self::Delete => {
                "DELETE FROM file_delete_votes WHERE rowid IN (
                     SELECT rowid FROM file_delete_votes
                     WHERE voter_node_id != ?1
                     ORDER BY voted_at ASC, rowid ASC
                     LIMIT ?2
                 )"
            }
            Self::Keep => {
                "DELETE FROM file_keep_votes WHERE rowid IN (
                     SELECT rowid FROM file_keep_votes
                     WHERE voter_node_id != ?1
                     ORDER BY voted_at ASC, rowid ASC
                     LIMIT ?2
                 )"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoteMutation {
    Cast,
    Remove,
}

#[allow(clippy::too_many_arguments)]
fn insert_vote_bounded_tx(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    canon_voter: &str,
    now: i64,
    kind: VoteKind,
    max_per_hash: i64,
    max_global: i64,
    is_local: bool,
) -> Result<bool> {
    // Prevent orphaned votes for blobs absent from `local_blobs`.
    let blob_exists: bool = tx
        .prepare_cached("SELECT 1 FROM local_blobs WHERE hash = ?1 LIMIT 1")?
        .query_row(params![hash], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if !blob_exists {
        return Ok(false);
    }

    let already_exists: bool = tx
        .prepare_cached(kind.exists_voter_sql())?
        .query_row(params![hash, canon_voter], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if already_exists {
        return Ok(true);
    }

    let hash_count: i64 = tx
        .prepare_cached(kind.count_sql())?
        .query_row(params![hash], |r| r.get(0))?;
    if hash_count >= max_per_hash {
        if !is_local {
            tracing::debug!(
                table = kind.table_name(),
                hash = %hash,
                cap = max_per_hash,
                "Per-hash vote cap reached; dropping remote vote"
            );
            return Ok(false);
        }
        let to_evict = (hash_count - max_per_hash + 1).max(1);
        let evicted = tx
            .prepare_cached(kind.evict_per_hash_sql())?
            .execute(params![hash, canon_voter, to_evict])? as i64;
        if hash_count - evicted >= max_per_hash {
            return Ok(false);
        }
    }

    let global_count: i64 = tx
        .prepare_cached(kind.global_count_sql())?
        .query_row([], |r| r.get(0))?;
    if global_count >= max_global {
        if !is_local {
            tracing::debug!(
                table = kind.table_name(),
                cap = max_global,
                "Global vote cap reached; dropping remote vote"
            );
            return Ok(false);
        }
        let to_evict = (global_count - max_global + 1).max(1);
        let evicted = tx
            .prepare_cached(kind.evict_global_sql())?
            .execute(params![canon_voter, to_evict])? as i64;
        if global_count - evicted >= max_global {
            return Ok(false);
        }
    }

    tx.prepare_cached(kind.insert_sql())?
        .execute(params![hash, canon_voter, now])?;
    Ok(true)
}

fn list_votes(db: &Database, hash: &str, kind: VoteKind) -> Result<Vec<String>> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    let mut stmt = conn.prepare(kind.select_voters_sql())?;
    let rows = stmt.query_map(params![hash], |r| r.get(0))?;
    let mut votes = Vec::new();
    for v in rows {
        votes.push(v?);
    }
    Ok(votes)
}

#[allow(clippy::too_many_arguments)]
fn mutate_vote_with_limits(
    db: &Database,
    hash: &str,
    voter_node_id: &str,
    kind: VoteKind,
    mutation: VoteMutation,
    max_per_hash: i64,
    max_global: i64,
    is_local: bool,
) -> Result<usize> {
    let hash = hash.to_ascii_lowercase();
    let hash = hash.as_str();
    let canon_voter = canonical_governance_voter_id(voter_node_id, None);
    let is_open_swarm = db.is_open_swarm();
    let now = now_unix();
    let count = {
        let mut conn = db.lock();
        let tx = conn.transaction()?;
        match mutation {
            VoteMutation::Cast => {
                let _ = insert_vote_bounded_tx(
                    &tx,
                    hash,
                    &canon_voter,
                    now,
                    kind,
                    max_per_hash,
                    max_global,
                    is_local,
                )?;
            }
            VoteMutation::Remove => {
                tx.prepare_cached(kind.delete_sql())?
                    .execute(params![hash, canon_voter])?;
            }
        }
        let _ = evaluate_deletion_schedule_tx(&tx, hash, now, is_open_swarm);
        let count: i64 = tx
            .prepare_cached(kind.count_sql())?
            .query_row(params![hash], |r| r.get(0))?;
        tx.commit()?;
        count
    };
    Ok(count.max(0) as usize)
}

fn mutate_vote(
    db: &Database,
    hash: &str,
    voter_node_id: &str,
    kind: VoteKind,
    mutation: VoteMutation,
) -> Result<usize> {
    mutate_vote_with_limits(
        db,
        hash,
        voter_node_id,
        kind,
        mutation,
        MAX_VOTES_PER_HASH,
        MAX_VOTES_GLOBAL,
        false,
    )
}

/// Retrieve all voter Node IDs who marked this file for deletion.
pub fn get_delete_votes(db: &Database, hash: &str) -> Result<Vec<String>> {
    list_votes(db, hash, VoteKind::Delete)
}

/// Retrieve all voter Node IDs who voted to KEEP/DEFEND this file against deletion.
pub fn get_keep_votes(db: &Database, hash: &str) -> Result<Vec<String>> {
    list_votes(db, hash, VoteKind::Keep)
}

/// Evaluates community delete and keep votes for a blob.
///
/// **Open-swarm anti-Sybil policy:** On the unauthenticated open swarm (`db.is_open_swarm()`),
/// remote delete votes are downgraded to local warning badges only and NEVER auto-schedule or
/// purge unpinned files (any stale `deletion_scheduled_at` is cleared and `Safe` is returned).
///
/// **Private-swarm quorum enforcement:** On authenticated private swarms, if Delete Quorum >= 3
/// AND Delete / (Delete + Keep) >= 86%:
///   - Schedules deletion grace period (24 hours) if not yet scheduled.
///   - If grace period has elapsed, purges the blob and returns `ExpiredAndDeleted`.
///
/// If votes drop below 86% or quorum (or the blob is pinned):
///   - Clears any scheduled deletion (cancels grace period) and returns `Safe`.
pub fn evaluate_deletion_schedule(db: &Database, hash: &str) -> Result<DeletionScheduleStatus> {
    let is_open_swarm = db.is_open_swarm();
    let now = now_unix();
    let mut conn = db.lock();
    let tx = conn.transaction()?;
    let status = evaluate_deletion_schedule_tx(&tx, hash, now, is_open_swarm)?;
    tx.commit()?;
    Ok(status)
}

/// Canonical governance voter identity key.
/// Currently canonicalizes `voter_node_id`; when Phase 3 institutional authentication is enabled,
/// passing a verified `email_hash` deduplicates multiple NodeIds belonging to the same student
/// across delete votes, keep votes, ratings, and quarantine reports.
pub fn canonical_governance_voter_id(voter_node_id: &str, email_hash: Option<&str>) -> String {
    if let Some(eh) = email_hash.map(str::trim).filter(|s| !s.is_empty()) {
        format!("email:{}", eh.to_ascii_lowercase())
    } else {
        crate::storage::db::to_canonical_node_id(voter_node_id)
    }
}

/// Cast a vote to delete a file. Automatically triggers schedule evaluation.
pub fn cast_delete_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote(db, hash, voter_node_id, VoteKind::Delete, VoteMutation::Cast)
}

/// Local-user variant of `cast_delete_vote` that prioritizes the local user's vote when remote
/// peers have filled `file_delete_votes` to capacity.
pub fn cast_delete_vote_local(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote_with_limits(
        db,
        hash,
        voter_node_id,
        VoteKind::Delete,
        VoteMutation::Cast,
        MAX_VOTES_PER_HASH,
        MAX_VOTES_GLOBAL,
        true,
    )
}

/// Retract a delete vote. Automatically recalculates deletion schedule.
pub fn remove_delete_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote(db, hash, voter_node_id, VoteKind::Delete, VoteMutation::Remove)
}

/// Cast a vote to KEEP / DEFEND a file against deletion. Automatically triggers schedule evaluation.
pub fn cast_keep_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote(db, hash, voter_node_id, VoteKind::Keep, VoteMutation::Cast)
}

/// Local-user variant of `cast_keep_vote` that prioritizes the local user's vote when remote
/// peers have filled `file_keep_votes` to capacity.
pub fn cast_keep_vote_local(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote_with_limits(
        db,
        hash,
        voter_node_id,
        VoteKind::Keep,
        VoteMutation::Cast,
        MAX_VOTES_PER_HASH,
        MAX_VOTES_GLOBAL,
        true,
    )
}

/// Retract a keep vote. Automatically recalculates deletion schedule.
pub fn remove_keep_vote(db: &Database, hash: &str, voter_node_id: &str) -> Result<usize> {
    mutate_vote(db, hash, voter_node_id, VoteKind::Keep, VoteMutation::Remove)
}

fn upsert_peer_seed_bounded_tx(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    peer_node_id: &str,
    now: i64,
    max_per_hash: i64,
    max_global: i64,
) -> Result<()> {
    // SECURITY (F-06): Never insert seed rows for hashes absent from `local_blobs`
    // to prevent unbounded orphan table flooding from rejected catalog entries.
    let blob_exists: bool = tx
        .prepare_cached("SELECT 1 FROM local_blobs WHERE hash = ?1 LIMIT 1")?
        .query_row(params![hash], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if !blob_exists {
        return Ok(());
    }

    let last_seen: Option<i64> = tx
        .prepare_cached("SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2")?
        .query_row(params![hash, peer_node_id], |r| r.get(0))
        .optional()?;

    if let Some(prev) = last_seen {
        if now - prev < 180 {
            // Already updated recently: avoid continuous WAL writes during sync cycles
            return Ok(());
        }
        tx.prepare_cached(
            "UPDATE file_seeds SET last_seen_at = ?3 WHERE hash = ?1 AND peer_node_id = ?2",
        )?
        .execute(params![hash, peer_node_id, now])?;
        return Ok(());
    }

    let stale_cutoff = now.saturating_sub(ACTIVE_FILE_SEED_PRUNE_WINDOW_SECS);
    let mut hash_count: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_seeds WHERE hash = ?1")?
        .query_row(params![hash], |r| r.get(0))?;
    if hash_count >= max_per_hash {
        let _ = tx
            .prepare_cached("DELETE FROM file_seeds WHERE hash = ?1 AND last_seen_at < ?2")?
            .execute(params![hash, stale_cutoff]);
        hash_count = tx
            .prepare_cached("SELECT COUNT(*) FROM file_seeds WHERE hash = ?1")?
            .query_row(params![hash], |r| r.get(0))?;
        if hash_count >= max_per_hash {
            let to_evict = (hash_count - max_per_hash + 1).max(1);
            let _ = tx
                .prepare_cached(
                    "DELETE FROM file_seeds WHERE rowid IN (
                         SELECT rowid FROM file_seeds
                         WHERE hash = ?1
                         ORDER BY last_seen_at ASC, rowid ASC
                         LIMIT ?2
                     )",
                )?
                .execute(params![hash, to_evict]);
        }
    }

    let mut global_count: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_seeds")?
        .query_row([], |r| r.get(0))?;
    if global_count >= max_global {
        let _ = tx
            .prepare_cached("DELETE FROM file_seeds WHERE last_seen_at < ?1")?
            .execute(params![stale_cutoff]);
        global_count = tx
            .prepare_cached("SELECT COUNT(*) FROM file_seeds")?
            .query_row([], |r| r.get(0))?;
        if global_count >= max_global {
            let to_evict = (global_count - max_global + 1).max(1);
            let _ = tx
                .prepare_cached(
                    "DELETE FROM file_seeds WHERE rowid IN (
                         SELECT rowid FROM file_seeds
                         ORDER BY last_seen_at ASC, rowid ASC
                         LIMIT ?1
                     )",
                )?
                .execute(params![to_evict]);
        }
    }

    tx.prepare_cached(
        "INSERT OR REPLACE INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES(?1, ?2, ?3)",
    )?
    .execute(params![hash, peer_node_id, now])?;
    Ok(())
}

/// Record that a peer node holds / is actively seeding a blob (bounded per-hash and globally).
pub fn record_peer_seed(db: &Database, hash: &str, peer_node_id: &str) -> Result<()> {
    record_peer_seed_with_limits(db, hash, peer_node_id, MAX_SEEDS_PER_HASH, MAX_SEEDS_GLOBAL)
}

fn record_peer_seed_with_limits(
    db: &Database,
    hash: &str,
    peer_node_id: &str,
    max_per_hash: i64,
    max_global: i64,
) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let now = now_unix();
    let mut conn = db.lock();
    let tx = conn.transaction()?;
    upsert_peer_seed_bounded_tx(&tx, &hash, peer_node_id, now, max_per_hash, max_global)?;
    tx.commit()?;
    Ok(())
}

/// Prune historical `file_seeds` rows older than [`STALE_FILE_SEED_TTL_SECS`].
pub fn prune_stale_file_seeds(db: &Database, now: i64) -> Result<usize> {
    let cutoff = now.saturating_sub(STALE_FILE_SEED_TTL_SECS);
    let conn = db.lock();
    let deleted = conn.execute(
        "DELETE FROM file_seeds WHERE last_seen_at < ?1",
        params![cutoff],
    )?;
    Ok(deleted)
}

/// Remove a peer seed entry (e.g. if peer evicted or deleted the file).
pub fn remove_peer_seed(db: &Database, hash: &str, peer_node_id: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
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
    let hash = hash.to_ascii_lowercase();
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

/// Bounded per-authenticated-sender uncached catalog insert quota (1-hour sliding window).
/// Prevents a single rogue peer rotating freshly generated Ed25519 `owner_node_id` keypairs from
/// exhausting `MAX_UNCACHED_TOTAL = 5000` and starving legitimate peers (Track 6 follow-up).
/// Total hourly cap (600) reserves 100 slots of live `FileAdded` headroom above the 500-entry
/// bulk sync cap (`MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR` == `SYNC_BATCH_LIMIT`).
const MAX_UNCACHED_PER_SENDER_PER_HOUR: u32 = 600;
const MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR: u32 = 500;
const SENDER_CATALOG_WINDOW_SECS: i64 = 3600;
const MAX_TRACKED_CATALOG_SENDERS: usize = 4096;

fn sender_uncached_quota_map(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn check_and_consume_sender_uncached_quota(
    map: &mut std::collections::HashMap<String, (i64, u32)>,
    canon_sender: &str,
    now: i64,
    is_bulk: bool,
) -> bool {
    if map.len() >= 1024 {
        map.retain(|_, (started, _)| now.saturating_sub(*started) < SENDER_CATALOG_WINDOW_SECS);
    }
    if !map.contains_key(canon_sender) && map.len() >= MAX_TRACKED_CATALOG_SENDERS {
        // Re-prune expired windows before falling back to LRU/under-quota eviction so 4,096
        // single-request ephemeral peers cannot lock out new legitimate peers for an hour.
        map.retain(|_, (started, _)| now.saturating_sub(*started) < SENDER_CATALOG_WINDOW_SECS);
        if map.len() >= MAX_TRACKED_CATALOG_SENDERS {
            // Prefer evicting the oldest under-quota peer (tie-broken by lowest count) so active
            // rate-limited abusers retain their hourly quota ban; fall back to oldest overall.
            let victim = map
                .iter()
                .filter(|(_, (_, count))| *count < MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR)
                .min_by_key(|(_, (started, count))| (*started, *count))
                .or_else(|| map.iter().min_by_key(|(_, (started, count))| (*started, *count)))
                .map(|(k, _)| k.clone());
            if let Some(evict_key) = victim {
                map.remove(&evict_key);
            }
        }
    }
    let entry = map.entry(canon_sender.to_string()).or_insert((now, 0));
    if now.saturating_sub(entry.0) >= SENDER_CATALOG_WINDOW_SECS {
        *entry = (now, 0);
    }
    let cap = if is_bulk {
        MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR
    } else {
        MAX_UNCACHED_PER_SENDER_PER_HOUR
    };
    if entry.1 >= cap {
        return false;
    }
    entry.1 += 1;
    true
}

fn allow_sender_uncached_insert(canon_sender: &str, now: i64, is_bulk: bool) -> bool {
    let Ok(mut guard) = sender_uncached_quota_map().lock() else {
        return false;
    };
    check_and_consume_sender_uncached_quota(&mut guard, canon_sender, now, is_bulk)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameCollisionPolicy {
    Error,
    Skip,
}

struct UpsertBlobParams<'a> {
    hash: &'a str,
    name: Option<&'a str>,
    size_bytes: u64,
    is_pinned: bool,
    owner_node_id: Option<&'a str>,
    locally_present: bool,
    sender_peer_id: Option<&'a str>,
    now: i64,
    collision_policy: NameCollisionPolicy,
    is_bulk_quota: bool,
}

/// In-transaction counter cache for uncached remote catalog caps during batch ingestion.
/// Eliminates repeated `SELECT COUNT(*)` table/index scans across a `SYNC_BATCH_CHUNK_SIZE`
/// transaction while remaining exact under inserts and mid-batch deletions.
#[derive(Default)]
struct UncachedCapCache {
    total_uncached: Option<i64>,
    owner_uncached: std::collections::HashMap<String, i64>,
    sender_uncached: std::collections::HashMap<String, i64>,
}

impl UncachedCapCache {
    fn clear(&mut self) {
        self.total_uncached = None;
        self.owner_uncached.clear();
        self.sender_uncached.clear();
    }
}

/// Execute all blocklist, tombstone, collision, AUDIT-05, AUDIT-29, quota, and upsert SQL
/// checks on an existing SQLite connection or transaction using cached prepared statements.
fn upsert_blob_on_conn(
    conn: &rusqlite::Connection,
    p: UpsertBlobParams<'_>,
    mut cap_cache: Option<&mut UncachedCapCache>,
) -> Result<()> {
    let hash = p.hash;

    // If this file has been locally blocked by the user, ignore all upsert attempts
    let is_blocked: bool = conn
        .prepare_cached("SELECT 1 FROM blocked_blobs WHERE hash = ?1 LIMIT 1")?
        .query_row(params![hash], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if is_blocked {
        tracing::debug!(hash = %hash, "Skipping upsert for locally blocked blob");
        return Ok(());
    }

    // SECURITY (TRACK-6): Never purge signed deletion tombstones during catalog upserts.
    // Intentional local re-uploads clear tombstones explicitly via `remove_deletion_tombstone`.
    let is_tombstoned: bool = conn
        .prepare_cached("SELECT 1 FROM deleted_blobs WHERE hash = ?1 LIMIT 1")?
        .query_row(params![hash], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if is_tombstoned {
        tracing::debug!(hash = %hash, "Skipping upsert for tombstoned (deleted) blob");
        return Ok(());
    }

    // Check if the virtual path is already taken by a different hash (uses idx_local_blobs_name)
    if let Some(target_name) = p.name {
        let existing_hash: Option<String> = conn
            .prepare_cached("SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1")?
            .query_row(params![target_name], |r| r.get(0))
            .optional()?;

        if let Some(existing) = existing_hash {
            if existing != hash {
                match p.collision_policy {
                    NameCollisionPolicy::Error => {
                        anyhow::bail!(
                            "Path already occupied by a different file. Delete the existing file first."
                        );
                    }
                    NameCollisionPolicy::Skip => return Ok(()),
                }
            }
        }
    }

    // Performance optimization: Check if blob already exists with identical attributes.
    // If unchanged, skip writing to disk to avoid continuous WAL churning during peer catalog sync.
    // (name, size_bytes, is_pinned, owner_node_id, written_at)
    type BlobSnapshot = (Option<String>, i64, i64, Option<String>, Option<i64>);
    let existing_info: Option<BlobSnapshot> = conn
        .prepare_cached(
            "SELECT name, size_bytes, is_pinned, owner_node_id, written_at FROM local_blobs WHERE hash = ?1",
        )?
        .query_row(params![hash], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;

    let is_new_record = existing_info.is_none();
    if let Some((existing_name, existing_size, existing_pinned, existing_owner, existing_written)) =
        existing_info
    {
        // SECURITY (AUDIT-05): For remote catalog sync writes, never allow a non-owner peer
        // to rename an existing blob, corrupt its size_bytes, or claim a NULL owner_node_id.
        if !p.locally_present {
            let sender_is_existing_owner = match (p.sender_peer_id, existing_owner.as_deref()) {
                (Some(s), Some(eo)) => crate::storage::db::is_matching_node_id(s, eo),
                _ => false,
            };
            if !sender_is_existing_owner {
                return Ok(());
            }
        }

        let name_matches = match (p.name, existing_name.as_deref()) {
            (None, _) => true,
            (Some(n), Some(en)) => n == en,
            (Some(_), None) => false,
        };
        let owner_matches = match (p.owner_node_id, existing_owner.as_deref()) {
            (None, _) => true,
            (Some(o), Some(eo)) => crate::storage::db::is_matching_node_id(o, eo),
            (Some(_), None) => false,
        };
        let pinned_matches = !p.is_pinned || (existing_pinned != 0);
        let size_matches = existing_size == p.size_bytes as i64;
        // A local write must always clear the "catalog-only" state.
        let presence_matches = !p.locally_present || existing_written.map(|w| w > 0).unwrap_or(false);

        if name_matches && owner_matches && pinned_matches && size_matches && presence_matches {
            // Already completely synchronized and identical. Skip SQLite write.
            return Ok(());
        }
    }

    let (bound_owner, bound_sender): (Option<String>, Option<String>) = if p.locally_present {
        (p.owner_node_id.map(str::to_string), None)
    } else if is_new_record {
        let Some((effective_owner, effective_sender)) =
            resolve_remote_owner_and_sender(p.owner_node_id, p.sender_peer_id)
        else {
            tracing::warn!(
                hash = %hash,
                "Rejected remote catalog insert: missing or invalid effective owner PublicKey"
            );
            return Ok(());
        };

        // SECURITY: Cap global, per-owner, and per-sender uncached catalog inserts to prevent
        // catalog flooding, ownerless NULL bypasses, and forged-owner exhaustion.
        let total_uncached: i64 = match cap_cache.as_deref_mut().and_then(|c| c.total_uncached) {
            Some(v) => v,
            None => {
                let v: i64 = conn
                    .prepare_cached(
                        "SELECT COUNT(*) FROM local_blobs WHERE written_at IS NULL OR written_at = 0",
                    )?
                    .query_row([], |r| r.get(0))
                    .unwrap_or(0);
                if let Some(c) = cap_cache.as_deref_mut() {
                    c.total_uncached = Some(v);
                }
                v
            }
        };
        if total_uncached >= MAX_UNCACHED_TOTAL {
            tracing::warn!(
                total_uncached,
                "Rejected remote catalog insert: global uncached cap reached"
            );
            return Ok(());
        }

        // Per-owner uncached insert cap (AUDIT-29, uses idx_local_blobs_uncached_owner_norm)
        let owner_uncached: i64 = match cap_cache
            .as_deref_mut()
            .and_then(|c| c.owner_uncached.get(&effective_owner).copied())
        {
            Some(v) => v,
            None => {
                let v: i64 = conn
                    .prepare_cached(
                        "SELECT COUNT(*) FROM local_blobs WHERE LOWER(TRIM(owner_node_id)) = ?1 AND (written_at IS NULL OR written_at = 0)",
                    )?
                    .query_row(params![&effective_owner], |r| r.get(0))
                    .unwrap_or(0);
                if let Some(c) = cap_cache.as_deref_mut() {
                    c.owner_uncached.insert(effective_owner.clone(), v);
                }
                v
            }
        };
        if owner_uncached >= MAX_UNCACHED_PER_OWNER {
            tracing::warn!(
                owner = %effective_owner,
                "Rejected remote catalog insert: per-owner uncached cap reached"
            );
            return Ok(());
        }

        // Per-sender uncached insert cap (bounds relayed/forged-owner flooding)
        let sender_uncached: i64 = match cap_cache
            .as_deref_mut()
            .and_then(|c| c.sender_uncached.get(&effective_sender).copied())
        {
            Some(v) => v,
            None => {
                let v: i64 = conn
                    .prepare_cached(
                        "SELECT COUNT(*) FROM catalog_entry_senders s
                         JOIN local_blobs b ON b.hash = s.hash
                         WHERE s.sender_peer_id = ?1 AND (b.written_at IS NULL OR b.written_at = 0)",
                    )?
                    .query_row(params![&effective_sender], |r| r.get(0))
                    .unwrap_or(0);
                if let Some(c) = cap_cache.as_deref_mut() {
                    c.sender_uncached.insert(effective_sender.clone(), v);
                }
                v
            }
        };
        if sender_uncached >= MAX_UNCACHED_PER_SENDER {
            tracing::warn!(
                sender = %effective_sender,
                "Rejected remote catalog insert: per-sender uncached cap reached"
            );
            return Ok(());
        }

        if !allow_sender_uncached_insert(&effective_sender, p.now, p.is_bulk_quota) {
            tracing::warn!(
                sender = %effective_sender,
                "Rejected remote catalog insert: per-sender hourly uncached quota reached"
            );
            return Ok(());
        }

        (Some(effective_owner), Some(effective_sender))
    } else {
        match resolve_remote_owner_and_sender(p.owner_node_id, p.sender_peer_id) {
            Some((effective_owner, effective_sender)) => {
                (Some(effective_owner), Some(effective_sender))
            }
            None => (
                p.owner_node_id.map(str::to_string),
                p.sender_peer_id.map(str::to_string),
            ),
        }
    };

    let written_at = if p.locally_present { p.now } else { 0 };

    conn.prepare_cached(
        "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(hash) DO UPDATE SET
             name             = COALESCE(excluded.name, local_blobs.name),
             size_bytes       = excluded.size_bytes,
             last_accessed_at = excluded.last_accessed_at,
             is_pinned        = MAX(local_blobs.is_pinned, excluded.is_pinned),
             owner_node_id    = COALESCE(local_blobs.owner_node_id, excluded.owner_node_id),
             written_at       = CASE
                                    WHEN excluded.written_at > 0 THEN excluded.written_at
                                    ELSE local_blobs.written_at
                                END",
    )?
    .execute(params![
        hash,
        p.name,
        p.size_bytes as i64,
        p.now,
        p.is_pinned as i64,
        bound_owner.as_deref(),
        written_at,
        p.now,
    ])?;

    if p.locally_present {
        let _ = conn
            .prepare_cached("DELETE FROM catalog_entry_senders WHERE hash = ?1")?
            .execute(params![hash]);
    } else if let Some(sender) = bound_sender.as_deref() {
        let _ = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO catalog_entry_senders(hash, sender_peer_id) VALUES(?1, ?2)",
            )?
            .execute(params![hash, sender]);
    }
    if is_new_record && !p.locally_present {
        if let Some(c) = cap_cache {
            if let Some(total) = c.total_uncached.as_mut() {
                *total += 1;
            }
            if let Some(owner) = bound_owner.as_deref() {
                if let Some(cnt) = c.owner_uncached.get_mut(owner) {
                    *cnt += 1;
                }
            }
            if let Some(sender) = bound_sender.as_deref() {
                if let Some(cnt) = c.sender_uncached.get_mut(sender) {
                    *cnt += 1;
                }
            }
        }
    }
    Ok(())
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
    let hash = hash.to_ascii_lowercase();
    let now = now_unix();
    let conn = db.lock();
    upsert_blob_on_conn(
        &conn,
        UpsertBlobParams {
            hash: hash.as_str(),
            name,
            size_bytes,
            is_pinned,
            owner_node_id,
            locally_present,
            sender_peer_id,
            now,
            collision_policy: NameCollisionPolicy::Error,
            is_bulk_quota: false,
        },
        None,
    )
}

/// Maximum number of sync records committed per SQLite transaction so UI reads/writes
/// can interleave without waiting behind a single long write transaction.
pub const SYNC_BATCH_CHUNK_SIZE: usize = 100;

fn delete_blob_tx(tx: &rusqlite::Transaction<'_>, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let _ = tx
        .prepare_cached("DELETE FROM file_delete_votes WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM file_keep_votes WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM file_seeds WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM quarantine_reports WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM file_ratings WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM seeding_receipts WHERE hash = ?1")?
        .execute(params![hash]);
    let _ = tx
        .prepare_cached("DELETE FROM catalog_entry_senders WHERE hash = ?1")?
        .execute(params![hash]);
    tx.prepare_cached("DELETE FROM local_blobs WHERE hash = ?1")?
        .execute(params![hash])?;
    Ok(())
}

fn evaluate_deletion_schedule_tx(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    now: i64,
    is_open_swarm: bool,
) -> Result<DeletionScheduleStatus> {
    let hash = hash.to_ascii_lowercase();
    let hash = hash.as_str();
    let (scheduled_at, is_pinned): (Option<i64>, bool) = tx
        .prepare_cached("SELECT deletion_scheduled_at, is_pinned FROM local_blobs WHERE hash = ?1")?
        .query_row(params![hash], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1).unwrap_or(0) == 1))
        })
        .unwrap_or((None, false));

    // Anti-Sybil & Anti-Censorship Policy:
    // 1. Pinned / locally protected files must NEVER be purged by external peer votes.
    // 2. On the unauthenticated open swarm, remote delete votes are downgraded to local
    //    warning badges only and never auto-schedule or auto-purge unpinned files.
    if is_pinned || is_open_swarm {
        if scheduled_at.is_some() {
            let _ = tx
                .prepare_cached("UPDATE local_blobs SET deletion_scheduled_at = NULL WHERE hash = ?1")?
                .execute(params![hash]);
        }
        return Ok(DeletionScheduleStatus::Safe);
    }

    let d_votes: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1")?
        .query_row(params![hash], |r| r.get(0))?;
    let k_votes: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1")?
        .query_row(params![hash], |r| r.get(0))?;
    let d_votes = d_votes.max(0) as usize;
    let k_votes = k_votes.max(0) as usize;
    let total_votes = d_votes + k_votes;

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

    let expected_network_gen = db.network_generation();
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
            hash: r.hash.to_ascii_lowercase(),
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

    for chunk in prepared.chunks(SYNC_BATCH_CHUNK_SIZE) {
        let now = now_unix();
        let is_open_swarm = db.is_open_swarm();
        let mut conn = db.lock();
        if db.network_generation() != expected_network_gen {
            tracing::warn!("Aborting catalog batch ingestion: active network switched mid-sync");
            break;
        }
        let tx = conn.transaction()?;
        let mut cap_cache = UncachedCapCache::default();

        for rec in chunk {
            let hash = rec.hash.as_str();
            let name = rec.clean_name.as_deref();
            let owner_node_id = rec.owner_node_id.as_deref();

            // 1. Remote catalog upsert (mirrors upsert_remote_catalog_blob).
            // Path collisions skip the upsert for this record.
            upsert_blob_on_conn(
                &tx,
                UpsertBlobParams {
                    hash,
                    name,
                    size_bytes: rec.capped_size,
                    is_pinned: false,
                    owner_node_id,
                    locally_present: false,
                    sender_peer_id,
                    now,
                    collision_policy: NameCollisionPolicy::Skip,
                    is_bulk_quota: true,
                },
                Some(&mut cap_cache),
            )?;

            // SECURITY (F-06): Skip vote and peer-seed writes whenever the blob was
            // rejected (blocked, tombstoned, path collision, invalid owner, or uncached cap)
            // and is absent from `local_blobs`, preventing orphan table flooding.
            let blob_exists: bool = tx
                .prepare_cached("SELECT 1 FROM local_blobs WHERE hash = ?1 LIMIT 1")?
                .query_row(params![hash], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if !blob_exists {
                continue;
            }

            // 2. Canonical vote attribution + deletion schedule evaluation + bounded peer seed update
            if let (Some(peer_id), Some(canon_voter)) = (sender_peer_id, canon_sender.as_deref()) {
                if rec.has_delete_vote {
                    let _ = insert_vote_bounded_tx(
                        &tx,
                        hash,
                        canon_voter,
                        now,
                        VoteKind::Delete,
                        MAX_VOTES_PER_HASH,
                        MAX_VOTES_GLOBAL,
                        false,
                    )?;
                    if matches!(
                        evaluate_deletion_schedule_tx(&tx, hash, now, is_open_swarm),
                        Ok(DeletionScheduleStatus::ExpiredAndDeleted)
                    ) {
                        cap_cache.clear();
                    }
                }

                if rec.has_keep_vote {
                    let _ = insert_vote_bounded_tx(
                        &tx,
                        hash,
                        canon_voter,
                        now,
                        VoteKind::Keep,
                        MAX_VOTES_PER_HASH,
                        MAX_VOTES_GLOBAL,
                        false,
                    )?;
                    if matches!(
                        evaluate_deletion_schedule_tx(&tx, hash, now, is_open_swarm),
                        Ok(DeletionScheduleStatus::ExpiredAndDeleted)
                    ) {
                        cap_cache.clear();
                    }
                }

                if rec.is_cached {
                    upsert_peer_seed_bounded_tx(
                        &tx,
                        hash,
                        peer_id,
                        now,
                        MAX_SEEDS_PER_HASH,
                        MAX_SEEDS_GLOBAL,
                    )?;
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
    let expected_network_gen = db.network_generation();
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
        if db.network_generation() != expected_network_gen {
            tracing::warn!("Aborting tombstone batch ingestion: active network switched mid-sync");
            break;
        }
        let tx = conn.transaction()?;

        for t in chunk {
            let canon_owner = crate::storage::db::to_canonical_node_id(&t.owner_node_id);

            // Reject overwriting an existing tombstone owned by a different peer (TRACK-6)
            let existing_tombstone_owner: Option<String> = tx
                .prepare_cached("SELECT owner_node_id FROM deleted_blobs WHERE hash = ?1 LIMIT 1")?
                .query_row(params![t.hash], |r| r.get(0))
                .optional()?;
            if let Some(ref existing_owner) = existing_tombstone_owner {
                if !crate::storage::db::is_matching_node_id(existing_owner, &canon_owner) {
                    tracing::warn!(
                        hash = %t.hash,
                        existing_owner = %existing_owner,
                        signer = %canon_owner,
                        "Rejected remote deletion tombstone: cannot overwrite existing tombstone owned by another peer"
                    );
                    continue;
                }
            }

            // Global and per-peer tombstone caps on new remote hashes (AUDIT-28, TRACK-6)
            if existing_tombstone_owner.is_none() {
                let remote_tombstone_count: i64 = tx
                    .prepare_cached(
                        "SELECT COUNT(*) FROM deleted_blobs WHERE is_local_origin = 0",
                    )?
                    .query_row([], |r| r.get(0))
                    .unwrap_or(0);
                if remote_tombstone_count >= MAX_REMOTE_TOMBSTONES_TOTAL {
                    tracing::warn!(
                        remote_tombstone_count,
                        "Rejected remote deletion tombstone: global remote tombstone cap reached"
                    );
                    continue;
                }
                let owner_tombstone_count: i64 = tx
                    .prepare_cached(
                        "SELECT COUNT(*) FROM deleted_blobs WHERE owner_node_id = ?1",
                    )?
                    .query_row(params![canon_owner], |r| r.get(0))
                    .unwrap_or(0);
                if owner_tombstone_count >= MAX_REMOTE_TOMBSTONES_PER_OWNER {
                    tracing::warn!(
                        owner = %canon_owner,
                        "Rejected remote deletion tombstone: per-peer tombstone cap reached"
                    );
                    continue;
                }
            }

            // Check local blob existence, pinned immunity, and owner authorization (AUDIT-01).
            // Rejecting remote tombstones for unknown hashes prevents preemptive non-owner censorship,
            // while still permitting same-owner refreshes of an already-recorded tombstone.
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
                        signer = %canon_owner,
                        "Rejected remote deletion tombstone: blob is locally pinned"
                    );
                    continue;
                }
                match existing_owner {
                    Some(ref known_owner) => {
                        if !crate::storage::db::is_matching_node_id(known_owner, &canon_owner) {
                            tracing::warn!(
                                hash = %t.hash,
                                known_owner = %known_owner,
                                signer = %canon_owner,
                                "Rejected deletion tombstone: signer is not the registered owner of this file"
                            );
                            continue;
                        }
                    }
                    None => {
                        tracing::warn!(
                            hash = %t.hash,
                            signer = %canon_owner,
                            "Rejected remote deletion tombstone: blob has no registered owner"
                        );
                        continue;
                    }
                }
            } else if existing_tombstone_owner.is_none() {
                tracing::debug!(
                    hash = %t.hash,
                    signer = %canon_owner,
                    "Rejected remote deletion tombstone: blob is not known in local catalog"
                );
                continue;
            }

            // Persist verified tombstone (keep deleted_at and signature atomic;
            // never overwrite another owner's tombstone, downgrade a newer signature,
            // or clear local-origin protection)
            tx.prepare_cached(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature, is_local_origin)
                 VALUES(?1, ?2, ?3, ?4, 0)
                 ON CONFLICT(hash) DO UPDATE SET
                     deleted_at = excluded.deleted_at,
                     signature  = excluded.signature
                 WHERE deleted_blobs.owner_node_id = excluded.owner_node_id
                   AND excluded.deleted_at > deleted_blobs.deleted_at",
            )?
            .execute(params![
                t.hash,
                canon_owner,
                t.deleted_at,
                t.signature.to_ascii_lowercase(),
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

    // Physically delete cached files from disk after releasing db.lock(), preserving blobs
    // still referenced by any other workspace in the shared FsStore (HIGH-1).
    if !disk_purge_hashes.is_empty() {
        let blob_dir = db.resolve_blob_dir();
        for hash in &disk_purge_hashes {
            if !db.is_hash_referenced_in_other_workspaces(hash) {
                crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, hash);
            }
        }
    }

    Ok(accepted_hashes)
}

/// Mark a catalog blob as locally present after it has been written to the store.
pub fn mark_blob_local(db: &Database, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET written_at = ?1 WHERE hash = ?2",
        params![now_unix(), hash],
    )?;
    Ok(())
}

/// Mark a catalog blob as remote / not locally present on disk or in the blob store.
pub fn mark_blob_remote(db: &Database, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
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
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    let now = now_unix();
    conn.execute(
        "UPDATE local_blobs SET last_accessed_at = ?1 WHERE hash = ?2 AND (?1 - last_accessed_at > 60)",
        params![now, hash],
    )?;
    Ok(())
}

/// Rename or move a blob to a new workspace path.
/// Enforces path collision protection so remote `FileMoved` and local moves cannot squat an occupied path.
pub fn rename_blob(db: &Database, hash: &str, new_name: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    let existing_hash: Option<String> = conn
        .query_row(
            "SELECT hash FROM local_blobs WHERE name = ?1 AND hash != ?2 LIMIT 1",
            params![new_name, hash],
            |r| r.get(0),
        )
        .optional()?;
    if existing_hash.is_some() {
        anyhow::bail!("Path already occupied by a different file.");
    }
    conn.execute(
        "UPDATE local_blobs SET name = ?1 WHERE hash = ?2",
        params![new_name, hash],
    )?;
    Ok(())
}

/// Set or clear the pinned flag on a blob.
pub fn set_pinned(db: &Database, hash: &str, pinned: bool) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    conn.execute(
        "UPDATE local_blobs SET is_pinned = ?1 WHERE hash = ?2",
        params![pinned as i64, hash],
    )?;
    Ok(())
}

/// Delete a blob record and all its associated delete votes, keep votes, seed records,
/// quarantine reports, file ratings, seeding receipts, and sender provenance rows.
pub fn delete_blob(db: &Database, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    let _ = conn.execute("DELETE FROM file_delete_votes WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM file_keep_votes WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM file_seeds WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM quarantine_reports WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM file_ratings WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM seeding_receipts WHERE hash = ?1", params![hash]);
    let _ = conn.execute("DELETE FROM catalog_entry_senders WHERE hash = ?1", params![hash]);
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

const BLOB_RECORD_SELECT_COLUMNS: &str =
    "hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, deletion_scheduled_at, \
     written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at, last_any_seed_seen_at";

/// Map a raw `local_blobs` SQLite row into a partially hydrated `BlobRecord`.
fn row_to_blob_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<BlobRecord> {
    Ok(BlobRecord {
        hash: row.get::<_, String>(0)?,
        name: row.get::<_, Option<String>>(1)?,
        size_bytes: row.get::<_, i64>(2)? as u64,
        last_accessed_at: row.get::<_, i64>(3)?,
        is_pinned: row.get::<_, i64>(4)? != 0,
        owner_node_id: row.get::<_, Option<String>>(5)?,
        delete_votes: Vec::new(),
        keep_votes: Vec::new(),
        deletion_scheduled_at: row.get::<_, Option<i64>>(6)?,
        seed_count: 0,
        is_cached: false,
        written_at: row.get::<_, Option<i64>>(7)?,
        is_quarantined: row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        quarantine_expires_at: row.get::<_, Option<i64>>(9)?,
        quarantine_report_count: 0,
        upvotes: 0,
        downvotes: 0,
        net_rating: 0,
        user_rating: None,
        is_starred: false,
        catalog_first_seen_at: row.get::<_, Option<i64>>(10)?,
        last_any_seed_seen_at: row.get::<_, Option<i64>>(11)?,
    })
}

/// Populate derived metadata fields on a single `BlobRecord`.
/// Callers must drop any held `db.lock()` guard before invoking this helper,
/// as the underlying queries acquire `db.lock()` internally.
fn hydrate_blob_record(db: &Database, record: &mut BlobRecord) {
    record.delete_votes = get_delete_votes(db, &record.hash).unwrap_or_default();
    record.keep_votes = get_keep_votes(db, &record.hash).unwrap_or_default();
    record.seed_count = get_seed_count(db, &record.hash, None, false).unwrap_or(1);
    let (up, down, net) = get_file_ratings(db, &record.hash).unwrap_or((0, 0, 0));
    record.upvotes = up;
    record.downvotes = down;
    record.net_rating = net;
    record.is_starred = is_starred(db, &record.hash).unwrap_or(false);
    record.quarantine_report_count = get_quarantine_report_count(db, &record.hash).unwrap_or(0);
}

/// Hydrate votes, active seeds, ratings, star flags, and recent quarantine reports
/// for `records` in constant-count (`O(1)`) batch queries on an already-locked connection.
fn hydrate_blob_records(
    conn: &rusqlite::Connection,
    records: &mut [BlobRecord],
    local_node_id: Option<&str>,
    now: i64,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }

    let mut index_by_hash: HashMap<String, usize> = HashMap::with_capacity(records.len());
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.seed_count = 0;
        index_by_hash.insert(rec.hash.clone(), idx);
    }

    // 1. Batch-load delete votes
    {
        let mut stmt = conn.prepare("SELECT hash, voter_node_id FROM file_delete_votes")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                records[idx].delete_votes.push(row.get::<_, String>(1)?);
            }
        }
    }

    // 2. Batch-load keep votes
    {
        let mut stmt = conn.prepare("SELECT hash, voter_node_id FROM file_keep_votes")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                records[idx].keep_votes.push(row.get::<_, String>(1)?);
            }
        }
    }

    // 3. Batch-load active seeds (last 30 minutes), optionally excluding local_node_id
    {
        let seed_threshold = now - 1800;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT hash, peer_node_id FROM file_seeds WHERE last_seen_at >= ?1",
        )?;
        let mut rows = stmt.query(params![seed_threshold])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                let peer_node_id = row.get_ref(1)?.as_str()?;
                if let Some(my_id) = local_node_id {
                    if crate::storage::db::is_matching_node_id(peer_node_id, my_id) {
                        continue;
                    }
                }
                records[idx].seed_count += 1;
            }
        }
    }

    // 4. Batch-load ratings aggregates (upvotes, downvotes, net_rating)
    {
        let mut stmt = conn.prepare(
            "SELECT hash,
                    COALESCE(SUM(CASE WHEN rating = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN rating = -1 THEN 1 ELSE 0 END), 0)
             FROM file_ratings
             GROUP BY hash",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                let upvotes: i64 = row.get(1)?;
                let downvotes: i64 = row.get(2)?;
                records[idx].upvotes = upvotes as usize;
                records[idx].downvotes = downvotes as usize;
                records[idx].net_rating = upvotes - downvotes;
            }
        }
    }

    // 4b. Batch-load current node's own rating per file
    if let Some(my_id) = local_node_id {
        let mut stmt = conn.prepare("SELECT hash, voter_node_id, rating FROM file_ratings")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                let voter_node_id = row.get_ref(1)?.as_str()?;
                if crate::storage::db::is_matching_node_id(voter_node_id, my_id) {
                    let rating: i8 = row.get(2)?;
                    if [-1, 0, 1].contains(&rating) {
                        records[idx].user_rating = Some(rating);
                    }
                }
            }
        }
    }

    // 5. Batch-load star flags
    {
        let mut stmt = conn.prepare("SELECT hash FROM file_stars")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                records[idx].is_starred = true;
            }
        }
    }

    // 6. Batch-load 1-hour quarantine report counts
    {
        let mut stmt = conn.prepare(
            "SELECT hash, COUNT(DISTINCT reporter_node_id)
             FROM quarantine_reports
             WHERE reported_at > (?1 - 3600)
             GROUP BY hash",
        )?;
        let mut rows = stmt.query(params![now])?;
        while let Some(row) = rows.next()? {
            let hash = row.get_ref(0)?.as_str()?;
            if let Some(&idx) = index_by_hash.get(hash) {
                let count: i64 = row.get(1)?;
                records[idx].quarantine_report_count = count as u32;
            }
        }
    }

    Ok(())
}

/// Return unpinned blobs ordered oldest-first (for eviction).
pub fn oldest_unpinned(db: &Database, limit: usize) -> Result<Vec<BlobRecord>> {
    oldest_unpinned_for_node(db, limit, None)
}

/// Return unpinned blobs ordered oldest-first, hydrating `seed_count` with optional
/// `local_node_id` exclusion in a single database lock acquisition.
pub fn oldest_unpinned_for_node(
    db: &Database,
    limit: usize,
    local_node_id: Option<&str>,
) -> Result<Vec<BlobRecord>> {
    let now = now_unix();
    let conn = db.lock();
    let mut records = {
        let sql = format!(
            "SELECT {BLOB_RECORD_SELECT_COLUMNS}
             FROM local_blobs
             WHERE is_pinned = 0 AND written_at IS NOT NULL AND written_at > 0
             ORDER BY last_accessed_at ASC
             LIMIT ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], row_to_blob_record)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    hydrate_blob_records(&conn, &mut records, local_node_id, now)?;
    Ok(records)
}

/// Lightweight single-query authorization check for serving a blob over `iroh_blobs`.
/// Returns `Ok(true)` only when the hash is present in the active network's `local_blobs`,
/// is NOT actively quarantined, is NOT locally blocked in `blocked_blobs`, and is NOT
/// tombstoned in `deleted_blobs`.
pub fn is_blob_authorized_for_serving(db: &Database, hash: &str) -> Result<bool> {
    let hash = hash.to_ascii_lowercase();
    let now = now_unix();
    let conn = db.lock();
    let authorized: bool = conn
        .prepare_cached(
            "SELECT 1
             FROM local_blobs b
             WHERE b.hash = ?1
               AND NOT (b.is_quarantined = 1 AND (b.quarantine_expires_at IS NULL OR b.quarantine_expires_at > ?2))
               AND NOT EXISTS (SELECT 1 FROM blocked_blobs bl WHERE bl.hash = b.hash)
               AND NOT EXISTS (SELECT 1 FROM deleted_blobs db WHERE db.hash = b.hash)
             LIMIT 1",
        )?
        .query_row(params![hash, now], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    Ok(authorized)
}

/// Batched authorization check for serving one or more blobs over `iroh_blobs` in a single
/// SQLite mutex acquisition.
///
/// Returns the subset of normalized lowercase hashes from `hashes` that are present in
/// `local_blobs`, NOT actively quarantined, NOT locally blocked in `blocked_blobs`, and
/// NOT tombstoned in `deleted_blobs`.
pub fn filter_authorized_blobs_for_serving(
    db: &Database,
    hashes: &[String],
) -> Result<HashSet<String>> {
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }

    let now = now_unix();
    let conn = db.lock();
    let mut authorized = HashSet::with_capacity(hashes.len().min(256));

    if hashes.len() == 1 {
        let normalized = hashes[0].to_ascii_lowercase();
        let allowed: bool = conn
            .prepare_cached(
                "SELECT 1
                 FROM local_blobs b
                 WHERE b.hash = ?1
                   AND NOT (b.is_quarantined = 1 AND (b.quarantine_expires_at IS NULL OR b.quarantine_expires_at > ?2))
                   AND NOT EXISTS (SELECT 1 FROM blocked_blobs bl WHERE bl.hash = b.hash)
                   AND NOT EXISTS (SELECT 1 FROM deleted_blobs db WHERE db.hash = b.hash)
                 LIMIT 1",
            )?
            .query_row(params![&normalized, now], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if allowed {
            authorized.insert(normalized);
        }
        return Ok(authorized);
    }

    // Chunk at 256 so placeholder counts always stay well below SQLite's bind parameter limit.
    const CHUNK_SIZE: usize = 256;
    for chunk in hashes.chunks(CHUNK_SIZE) {
        let mut placeholders = String::with_capacity(chunk.len() * 4);
        let mut sql_params: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        sql_params.push(rusqlite::types::Value::Integer(now));
        for (idx, h) in chunk.iter().enumerate() {
            if idx > 0 {
                placeholders.push_str(", ");
            }
            placeholders.push('?');
            placeholders.push_str(&(idx + 2).to_string());
            sql_params.push(rusqlite::types::Value::Text(h.to_ascii_lowercase()));
        }
        let sql = format!(
            "SELECT b.hash
             FROM local_blobs b
             WHERE b.hash IN ({placeholders})
               AND NOT (b.is_quarantined = 1 AND (b.quarantine_expires_at IS NULL OR b.quarantine_expires_at > ?1))
               AND NOT EXISTS (SELECT 1 FROM blocked_blobs bl WHERE bl.hash = b.hash)
               AND NOT EXISTS (SELECT 1 FROM deleted_blobs db WHERE db.hash = b.hash)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(sql_params.iter()), |row| {
            row.get::<_, String>(0)
        })?;
        for row in rows {
            authorized.insert(row?.to_ascii_lowercase());
        }
    }

    Ok(authorized)
}

/// Look up a single blob by hash.
pub fn get_blob(db: &Database, hash: &str) -> Result<Option<BlobRecord>> {
    let hash = hash.to_ascii_lowercase();
    let record = {
        let conn = db.lock();
        let sql = format!(
            "SELECT {BLOB_RECORD_SELECT_COLUMNS}
             FROM local_blobs WHERE hash = ?1"
        );
        conn.query_row(&sql, params![hash], row_to_blob_record)
            .optional()?
    };

    let Some(mut record) = record else {
        return Ok(None);
    };

    hydrate_blob_record(db, &mut record);
    Ok(Some(record))
}

/// Return all blobs in the database ordered by last_accessed_at descending (excluding quarantined files by default).
pub fn list_all_blobs(db: &Database) -> Result<Vec<BlobRecord>> {
    list_all_blobs_filtered_for_node(db, false, None)
}

/// Return all non-quarantined blobs ordered by last_accessed_at descending,
/// hydrating `seed_count` with optional `local_node_id` exclusion in a single lock acquisition.
pub fn list_all_blobs_for_node(
    db: &Database,
    local_node_id: Option<&str>,
) -> Result<Vec<BlobRecord>> {
    list_all_blobs_filtered_for_node(db, false, local_node_id)
}

/// Return blobs in the database, with option to include quarantined items.
pub fn list_all_blobs_filtered(db: &Database, include_quarantined: bool) -> Result<Vec<BlobRecord>> {
    list_all_blobs_filtered_for_node(db, include_quarantined, None)
}

/// Auto-expire any quarantines that have exceeded their duration (7 days).
fn expire_stale_quarantines(conn: &rusqlite::Connection, now: i64) {
    let _ = conn.execute(
        "UPDATE local_blobs
         SET is_quarantined = 0, quarantine_expires_at = NULL
         WHERE is_quarantined = 1 AND quarantine_expires_at IS NOT NULL AND quarantine_expires_at <= ?1",
        params![now],
    );
}

/// Return blobs in the database, with option to include quarantined items and exclude
/// `local_node_id` from active remote seed counts, all inside a single database lock acquisition.
pub fn list_all_blobs_filtered_for_node(
    db: &Database,
    include_quarantined: bool,
    local_node_id: Option<&str>,
) -> Result<Vec<BlobRecord>> {
    let now = now_unix();
    let conn = db.lock();

    expire_stale_quarantines(&conn, now);

    let mut records = {
        let quarantine_filter = if include_quarantined {
            ""
        } else {
            "(is_quarantined = 0 OR is_quarantined IS NULL) AND "
        };
        let sql = format!(
            "SELECT {BLOB_RECORD_SELECT_COLUMNS}
             FROM local_blobs
             WHERE {quarantine_filter}hash NOT IN (SELECT hash FROM deleted_blobs)
               AND hash NOT IN (SELECT hash FROM blocked_blobs)
             ORDER BY last_accessed_at DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_blob_record)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    hydrate_blob_records(&conn, &mut records, local_node_id, now)?;
    Ok(records)
}

/// Lean SQL-limited catalog query for P2P peer synchronization.
/// Loads at most `limit` non-quarantined, non-deleted, non-blocked blobs and only the fields
/// consumed by sync receivers (`hash`, `name`, `size_bytes`, `owner_node_id`, and whether
/// `our_node_id` cast a delete or keep vote) in a constant number of SQLite queries.
pub fn list_sync_catalog_entries(
    db: &Database,
    our_node_id: &str,
    limit: usize,
) -> Result<Vec<CompactCatalogEntry>> {
    let now = now_unix();
    let canon_node_id = crate::storage::db::to_canonical_node_id(our_node_id);
    let conn = db.lock();

    expire_stale_quarantines(&conn, now);

    let mut stmt = conn.prepare(
        "SELECT b.hash, b.name, b.size_bytes, b.owner_node_id,
                EXISTS(
                    SELECT 1 FROM file_delete_votes dv
                    WHERE dv.hash = b.hash AND dv.voter_node_id = ?1
                ) AS voted_delete,
                EXISTS(
                    SELECT 1 FROM file_keep_votes kv
                    WHERE kv.hash = b.hash AND kv.voter_node_id = ?1
                ) AS voted_keep
         FROM local_blobs b
         WHERE (b.is_quarantined = 0 OR b.is_quarantined IS NULL)
           AND NOT EXISTS (SELECT 1 FROM deleted_blobs db WHERE db.hash = b.hash)
           AND NOT EXISTS (SELECT 1 FROM blocked_blobs bb WHERE bb.hash = b.hash)
         ORDER BY b.last_accessed_at DESC, b.hash ASC
         LIMIT ?2",
    )?;

    let rows = stmt.query_map(params![canon_node_id, limit as i64], |row| {
        Ok(CompactCatalogEntry {
            hash: row.get(0)?,
            name: row.get(1)?,
            size_bytes: row.get::<_, i64>(2)?.max(0) as u64,
            owner_node_id: row.get(3)?,
            is_cached: false,
            voted_delete: row.get::<_, i64>(4)? != 0,
            voted_keep: row.get::<_, i64>(5)? != 0,
        })
    })?;

    let mut entries = Vec::new();
    for r in rows {
        entries.push(r?);
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Step 38: Study Ratings, Bookmarks, and Emergency Quarantine
// ---------------------------------------------------------------------------

/// Cast an upvote (+1), downvote (-1), or neutral (0) rating on a file.
/// Enforces per-hash and global row caps on new rows; updates to existing voter rows
/// and `rating == 0` withdrawals remain allowed at capacity.
pub fn rate_file(db: &Database, hash: &str, voter_node_id: &str, rating: i8) -> Result<()> {
    rate_file_with_limits(
        db,
        hash,
        voter_node_id,
        rating,
        MAX_FILE_RATINGS_PER_HASH,
        MAX_FILE_RATINGS_GLOBAL,
        false,
    )
}

/// Local-user variant of `rate_file` that evicts the oldest non-local row if remote
/// entries have filled `file_ratings` to capacity, preserving local user ratings.
pub fn rate_file_local(db: &Database, hash: &str, voter_node_id: &str, rating: i8) -> Result<()> {
    rate_file_with_limits(
        db,
        hash,
        voter_node_id,
        rating,
        MAX_FILE_RATINGS_PER_HASH,
        MAX_FILE_RATINGS_GLOBAL,
        true,
    )
}

fn rate_file_with_limits(
    db: &Database,
    hash: &str,
    voter_node_id: &str,
    rating: i8,
    max_per_hash: i64,
    max_global: i64,
    is_local: bool,
) -> Result<()> {
    if ![-1, 0, 1].contains(&rating) {
        anyhow::bail!("Rating must be -1, 0, or 1");
    }
    let hash = hash.to_ascii_lowercase();
    let canon_voter = canonical_governance_voter_id(voter_node_id, None);
    let now = now_unix();
    let conn = db.lock();
    let tx = conn.unchecked_transaction()?;

    if rating == 0 {
        tx.execute(
            "DELETE FROM file_ratings WHERE hash = ?1 AND voter_node_id = ?2",
            params![hash, canon_voter],
        )?;
    } else {
        let already_exists: bool = tx
            .query_row(
                "SELECT 1 FROM file_ratings WHERE hash = ?1 AND voter_node_id = ?2",
                params![hash, canon_voter],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);

        if already_exists {
            tx.execute(
                "UPDATE file_ratings SET rating = ?3, voted_at = ?4
                 WHERE hash = ?1 AND voter_node_id = ?2",
                params![hash, canon_voter, rating, now],
            )?;
        } else {
            let hash_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )?;
            let global_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM file_ratings",
                [],
                |r| r.get(0),
            )?;

            if hash_count >= max_per_hash {
                if !is_local {
                    anyhow::bail!(
                        "Per-file rating cap ({max_per_hash}) reached for hash {hash}"
                    );
                }
                let to_evict = (hash_count - max_per_hash + 1).max(1);
                let evicted = tx.execute(
                    "DELETE FROM file_ratings WHERE rowid IN (
                         SELECT rowid FROM file_ratings
                         WHERE hash = ?1 AND voter_node_id != ?2
                         ORDER BY voted_at ASC, rowid ASC
                         LIMIT ?3
                     )",
                    params![hash, canon_voter, to_evict],
                )? as i64;
                if hash_count - evicted >= max_per_hash {
                    anyhow::bail!(
                        "Per-file rating cap ({max_per_hash}) reached for hash {hash}"
                    );
                }
            }

            let current_global: i64 = if hash_count >= max_per_hash {
                tx.query_row("SELECT COUNT(*) FROM file_ratings", [], |r| r.get(0))?
            } else {
                global_count
            };

            if current_global >= max_global {
                if !is_local {
                    anyhow::bail!("Global file ratings cap ({max_global}) reached");
                }
                let to_evict = (current_global - max_global + 1).max(1);
                let evicted = tx.execute(
                    "DELETE FROM file_ratings WHERE rowid IN (
                         SELECT rowid FROM file_ratings
                         WHERE voter_node_id != ?1
                         ORDER BY voted_at ASC, rowid ASC
                         LIMIT ?2
                     )",
                    params![canon_voter, to_evict],
                )? as i64;
                if current_global - evicted >= max_global {
                    anyhow::bail!("Global file ratings cap ({max_global}) reached");
                }
            }

            tx.execute(
                "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at)
                 VALUES(?1, ?2, ?3, ?4)",
                params![hash, canon_voter, rating, now],
            )?;
        }
    }

    // Only evaluate quarantine clearance on an upvote (+1), counting strictly post-quarantine
    // upvotes with a minimum quorum against all triggering reports for the full 7-day duration.
    if rating == 1 {
        let quar_info: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT COALESCE(is_quarantined, 0), quarantine_expires_at FROM local_blobs WHERE hash = ?1",
                params![hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        if let Some((is_quar, Some(expires_at))) = quar_info {
            if is_quar != 0 && expires_at > now {
                let quarantined_at = expires_at.saturating_sub(QUARANTINE_DURATION_SECS);
                let report_window_start =
                    quarantined_at.saturating_sub(QUARANTINE_REPORT_WINDOW_SECS);

                let clear_votes: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1 AND rating = 1 AND voted_at >= ?2",
                        params![hash, quarantined_at],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);

                let report_votes: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1 AND reported_at >= ?2",
                        params![hash, report_window_start],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);

                let total = clear_votes + report_votes;
                if clear_votes >= QUARANTINE_CLEAR_MIN_VOTES
                    && total > 0
                    && (clear_votes as f64 / total as f64) >= 0.80
                {
                    let _ = tx.execute(
                        "UPDATE local_blobs SET is_quarantined = 0, quarantine_expires_at = NULL WHERE hash = ?1",
                        params![hash],
                    );
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Retrieve ratings count (upvotes, downvotes, net score).
pub fn get_file_ratings(db: &Database, hash: &str) -> Result<(usize, usize, i64)> {
    let hash = hash.to_ascii_lowercase();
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

fn is_starred_on_conn(conn: &rusqlite::Connection, hash: &str) -> Result<bool> {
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

/// Toggle bookmark / star state for a file (stored locally, not synced to peers).
pub fn toggle_star(db: &Database, hash: &str) -> Result<bool> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    let exists = is_starred_on_conn(&conn, &hash)?;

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
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    is_starred_on_conn(&conn, &hash)
}

/// Report a file as dangerous. Triggers emergency quarantine if quorum of reports arrives in 1 hour.
/// Prunes expired reports and enforces per-hash and global row caps on new reports while
/// allowing existing reporters to refresh their report at capacity.
pub fn report_dangerous(
    db: &Database,
    hash: &str,
    reporter_node_id: &str,
    reason: Option<&str>,
) -> Result<QuarantineStatus> {
    report_dangerous_with_limits(
        db,
        hash,
        reporter_node_id,
        reason,
        MAX_QUARANTINE_REPORTS_PER_HASH,
        MAX_QUARANTINE_REPORTS_GLOBAL,
        false,
    )
}

/// Local-user variant of `report_dangerous` that evicts the oldest non-local report if remote
/// peers have filled `quarantine_reports` to capacity, preserving local user reports.
pub fn report_dangerous_local(
    db: &Database,
    hash: &str,
    reporter_node_id: &str,
    reason: Option<&str>,
) -> Result<QuarantineStatus> {
    report_dangerous_with_limits(
        db,
        hash,
        reporter_node_id,
        reason,
        MAX_QUARANTINE_REPORTS_PER_HASH,
        MAX_QUARANTINE_REPORTS_GLOBAL,
        true,
    )
}

fn report_dangerous_with_limits(
    db: &Database,
    hash: &str,
    reporter_node_id: &str,
    reason: Option<&str>,
    max_per_hash: i64,
    max_global: i64,
    is_local: bool,
) -> Result<QuarantineStatus> {
    const MAX_QUARANTINE_REASON_CHARS: usize = 256;
    let hash = hash.to_ascii_lowercase();
    let canon_reporter = canonical_governance_voter_id(reporter_node_id, None);
    let sanitized_reason: Option<String> = reason.and_then(|r| {
        let cleaned: String = r
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_QUARANTINE_REASON_CHARS)
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    });
    let now = now_unix();
    let is_open_swarm = db.is_open_swarm();
    let conn = db.lock();
    let tx = conn.unchecked_transaction()?;

    // Prune expired (>1h) quarantine reports for non-quarantined files, while retaining
    // triggering reports for actively quarantined hashes for the full 7-day quarantine duration
    // so clearance ratio evaluation cannot be bypassed after 61 minutes.
    tx.execute(
        "DELETE FROM quarantine_reports
         WHERE reported_at <= (?1 - ?2)
           AND NOT EXISTS (
               SELECT 1 FROM local_blobs b
               WHERE b.hash = quarantine_reports.hash
                 AND b.is_quarantined = 1
                 AND b.quarantine_expires_at IS NOT NULL
                 AND b.quarantine_expires_at > ?1
                 AND quarantine_reports.reported_at >= (b.quarantine_expires_at - ?3 - ?2)
           )",
        params![now, QUARANTINE_REPORT_WINDOW_SECS, QUARANTINE_DURATION_SECS],
    )?;

    let already_exists: bool = tx
        .query_row(
            "SELECT 1 FROM quarantine_reports WHERE hash = ?1 AND reporter_node_id = ?2",
            params![hash, canon_reporter],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    if already_exists {
        tx.execute(
            "UPDATE quarantine_reports SET reported_at = ?3, reason = ?4
             WHERE hash = ?1 AND reporter_node_id = ?2",
            params![hash, canon_reporter, now, sanitized_reason],
        )?;
    } else {
        let hash_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1",
            params![hash],
            |r| r.get(0),
        )?;
        let global_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM quarantine_reports",
            [],
            |r| r.get(0),
        )?;

        if hash_count >= max_per_hash {
            if !is_local {
                tx.commit()?;
                anyhow::bail!(
                    "Per-file quarantine report cap ({max_per_hash}) reached for hash {hash}"
                );
            }
            let to_evict = (hash_count - max_per_hash + 1).max(1);
            let evicted = tx.execute(
                "DELETE FROM quarantine_reports WHERE rowid IN (
                     SELECT rowid FROM quarantine_reports
                     WHERE hash = ?1 AND reporter_node_id != ?2
                     ORDER BY reported_at ASC, rowid ASC
                     LIMIT ?3
                 )",
                params![hash, canon_reporter, to_evict],
            )? as i64;
            if hash_count - evicted >= max_per_hash {
                tx.commit()?;
                anyhow::bail!(
                    "Per-file quarantine report cap ({max_per_hash}) reached for hash {hash}"
                );
            }
        }

        let current_global: i64 = if hash_count >= max_per_hash {
            tx.query_row("SELECT COUNT(*) FROM quarantine_reports", [], |r| r.get(0))?
        } else {
            global_count
        };

        if current_global >= max_global {
            if !is_local {
                tx.commit()?;
                anyhow::bail!("Global quarantine reports cap ({max_global}) reached");
            }
            let to_evict = (current_global - max_global + 1).max(1);
            let evicted = tx.execute(
                "DELETE FROM quarantine_reports WHERE rowid IN (
                     SELECT rowid FROM quarantine_reports
                     WHERE reporter_node_id != ?1
                     ORDER BY reported_at ASC, rowid ASC
                     LIMIT ?2
                 )",
                params![canon_reporter, to_evict],
            )? as i64;
            if current_global - evicted >= max_global {
                tx.commit()?;
                anyhow::bail!("Global quarantine reports cap ({max_global}) reached");
            }
        }

        tx.execute(
            "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
             VALUES(?1, ?2, ?3, ?4)",
            params![hash, canon_reporter, now, sanitized_reason],
        )?;
    }

    // Check distinct reports within the last 1 hour (3600 seconds)
    let count: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT reporter_node_id) FROM quarantine_reports WHERE hash = ?1 AND reported_at > (?2 - ?3)",
        params![hash, now, QUARANTINE_REPORT_WINDOW_SECS],
        |r| r.get(0),
    )?;

    // SECURITY (AUDIT-04 & Open-Swarm Anti-Sybil Policy):
    // 1. Locally pinned files are immune to remote quarantine lockout.
    // 2. On the unauthenticated open swarm, quarantine reports are recorded for local
    //    warning badges (`Flagged (N)`) only and NEVER automatically set `is_quarantined = 1`
    //    from unauthenticated peer consensus. Full quorum enforcement applies on private swarms.
    let is_pinned: bool = tx
        .query_row(
            "SELECT is_pinned FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, i64>(0).map(|v| v != 0),
        )
        .unwrap_or(false);
    if is_pinned || is_open_swarm {
        tx.commit()?;
        return Ok(QuarantineStatus {
            is_quarantined: false,
            report_count: count as u32,
        });
    }

    // Anti-Sybil Defense (VULN-03): Check existing community keep votes or stars
    let keep_votes: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM file_keep_votes WHERE hash = ?1",
            params![hash],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // If community nodes actively voted to keep the file, require higher quorum to prevent censorship
    let required_threshold = 5 + keep_votes;

    let is_quarantined = if count >= required_threshold {
        let expires_at = now + QUARANTINE_DURATION_SECS; // 7 days
        tx.execute(
            "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
            params![expires_at, hash],
        )?;
        true
    } else {
        tx.query_row(
            "SELECT is_quarantined FROM local_blobs WHERE hash = ?1",
            params![hash],
            |r| r.get::<_, Option<i64>>(0).map(|v| v.unwrap_or(0) != 0),
        )
        .unwrap_or(false)
    };

    tx.commit()?;
    Ok(QuarantineStatus {
        is_quarantined,
        report_count: count as u32,
    })
}

/// Check if a file is currently under quarantine.
pub fn is_quarantined(db: &Database, hash: &str) -> Result<bool> {
    let hash = hash.to_ascii_lowercase();
    let now = now_unix();
    let conn = db.lock();
    expire_stale_quarantines(&conn, now);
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
    let hash = hash.to_ascii_lowercase();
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

/// Retrieve comprehensive quarantine status and reported reasons (bounded and active within 1 hour).
pub fn get_quarantine_info(db: &Database, hash: &str) -> Result<QuarantineInfo> {
    let hash = hash.to_ascii_lowercase();
    let now = now_unix();
    let is_quar = is_quarantined(db, &hash)?;
    let count = get_quarantine_report_count(db, &hash)?;
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT reason
         FROM quarantine_reports
         WHERE hash = ?1
           AND reason IS NOT NULL
           AND reason != ''
           AND reported_at > (?2 - ?3)
         GROUP BY reason
         ORDER BY MAX(reported_at) DESC, reason ASC
         LIMIT ?4",
    )?;
    let reasons: Vec<String> = stmt
        .query_map(
            params![hash, now, QUARANTINE_REPORT_WINDOW_SECS, MAX_QUARANTINE_INFO_REASONS],
            |r| r.get::<_, String>(0),
        )?
        .filter_map(|r| r.ok())
        .collect();

    Ok(QuarantineInfo {
        is_quarantined: is_quar,
        report_count: count,
        reasons,
    })
}

/// Compute the case-sensitive SQLite `BINARY` range bounds `[lower, upper)` matching all
/// child paths strictly under `clean_folder` (`"{clean_folder}/..."`).
///
/// Because `'/'` is ASCII `0x2F` and `'0'` is ASCII `0x30`, any UTF-8 string starting with
/// `"{clean_folder}/"` satisfies `col >= "{clean_folder}/" AND col < "{clean_folder}0"`,
/// avoiding case-insensitive `LIKE` matching and wildcard escaping while enabling index range scans.
fn folder_child_range(clean_folder: &str) -> (String, String) {
    (format!("{clean_folder}/"), format!("{clean_folder}0"))
}

/// Verify folder is empty before deletion.
pub fn check_folder_empty(db: &Database, virtual_path: &str) -> Result<()> {
    let conn = db.lock();
    let clean = virtual_path.trim().trim_matches('/').replace('\\', "/");
    let (prefix_start, prefix_end) = folder_child_range(&clean);
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM local_blobs WHERE name >= ?1 AND name < ?2",
        params![prefix_start, prefix_end],
        |r| r.get(0),
    )?;
    if count > 0 {
        anyhow::bail!("Cannot delete a folder that still contains files. Remove all files first.");
    }
    Ok(())
}

/// Create and persist a virtual folder, along with its parent segments.
pub fn create_virtual_folder(db: &Database, virtual_path: &str) -> Result<()> {
    create_virtual_folder_with_limits(db, virtual_path, None, None, None)
}

/// Atomically create and persist a virtual folder and any missing parent segments
/// inside a single SQLite transaction, optionally recording `owner_node_id` and
/// enforcing global (`max_total`) and per-peer (`max_per_peer`) folder quotas.
pub fn create_virtual_folder_with_limits(
    db: &Database,
    virtual_path: &str,
    owner_node_id: Option<&str>,
    max_total: Option<usize>,
    max_per_peer: Option<usize>,
) -> Result<()> {
    create_virtual_folder_internal(
        db,
        virtual_path,
        owner_node_id,
        None,
        max_total,
        max_per_peer,
        false,
    )
}

/// Remote-sync variant of `create_virtual_folder_with_limits` that defends against Sybil peers
/// exhausting the global virtual-folder cap (`MAX_VIRTUAL_FOLDERS`): when the global cap would
/// be exceeded by a peer within its per-peer quota, atomically evicts empty remote leaf folders
/// (prioritizing the largest remote empty-folder hoarders, then oldest) while strictly
/// protecting local folders (`owner_node_id IS NULL` or `protected_local_owner`), the
/// requester's own folders, and any folder containing files.
pub fn create_remote_virtual_folder_with_limits(
    db: &Database,
    virtual_path: &str,
    owner_node_id: &str,
    protected_local_owner: Option<&str>,
    max_total: usize,
    max_per_peer: usize,
) -> Result<()> {
    create_virtual_folder_internal(
        db,
        virtual_path,
        Some(owner_node_id),
        protected_local_owner,
        Some(max_total),
        Some(max_per_peer),
        true,
    )
}

fn create_virtual_folder_internal(
    db: &Database,
    virtual_path: &str,
    owner_node_id: Option<&str>,
    protected_local_owner: Option<&str>,
    max_total: Option<usize>,
    max_per_peer: Option<usize>,
    evict_empty_remote_if_full: bool,
) -> Result<()> {
    let clean = crate::storage::path_utils::sanitize_virtual_path(virtual_path)?;
    let parts: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }

    let canonical_owner: Option<String> = owner_node_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::storage::db::to_canonical_node_id);
    let canonical_protected_local: Option<String> = protected_local_owner
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::storage::db::to_canonical_node_id);

    if max_per_peer.is_some() && canonical_owner.is_none() {
        anyhow::bail!("owner_node_id is required when enforcing per-peer virtual folder quota");
    }

    let mut prefixes = Vec::with_capacity(parts.len());
    let mut current = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            current.push('/');
        }
        current.push_str(part);
        prefixes.push(current.clone());
    }

    let mut conn = db.lock();
    let tx = conn.transaction()?;
    let now = now_unix();

    let mut missing_prefixes = Vec::with_capacity(prefixes.len());
    for prefix in &prefixes {
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM virtual_folders WHERE path = ?1",
                params![prefix],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            missing_prefixes.push(prefix.as_str());
        }
    }

    if missing_prefixes.is_empty() {
        tx.commit()?;
        return Ok(());
    }

    // Enforce per-peer quota BEFORE any global eviction so an over-quota peer cannot trigger
    // eviction of other peers' folders.
    if let (Some(peer_cap), Some(owner)) = (max_per_peer, canonical_owner.as_deref()) {
        let current_peer_count: usize = tx
            .query_row(
                "SELECT COUNT(*) FROM virtual_folders WHERE owner_node_id = ?1",
                params![owner],
                |r| r.get::<_, i64>(0),
            )?
            .max(0) as usize;
        if current_peer_count.saturating_add(missing_prefixes.len()) > peer_cap {
            anyhow::bail!(
                "Per-peer virtual folder quota ({peer_cap}) would be exceeded (current={current_peer_count}, adding={})",
                missing_prefixes.len()
            );
        }
    }

    if let Some(total_cap) = max_total {
        let mut current_total: usize = tx
            .query_row("SELECT COUNT(*) FROM virtual_folders", [], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as usize;
        if current_total.saturating_add(missing_prefixes.len()) > total_cap {
            if evict_empty_remote_if_full {
                let needed = current_total
                    .saturating_add(missing_prefixes.len())
                    .saturating_sub(total_cap);
                let requester = canonical_owner.as_deref().unwrap_or("");
                let protected = canonical_protected_local.as_deref().unwrap_or("");
                let mut evicted_total = 0usize;
                for _ in 0..needed {
                    let victim_rowid: Option<i64> = tx
                        .query_row(
                            "SELECT vf.rowid
                             FROM virtual_folders vf
                             WHERE vf.owner_node_id IS NOT NULL
                               AND vf.owner_node_id != ?1
                               AND (?2 = '' OR vf.owner_node_id != ?2)
                               AND NOT EXISTS (
                                   SELECT 1 FROM local_blobs b
                                   WHERE b.name = vf.path
                                      OR (b.name >= vf.path || '/' AND b.name < vf.path || '0')
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM virtual_folders child
                                   WHERE child.path >= vf.path || '/' AND child.path < vf.path || '0'
                               )
                             ORDER BY
                               (SELECT COUNT(*) FROM virtual_folders o WHERE o.owner_node_id = vf.owner_node_id) DESC,
                               vf.created_at ASC,
                               vf.rowid ASC
                             LIMIT 1",
                            params![requester, protected],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let Some(rowid) = victim_rowid else {
                        break;
                    };
                    let deleted = tx.execute(
                        "DELETE FROM virtual_folders WHERE rowid = ?1",
                        params![rowid],
                    )?;
                    evicted_total += deleted;
                }
                current_total = current_total.saturating_sub(evicted_total);
            }
            if current_total.saturating_add(missing_prefixes.len()) > total_cap {
                anyhow::bail!(
                    "Virtual folder global limit ({total_cap}) would be exceeded (current={current_total}, adding={})",
                    missing_prefixes.len()
                );
            }
        }
    }

    {
        let mut insert_stmt = tx.prepare(
            "INSERT OR IGNORE INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
        )?;
        for prefix in missing_prefixes {
            insert_stmt.execute(params![prefix, now, canonical_owner.as_deref()])?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Prune empty remote virtual folders older than [`EMPTY_REMOTE_FOLDER_TTL_SECS`] (leaf-first to
/// fixed point), strictly preserving local folders (`owner_node_id IS NULL` or `local_node_id`)
/// and any folder containing files.
pub fn prune_stale_empty_remote_virtual_folders(
    db: &Database,
    now: i64,
    local_node_id: Option<&str>,
) -> Result<usize> {
    let cutoff = now.saturating_sub(EMPTY_REMOTE_FOLDER_TTL_SECS);
    let canonical_local = local_node_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::storage::db::to_canonical_node_id)
        .unwrap_or_default();
    let mut conn = db.lock();
    let tx = conn.transaction()?;
    let mut total_deleted = 0usize;
    loop {
        let deleted = tx.execute(
            "DELETE FROM virtual_folders
             WHERE owner_node_id IS NOT NULL
               AND (?1 = '' OR owner_node_id != ?1)
               AND created_at < ?2
               AND NOT EXISTS (
                   SELECT 1 FROM local_blobs b
                   WHERE b.name = virtual_folders.path
                      OR (b.name >= virtual_folders.path || '/' AND b.name < virtual_folders.path || '0')
               )
               AND NOT EXISTS (
                   SELECT 1 FROM virtual_folders child
                   WHERE child.path >= virtual_folders.path || '/' AND child.path < virtual_folders.path || '0'
               )",
            params![canonical_local, cutoff],
        )?;
        if deleted == 0 {
            break;
        }
        total_deleted += deleted;
    }
    tx.commit()?;
    Ok(total_deleted)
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

/// Delete an empty virtual folder and any empty subfolders from persistence (local user action).
/// Legacy rows with `owner_node_id IS NULL` remain deletable locally.
pub fn delete_virtual_folder(db: &Database, virtual_path: &str) -> Result<()> {
    check_folder_empty(db, virtual_path)?;
    delete_virtual_folder_cascade(db, virtual_path)
}

/// Atomically delete an empty virtual folder and its subfolders only if `sender_peer_id`
/// owns the target folder and every matching subfolder. Legacy rows without an owner
/// (`owner_node_id IS NULL`) are rejected for remote deletion.
pub fn delete_virtual_folder_for_owner(
    db: &Database,
    virtual_path: &str,
    sender_peer_id: &str,
) -> Result<()> {
    let clean = crate::storage::path_utils::sanitize_virtual_path(virtual_path)?;
    let (prefix_start, prefix_end) = folder_child_range(&clean);

    let mut conn = db.lock();
    let tx = conn.transaction()?;

    let file_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM local_blobs WHERE name = ?1 OR (name >= ?2 AND name < ?3)",
        params![clean, prefix_start, prefix_end],
        |r| r.get(0),
    )?;
    if file_count > 0 {
        anyhow::bail!("Cannot delete a folder that still contains files. Remove all files first.");
    }

    let matching_rows: Vec<(String, Option<String>)> = {
        let mut stmt = tx.prepare(
            "SELECT path, owner_node_id FROM virtual_folders WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        )?;
        let rows = stmt.query_map(params![clean, prefix_start, prefix_end], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };

    if matching_rows.is_empty() {
        tx.commit()?;
        return Ok(());
    }

    for (row_path, owner_opt) in &matching_rows {
        let is_owner = owner_opt
            .as_deref()
            .filter(|o| !o.trim().is_empty())
            .map(|o| crate::storage::db::is_matching_node_id(o, sender_peer_id))
            .unwrap_or(false);
        if !is_owner {
            anyhow::bail!(
                "Refusing to delete virtual folder '{}': '{}' is not owned by sender",
                clean,
                row_path
            );
        }
    }

    tx.execute(
        "DELETE FROM virtual_folders WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![clean, prefix_start, prefix_end],
    )?;

    tx.commit()?;
    Ok(())
}

/// Unconditionally remove a virtual folder and any of its child subfolders from the virtual_folders index.
pub fn delete_virtual_folder_cascade(db: &Database, virtual_path: &str) -> Result<()> {
    let clean = virtual_path.trim().trim_matches('/').replace('\\', "/");
    let conn = db.lock();
    let (prefix_start, prefix_end) = folder_child_range(&clean);
    conn.execute(
        "DELETE FROM virtual_folders WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![clean, prefix_start, prefix_end],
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
    let (prefix_start, prefix_end) = folder_child_range(&clean);

    let mut deleted_hashes = Vec::new();
    let mut tombstones = Vec::new();
    let mut foreign_files: Vec<String> = Vec::new();

    // SECURITY (AUDIT-25): Compute network domain BEFORE acquiring `db.lock()` to prevent
    // a guaranteed non-reentrant std::sync::Mutex deadlock when signing tombstones.
    let net_domain = crate::p2p::sync::get_network_domain(db);

    {
        let conn = db.lock();
        let mut stmt = conn.prepare(
            "SELECT hash, name, owner_node_id FROM local_blobs WHERE name = ?1 OR (name >= ?2 AND name < ?3)",
        )?;
        let rows = stmt.query_map(params![exact_match, prefix_start, prefix_end], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;

        for row in rows.flatten() {
            let (hash, name, owner_id) = row;
            // Never allow a client to erase catalog entries uploaded by other peers or
            // unowned/legacy NULL rows (TRACK-6 fail-closed ownership, matching delete_file_impl).
            let owned_by_us = match owner_id.as_deref() {
                None | Some("") => false,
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

    // Now delete from local_blobs, associated metadata tables, and virtual_folders atomically
    let mut conn = db.lock();
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM local_blobs WHERE name = ?1 OR (name >= ?2 AND name < ?3)",
        params![exact_match, prefix_start, prefix_end],
    )?;
    for hash in &deleted_hashes {
        let _ = tx.execute("DELETE FROM file_delete_votes WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM file_keep_votes WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM file_seeds WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM quarantine_reports WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM file_ratings WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM seeding_receipts WHERE hash = ?1", params![hash]);
        let _ = tx.execute("DELETE FROM catalog_entry_senders WHERE hash = ?1", params![hash]);
    }
    tx.execute(
        "DELETE FROM virtual_folders WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![exact_match, prefix_start, prefix_end],
    )?;
    tx.commit()?;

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
    let hash = hash.to_ascii_lowercase();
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

pub fn remove_resume_queue(db: &Database, hash: &str) -> Result<()> {
    let hash = hash.to_ascii_lowercase();
    let conn = db.lock();
    conn.execute("DELETE FROM transfer_resume_queue WHERE hash = ?1", params![hash])?;
    Ok(())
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
    store_seeding_receipt_with_limits(
        db,
        hash,
        seeder_node_id,
        recipient_node_id,
        bytes_transferred,
        issued_at,
        signature,
        MAX_SEEDING_RECEIPTS_PER_HASH,
        MAX_SEEDING_RECEIPTS_PER_SEEDER,
        MAX_SEEDING_RECEIPTS_GLOBAL,
    )
}

#[allow(clippy::too_many_arguments)]
fn store_seeding_receipt_with_limits(
    db: &Database,
    hash: &str,
    seeder_node_id: &str,
    recipient_node_id: &str,
    bytes_transferred: u64,
    issued_at: i64,
    signature: &str,
    max_per_hash: i64,
    max_per_seeder: i64,
    max_global: i64,
) -> Result<()> {
    // AUDIT-18, TRACK-6: Canonicalize node IDs + signature hex, reject self-dealing,
    // deduplicate per (hash, seeder, recipient), reject orphans, prune expired receipts,
    // and enforce per-hash, per-seeder, and global row caps against ephemeral recipient floods.
    if crate::storage::db::is_matching_node_id(seeder_node_id, recipient_node_id) {
        return Ok(());
    }
    let hash = hash.to_ascii_lowercase();
    let canonical_seeder = crate::storage::db::to_canonical_node_id(seeder_node_id);
    let canonical_recipient = crate::storage::db::to_canonical_node_id(recipient_node_id);
    let canonical_sig = signature.trim().to_ascii_lowercase();
    let now = now_unix();
    let expiry_cutoff = now.saturating_sub(SEEDING_RECEIPT_TTL_SECS);
    if issued_at < expiry_cutoff {
        return Ok(());
    }

    let mut conn = db.lock();
    let tx = conn.transaction()?;

    // Reject orphaned receipts for blobs absent from `local_blobs`.
    let blob_exists: bool = tx
        .prepare_cached("SELECT 1 FROM local_blobs WHERE hash = ?1 LIMIT 1")?
        .query_row(params![&hash], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if !blob_exists {
        tx.commit()?;
        return Ok(());
    }

    // Prune expired receipts before evaluating caps.
    let _ = tx
        .prepare_cached("DELETE FROM seeding_receipts WHERE issued_at < ?1")?
        .execute(params![expiry_cutoff]);

    let already_recorded: bool = tx
        .prepare_cached(
            "SELECT 1 FROM seeding_receipts
             WHERE hash = ?1 AND seeder_node_id = ?2 AND recipient_node_id = ?3
             LIMIT 1",
        )?
        .query_row(params![&hash, &canonical_seeder, &canonical_recipient], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if already_recorded {
        tx.commit()?;
        return Ok(());
    }

    let hash_count: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM seeding_receipts WHERE hash = ?1")?
        .query_row(params![&hash], |r| r.get(0))?;
    if hash_count >= max_per_hash {
        tx.commit()?;
        return Ok(());
    }

    let seeder_count: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM seeding_receipts WHERE seeder_node_id = ?1")?
        .query_row(params![&canonical_seeder], |r| r.get(0))?;
    if seeder_count >= max_per_seeder {
        tx.commit()?;
        return Ok(());
    }

    let global_count: i64 = tx
        .prepare_cached("SELECT COUNT(*) FROM seeding_receipts")?
        .query_row([], |r| r.get(0))?;
    if global_count >= max_global {
        tx.commit()?;
        return Ok(());
    }

    tx.prepare_cached(
        "INSERT OR IGNORE INTO seeding_receipts(hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        &hash,
        &canonical_seeder,
        &canonical_recipient,
        bytes_transferred as i64,
        issued_at,
        &canonical_sig
    ])?;
    tx.commit()?;
    Ok(())
}

/// Prune expired bilateral seeding receipts older than [`SEEDING_RECEIPT_TTL_SECS`].
pub fn prune_expired_seeding_receipts(db: &Database, now: i64) -> Result<usize> {
    let cutoff = now.saturating_sub(SEEDING_RECEIPT_TTL_SECS);
    let conn = db.lock();
    let deleted = conn.execute(
        "DELETE FROM seeding_receipts WHERE issued_at < ?1",
        params![cutoff],
    )?;
    Ok(deleted)
}

pub fn count_verified_receipts_for_seeder(
    db: &Database,
    seeder_node_id: &str,
    since_timestamp: i64,
) -> Result<usize> {
    let canonical_seeder = crate::storage::db::to_canonical_node_id(seeder_node_id);
    let conn = db.lock();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM seeding_receipts
         WHERE seeder_node_id = ?1
           AND issued_at > ?2
           AND recipient_node_id != seeder_node_id",
        params![canonical_seeder, since_timestamp],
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

/// Record or update an announced application version for a swarm peer (bounded to
/// [`MAX_PEER_VERSIONS_ROWS`] with stale-entry pruning and oldest-entry eviction).
pub fn record_peer_version(db: &Database, node_id: &str, app_version: &str) -> Result<()> {
    record_peer_version_with_limit(db, node_id, app_version, MAX_PEER_VERSIONS_ROWS)
}

fn record_peer_version_with_limit(
    db: &Database,
    node_id: &str,
    app_version: &str,
    max_rows: i64,
) -> Result<()> {
    let canonical_node = crate::storage::db::to_canonical_node_id(node_id);
    let now = now_unix();
    let mut conn = db.lock();
    let tx = conn.transaction()?;
    let existing: Option<(String, i64)> = tx
        .query_row(
            "SELECT app_version, last_seen_at FROM peer_versions WHERE node_id = ?1",
            params![&canonical_node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    if let Some((ref ver, last_seen)) = existing {
        if ver == app_version && now - last_seen < 60 {
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "UPDATE peer_versions SET app_version = ?2, last_seen_at = ?3 WHERE node_id = ?1",
            params![&canonical_node, app_version, now],
        )?;
        tx.commit()?;
        return Ok(());
    }

    let mut total_rows: i64 =
        tx.query_row("SELECT COUNT(*) FROM peer_versions", [], |r| r.get(0))?;
    if total_rows >= max_rows {
        let stale_cutoff = now.saturating_sub(PEER_VERSION_ACTIVE_WINDOW_SECS);
        let _ = tx.execute(
            "DELETE FROM peer_versions WHERE last_seen_at < ?1",
            params![stale_cutoff],
        );
        total_rows = tx.query_row("SELECT COUNT(*) FROM peer_versions", [], |r| r.get(0))?;
        if total_rows >= max_rows {
            let to_evict = (total_rows - max_rows + 1).max(1);
            let _ = tx.execute(
                "DELETE FROM peer_versions WHERE rowid IN (
                     SELECT rowid FROM peer_versions
                     ORDER BY last_seen_at ASC, rowid ASC
                     LIMIT ?1
                 )",
                params![to_evict],
            );
        }
    }

    tx.execute(
        "INSERT INTO peer_versions (node_id, app_version, last_seen_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(node_id) DO UPDATE SET
             app_version  = excluded.app_version,
             last_seen_at = excluded.last_seen_at",
        params![&canonical_node, app_version, now],
    )?;
    tx.commit()?;
    Ok(())
}

/// Prune stale `peer_versions` entries older than [`PEER_VERSION_ACTIVE_WINDOW_SECS`].
pub fn prune_stale_peer_versions(db: &Database, now: i64) -> Result<usize> {
    let cutoff = now.saturating_sub(PEER_VERSION_ACTIVE_WINDOW_SECS);
    let conn = db.lock();
    let deleted = conn.execute(
        "DELETE FROM peer_versions WHERE last_seen_at < ?1",
        params![cutoff],
    )?;
    Ok(deleted)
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
        let peer_id = iroh::SecretKey::generate().public().to_string();
        // A remote catalog row contains metadata only and no local bytes.
        upsert_catalog_blob(&db, "remote_hash", Some("cloud.pdf"), 900, false, Some(&peer_id)).unwrap();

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
        // Private swarm enforces community deletion grace periods (open swarm downgrades to warning badges).
        db.switch_network("private-quorum-test").unwrap();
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
        // Private swarm enforces 5-report quarantine quorum (open swarm downgrades to warning badges).
        db.switch_network("private-quarantine-test").unwrap();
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

        // Place an owned file inside CS50/Lectures
        upsert_blob(&db, "f_hash", Some("CS50/Lectures/slide.pdf"), 200, false, Some("my_node")).unwrap();

        // Attempting to delete CS50/Lectures should now fail because it's non-empty
        assert!(delete_virtual_folder(&db, "CS50/Lectures").is_err());

        // But recursive deletion succeeds for owned files, removes files and folder, and issues tombstones when keyed
        let (deleted, tombstones) =
            delete_virtual_folder_recursive(&db, "CS50", Some("my_node"), None).unwrap();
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
        let (name, received_bytes): (Option<String>, i64) = db
            .lock()
            .query_row(
                "SELECT name, received_bytes FROM transfer_resume_queue WHERE hash = ?1",
                params!["resume_hash"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name.as_deref(), Some("large.iso"));
        assert_eq!(received_bytes, 200);

        add_or_update_resume_queue(&db, "resume_hash", None, 1000, 600, None).unwrap();
        let (name_updated, received_updated): (Option<String>, i64) = db
            .lock()
            .query_row(
                "SELECT name, received_bytes FROM transfer_resume_queue WHERE hash = ?1",
                params!["resume_hash"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name_updated.as_deref(), Some("large.iso"));
        assert_eq!(received_updated, 600);

        remove_resume_queue(&db, "resume_hash").unwrap();
        let remaining: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM transfer_resume_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);

        // Seeding receipts (must reference an existing blob and recent timestamp within 14d TTL)
        let now = now_unix();
        upsert_blob(&db, "receipt_blob", Some("seeded.pdf"), 5000, false, Some("seeder_1")).unwrap();
        store_seeding_receipt(&db, "receipt_blob", "seeder_1", "recipient_2", 5000, now, "sig123").unwrap();
        let count = count_verified_receipts_for_seeder(&db, "seeder_1", now - 500).unwrap();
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
    fn regression_remote_catalog_sync_never_purges_signed_tombstone() {
        let (_dir, db) = make_db();

        let peer_a_key = iroh::SecretKey::generate();
        let peer_a_id = peer_a_key.public().to_string();
        let peer_b_key = iroh::SecretKey::generate();
        let peer_b_id = peer_b_key.public().to_string();

        let hash = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        // Peer A owns the file and issues a cryptographically signed deletion tombstone.
        upsert_blob(&db, hash, Some("peer_a_notes.pdf"), 4096, false, Some(&peer_a_id)).unwrap();
        let tombstone_a = DeletionTombstone::create_signed(
            hash.to_string(),
            peer_a_id.clone(),
            now_unix(),
            &peer_a_key,
        );
        assert!(record_deletion_tombstone(&db, &tombstone_a).unwrap());
        assert!(get_blob(&db, hash).unwrap().is_none());

        // 1. Peer B attempts to hijack/resurrect via single-record FileAdded (upsert_remote_catalog_blob)
        upsert_remote_catalog_blob(
            &db,
            hash,
            Some("hijacked_by_b.pdf"),
            4096,
            Some(&peer_b_id),
            Some(&peer_b_id),
        )
        .unwrap();

        let stored_after_single = get_tombstone(&db, hash)
            .unwrap()
            .expect("Peer A's signed tombstone must remain in deleted_blobs");
        assert_eq!(stored_after_single.owner_node_id, peer_a_id);
        assert_eq!(stored_after_single.signature, tombstone_a.signature);
        assert!(list_all_blobs(&db).unwrap().is_empty(), "local_blobs must remain empty");
        assert!(get_blob(&db, hash).unwrap().is_none());
        assert!(
            !is_blob_authorized_for_serving(&db, hash).unwrap(),
            "Tombstoned blob must not be authorized for serving"
        );

        // 2. Peer B attempts to hijack/resurrect via CatalogDump / CompactCatalogDump (ingest_remote_catalog_batch)
        let batch_record = BlobRecord {
            hash: hash.to_string(),
            name: Some("hijacked_batch_b.pdf".to_string()),
            size_bytes: 4096,
            owner_node_id: Some(peer_b_id.clone()),
            is_cached: true,
            ..Default::default()
        };
        ingest_remote_catalog_batch(&db, vec![batch_record], Some(&peer_b_id)).unwrap();

        let stored_after_batch = get_tombstone(&db, hash)
            .unwrap()
            .expect("Peer A's signed tombstone must remain in deleted_blobs after batch sync");
        assert_eq!(stored_after_batch.owner_node_id, peer_a_id);
        assert_eq!(stored_after_batch.signature, tombstone_a.signature);
        assert!(list_all_blobs(&db).unwrap().is_empty(), "local_blobs must remain empty after batch sync");
        assert!(get_blob(&db, hash).unwrap().is_none());
        assert!(
            !is_blob_authorized_for_serving(&db, hash).unwrap(),
            "Tombstoned blob must not be authorized for serving after batch sync"
        );
    }

    #[test]
    fn regression_remote_tombstone_for_unknown_hash_rejected_to_prevent_preemptive_censorship() {
        let (_dir, db) = make_db();

        let attacker_key = iroh::SecretKey::generate();
        let attacker_id = attacker_key.public().to_string();
        let owner_key = iroh::SecretKey::generate();
        let owner_id = owner_key.public().to_string();

        let hash_single = "7777777777777777777777777777777777777777777777777777777777777777";
        let hash_batch = "8888888888888888888888888888888888888888888888888888888888888888";

        let preemptive_single = DeletionTombstone::create_signed(
            hash_single.to_string(),
            attacker_id.clone(),
            now_unix(),
            &attacker_key,
        );
        assert!(
            !record_deletion_tombstone(&db, &preemptive_single).unwrap(),
            "Remote tombstone for unknown hash must be rejected"
        );
        assert!(!is_blob_tombstoned(&db, hash_single).unwrap());

        let preemptive_batch = DeletionTombstone::create_signed(
            hash_batch.to_string(),
            attacker_id.clone(),
            now_unix(),
            &attacker_key,
        );
        let accepted = ingest_remote_tombstones_batch(&db, vec![preemptive_batch.clone()]).unwrap();
        assert!(accepted.is_empty(), "Batch remote tombstone for unknown hash must be rejected");
        assert!(!is_blob_tombstoned(&db, hash_batch).unwrap());

        // Legitimate owner can still publish both hashes afterward.
        upsert_remote_catalog_blob(
            &db,
            hash_single,
            Some("legit_single.pdf"),
            1024,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        upsert_remote_catalog_blob(
            &db,
            hash_batch,
            Some("legit_batch.pdf"),
            2048,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        let single_blob = get_blob(&db, hash_single)
            .unwrap()
            .expect("Synced single hash must exist in local_blobs catalog map");
        let batch_blob = get_blob(&db, hash_batch)
            .unwrap()
            .expect("Synced batch hash must exist in local_blobs catalog map");
        assert_eq!(single_blob.seed_count, 0, "Zero-seeder synced file must remain in catalog map");
        assert_eq!(batch_blob.seed_count, 0, "Zero-seeder synced file must remain in catalog map");
        assert!(!single_blob.is_cached, "Uncached synced file must remain in catalog map");
        assert!(!batch_blob.is_cached, "Uncached synced file must remain in catalog map");

        // Non-owner tombstones for synced entries must still be rejected.
        assert!(
            !record_deletion_tombstone(&db, &preemptive_single).unwrap(),
            "Non-owner tombstone for synced catalog entry must be rejected"
        );
        let rejected_batch = ingest_remote_tombstones_batch(&db, vec![preemptive_batch]).unwrap();
        assert!(
            rejected_batch.is_empty(),
            "Non-owner batch tombstone for synced catalog entry must be rejected"
        );

        // Legitimate owner tombstones for uncached, zero-seeder synced entries must be accepted.
        let owner_tombstone_single = DeletionTombstone::create_signed(
            hash_single.to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_key,
        );
        assert!(
            record_deletion_tombstone(&db, &owner_tombstone_single).unwrap(),
            "Owner tombstone for synced zero-seeder catalog entry must be accepted"
        );
        assert!(is_blob_tombstoned(&db, hash_single).unwrap());
        assert!(get_blob(&db, hash_single).unwrap().is_none());

        let owner_tombstone_batch = DeletionTombstone::create_signed(
            hash_batch.to_string(),
            owner_id.clone(),
            now_unix(),
            &owner_key,
        );
        let accepted_owner =
            ingest_remote_tombstones_batch(&db, vec![owner_tombstone_batch]).unwrap();
        assert_eq!(
            accepted_owner,
            vec![hash_batch.to_string()],
            "Owner batch tombstone for synced zero-seeder catalog entry must be accepted"
        );
        assert!(is_blob_tombstoned(&db, hash_batch).unwrap());
        assert!(get_blob(&db, hash_batch).unwrap().is_none());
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
        assert!(list_blocked_blobs_detailed(&db).unwrap().is_empty());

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

    /// Helper that attaches `sqlite3_trace_v2(SQLITE_TRACE_STMT)` to `db`'s connection,
    /// runs `f`, detaches the trace callback, and returns `(result, executed_sql_statements)`.
    fn trace_sql_statements<T>(db: &Database, f: impl FnOnce() -> T) -> (T, Vec<String>) {
        use std::ffi::{c_int, c_void, CStr};
        use std::os::raw::c_char;

        unsafe extern "C" fn trace_cb(
            mask: u32,
            ctx: *mut c_void,
            _p: *mut c_void,
            x: *mut c_void,
        ) -> c_int {
            if mask == rusqlite::ffi::SQLITE_TRACE_STMT && !ctx.is_null() && !x.is_null() {
                let log = &mut *(ctx as *mut Vec<String>);
                let sql = CStr::from_ptr(x as *const c_char)
                    .to_string_lossy()
                    .into_owned();
                log.push(sql);
            }
            0
        }

        let mut log = Box::new(Vec::<String>::new());
        let log_ptr: *mut Vec<String> = &mut *log;

        {
            let conn = db.lock();
            unsafe {
                rusqlite::ffi::sqlite3_trace_v2(
                    conn.handle(),
                    rusqlite::ffi::SQLITE_TRACE_STMT,
                    Some(trace_cb),
                    log_ptr as *mut c_void,
                );
            }
        }

        let result = f();

        {
            let conn = db.lock();
            unsafe {
                rusqlite::ffi::sqlite3_trace_v2(conn.handle(), 0, None, std::ptr::null_mut());
            }
        }

        (result, *log)
    }

    fn seed_bulk_blobs(db: &Database, count: usize, our_node_id: &str, other_node_id: &str) {
        let now = now_unix();
        let conn = db.lock();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let mut blob_stmt = conn
                .prepare(
                    "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?4, ?4)",
                )
                .unwrap();
            let mut dv_stmt = conn
                .prepare("INSERT INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut kv_stmt = conn
                .prepare("INSERT INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut rate_stmt = conn
                .prepare("INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES (?1, ?2, 1, ?3)")
                .unwrap();
            let mut seed_stmt = conn
                .prepare("INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)")
                .unwrap();

            for i in 0..count {
                let hash = format!("{i:064x}");
                let name = format!("Semester1/Course{}/Lecture_{i:04}.pdf", i % 10);
                let ts = now - (count - i) as i64;
                blob_stmt
                    .execute(params![hash, name, (i as i64 + 1) * 1024, ts, our_node_id])
                    .unwrap();
                // Other peer votes on every row (should NOT appear in our_node_id's compact flags)
                dv_stmt.execute(params![hash, other_node_id, ts]).unwrap();
                kv_stmt.execute(params![hash, other_node_id, ts]).unwrap();
                rate_stmt.execute(params![hash, other_node_id, ts]).unwrap();
                seed_stmt.execute(params![hash, other_node_id, ts]).unwrap();
                // Our own node casts a delete vote on even-indexed rows divisible by 10,
                // and a keep vote on rows % 10 == 1
                if i % 10 == 0 {
                    dv_stmt.execute(params![hash, our_node_id, ts]).unwrap();
                }
                if i % 10 == 1 {
                    kv_stmt.execute(params![hash, our_node_id, ts]).unwrap();
                }
            }
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    #[test]
    fn test_lean_sync_query_2000_rows_constant_queries_and_no_enrichment() {
        let (_dir, db) = make_db();
        let our_node = iroh::SecretKey::generate().public().to_string();
        let other_node = iroh::SecretKey::generate().public().to_string();

        seed_bulk_blobs(&db, 2000, &our_node, &other_node);

        // Also seed 600 tombstones to verify list_tombstones_limited enforces LIMIT 500 in SQL
        {
            let now = now_unix();
            let conn = db.lock();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let mut stmt = conn
                .prepare(
                    "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .unwrap();
            for i in 0..600usize {
                let hash = format!("f{:063x}", i);
                stmt.execute(params![hash, our_node, now - i as i64, "00".repeat(64)])
                    .unwrap();
            }
            conn.execute_batch("COMMIT").unwrap();
        }

        let (entries_res, sql_log) =
            trace_sql_statements(&db, || list_sync_catalog_entries(&db, &our_node, 500));
        let entries = entries_res.unwrap();

        assert_eq!(entries.len(), 500, "Must cap rows at 500 in SQL");
        assert!(
            sql_log.len() <= 2,
            "Expected constant <= 2 SQL statements on 2,000-row DB, got {}: {:?}",
            sql_log.len(),
            sql_log
        );
        for sql in &sql_log {
            let lower = sql.to_ascii_lowercase();
            assert!(!lower.contains("file_ratings"), "Unexpected file_ratings query: {sql}");
            assert!(!lower.contains("file_stars"), "Unexpected file_stars query: {sql}");
            assert!(!lower.contains("file_seeds"), "Unexpected file_seeds query: {sql}");
            assert!(
                !lower.contains("quarantine_reports"),
                "Unexpected quarantine_reports query: {sql}"
            );
        }

        // Verify local vote flags match our_node_id only (ignoring other_node's votes)
        let entry_1990 = entries.iter().find(|e| e.hash == format!("{:064x}", 1990)).unwrap();
        assert!(entry_1990.voted_delete);
        assert!(!entry_1990.voted_keep);

        let entry_1991 = entries.iter().find(|e| e.hash == format!("{:064x}", 1991)).unwrap();
        assert!(!entry_1991.voted_delete);
        assert!(entry_1991.voted_keep);

        let entry_1992 = entries.iter().find(|e| e.hash == format!("{:064x}", 1992)).unwrap();
        assert!(!entry_1992.voted_delete);
        assert!(!entry_1992.voted_keep);

        let (tombstones_res, t_sql_log) =
            trace_sql_statements(&db, || list_tombstones_limited(&db, 500));
        let tombstones = tombstones_res.unwrap();
        assert_eq!(tombstones.len(), 500);
        assert_eq!(t_sql_log.len(), 1, "Expected 1 SQL query for list_tombstones_limited");
    }

    #[test]
    fn test_before_after_1000_rows_query_count_and_payload_bytes() {
        let (_dir, db) = make_db();
        let our_node = iroh::SecretKey::generate().public().to_string();
        let other_node = iroh::SecretKey::generate().public().to_string();

        seed_bulk_blobs(&db, 1000, &our_node, &other_node);

        // BEFORE: list_all_blobs + truncate(500) + full CatalogDump JSON
        let (legacy_res, legacy_sql_log) = trace_sql_statements(&db, || {
            let mut rows = list_all_blobs(&db).unwrap();
            rows.truncate(500);
            rows
        });
        let legacy_query_count = legacy_sql_log.len();
        let legacy_payload_bytes = serde_json::to_vec(&crate::p2p::sync::SyncMessage::CatalogDump(legacy_res))
            .unwrap()
            .len();

        // AFTER: list_sync_catalog_entries(500) + digest check (matching) / CompactCatalogDump (differing)
        let (lean_res, lean_sql_log) =
            trace_sql_statements(&db, || list_sync_catalog_entries(&db, &our_node, 500).unwrap());
        let lean_query_count = lean_sql_log.len();
        let catalog_digest = crate::p2p::sync::compute_catalog_digest(&lean_res);
        let tombstone_digest = crate::p2p::sync::compute_tombstone_digest(&[]);

        let digest_req_bytes = serde_json::to_vec(&crate::p2p::sync::SyncMessage::CatalogDigestCheck {
            catalog_digest,
            tombstone_digest,
        })
        .unwrap()
        .len();
        let digest_reply_bytes = serde_json::to_vec(&crate::p2p::sync::SyncMessage::CatalogDigestReply {
            catalog_matches: true,
            tombstone_matches: true,
        })
        .unwrap()
        .len();
        let matching_roundtrip_bytes = digest_req_bytes + digest_reply_bytes;

        let compact_payload_bytes =
            serde_json::to_vec(&crate::p2p::sync::SyncMessage::CompactCatalogDump(lean_res))
                .unwrap()
                .len();

        eprintln!(
            "[1000-row benchmark] queries: before={legacy_query_count}, after={lean_query_count} | \
             500-row payload bytes: legacy_dump={legacy_payload_bytes}, \
             compact_dump={compact_payload_bytes}, matching_digest_roundtrip={matching_roundtrip_bytes}"
        );

        assert!(
            lean_query_count < legacy_query_count,
            "Lean sync query ({lean_query_count}) should execute fewer SQLite queries than list_all_blobs ({legacy_query_count})"
        );
        assert!(
            lean_query_count <= 2,
            "Lean sync query should execute <= 2 SQLite queries, got {lean_query_count}"
        );
        assert!(
            matching_roundtrip_bytes < 1024,
            "Matching 500-file digest check + reply must be < 1 KB, got {matching_roundtrip_bytes} bytes"
        );
        assert!(
            compact_payload_bytes < legacy_payload_bytes / 2,
            "CompactCatalogDump ({compact_payload_bytes} B) should be < 50% of legacy CatalogDump ({legacy_payload_bytes} B)"
        );
    }

    // -----------------------------------------------------------------------
    // Batch hydration equivalence, O(1) statement-count regression, & benchmark
    // -----------------------------------------------------------------------

    thread_local! {
        static SQL_STATEMENT_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn count_sql_statement(event: rusqlite::trace::TraceEvent<'_>) {
        if matches!(event, rusqlite::trace::TraceEvent::Profile(..)) {
            SQL_STATEMENT_COUNT.with(|c| c.set(c.get() + 1));
        }
    }

    fn with_sql_statement_count<T>(db: &Database, f: impl FnOnce() -> T) -> (T, usize) {
        SQL_STATEMENT_COUNT.with(|c| c.set(0));
        {
            let mut conn = db.lock();
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(count_sql_statement),
            )
            .unwrap();
        }
        let result = f();
        {
            let mut conn = db.lock();
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::empty(),
                None::<fn(rusqlite::trace::TraceEvent<'_>)>,
            )
            .unwrap();
        }
        let count = SQL_STATEMENT_COUNT.with(|c| c.get());
        (result, count)
    }

    /// Reference baseline implementation matching the pre-optimization per-row hydration loop.
    fn baseline_hydrate_records(
        db: &Database,
        records: &mut [BlobRecord],
        local_node_id: Option<&str>,
    ) {
        for r in records {
            r.delete_votes = get_delete_votes(db, &r.hash).unwrap_or_default();
            r.keep_votes = get_keep_votes(db, &r.hash).unwrap_or_default();
            r.seed_count = get_seed_count(db, &r.hash, local_node_id, false).unwrap_or(1);
            let (up, down, net) = get_file_ratings(db, &r.hash).unwrap_or((0, 0, 0));
            r.upvotes = up;
            r.downvotes = down;
            r.net_rating = net;
            r.is_starred = is_starred(db, &r.hash).unwrap_or(false);
            r.quarantine_report_count = get_quarantine_report_count(db, &r.hash).unwrap_or(0);
        }
    }

    fn baseline_list_all_blobs_filtered_for_node(
        db: &Database,
        include_quarantined: bool,
        local_node_id: Option<&str>,
    ) -> Result<Vec<BlobRecord>> {
        let now = now_unix();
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
            let raw_rows = stmt.query_map([], row_to_blob_record)?;
            let mut list = Vec::new();
            for r in raw_rows {
                list.push(r?);
            }
            list
        };
        baseline_hydrate_records(db, &mut records, local_node_id);
        Ok(records)
    }

    fn baseline_oldest_unpinned_for_node(
        db: &Database,
        limit: usize,
        local_node_id: Option<&str>,
    ) -> Result<Vec<BlobRecord>> {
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
            let raw_rows = stmt.query_map(params![limit as i64], row_to_blob_record)?;
            let mut list = Vec::new();
            for r in raw_rows {
                list.push(r?);
            }
            list
        };
        baseline_hydrate_records(db, &mut records, local_node_id);
        Ok(records)
    }

    fn assert_records_equivalent(actual: &[BlobRecord], expected: &[BlobRecord]) {
        assert_eq!(actual.len(), expected.len(), "record count mismatch");
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.hash, e.hash);
            assert_eq!(a.name, e.name);
            assert_eq!(a.size_bytes, e.size_bytes);
            assert_eq!(a.last_accessed_at, e.last_accessed_at);
            assert_eq!(a.is_pinned, e.is_pinned);
            assert_eq!(a.owner_node_id, e.owner_node_id);
            let mut a_del = a.delete_votes.clone();
            let mut e_del = e.delete_votes.clone();
            a_del.sort();
            e_del.sort();
            assert_eq!(a_del, e_del, "delete_votes mismatch for {}", a.hash);
            let mut a_keep = a.keep_votes.clone();
            let mut e_keep = e.keep_votes.clone();
            a_keep.sort();
            e_keep.sort();
            assert_eq!(a_keep, e_keep, "keep_votes mismatch for {}", a.hash);
            assert_eq!(a.deletion_scheduled_at, e.deletion_scheduled_at);
            assert_eq!(a.seed_count, e.seed_count, "seed_count mismatch for {}", a.hash);
            assert_eq!(a.is_cached, e.is_cached);
            assert_eq!(a.written_at, e.written_at);
            assert_eq!(a.is_quarantined, e.is_quarantined);
            assert_eq!(a.quarantine_expires_at, e.quarantine_expires_at);
            assert_eq!(
                a.quarantine_report_count, e.quarantine_report_count,
                "quarantine_report_count mismatch for {}",
                a.hash
            );
            assert_eq!(a.upvotes, e.upvotes);
            assert_eq!(a.downvotes, e.downvotes);
            assert_eq!(a.net_rating, e.net_rating);
            assert_eq!(a.is_starred, e.is_starred);
            assert_eq!(a.catalog_first_seen_at, e.catalog_first_seen_at);
            assert_eq!(a.last_any_seed_seen_at, e.last_any_seed_seen_at);
        }
    }

    fn populate_synthetic_catalog(db: &Database, count: usize, local_node_id: &str) {
        let now = now_unix();
        let conn = db.lock();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        for i in 0..count {
            let hash = format!("{i:064x}");
            let name = format!("Course/file_{i:04}.pdf");
            let size = 1024 + (i as i64 * 17);
            let last_accessed = now - (count as i64 - i as i64) * 10;
            let is_pinned = if i % 10 == 0 { 1i64 } else { 0i64 };
            let written_at = if i % 7 == 0 { 0i64 } else { last_accessed };
            let (is_quar, quar_exp) = if i % 25 == 0 {
                (1i64, Some(now + 3600))
            } else if i % 33 == 0 {
                (1i64, Some(now - 10)) // expired quarantine
            } else {
                (0i64, None)
            };

            conn.execute(
                "INSERT INTO local_blobs(
                    hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id,
                    written_at, is_quarantined, quarantine_expires_at, catalog_first_seen_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    hash,
                    name,
                    size,
                    last_accessed,
                    is_pinned,
                    format!("owner_{}", i % 5),
                    written_at,
                    is_quar,
                    quar_exp,
                    last_accessed,
                ],
            )
            .unwrap();

            // Delete & keep votes
            if i % 3 == 0 {
                conn.execute(
                    "INSERT INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES (?1, ?2, ?3)",
                    params![hash, format!("voter_d_{}", i % 4), now - 100],
                )
                .unwrap();
            }
            if i % 4 == 0 {
                conn.execute(
                    "INSERT INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES (?1, ?2, ?3)",
                    params![hash, format!("voter_k_{}", i % 3), now - 90],
                )
                .unwrap();
            }

            // Ratings (upvotes and downvotes)
            if i % 2 == 0 {
                conn.execute(
                    "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES (?1, 'rater_1', 1, ?2)",
                    params![hash, now - 50],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES (?1, 'rater_2', 1, ?2)",
                    params![hash, now - 40],
                )
                .unwrap();
            }
            if i % 5 == 0 {
                conn.execute(
                    "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES (?1, 'rater_3', -1, ?2)",
                    params![hash, now - 30],
                )
                .unwrap();
            }

            // Stars
            if i % 6 == 0 {
                conn.execute(
                    "INSERT INTO file_stars(hash, starred_at) VALUES (?1, ?2)",
                    params![hash, now - 20],
                )
                .unwrap();
            }

            // Active remote seeds, expired remote seed (>30m), and local node seed (case variant)
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                params![hash, format!("peer_active_{}", i % 7), now - 300],
            )
            .unwrap();
            if i % 2 == 0 {
                conn.execute(
                    "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    params![hash, format!("peer_active_b_{}", i % 5), now - 600],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, 'peer_stale', ?2)",
                params![hash, now - 3600],
            )
            .unwrap();
            if i % 3 == 0 {
                let local_variant = if i % 6 == 0 {
                    format!("  {}  ", local_node_id.to_uppercase())
                } else {
                    local_node_id.to_string()
                };
                conn.execute(
                    "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    params![hash, local_variant, now - 100],
                )
                .unwrap();
            }

            // Quarantine reports: recent (<1h) and stale (>1h)
            if i % 8 == 0 {
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES (?1, 'rep_recent_1', ?2, 'spam')",
                    params![hash, now - 600],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES (?1, 'rep_recent_2', ?2, 'malware')",
                    params![hash, now - 1200],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES (?1, 'rep_stale', ?2, 'old')",
                    params![hash, now - 7200],
                )
                .unwrap();
            }
        }
        conn.execute_batch("COMMIT;").unwrap();
    }

    #[test]
    fn batch_hydration_matches_baseline_across_all_fields_and_windows() {
        let (_dir, db) = make_db();
        let local_sk = iroh::SecretKey::generate();
        let local_id = local_sk.public().to_string();

        // Empty catalog edge case
        assert!(list_all_blobs_filtered(&db, true).unwrap().is_empty());
        assert!(oldest_unpinned(&db, 50).unwrap().is_empty());

        populate_synthetic_catalog(&db, 40, &local_id);

        // Compare list_all_blobs_filtered(false)
        let batch_unquar = list_all_blobs_filtered(&db, false).unwrap();
        let base_unquar = baseline_list_all_blobs_filtered_for_node(&db, false, None).unwrap();
        assert_records_equivalent(&batch_unquar, &base_unquar);
        assert!(batch_unquar.windows(2).all(|w| w[0].last_accessed_at >= w[1].last_accessed_at));

        // Compare list_all_blobs_filtered_for_node(true, Some(&local_id))
        let batch_all_node = list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap();
        let base_all_node =
            baseline_list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap();
        assert_records_equivalent(&batch_all_node, &base_all_node);

        // Verify local_node_id exclusion actually reduced seed_count on blobs where local node seeded
        let batch_all_no_node = list_all_blobs_filtered(&db, true).unwrap();
        let mut saw_excluded_local_seed = false;
        for (with_node, without_node) in batch_all_node.iter().zip(batch_all_no_node.iter()) {
            if with_node.seed_count + 1 == without_node.seed_count {
                saw_excluded_local_seed = true;
            }
        }
        assert!(saw_excluded_local_seed, "expected local node seed to be excluded via is_matching_node_id");

        // Compare oldest_unpinned and oldest_unpinned_for_node
        let batch_oldest = oldest_unpinned(&db, 20).unwrap();
        let base_oldest = baseline_oldest_unpinned_for_node(&db, 20, None).unwrap();
        assert_records_equivalent(&batch_oldest, &base_oldest);
        assert!(batch_oldest.windows(2).all(|w| w[0].last_accessed_at <= w[1].last_accessed_at));

        let batch_oldest_node = oldest_unpinned_for_node(&db, 20, Some(&local_id)).unwrap();
        let base_oldest_node = baseline_oldest_unpinned_for_node(&db, 20, Some(&local_id)).unwrap();
        assert_records_equivalent(&batch_oldest_node, &base_oldest_node);
    }

    #[test]
    fn regression_catalog_hydration_statement_count_is_constant() {
        let local_sk = iroh::SecretKey::generate();
        let local_id = local_sk.public().to_string();

        // N = 0 should short-circuit hydration queries
        {
            let (_dir, db) = make_db();
            let (rows, stmts_list_0) =
                with_sql_statement_count(&db, || list_all_blobs_filtered(&db, true).unwrap());
            assert!(rows.is_empty());
            assert!(stmts_list_0 <= 2, "expected <= 2 statements for empty catalog, got {stmts_list_0}");

            let (rows, stmts_oldest_0) =
                with_sql_statement_count(&db, || oldest_unpinned(&db, 100).unwrap());
            assert!(rows.is_empty());
            assert!(stmts_oldest_0 <= 1, "expected <= 1 statement for empty oldest_unpinned, got {stmts_oldest_0}");
        }

        let mut list_counts = Vec::new();
        let mut oldest_counts = Vec::new();

        for n in [10usize, 100, 500] {
            let (_dir, db) = make_db();
            populate_synthetic_catalog(&db, n, &local_id);

            let (rows, list_stmts) = with_sql_statement_count(&db, || {
                list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap()
            });
            assert_eq!(rows.len(), n);
            list_counts.push(list_stmts);

            let (oldest_rows, oldest_stmts) = with_sql_statement_count(&db, || {
                oldest_unpinned_for_node(&db, n, Some(&local_id)).unwrap()
            });
            assert!(!oldest_rows.is_empty());
            oldest_counts.push(oldest_stmts);
        }

        // Statement counts must be strictly constant regardless of N
        assert_eq!(
            list_counts[0], list_counts[1],
            "list_all_blobs_filtered statement count scaled between N=10 and N=100: {list_counts:?}"
        );
        assert_eq!(
            list_counts[1], list_counts[2],
            "list_all_blobs_filtered statement count scaled between N=100 and N=500: {list_counts:?}"
        );
        assert!(
            list_counts[0] <= 10,
            "expected O(1) <= 10 statements for list_all_blobs_filtered, got {}",
            list_counts[0]
        );

        assert_eq!(
            oldest_counts[0], oldest_counts[1],
            "oldest_unpinned statement count scaled between N=10 and N=100: {oldest_counts:?}"
        );
        assert_eq!(
            oldest_counts[1], oldest_counts[2],
            "oldest_unpinned statement count scaled between N=100 and N=500: {oldest_counts:?}"
        );
        assert!(
            oldest_counts[0] <= 10,
            "expected O(1) <= 10 statements for oldest_unpinned, got {}",
            oldest_counts[0]
        );
    }

    #[test]
    fn benchmark_batch_hydration_1000_blobs_before_and_after() {
        let (_dir, db) = make_db();
        let local_sk = iroh::SecretKey::generate();
        let local_id = local_sk.public().to_string();

        populate_synthetic_catalog(&db, 1_000, &local_id);

        // Warm up SQLite page cache
        let _ = list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap();

        // Measure baseline (N+1 per-row hydration)
        let t0 = std::time::Instant::now();
        let (baseline_rows, baseline_stmts) = with_sql_statement_count(&db, || {
            baseline_list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap()
        });
        let baseline_elapsed = t0.elapsed();

        // Measure post-fix (constant-count batch hydration)
        let t1 = std::time::Instant::now();
        let (batch_rows, batch_stmts) = with_sql_statement_count(&db, || {
            list_all_blobs_filtered_for_node(&db, true, Some(&local_id)).unwrap()
        });
        let batch_elapsed = t1.elapsed();

        eprintln!(
            "[1000-blob hydration benchmark] baseline: {} SQLite statements in {:?} | batch: {} SQLite statements in {:?} ({:.1}x fewer statements, {:.1}x faster)",
            baseline_stmts,
            baseline_elapsed,
            batch_stmts,
            batch_elapsed,
            baseline_stmts as f64 / batch_stmts.max(1) as f64,
            baseline_elapsed.as_secs_f64() / batch_elapsed.as_secs_f64().max(1e-9),
        );

        assert_eq!(baseline_rows.len(), 1_000);
        assert_records_equivalent(&batch_rows, &baseline_rows);
        assert!(
            baseline_stmts >= 7_000,
            "expected baseline to execute >= 7,000 statements for 1,000 blobs, got {baseline_stmts}"
        );
        assert!(
            batch_stmts <= 10,
            "expected batch hydration to execute <= 10 statements for 1,000 blobs, got {batch_stmts}"
        );
        assert!(
            batch_elapsed < baseline_elapsed,
            "expected batch hydration ({batch_elapsed:?}) to be faster than baseline ({baseline_elapsed:?})"
        );
    }

    fn make_test_blob_hash(seed: usize) -> String {
        format!("{seed:064x}")
    }

    fn count_uncached_rows(db: &Database) -> i64 {
        db.lock()
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE written_at IS NULL OR written_at = 0",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn remote_catalog_none_owner_binds_sender_and_enforces_cap() {
        let (_dir, db) = make_db();
        let sender_id = iroh::SecretKey::generate().public().to_string();

        // 1. Batch ingestion with >500 records using owner_node_id: None
        let batch_records: Vec<BlobRecord> = (0..550)
            .map(|i| BlobRecord {
                hash: make_test_blob_hash(10_000 + i),
                name: Some(format!("NoneOwner/batch_{i}.pdf")),
                size_bytes: 1024,
                owner_node_id: None,
                is_cached: false,
                ..Default::default()
            })
            .collect();
        ingest_remote_catalog_batch(&db, batch_records, Some(&sender_id)).unwrap();

        assert_eq!(count_uncached_rows(&db), MAX_UNCACHED_PER_OWNER);

        let null_owner_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            null_owner_count, 0,
            "Remote inserts with owner_node_id: None must bind effective_owner instead of SQL NULL"
        );

        let bound_owner_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1",
                params![&sender_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound_owner_count, MAX_UNCACHED_PER_OWNER);

        // 2. Single-record upsert_remote_catalog_blob with owner_node_id: None on a fresh DB
        let (_dir2, db2) = make_db();
        let sender_id_2 = iroh::SecretKey::generate().public().to_string();
        for i in 0..525 {
            upsert_remote_catalog_blob(
                &db2,
                &make_test_blob_hash(20_000 + i),
                Some(&format!("NoneOwnerSingle/doc_{i}.pdf")),
                512,
                None,
                Some(&sender_id_2),
            )
            .unwrap();
        }
        assert_eq!(count_uncached_rows(&db2), MAX_UNCACHED_PER_OWNER);
        let null_owner_count_2: i64 = db2
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(null_owner_count_2, 0);
    }

    #[test]
    fn remote_catalog_rejects_missing_or_invalid_public_key_owners() {
        let (_dir, db) = make_db();
        let valid_sender = iroh::SecretKey::generate().public().to_string();

        // Missing both owner_node_id and sender_peer_id -> rejected
        upsert_remote_catalog_blob(
            &db,
            &make_test_blob_hash(30_001),
            Some("NoOwner/a.pdf"),
            100,
            None,
            None,
        )
        .unwrap();

        // Fabricated non-PublicKey owner_node_id string -> rejected even with valid sender
        for i in 0..10 {
            upsert_remote_catalog_blob(
                &db,
                &make_test_blob_hash(30_100 + i),
                Some(&format!("Forged/f_{i}.pdf")),
                100,
                Some(&format!("fabricated_owner_{i}")),
                Some(&valid_sender),
            )
            .unwrap();
        }

        // Batch with fabricated non-PublicKey owner strings -> all rejected
        let forged_batch: Vec<BlobRecord> = (0..20)
            .map(|i| BlobRecord {
                hash: make_test_blob_hash(30_200 + i),
                name: Some(format!("ForgedBatch/f_{i}.pdf")),
                size_bytes: 100,
                owner_node_id: Some(format!("not_a_public_key_{i}")),
                is_cached: false,
                ..Default::default()
            })
            .collect();
        ingest_remote_catalog_batch(&db, forged_batch, Some(&valid_sender)).unwrap();

        assert_eq!(
            count_uncached_rows(&db),
            0,
            "Invalid or missing PublicKey owners must never be inserted"
        );
    }

    #[test]
    fn remote_catalog_caps_relayed_distinct_owners_per_sender() {
        let (_dir, db) = make_db();
        let sender_id = iroh::SecretKey::generate().public().to_string();

        // One sender relays >500 records with distinct valid PublicKey owners via batch
        let first_owner = iroh::SecretKey::generate().public().to_string();
        let mut records = Vec::with_capacity(550);
        for i in 0..550 {
            let owner = if i == 0 {
                first_owner.clone()
            } else {
                iroh::SecretKey::generate().public().to_string()
            };
            records.push(BlobRecord {
                hash: make_test_blob_hash(40_000 + i),
                name: Some(format!("Relayed/file_{i}.pdf")),
                size_bytes: 256,
                owner_node_id: Some(owner),
                is_cached: false,
                ..Default::default()
            });
        }
        ingest_remote_catalog_batch(&db, records, Some(&sender_id)).unwrap();

        assert_eq!(
            count_uncached_rows(&db),
            MAX_UNCACHED_PER_SENDER,
            "Single sender rotating valid PublicKey owners must be bounded by MAX_UNCACHED_PER_SENDER"
        );

        // Legitimate relayed entry kept its original owner_node_id (not overwritten with sender_id)
        let first_rec = get_blob(&db, &make_test_blob_hash(40_000)).unwrap().unwrap();
        assert_eq!(first_rec.owner_node_id.as_deref(), Some(first_owner.as_str()));

        // Same check for upsert_remote_catalog_blob
        let (_dir2, db2) = make_db();
        let sender_id_2 = iroh::SecretKey::generate().public().to_string();
        for i in 0..520 {
            let distinct_owner = iroh::SecretKey::generate().public().to_string();
            upsert_remote_catalog_blob(
                &db2,
                &make_test_blob_hash(50_000 + i),
                Some(&format!("RelayedSingle/file_{i}.pdf")),
                256,
                Some(&distinct_owner),
                Some(&sender_id_2),
            )
            .unwrap();
        }
        assert_eq!(count_uncached_rows(&db2), MAX_UNCACHED_PER_SENDER);
    }

    #[test]
    fn remote_catalog_enforces_global_uncached_cap_and_preserves_local_uploads() {
        let (_dir, db) = make_db();

        // Seed 50 legacy ownerless uncached rows (simulating rows from older versions)
        {
            let conn = db.lock();
            for i in 0..50usize {
                conn.execute(
                    "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
                     VALUES(?1, ?2, 128, 1000, 0, NULL, 0, 1000)",
                    params![make_test_blob_hash(60_000 + i), format!("Legacy/null_{i}.pdf")],
                )
                .unwrap();
            }
        }

        // 12 distinct senders each send 500 records (6,000 total attempted)
        for peer_idx in 0..12usize {
            let peer_id = iroh::SecretKey::generate().public().to_string();
            let records: Vec<BlobRecord> = (0..500usize)
                .map(|i| BlobRecord {
                    hash: make_test_blob_hash(70_000 + peer_idx * 1_000 + i),
                    name: Some(format!("Global/p{peer_idx}_f{i}.pdf")),
                    size_bytes: 512,
                    owner_node_id: Some(peer_id.clone()),
                    is_cached: false,
                    ..Default::default()
                })
                .collect();
            ingest_remote_catalog_batch(&db, records, Some(&peer_id)).unwrap();
        }

        // Global uncached count (including the 50 legacy NULL-owner rows) must stay at MAX_UNCACHED_TOTAL
        assert_eq!(count_uncached_rows(&db), MAX_UNCACHED_TOTAL);

        // Additional single-record remote insert is also blocked by global cap
        let extra_peer = iroh::SecretKey::generate().public().to_string();
        upsert_remote_catalog_blob(
            &db,
            &make_test_blob_hash(99_999),
            Some("Global/overflow.pdf"),
            512,
            Some(&extra_peer),
            Some(&extra_peer),
        )
        .unwrap();
        assert_eq!(count_uncached_rows(&db), MAX_UNCACHED_TOTAL);

        // Local uploads (locally_present = true) must remain completely unaffected by uncached caps
        let local_owner = iroh::SecretKey::generate().public().to_string();
        let local_hash = make_test_blob_hash(100_001);
        upsert_blob(
            &db,
            &local_hash,
            Some("Local/my_upload.pdf"),
            4096,
            false,
            Some(&local_owner),
        )
        .unwrap();
        assert!(get_blob(&db, &local_hash).unwrap().is_some());
    }

    #[test]
    fn track6_tombstone_hijacking_resurrection_and_case_cap_bypass_blocked() {
        let (_dir, db) = make_db();
        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();
        let attacker_sk = iroh::SecretKey::generate();
        let attacker_id = attacker_sk.public().to_string();

        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        upsert_blob(&db, hash, Some("exam_notes.pdf"), 2048, false, Some(&owner_id)).unwrap();

        // Owner deletes file with valid signed tombstone
        let now = now_unix();
        let owner_t = DeletionTombstone::create_signed(hash.to_string(), owner_id.clone(), now, &owner_sk);
        assert!(record_deletion_tombstone(&db, &owner_t).unwrap());
        assert!(get_blob(&db, hash).unwrap().is_none());

        // 1. Attacker attempts to overwrite existing tombstone with their own self-signed tombstone
        let attacker_t = DeletionTombstone::create_signed(
            hash.to_string(),
            attacker_id.clone(),
            now - 10,
            &attacker_sk,
        );
        assert!(attacker_t.verify());
        assert!(
            !record_deletion_tombstone(&db, &attacker_t).unwrap(),
            "Remote non-owner must not overwrite an existing tombstone"
        );
        let batch_accepted = ingest_remote_tombstones_batch(&db, vec![attacker_t]).unwrap();
        assert!(batch_accepted.is_empty());

        // Stored tombstone must still belong to owner_id and verify cleanly
        let stored = get_tombstone(&db, hash).unwrap().unwrap();
        assert_eq!(stored.owner_node_id, crate::storage::db::to_canonical_node_id(&owner_id));
        assert!(stored.verify());

        // 2. Attacker sends remote upsert & CatalogDump claiming attacker_id owns hash:
        // must NOT purge owner's tombstone or resurrect hash
        upsert_remote_catalog_blob(&db, hash, Some("resurrected.pdf"), 2048, Some(&attacker_id), Some(&attacker_id)).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_none());
        assert!(is_blob_tombstoned(&db, hash).unwrap());

        let fake_record = BlobRecord {
            hash: hash.to_string(),
            name: Some("resurrected.pdf".to_string()),
            size_bytes: 2048,
            owner_node_id: Some(attacker_id.clone()),
            ..Default::default()
        };
        ingest_remote_catalog_batch(&db, vec![fake_record], Some(&attacker_id)).unwrap();
        assert!(get_blob(&db, hash).unwrap().is_none());
        assert!(is_blob_tombstoned(&db, hash).unwrap());

        // 3. Per-peer 200-tombstone cap enforced on canonical owner_node_id, and non-canonical
        // hex case variations fail PublicKey parsing / verification.
        let uppercase_t = DeletionTombstone::create_signed(
            format!("b{:063x}", 999),
            attacker_id.to_ascii_uppercase(),
            now,
            &attacker_sk,
        );
        assert!(
            !record_deletion_tombstone(&db, &uppercase_t).unwrap(),
            "Uppercase non-canonical owner_node_id must be rejected"
        );
        for i in 0..200usize {
            let h = format!("b{:063x}", i);
            upsert_blob(&db, &h, Some(&format!("cap_{i}.pdf")), 1024, false, Some(&attacker_id)).unwrap();
            let t = DeletionTombstone::create_signed(h, attacker_id.clone(), now, &attacker_sk);
            assert!(record_deletion_tombstone(&db, &t).unwrap());
        }
        let h_201 = format!("b{:063x}", 201);
        upsert_blob(&db, &h_201, Some("cap_201.pdf"), 1024, false, Some(&attacker_id)).unwrap();
        let t_201 = DeletionTombstone::create_signed(h_201, attacker_id.clone(), now, &attacker_sk);
        assert!(
            !record_deletion_tombstone(&db, &t_201).unwrap(),
            "201st tombstone from same key must be rejected by 200-cap"
        );
    }

    #[test]
    fn track6_rename_collision_fake_owner_reason_cap_receipt_dedup_and_email_hook() {
        let (_dir, db) = make_db();
        let peer_a = iroh::SecretKey::generate().public().to_string();
        let peer_b = iroh::SecretKey::generate().public().to_string();

        // 1. rename_blob must reject path squatting onto an occupied virtual path
        let h1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let h2 = "2222222222222222222222222222222222222222222222222222222222222222";
        upsert_blob(&db, h1, Some("Course/exam.pdf"), 100, false, Some(&peer_a)).unwrap();
        upsert_blob(&db, h2, Some("Course/other.pdf"), 100, false, Some(&peer_b)).unwrap();
        assert!(rename_blob(&db, h2, "Course/exam.pdf").is_err());
        assert_eq!(get_blob(&db, h2).unwrap().unwrap().name.as_deref(), Some("Course/other.pdf"));

        // 2. ingest_remote_catalog_batch rejects invalid non-PublicKey owner_node_id strings
        let h3 = "3333333333333333333333333333333333333333333333333333333333333333";
        let bad_owner_rec = BlobRecord {
            hash: h3.to_string(),
            name: Some("Course/fake.pdf".to_string()),
            size_bytes: 512,
            owner_node_id: Some("not-a-valid-ed25519-pubkey".to_string()),
            ..Default::default()
        };
        ingest_remote_catalog_batch(&db, vec![bad_owner_rec], Some(&peer_b)).unwrap();
        assert!(get_blob(&db, h3).unwrap().is_none());

        // 3. report_dangerous truncates oversized reason to 256 chars and strips control chars
        let huge_reason = format!("malware\x00\n{}", "A".repeat(1000));
        let _ = report_dangerous(&db, h1, &peer_b, Some(&huge_reason)).unwrap();
        let q = get_quarantine_info(&db, h1).unwrap();
        assert_eq!(q.reasons.len(), 1);
        assert!(q.reasons[0].len() <= 256);
        assert!(!q.reasons[0].contains('\0'));

        // 4. store_seeding_receipt deduplicates case-variant signatures and repeated triples,
        // and count_verified_receipts_for_seeder canonicalizes seeder_node_id
        let ts = now_unix();
        store_seeding_receipt(&db, h1, &peer_a, &peer_b, 100, ts, "AABBCC").unwrap();
        store_seeding_receipt(&db, h1, &peer_a, &peer_b, 100, ts, "aabbcc").unwrap();
        store_seeding_receipt(&db, h1, &peer_a, &peer_b, 99, ts + 1, "ddeeff").unwrap();
        assert_eq!(
            count_verified_receipts_for_seeder(&db, &peer_a.to_ascii_uppercase(), ts - 10).unwrap(),
            1
        );

        // 5. Phase 3 email_hash deduplication hook
        assert_eq!(
            canonical_governance_voter_id(&peer_a, Some("  DEADbeef1234  ")),
            "email:deadbeef1234"
        );
        assert_eq!(
            canonical_governance_voter_id(&peer_a.to_ascii_uppercase(), None),
            crate::storage::db::to_canonical_node_id(&peer_a)
        );
    }

    #[test]
    fn todo_sender_uncached_quota_blocks_key_rotation_flood() {
        let mut map = std::collections::HashMap::new();
        let now = 1_700_000_000i64;

        // A full bulk catalog dump (500 entries) consumes the bulk cap without consuming live headroom.
        for _ in 0..MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR {
            assert!(check_and_consume_sender_uncached_quota(&mut map, "sender-a", now, true));
        }
        // Further bulk inserts are blocked at the bulk cap.
        assert!(!check_and_consume_sender_uncached_quota(&mut map, "sender-a", now, true));

        // Live FileAdded inserts still succeed in the reserved headroom up to the hourly cap.
        let live_headroom = MAX_UNCACHED_PER_SENDER_PER_HOUR - MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR;
        assert!(live_headroom > 0);
        for _ in 0..live_headroom {
            assert!(check_and_consume_sender_uncached_quota(&mut map, "sender-a", now, false));
        }
        // Once the hourly cap is reached, live inserts are blocked too.
        assert!(!check_and_consume_sender_uncached_quota(&mut map, "sender-a", now, false));

        // Independent peer still has its own bulk and live quota.
        assert!(check_and_consume_sender_uncached_quota(&mut map, "sender-b", now, true));
        assert!(check_and_consume_sender_uncached_quota(&mut map, "sender-b", now, false));

        // Window expiry resets quota cleanly for both bulk and live inserts.
        assert!(check_and_consume_sender_uncached_quota(
            &mut map,
            "sender-a",
            now + SENDER_CATALOG_WINDOW_SECS,
            true
        ));
        assert!(check_and_consume_sender_uncached_quota(
            &mut map,
            "sender-a",
            now + SENDER_CATALOG_WINDOW_SECS,
            false
        ));
    }

    #[test]
    fn rename_blob_allows_self_rename_and_rejects_collisions() {
        let (_dir, db) = make_db();
        let peer_a = iroh::SecretKey::generate().public().to_string();
        let peer_b = iroh::SecretKey::generate().public().to_string();

        let h_victim = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h_attacker = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        upsert_blob(&db, h_victim, Some("CS101/Lecture1.pdf"), 100, false, Some(&peer_a)).unwrap();
        upsert_blob(&db, h_attacker, Some("temp.pdf"), 100, false, Some(&peer_b)).unwrap();

        // No-op self-rename to own current path succeeds
        rename_blob(&db, h_victim, "CS101/Lecture1.pdf").unwrap();
        assert_eq!(
            get_blob(&db, h_victim).unwrap().unwrap().name.as_deref(),
            Some("CS101/Lecture1.pdf")
        );

        // Moving a different blob onto an occupied path must fail
        assert!(rename_blob(&db, h_attacker, "CS101/Lecture1.pdf").is_err());
        assert_eq!(
            get_blob(&db, h_attacker).unwrap().unwrap().name.as_deref(),
            Some("temp.pdf")
        );

        // Moving onto an unoccupied path succeeds
        rename_blob(&db, h_attacker, "CS101/Lecture2.pdf").unwrap();
        assert_eq!(
            get_blob(&db, h_attacker).unwrap().unwrap().name.as_deref(),
            Some("CS101/Lecture2.pdf")
        );
    }

    #[test]
    fn virtual_folder_atomic_quotas_and_ownership_checks() {
        let (_dir, db) = make_db();
        let peer_a = iroh::SecretKey::generate().public().to_string();
        let peer_b = iroh::SecretKey::generate().public().to_string();

        // 1. Atomic global cap: 2 existing rows, cap = 3 -> adding 2-segment path must fail atomically
        create_virtual_folder_with_limits(&db, "RootA/Sub1", Some(&peer_a), Some(3), Some(10))
            .unwrap();
        assert_eq!(list_virtual_folders(&db).unwrap().len(), 2);

        let err = create_virtual_folder_with_limits(
            &db,
            "RootB/Sub2",
            Some(&peer_b),
            Some(3),
            Some(10),
        )
        .expect_err("multi-segment insert exceeding global cap must fail atomically");
        assert!(err.to_string().contains("global limit"));
        assert_eq!(
            list_virtual_folders(&db).unwrap().len(),
            2,
            "no partial prefix rows may be inserted on cap rejection"
        );

        // 2. Per-peer quota enforcement + idempotent re-creation
        create_virtual_folder_with_limits(&db, "RootA/Sub2", Some(&peer_a), Some(100), Some(3))
            .unwrap();
        assert_eq!(list_virtual_folders(&db).unwrap().len(), 3);
        // Re-creating an existing folder does not consume additional quota
        create_virtual_folder_with_limits(&db, "RootA/Sub2", Some(&peer_a), Some(100), Some(3))
            .unwrap();
        // 4th folder for peer_a is rejected
        let err = create_virtual_folder_with_limits(
            &db,
            "RootA/Sub3",
            Some(&peer_a),
            Some(100),
            Some(3),
        )
        .expect_err("peer exceeding per-peer quota must be rejected");
        assert!(err.to_string().contains("Per-peer"));
        // peer_b still has its own quota and can create under shared parent RootA
        create_virtual_folder_with_limits(&db, "RootA/PeerBSub", Some(&peer_b), Some(100), Some(3))
            .unwrap();

        // 3. Owner-checked deletion:
        // peer_a cannot delete RootA because it has subfolder RootA/PeerBSub owned by peer_b
        assert!(delete_virtual_folder_for_owner(&db, "RootA", &peer_a).is_err());
        assert!(list_virtual_folders(&db).unwrap().contains(&"RootA/PeerBSub".to_string()));

        // peer_b cannot delete peer_a's folder
        assert!(delete_virtual_folder_for_owner(&db, "RootA/Sub2", &peer_b).is_err());

        // peer_a can delete its own empty folder (even with case/whitespace variant of node ID)
        delete_virtual_folder_for_owner(
            &db,
            "RootA/Sub2",
            &format!("  {}  ", peer_a.to_ascii_uppercase()),
        )
        .unwrap();
        assert!(!list_virtual_folders(&db).unwrap().contains(&"RootA/Sub2".to_string()));

        // 4. Legacy NULL-owner row: rejected remotely, allowed locally
        create_virtual_folder(&db, "LegacyFolder").unwrap();
        assert!(delete_virtual_folder_for_owner(&db, "LegacyFolder", &peer_a).is_err());
        assert!(list_virtual_folders(&db).unwrap().contains(&"LegacyFolder".to_string()));
        delete_virtual_folder(&db, "LegacyFolder").unwrap();
        assert!(!list_virtual_folders(&db).unwrap().contains(&"LegacyFolder".to_string()));
    }

    #[test]
    fn uppercase_hashes_match_lowercase_policies_and_are_rejected_in_remote_ingest() {
        let (_dir, db) = make_db();
        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();
        let attacker_id = iroh::SecretKey::generate().public().to_string();

        // 1. Local blocklist matches uppercase lookup and blocks uppercase upsert
        let blocked_lower = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let blocked_upper = blocked_lower.to_ascii_uppercase();
        block_blob(&db, blocked_lower, Some("harmful")).unwrap();
        assert!(is_blob_blocked(&db, &blocked_upper).unwrap());
        upsert_remote_catalog_blob(
            &db,
            &blocked_upper,
            Some("Course/evil.pdf"),
            100,
            Some(&attacker_id),
            Some(&attacker_id),
        )
        .unwrap();
        assert!(get_blob(&db, blocked_lower).unwrap().is_none());
        assert!(!is_blob_authorized_for_serving(&db, &blocked_upper).unwrap());

        // 2. Deletion tombstone matches uppercase lookup and blocks uppercase upsert
        let tomb_lower = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let tomb_upper = tomb_lower.to_ascii_uppercase();
        upsert_blob(&db, tomb_lower, Some("Course/deleted.pdf"), 100, false, Some(&owner_id)).unwrap();
        let now = now_unix();
        let valid_tombstone =
            DeletionTombstone::create_signed(tomb_lower.to_string(), owner_id.clone(), now, &owner_sk);
        assert!(record_deletion_tombstone(&db, &valid_tombstone).unwrap());
        assert!(is_blob_tombstoned(&db, &tomb_upper).unwrap());
        assert!(get_tombstone(&db, &tomb_upper).unwrap().is_some());
        upsert_remote_catalog_blob(
            &db,
            &tomb_upper,
            Some("Course/deleted.pdf"),
            100,
            Some(&attacker_id),
            Some(&attacker_id),
        )
        .unwrap();
        assert!(get_blob(&db, tomb_lower).unwrap().is_none());

        // Uppercase tombstone itself must be rejected (both remote and local)
        let upper_tombstone =
            DeletionTombstone::create_signed(tomb_upper.clone(), owner_id.clone(), now + 1, &owner_sk);
        assert!(!record_deletion_tombstone(&db, &upper_tombstone).unwrap());
        assert!(!record_deletion_tombstone_local(&db, &upper_tombstone).unwrap());

        // 3. Quarantine, non-owner overwrite protection, votes, seeds, ratings, stars, and receipts
        // Switch to private swarm so 5-report quarantine quorum is enforced for this test.
        db.switch_network("private-uppercase-policy-test").unwrap();
        let file_lower = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let file_upper = file_lower.to_ascii_uppercase();
        upsert_blob(&db, file_lower, Some("Course/notes.pdf"), 256, false, Some(&owner_id)).unwrap();
        assert_eq!(get_blob(&db, &file_upper).unwrap().unwrap().hash, file_lower);

        // Non-owner uppercase upsert must not overwrite existing lowercase record
        upsert_remote_catalog_blob(
            &db,
            &file_upper,
            Some("Course/hijacked.pdf"),
            999,
            Some(&attacker_id),
            Some(&attacker_id),
        )
        .unwrap();
        let rec = get_blob(&db, file_lower).unwrap().unwrap();
        assert_eq!(rec.name.as_deref(), Some("Course/notes.pdf"));
        assert_eq!(rec.owner_node_id.as_deref(), Some(owner_id.as_str()));

        // Trigger quarantine on lowercase hash and verify uppercase lookup matches
        for _ in 0..5 {
            let reporter = iroh::SecretKey::generate().public().to_string();
            report_dangerous(&db, file_lower, &reporter, Some("malware")).unwrap();
        }
        assert!(is_quarantined(&db, &file_upper).unwrap());
        assert!(get_quarantine_info(&db, &file_upper).unwrap().is_quarantined);
        assert!(!is_blob_authorized_for_serving(&db, &file_upper).unwrap());

        // Votes, seeds, ratings, stars, and seeding receipts normalize uppercase hashes
        assert_eq!(cast_delete_vote(&db, &file_upper, &attacker_id).unwrap(), 1);
        assert_eq!(get_delete_votes(&db, file_lower).unwrap().len(), 1);
        assert_eq!(cast_keep_vote(&db, &file_upper, &owner_id).unwrap(), 1);
        assert_eq!(get_keep_votes(&db, file_lower).unwrap().len(), 1);
        record_peer_seed(&db, &file_upper, &attacker_id).unwrap();
        assert_eq!(get_seed_count(&db, file_lower, Some(&owner_id), false).unwrap(), 1);
        rate_file(&db, &file_upper, &attacker_id, -1).unwrap();
        assert_eq!(get_file_ratings(&db, file_lower).unwrap(), (0, 1, -1));
        assert!(toggle_star(&db, &file_upper).unwrap());
        assert!(is_starred(&db, file_lower).unwrap());
        store_seeding_receipt(&db, &file_upper, &owner_id, &attacker_id, 256, now, "aabbcc").unwrap();

        // 4. ingest_remote_catalog_batch rejects uppercase hashes outright
        let batch_upper = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD";
        let upper_rec = BlobRecord {
            hash: batch_upper.to_string(),
            name: Some("Course/upper.pdf".to_string()),
            size_bytes: 128,
            owner_node_id: Some(attacker_id.clone()),
            ..Default::default()
        };
        ingest_remote_catalog_batch(&db, vec![upper_rec], Some(&attacker_id)).unwrap();
        assert!(get_blob(&db, &batch_upper.to_ascii_lowercase()).unwrap().is_none());
    }

    #[test]
    fn remote_catalog_owner_cap_counts_mixed_case_and_padded_legacy_rows() {
        let owner_id = iroh::SecretKey::generate().public().to_string();
        let sender_id = iroh::SecretKey::generate().public().to_string();
        let upper_padded = format!("  {}  ", owner_id.to_ascii_uppercase());
        let mixed_padded = format!(
            " {}{} ",
            owner_id[..16].to_ascii_uppercase(),
            &owner_id[16..]
        );

        let seed_legacy_rows = |db: &Database, base_idx: usize, count: i64| {
            let conn = db.lock();
            for i in 0..count {
                let legacy_owner = if i % 2 == 0 {
                    upper_padded.as_str()
                } else {
                    mixed_padded.as_str()
                };
                let hash = make_test_blob_hash(base_idx + i as usize);
                conn.execute(
                    "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at)
                     VALUES(?1, ?2, 128, 1, 0, ?3, 0)",
                    params![hash, format!("Legacy/file_{i}.pdf"), legacy_owner],
                )
                .unwrap();
            }
        };

        // 1. Live single-record path (upsert_remote_catalog_blob -> upsert_blob_internal)
        let (_dir1, db1) = make_db();
        seed_legacy_rows(&db1, 60_000, MAX_UNCACHED_PER_OWNER - 1);

        let live_ok_hash = make_test_blob_hash(61_000);
        let live_blocked_hash = make_test_blob_hash(61_001);
        upsert_remote_catalog_blob(
            &db1,
            &live_ok_hash,
            Some("Legacy/live_ok.pdf"),
            256,
            Some(&owner_id),
            Some(&sender_id),
        )
        .unwrap();
        upsert_remote_catalog_blob(
            &db1,
            &live_blocked_hash,
            Some("Legacy/live_blocked.pdf"),
            256,
            Some(&owner_id),
            Some(&sender_id),
        )
        .unwrap();

        assert!(
            get_blob(&db1, &live_ok_hash).unwrap().is_some(),
            "500th uncached row for owner should be accepted"
        );
        assert!(
            get_blob(&db1, &live_blocked_hash).unwrap().is_none(),
            "501st uncached row must be rejected when legacy mixed-case/padded rows already count toward MAX_UNCACHED_PER_OWNER"
        );
        assert_eq!(count_uncached_rows(&db1), MAX_UNCACHED_PER_OWNER);

        // 2. Bulk batch ingestion path (ingest_remote_catalog_batch)
        let (_dir2, db2) = make_db();
        let sender_id_2 = iroh::SecretKey::generate().public().to_string();
        seed_legacy_rows(&db2, 70_000, MAX_UNCACHED_PER_OWNER - 1);

        let batch_ok_hash = make_test_blob_hash(71_000);
        let batch_blocked_hash = make_test_blob_hash(71_001);
        let batch = vec![
            BlobRecord {
                hash: batch_ok_hash.clone(),
                name: Some("Legacy/batch_ok.pdf".to_string()),
                size_bytes: 256,
                owner_node_id: Some(owner_id.clone()),
                is_cached: false,
                ..Default::default()
            },
            BlobRecord {
                hash: batch_blocked_hash.clone(),
                name: Some("Legacy/batch_blocked.pdf".to_string()),
                size_bytes: 256,
                owner_node_id: Some(owner_id.clone()),
                is_cached: false,
                ..Default::default()
            },
        ];
        ingest_remote_catalog_batch(&db2, batch, Some(&sender_id_2)).unwrap();

        assert!(
            get_blob(&db2, &batch_ok_hash).unwrap().is_some(),
            "500th uncached row in batch for owner should be accepted"
        );
        assert!(
            get_blob(&db2, &batch_blocked_hash).unwrap().is_none(),
            "501st uncached row in batch must be rejected when legacy mixed-case/padded rows already count toward MAX_UNCACHED_PER_OWNER"
        );
        assert_eq!(count_uncached_rows(&db2), MAX_UNCACHED_PER_OWNER);
    }

    fn encode_base32_nopad_test(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        for &b in bytes {
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(ALPHABET[((acc >> bits) & 0x1F) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHABET[((acc << (5 - bits)) & 0x1F) as usize] as char);
        }
        out
    }

    #[test]
    fn tombstone_cap_enforced_across_base32_and_uppercase_in_single_and_batch_ingest() {
        let (_dir, db) = make_db();
        let now = now_unix();

        // 1. A base32-encoded owner_node_id under the cap verifies and is stored canonically.
        let fresh_key = iroh::SecretKey::generate();
        let fresh_pub = fresh_key.public();
        let fresh_canon = fresh_pub.to_string();
        let fresh_base32 = encode_base32_nopad_test(fresh_pub.as_bytes());
        assert_ne!(fresh_canon, fresh_base32);
        let base32_hash = format!("c{:063x}", 0);
        upsert_blob(&db, &base32_hash, Some("fresh_b32.pdf"), 1024, false, Some(&fresh_canon))
            .unwrap();
        let base32_t = DeletionTombstone::create_signed(
            base32_hash.clone(),
            fresh_base32,
            now,
            &fresh_key,
        );
        assert!(base32_t.verify());
        assert!(record_deletion_tombstone(&db, &base32_t).unwrap());
        let stored_fresh = get_tombstone(&db, &base32_hash).unwrap().unwrap();
        assert_eq!(stored_fresh.owner_node_id, fresh_canon);

        // 2. Fill 200 lowercase-hex tombstones for a peer, then verify 201st base32 and uppercase-hex
        // tombstones from the same key are rejected by both single and batch ingestion.
        let peer_key = iroh::SecretKey::generate();
        let peer_pub = peer_key.public();
        let peer_canon = peer_pub.to_string();
        let peer_base32 = encode_base32_nopad_test(peer_pub.as_bytes());
        let peer_upper = peer_canon.to_ascii_uppercase();

        for i in 0..200usize {
            let h = format!("d{:063x}", i);
            upsert_blob(&db, &h, Some(&format!("peer_{i}.pdf")), 1024, false, Some(&peer_canon))
                .unwrap();
            let t = DeletionTombstone::create_signed(h, peer_canon.clone(), now, &peer_key);
            assert!(record_deletion_tombstone(&db, &t).unwrap());
        }

        let h_201_b32 = format!("d{:063x}", 201);
        upsert_blob(&db, &h_201_b32, Some("peer_201_b32.pdf"), 1024, false, Some(&peer_canon))
            .unwrap();
        let t_201_b32 =
            DeletionTombstone::create_signed(h_201_b32.clone(), peer_base32, now, &peer_key);
        assert!(t_201_b32.verify());
        assert!(
            !record_deletion_tombstone(&db, &t_201_b32).unwrap(),
            "201st base32 tombstone from same key must be rejected by record_deletion_tombstone"
        );
        let batch_b32 = ingest_remote_tombstones_batch(&db, vec![t_201_b32]).unwrap();
        assert!(
            batch_b32.is_empty(),
            "201st base32 tombstone from same key must be rejected by ingest_remote_tombstones_batch"
        );
        assert!(!is_blob_tombstoned(&db, &h_201_b32).unwrap());

        let h_201_upper = format!("d{:063x}", 202);
        upsert_blob(&db, &h_201_upper, Some("peer_201_upper.pdf"), 1024, false, Some(&peer_canon))
            .unwrap();
        let t_201_upper =
            DeletionTombstone::create_signed(h_201_upper.clone(), peer_upper, now, &peer_key);
        assert!(
            !record_deletion_tombstone(&db, &t_201_upper).unwrap(),
            "201st uppercase-hex tombstone from same key must be rejected by record_deletion_tombstone"
        );
        let batch_upper = ingest_remote_tombstones_batch(&db, vec![t_201_upper]).unwrap();
        assert!(
            batch_upper.is_empty(),
            "201st uppercase-hex tombstone from same key must be rejected by ingest_remote_tombstones_batch"
        );
        assert!(!is_blob_tombstoned(&db, &h_201_upper).unwrap());
    }

    #[test]
    fn tombstone_blocks_newer_cross_owner_overwrite_preserves_same_owner_updates_and_local_override() {
        let (_dir, db) = make_db();
        let owner_key = iroh::SecretKey::generate();
        let owner_id = owner_key.public().to_string();
        let other_key = iroh::SecretKey::generate();
        let other_id = other_key.public().to_string();

        let hash = "e111111111111111111111111111111111111111111111111111111111111111";
        upsert_blob(&db, hash, Some("owner_file.pdf"), 1024, false, Some(&owner_id)).unwrap();
        let now = now_unix();
        let owner_t1 =
            DeletionTombstone::create_signed(hash.to_string(), owner_id.clone(), now - 60, &owner_key);
        assert!(record_deletion_tombstone(&db, &owner_t1).unwrap());

        // 1. Second peer with a NEWER timestamp must be rejected by both single and batch paths.
        let other_newer =
            DeletionTombstone::create_signed(hash.to_string(), other_id.clone(), now, &other_key);
        assert!(other_newer.verify());
        assert!(!record_deletion_tombstone(&db, &other_newer).unwrap());
        assert!(ingest_remote_tombstones_batch(&db, vec![other_newer]).unwrap().is_empty());

        let stored = get_tombstone(&db, hash).unwrap().unwrap();
        assert_eq!(stored.owner_node_id, owner_id);
        assert_eq!(stored.deleted_at, now - 60);
        assert_eq!(stored.signature, owner_t1.signature);
        assert!(stored.verify());

        // 2. Same owner with a NEWER timestamp updates deleted_at + signature atomically.
        let owner_t2 =
            DeletionTombstone::create_signed(hash.to_string(), owner_id.clone(), now - 10, &owner_key);
        assert!(record_deletion_tombstone(&db, &owner_t2).unwrap());
        let stored_updated = get_tombstone(&db, hash).unwrap().unwrap();
        assert_eq!(stored_updated.owner_node_id, owner_id);
        assert_eq!(stored_updated.deleted_at, now - 10);
        assert_eq!(stored_updated.signature, owner_t2.signature);
        assert!(stored_updated.verify());

        // 3. Same owner with an OLDER timestamp must NOT downgrade deleted_at or signature.
        let owner_older =
            DeletionTombstone::create_signed(hash.to_string(), owner_id.clone(), now - 120, &owner_key);
        assert!(record_deletion_tombstone(&db, &owner_older).unwrap());
        let stored_after_older = get_tombstone(&db, hash).unwrap().unwrap();
        assert_eq!(stored_after_older.deleted_at, now - 10);
        assert_eq!(stored_after_older.signature, owner_t2.signature);
        assert!(stored_after_older.verify());

        // 4. Local-origin deletion still overrides a stale remote tombstone from another owner.
        let local_override =
            DeletionTombstone::create_signed(hash.to_string(), other_id.clone(), now - 20, &other_key);
        assert!(record_deletion_tombstone_local(&db, &local_override).unwrap());
        let stored_local = get_tombstone(&db, hash).unwrap().unwrap();
        assert_eq!(stored_local.owner_node_id, other_id);
        assert_eq!(stored_local.deleted_at, now - 20);
        assert_eq!(stored_local.signature, local_override.signature);
        assert!(stored_local.verify());
    }

    #[test]
    fn virtual_folder_binary_range_isolates_case_variants_across_all_helpers() {
        let (_dir, db) = make_db();
        let peer_a_sk = iroh::SecretKey::generate();
        let peer_a = peer_a_sk.public().to_string();
        let peer_b = iroh::SecretKey::generate().public().to_string();

        assert_eq!(
            folder_child_range("math"),
            ("math/".to_string(), "math0".to_string())
        );

        // 1. check_folder_empty: empty `math` succeeds when `Math/file.pdf` exists.
        let upper_hash = "f111111111111111111111111111111111111111111111111111111111111111";
        upsert_blob(&db, upper_hash, Some("Math/file.pdf"), 128, false, Some(&peer_b)).unwrap();
        assert!(check_folder_empty(&db, "math").is_ok());
        assert!(check_folder_empty(&db, "Math").is_err());

        // 2. delete_virtual_folder_for_owner:
        //    Peer A deletes `math` while Peer B owns `Math/Sub` and `Math/file.pdf`.
        create_virtual_folder_with_limits(&db, "math", Some(&peer_a), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "Math/Sub", Some(&peer_b), None, None).unwrap();
        delete_virtual_folder_for_owner(&db, "math", &peer_a).unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"math".to_string()));
        assert!(folders.contains(&"Math".to_string()));
        assert!(folders.contains(&"Math/Sub".to_string()));
        assert!(get_blob(&db, upper_hash).unwrap().is_some());

        //    When Peer A owns both `math` and `Math/SameOwnerSub`, deleting `math` preserves `Math/SameOwnerSub`.
        create_virtual_folder_with_limits(&db, "math", Some(&peer_a), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "Math/SameOwnerSub", Some(&peer_a), None, None)
            .unwrap();
        delete_virtual_folder_for_owner(&db, "math", &peer_a).unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"math".to_string()));
        assert!(folders.contains(&"Math/SameOwnerSub".to_string()));

        // 3. delete_virtual_folder_cascade:
        //    Deletes `math` and `math/child`, preserves `Math`, `Math/child`, and boundary siblings (`math0`, `math-2`, `math_2`).
        create_virtual_folder(&db, "math/child").unwrap();
        create_virtual_folder(&db, "Math/child").unwrap();
        create_virtual_folder(&db, "math0/child").unwrap();
        create_virtual_folder(&db, "math-2/child").unwrap();
        create_virtual_folder(&db, "math_2/child").unwrap();
        delete_virtual_folder_cascade(&db, "math").unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"math".to_string()));
        assert!(!folders.contains(&"math/child".to_string()));
        assert!(folders.contains(&"Math".to_string()));
        assert!(folders.contains(&"Math/child".to_string()));
        assert!(folders.contains(&"math0".to_string()));
        assert!(folders.contains(&"math0/child".to_string()));
        assert!(folders.contains(&"math-2/child".to_string()));
        assert!(folders.contains(&"math_2/child".to_string()));

        // 4. delete_virtual_folder_recursive:
        //    Deletes and tombstones only files under `math/`, preserves `Math/file.pdf` (owned by foreign peer B)
        //    and does not fail on foreign files under `Math/`.
        let lower_hash = "f222222222222222222222222222222222222222222222222222222222222222";
        create_virtual_folder(&db, "math/sub").unwrap();
        upsert_blob(&db, lower_hash, Some("math/sub/notes.pdf"), 256, false, Some(&peer_a))
            .unwrap();

        let (deleted_hashes, tombstones) =
            delete_virtual_folder_recursive(&db, "math", Some(&peer_a), Some(&peer_a_sk)).unwrap();
        assert_eq!(deleted_hashes, vec![lower_hash.to_string()]);
        assert_eq!(tombstones.len(), 1);
        assert_eq!(tombstones[0].hash, lower_hash);
        assert!(get_blob(&db, lower_hash).unwrap().is_none());
        assert!(is_blob_tombstoned(&db, lower_hash).unwrap());

        assert!(get_blob(&db, upper_hash).unwrap().is_some());
        assert!(!is_blob_tombstoned(&db, upper_hash).unwrap());
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"math".to_string()));
        assert!(!folders.contains(&"math/sub".to_string()));
        assert!(folders.contains(&"Math".to_string()));
        assert!(folders.contains(&"Math/child".to_string()));
    }

    #[test]
    fn virtual_folder_binary_range_matches_literal_special_characters_without_wildcard_expansion() {
        let (_dir, db) = make_db();
        let peer_a_sk = iroh::SecretKey::generate();
        let peer_a = peer_a_sk.public().to_string();

        // Literal `%`, `_`, and `\` (backslash-bearing sibling row) must never expand as wildcards.
        create_virtual_folder_with_limits(&db, "100%/sub", Some(&peer_a), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "1000/sub", Some(&peer_a), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "a_b/sub", Some(&peer_a), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "aXb/sub", Some(&peer_a), None, None).unwrap();
        {
            // Insert a legacy/raw row containing a literal backslash to verify `\` is matched literally.
            let conn = db.lock();
            let now = now_unix();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
                params![r"esc\dir", now, &peer_a],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
                params![r"esc\dir/child", now, &peer_a],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
                params!["escXdir/child", now, &peer_a],
            )
            .unwrap();
        }

        let h_1000 = "e211111111111111111111111111111111111111111111111111111111111111";
        let h_axb = "e222222222222222222222222222222222222222222222222222222222222222";
        let h_a_b = "e233333333333333333333333333333333333333333333333333333333333333";
        let h_bs = "e244444444444444444444444444444444444444444444444444444444444444";
        upsert_blob(&db, h_1000, Some("1000/sub/file.pdf"), 64, false, Some(&peer_a)).unwrap();
        upsert_blob(&db, h_axb, Some("aXb/sub/file.pdf"), 64, false, Some(&peer_a)).unwrap();
        upsert_blob(&db, h_a_b, Some("a_b/sub/file.pdf"), 64, false, Some(&peer_a)).unwrap();
        upsert_blob(&db, h_bs, Some(r"esc\dir/child/file.pdf"), 64, false, Some(&peer_a)).unwrap();

        // `100%` is empty even though `1000/sub/file.pdf` exists.
        assert!(check_folder_empty(&db, "100%").is_ok());
        delete_virtual_folder_for_owner(&db, "100%", &peer_a).unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"100%".to_string()));
        assert!(!folders.contains(&"100%/sub".to_string()));
        assert!(folders.contains(&"1000/sub".to_string()));
        assert!(get_blob(&db, h_1000).unwrap().is_some());

        // Deleting `a_b` recursively deletes only `a_b/sub/file.pdf`, preserving `aXb/sub/file.pdf`.
        assert!(check_folder_empty(&db, "a_b").is_err());
        let (deleted_hashes, _) =
            delete_virtual_folder_recursive(&db, "a_b", Some(&peer_a), Some(&peer_a_sk)).unwrap();
        assert_eq!(deleted_hashes, vec![h_a_b.to_string()]);
        assert!(get_blob(&db, h_a_b).unwrap().is_none());
        assert!(get_blob(&db, h_axb).unwrap().is_some());
        let folders = list_virtual_folders(&db).unwrap();
        assert!(!folders.contains(&"a_b".to_string()));
        assert!(!folders.contains(&"a_b/sub".to_string()));
        assert!(folders.contains(&"aXb/sub".to_string()));

        // Literal `\` range bounds match `esc\dir/child` and NOT `escXdir/child`.
        let (bs_start, bs_end) = folder_child_range(r"esc\dir");
        assert_eq!(bs_start, r"esc\dir/");
        assert_eq!(bs_end, r"esc\dir0");
        {
            let conn = db.lock();
            let matched: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM virtual_folders WHERE path >= ?1 AND path < ?2",
                    params![bs_start, bs_end],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(matched, 1);
        }
        // Deleting `esc` must not touch `esc\dir` or `escXdir/child`.
        delete_virtual_folder_cascade(&db, "esc").unwrap();
        let folders = list_virtual_folders(&db).unwrap();
        assert!(folders.contains(&r"esc\dir".to_string()));
        assert!(folders.contains(&r"esc\dir/child".to_string()));
        assert!(folders.contains(&"escXdir/child".to_string()));
        assert!(get_blob(&db, h_bs).unwrap().is_some());
    }

    #[test]
    fn tombstone_global_cap_blocks_ephemeral_key_flood_preserves_local_and_same_owner_refresh() {
        let (_dir, db) = make_db();
        let now = now_unix();

        // 0. Verify idx_deleted_blobs_deleted_at index exists and is used by list_tombstones_limited
        {
            let conn = db.lock();
            let plan: String = conn
                .query_row(
                    "EXPLAIN QUERY PLAN
                     SELECT hash, owner_node_id, deleted_at, signature
                     FROM deleted_blobs
                     ORDER BY deleted_at DESC, hash ASC
                     LIMIT 500",
                    [],
                    |r| r.get::<_, String>(3),
                )
                .unwrap();
            assert!(
                plan.contains("idx_deleted_blobs_deleted_at"),
                "Expected list_tombstones_limited to use idx_deleted_blobs_deleted_at, got plan: {plan}"
            );
        }

        // 1. Record a local-origin tombstone before the remote flood
        let local_key = iroh::SecretKey::generate();
        let local_id = local_key.public().to_string();
        let local_hash_before = format!("a0{:062x}", 1);
        upsert_blob(&db, &local_hash_before, Some("local_before.pdf"), 512, false, Some(&local_id))
            .unwrap();
        let local_t_before = DeletionTombstone::create_signed(
            local_hash_before.clone(),
            local_id.clone(),
            now - 100,
            &local_key,
        );
        assert!(record_deletion_tombstone_local(&db, &local_t_before).unwrap());

        // 2. Flood MAX_REMOTE_TOMBSTONES_TOTAL remote tombstones by cycling ephemeral Ed25519 keys.
        //    First 24 keys * 200 = 4800 via batch ingestion; 25th key * 200 = 200 via single-tombstone path.
        let batch_keys = (MAX_REMOTE_TOMBSTONES_TOTAL / MAX_REMOTE_TOMBSTONES_PER_OWNER) as usize - 1;
        let per_key = MAX_REMOTE_TOMBSTONES_PER_OWNER as usize;
        let mut seq: usize = 0;

        for _ in 0..batch_keys {
            let eph_key = iroh::SecretKey::generate();
            let eph_id = eph_key.public().to_string();
            let mut records = Vec::with_capacity(per_key);
            let mut tombstones = Vec::with_capacity(per_key);
            for _ in 0..per_key {
                seq += 1;
                let h = format!("f{:063x}", seq);
                records.push(BlobRecord {
                    hash: h.clone(),
                    name: Some(format!("flood_{seq}.pdf")),
                    size_bytes: 128,
                    owner_node_id: Some(eph_id.clone()),
                    ..Default::default()
                });
                tombstones.push(DeletionTombstone::create_signed(
                    h,
                    eph_id.clone(),
                    now - 50,
                    &eph_key,
                ));
            }
            ingest_remote_catalog_batch(&db, records, Some(&eph_id)).unwrap();
            let accepted = ingest_remote_tombstones_batch(&db, tombstones).unwrap();
            assert_eq!(accepted.len(), per_key);
        }

        // Fill the final 200 slots via upsert_remote_catalog_blob + record_deletion_tombstone
        let last_key = iroh::SecretKey::generate();
        let last_id = last_key.public().to_string();
        let mut last_recorded_hash = String::new();
        for _ in 0..per_key {
            seq += 1;
            let h = format!("f{:063x}", seq);
            upsert_remote_catalog_blob(
                &db,
                &h,
                Some(&format!("flood_{seq}.pdf")),
                128,
                Some(&last_id),
                Some(&last_id),
            )
            .unwrap();
            let t = DeletionTombstone::create_signed(h.clone(), last_id.clone(), now - 40, &last_key);
            assert!(record_deletion_tombstone(&db, &t).unwrap());
            last_recorded_hash = h;
        }

        let count_remote = || -> i64 {
            let conn = db.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM deleted_blobs WHERE is_local_origin = 0",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count_remote(), MAX_REMOTE_TOMBSTONES_TOTAL);

        // 3. A brand-new ephemeral keypair must be rejected by both single and batch paths at the global cap.
        let overflow_key = iroh::SecretKey::generate();
        let overflow_id = overflow_key.public().to_string();
        let overflow_single_hash = format!("f{:063x}", seq + 1);
        upsert_remote_catalog_blob(
            &db,
            &overflow_single_hash,
            Some("overflow_single.pdf"),
            128,
            Some(&overflow_id),
            Some(&overflow_id),
        )
        .unwrap();
        let overflow_single_t = DeletionTombstone::create_signed(
            overflow_single_hash.clone(),
            overflow_id.clone(),
            now - 10,
            &overflow_key,
        );
        assert!(
            !record_deletion_tombstone(&db, &overflow_single_t).unwrap(),
            "Single remote tombstone must be rejected once MAX_REMOTE_TOMBSTONES_TOTAL is reached"
        );
        assert!(!is_blob_tombstoned(&db, &overflow_single_hash).unwrap());

        let overflow_batch_hash = format!("f{:063x}", seq + 2);
        upsert_remote_catalog_blob(
            &db,
            &overflow_batch_hash,
            Some("overflow_batch.pdf"),
            128,
            Some(&overflow_id),
            Some(&overflow_id),
        )
        .unwrap();
        let overflow_batch_t = DeletionTombstone::create_signed(
            overflow_batch_hash.clone(),
            overflow_id.clone(),
            now - 10,
            &overflow_key,
        );
        let overflow_accepted = ingest_remote_tombstones_batch(&db, vec![overflow_batch_t]).unwrap();
        assert!(
            overflow_accepted.is_empty(),
            "Batch remote tombstone must be rejected once MAX_REMOTE_TOMBSTONES_TOTAL is reached"
        );
        assert!(!is_blob_tombstoned(&db, &overflow_batch_hash).unwrap());
        assert_eq!(count_remote(), MAX_REMOTE_TOMBSTONES_TOTAL);

        // 4. Same-owner timestamp refresh on an already-stored tombstone must still succeed at the cap.
        let refresh_single = DeletionTombstone::create_signed(
            last_recorded_hash.clone(),
            last_id.clone(),
            now - 20,
            &last_key,
        );
        assert!(
            record_deletion_tombstone(&db, &refresh_single).unwrap(),
            "Same-owner refresh must bypass global remote tombstone cap"
        );
        assert_eq!(
            get_tombstone(&db, &last_recorded_hash).unwrap().unwrap().deleted_at,
            now - 20
        );
        let refresh_batch = DeletionTombstone::create_signed(
            last_recorded_hash.clone(),
            last_id.clone(),
            now - 5,
            &last_key,
        );
        let refreshed = ingest_remote_tombstones_batch(&db, vec![refresh_batch]).unwrap();
        assert_eq!(refreshed, vec![last_recorded_hash.clone()]);
        assert_eq!(
            get_tombstone(&db, &last_recorded_hash).unwrap().unwrap().deleted_at,
            now - 5
        );
        assert_eq!(count_remote(), MAX_REMOTE_TOMBSTONES_TOTAL);

        // 5. Local-origin deletions must remain intact and continue to succeed even at the remote cap.
        assert!(is_blob_tombstoned(&db, &local_hash_before).unwrap());
        let local_hash_after = format!("a0{:062x}", 2);
        upsert_blob(&db, &local_hash_after, Some("local_after.pdf"), 512, false, Some(&local_id))
            .unwrap();
        let local_t_after = DeletionTombstone::create_signed(
            local_hash_after.clone(),
            local_id.clone(),
            now,
            &local_key,
        );
        assert!(
            record_deletion_tombstone_local(&db, &local_t_after).unwrap(),
            "Local-origin deletion must succeed even when global remote tombstone cap is reached"
        );
        assert!(is_blob_tombstoned(&db, &local_hash_after).unwrap());
        assert_eq!(count_remote(), MAX_REMOTE_TOMBSTONES_TOTAL);
    }

    #[test]
    fn rate_file_enforces_per_hash_and_global_caps_and_allows_updates_and_local_priority() {
        let (_dir, db) = make_db();
        let h1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        upsert_blob(&db, h1, Some("doc1.pdf"), 100, false, None).unwrap();
        upsert_blob(&db, h2, Some("doc2.pdf"), 100, false, None).unwrap();

        // Fill h1 up to per-hash cap = 2 (global cap = 3)
        rate_file_with_limits(&db, h1, "peer_1", 1, 2, 3, false).unwrap();
        rate_file_with_limits(&db, h1, "peer_2", -1, 2, 3, false).unwrap();

        // 3rd distinct remote voter on h1 is rejected by per-hash cap
        assert!(rate_file_with_limits(&db, h1, "peer_3", 1, 2, 3, false).is_err());

        // Existing voter can update their rating even at per-hash cap
        rate_file_with_limits(&db, h1, "peer_2", 1, 2, 3, false).unwrap();
        assert_eq!(get_file_ratings(&db, h1).unwrap(), (2, 0, 2));

        // Fill h2 with 1 voter -> global cap = 3 is now reached
        rate_file_with_limits(&db, h2, "peer_4", 1, 2, 3, false).unwrap();
        // New remote voter on h2 is rejected by global cap
        assert!(rate_file_with_limits(&db, h2, "peer_5", 1, 2, 3, false).is_err());

        // Local user can still rate h1 when at per-hash & global cap (evicts oldest non-local row)
        rate_file_with_limits(&db, h1, "local_me", -1, 2, 3, true).unwrap();
        let total_rows: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM file_ratings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_rows, 3);
        let h1_rows: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM file_ratings WHERE hash = ?1",
                params![h1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h1_rows, 2);

        // Withdrawal (rating == 0) is allowed even at cap and frees a slot
        rate_file_with_limits(&db, h1, "local_me", 0, 2, 3, false).unwrap();
        rate_file_with_limits(&db, h1, "peer_6", 1, 2, 3, false).unwrap();
        assert_eq!(get_file_ratings(&db, h1).unwrap(), (2, 0, 2));
    }

    #[test]
    fn report_dangerous_prunes_expired_and_enforces_caps_and_local_priority() {
        let (_dir, db) = make_db();
        let h1 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let h2 = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        upsert_blob(&db, h1, Some("suspect1.pdf"), 100, false, None).unwrap();
        upsert_blob(&db, h2, Some("suspect2.pdf"), 100, false, None).unwrap();

        // Seed 2 expired reports (> 1 hour old) directly in SQLite
        let expired_ts = now_unix() - QUARANTINE_REPORT_WINDOW_SECS - 10;
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                 VALUES(?1, 'old_1', ?2, 'stale_1'), (?1, 'old_2', ?2, 'stale_2')",
                params![h1, expired_ts],
            )
            .unwrap();
        }

        // Calling report_dangerous prunes expired rows before checking per-hash cap (cap = 2)
        report_dangerous_with_limits(&db, h1, "rep_1", Some("spam"), 2, 3, false).unwrap();
        report_dangerous_with_limits(&db, h1, "rep_2", Some("phishing"), 2, 3, false).unwrap();

        let h1_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1",
                params![h1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h1_count, 2, "expired rows should have been pruned");

        // 3rd distinct remote reporter on h1 is rejected by per-hash cap
        assert!(
            report_dangerous_with_limits(&db, h1, "rep_3", Some("extra"), 2, 3, false).is_err()
        );

        // Existing reporter can update their report even at cap
        report_dangerous_with_limits(&db, h1, "rep_2", Some("updated_reason"), 2, 3, false)
            .unwrap();

        // Fill global cap = 3 via h2
        report_dangerous_with_limits(&db, h2, "rep_4", Some("malware"), 2, 3, false).unwrap();
        // New remote reporter on h2 is rejected by global cap
        assert!(
            report_dangerous_with_limits(&db, h2, "rep_5", Some("malware"), 2, 3, false).is_err()
        );

        // Local user report succeeds even at cap by evicting oldest non-local row
        report_dangerous_with_limits(&db, h1, "local_me", Some("local_reason"), 2, 3, true)
            .unwrap();
        let total_rows: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM quarantine_reports", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_rows, 3);
    }

    #[test]
    fn expired_quarantine_reports_do_not_block_rate_file_clearance() {
        let (_dir, db) = make_db();
        let hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        upsert_blob(&db, hash, Some("cleared.pdf"), 100, false, None).unwrap();

        let now = now_unix();
        let quarantined_at = now - 60;
        let expires_at = quarantined_at + QUARANTINE_DURATION_SECS;
        // Reports predating the quarantine trigger window (older than quarantined_at - 1h)
        let ancient_ts = quarantined_at - QUARANTINE_REPORT_WINDOW_SECS - 30;
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                params![expires_at, hash],
            )
            .unwrap();
            for i in 0..5 {
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                     VALUES(?1, ?2, ?3, 'ancient report')",
                    params![hash, format!("old_rep_{i}"), ancient_ts],
                )
                .unwrap();
            }
        }

        // Below quorum (< 5 post-quarantine upvotes) must NOT clear quarantine even with 0 triggering reports
        for i in 1..QUARANTINE_CLEAR_MIN_VOTES {
            rate_file(&db, hash, &format!("clear_voter_{i}"), 1).unwrap();
            assert!(
                is_quarantined(&db, hash).unwrap(),
                "fewer than {QUARANTINE_CLEAR_MIN_VOTES} post-quarantine upvotes must not clear quarantine"
            );
        }

        // Reaching quorum (5 post-quarantine upvotes) with 0 triggering reports clears quarantine (5/5 = 100% >= 80%)
        rate_file(&db, hash, "clear_voter_quorum", 1).unwrap();
        assert!(
            !is_quarantined(&db, hash).unwrap(),
            "ancient reports predating quarantine window must not block quorum clearance"
        );
    }

    #[test]
    fn delete_blob_and_delete_blob_tx_cleanup_ratings_and_quarantine_reports() {
        let (_dir, db) = make_db();
        let h1 = "1111111111111111111111111111111111111111111111111111111111111112";
        let h2 = "2222222222222222222222222222222222222222222222222222222222222223";
        upsert_blob(&db, h1, Some("del1.pdf"), 100, false, None).unwrap();
        upsert_blob(&db, h2, Some("del2.pdf"), 100, false, None).unwrap();

        rate_file(&db, h1, "voter_a", 1).unwrap();
        report_dangerous(&db, h1, "rep_a", Some("bad")).unwrap();
        rate_file(&db, h2, "voter_b", -1).unwrap();
        report_dangerous(&db, h2, "rep_b", Some("worse")).unwrap();

        // 1. delete_blob removes associated ratings & quarantine reports for h1 only
        delete_blob(&db, h1).unwrap();
        {
            let conn = db.lock();
            let r1: i64 = conn
                .query_row("SELECT COUNT(*) FROM file_ratings WHERE hash = ?1", params![h1], |r| r.get(0))
                .unwrap();
            let q1: i64 = conn
                .query_row("SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1", params![h1], |r| r.get(0))
                .unwrap();
            let r2: i64 = conn
                .query_row("SELECT COUNT(*) FROM file_ratings WHERE hash = ?1", params![h2], |r| r.get(0))
                .unwrap();
            let q2: i64 = conn
                .query_row("SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1", params![h2], |r| r.get(0))
                .unwrap();
            assert_eq!(r1, 0);
            assert_eq!(q1, 0);
            assert_eq!(r2, 1);
            assert_eq!(q2, 1);
        }

        // 2. delete_blob_tx removes associated ratings & quarantine reports for h2
        {
            let conn = db.lock();
            let tx = conn.unchecked_transaction().unwrap();
            delete_blob_tx(&tx, h2).unwrap();
            tx.commit().unwrap();
            let r2: i64 = conn
                .query_row("SELECT COUNT(*) FROM file_ratings WHERE hash = ?1", params![h2], |r| r.get(0))
                .unwrap();
            let q2: i64 = conn
                .query_row("SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1", params![h2], |r| r.get(0))
                .unwrap();
            assert_eq!(r2, 0);
            assert_eq!(q2, 0);
        }
    }

    #[test]
    fn get_quarantine_info_filters_expired_and_bounds_reasons() {
        let (_dir, db) = make_db();
        let hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        upsert_blob(&db, hash, Some("bounded.pdf"), 100, false, None).unwrap();

        let now = now_unix();
        let expired_ts = now - QUARANTINE_REPORT_WINDOW_SECS - 60;
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                 VALUES(?1, 'expired_rep', ?2, 'expired_reason_should_not_appear')",
                params![hash, expired_ts],
            )
            .unwrap();
            for i in 0..(MAX_QUARANTINE_INFO_REASONS + 15) {
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                     VALUES(?1, ?2, ?3, ?4)",
                    params![hash, format!("active_rep_{i}"), now - i, format!("reason_{i:02}")],
                )
                .unwrap();
            }
        }

        let info = get_quarantine_info(&db, hash).unwrap();
        assert_eq!(info.reasons.len(), MAX_QUARANTINE_INFO_REASONS as usize);
        assert!(
            !info
                .reasons
                .iter()
                .any(|r| r == "expired_reason_should_not_appear"),
            "expired reasons must be excluded from get_quarantine_info"
        );
        assert_eq!(info.reasons[0], "reason_00");
    }

    #[test]
    fn list_all_blobs_hydrates_user_rating_for_local_node_and_clears_on_zero() {
        let (_dir, db) = make_db();
        let my_key = iroh::SecretKey::generate();
        let my_id = my_key.public().to_string();
        let other_key = iroh::SecretKey::generate();
        let other_id = other_key.public().to_string();

        let hash = "f111111111111111111111111111111111111111111111111111111111111111";
        upsert_blob(&db, hash, Some("rated_notes.pdf"), 2048, false, Some(&my_id)).unwrap();

        // Initially no user rating
        let blobs = list_all_blobs_filtered_for_node(&db, true, Some(&my_id)).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0].user_rating, None);

        // Other peer votes -1, local node votes +1
        rate_file(&db, hash, &other_id, -1).unwrap();
        rate_file(&db, hash, &my_id, 1).unwrap();
        let blobs = list_all_blobs_filtered_for_node(&db, true, Some(&my_id)).unwrap();
        assert_eq!(blobs[0].upvotes, 1);
        assert_eq!(blobs[0].downvotes, 1);
        assert_eq!(blobs[0].net_rating, 0);
        assert_eq!(blobs[0].user_rating, Some(1));

        // Local node switches to -1
        rate_file(&db, hash, &my_id, -1).unwrap();
        let blobs = list_all_blobs_filtered_for_node(&db, true, Some(&my_id)).unwrap();
        assert_eq!(blobs[0].upvotes, 0);
        assert_eq!(blobs[0].downvotes, 2);
        assert_eq!(blobs[0].net_rating, -2);
        assert_eq!(blobs[0].user_rating, Some(-1));

        // Local node clears vote (0) -> row deleted, user_rating becomes None
        rate_file(&db, hash, &my_id, 0).unwrap();
        let blobs = list_all_blobs_filtered_for_node(&db, true, Some(&my_id)).unwrap();
        assert_eq!(blobs[0].downvotes, 1);
        assert_eq!(blobs[0].net_rating, -1);
        assert_eq!(blobs[0].user_rating, None);
    }

    #[test]
    fn blob_record_deserializes_without_user_rating_field() {
        let legacy_json = r#"{
            "hash": "a111111111111111111111111111111111111111111111111111111111111111",
            "name": "legacy.pdf",
            "size_bytes": 1024,
            "last_accessed_at": 1700000000,
            "is_pinned": false,
            "owner_node_id": null
        }"#;
        let record: BlobRecord = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(record.hash, "a111111111111111111111111111111111111111111111111111111111111111");
        assert_eq!(record.user_rating, None);
    }

    #[test]
    fn single_and_batched_remote_upserts_enforce_identical_guards_and_collision_policy() {
        let (_dir1, db_single) = make_db();
        let (_dir2, db_batch) = make_db();

        let owner_id = iroh::SecretKey::generate().public().to_string();
        let attacker_id = iroh::SecretKey::generate().public().to_string();

        let hash_ok = "1000000000000000000000000000000000000000000000000000000000000001";
        let hash_blocked = "1000000000000000000000000000000000000000000000000000000000000002";
        let hash_collide = "1000000000000000000000000000000000000000000000000000000000000003";

        // 1. Blocked blob is skipped in both single and batch paths.
        {
            let conn = db_single.lock();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at) VALUES(?1, ?2)",
                params![hash_blocked, now_unix()],
            )
            .unwrap();
        }
        {
            let conn = db_batch.lock();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at) VALUES(?1, ?2)",
                params![hash_blocked, now_unix()],
            )
            .unwrap();
        }

        upsert_remote_catalog_blob(
            &db_single,
            hash_blocked,
            Some("blocked.pdf"),
            1024,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        ingest_remote_catalog_batch(
            &db_batch,
            vec![BlobRecord {
                hash: hash_blocked.to_string(),
                name: Some("blocked.pdf".to_string()),
                size_bytes: 1024,
                owner_node_id: Some(owner_id.clone()),
                ..Default::default()
            }],
            Some(&owner_id),
        )
        .unwrap();
        assert!(get_blob(&db_single, hash_blocked).unwrap().is_none());
        assert!(get_blob(&db_batch, hash_blocked).unwrap().is_none());

        // 2. Initial remote insert succeeds identically in both paths.
        upsert_remote_catalog_blob(
            &db_single,
            hash_ok,
            Some("course/lecture1.pdf"),
            2048,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        ingest_remote_catalog_batch(
            &db_batch,
            vec![BlobRecord {
                hash: hash_ok.to_string(),
                name: Some("course/lecture1.pdf".to_string()),
                size_bytes: 2048,
                owner_node_id: Some(owner_id.clone()),
                ..Default::default()
            }],
            Some(&owner_id),
        )
        .unwrap();

        let rec_single = get_blob(&db_single, hash_ok).unwrap().unwrap();
        let rec_batch = get_blob(&db_batch, hash_ok).unwrap().unwrap();
        assert_eq!(rec_single.name, rec_batch.name);
        assert_eq!(rec_single.size_bytes, rec_batch.size_bytes);
        assert_eq!(rec_single.owner_node_id, rec_batch.owner_node_id);

        // 3. AUDIT-05: Non-owner peer cannot overwrite existing metadata in either path.
        upsert_remote_catalog_blob(
            &db_single,
            hash_ok,
            Some("course/hijacked.pdf"),
            9999,
            Some(&attacker_id),
            Some(&attacker_id),
        )
        .unwrap();
        ingest_remote_catalog_batch(
            &db_batch,
            vec![BlobRecord {
                hash: hash_ok.to_string(),
                name: Some("course/hijacked.pdf".to_string()),
                size_bytes: 9999,
                owner_node_id: Some(attacker_id.clone()),
                ..Default::default()
            }],
            Some(&attacker_id),
        )
        .unwrap();
        assert_eq!(
            get_blob(&db_single, hash_ok).unwrap().unwrap().name.as_deref(),
            Some("course/lecture1.pdf")
        );
        assert_eq!(
            get_blob(&db_batch, hash_ok).unwrap().unwrap().name.as_deref(),
            Some("course/lecture1.pdf")
        );

        // 4. Genuine owner can update metadata in both paths.
        upsert_remote_catalog_blob(
            &db_single,
            hash_ok,
            Some("course/lecture1_v2.pdf"),
            4096,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap();
        ingest_remote_catalog_batch(
            &db_batch,
            vec![BlobRecord {
                hash: hash_ok.to_string(),
                name: Some("course/lecture1_v2.pdf".to_string()),
                size_bytes: 4096,
                owner_node_id: Some(owner_id.clone()),
                ..Default::default()
            }],
            Some(&owner_id),
        )
        .unwrap();
        assert_eq!(
            get_blob(&db_single, hash_ok).unwrap().unwrap().name.as_deref(),
            Some("course/lecture1_v2.pdf")
        );
        assert_eq!(
            get_blob(&db_batch, hash_ok).unwrap().unwrap().name.as_deref(),
            Some("course/lecture1_v2.pdf")
        );
        assert_eq!(get_blob(&db_single, hash_ok).unwrap().unwrap().size_bytes, 4096);
        assert_eq!(get_blob(&db_batch, hash_ok).unwrap().unwrap().size_bytes, 4096);

        // 5. Name collision policy:
        //    - single-record upsert returns Err
        //    - batched upsert skips the colliding upsert AND does not insert orphan votes/seeds (F-06)
        let single_err = upsert_remote_catalog_blob(
            &db_single,
            hash_collide,
            Some("course/lecture1_v2.pdf"),
            512,
            Some(&owner_id),
            Some(&owner_id),
        )
        .unwrap_err();
        assert!(
            single_err.to_string().contains("Path already occupied"),
            "Unexpected error message: {single_err}"
        );
        assert!(get_blob(&db_single, hash_collide).unwrap().is_none());

        ingest_remote_catalog_batch(
            &db_batch,
            vec![BlobRecord {
                hash: hash_collide.to_string(),
                name: Some("course/lecture1_v2.pdf".to_string()),
                size_bytes: 512,
                owner_node_id: Some(owner_id.clone()),
                delete_votes: vec![owner_id.clone()],
                is_cached: true,
                ..Default::default()
            }],
            Some(&owner_id),
        )
        .unwrap();
        assert!(
            get_blob(&db_batch, hash_collide).unwrap().is_none(),
            "Colliding batch upsert must be skipped"
        );
        assert_eq!(
            get_delete_votes(&db_batch, hash_collide).unwrap().len(),
            0,
            "Rejected/colliding batch upsert must not insert orphan delete votes"
        );
        assert_eq!(
            get_seed_count(&db_batch, hash_collide, None, false).unwrap(),
            0,
            "Rejected/colliding batch upsert must not insert orphan peer seeds"
        );
    }

    #[test]
    fn shared_vote_quarantine_and_star_helpers_preserve_behavior() {
        let (_dir, db) = make_db();
        let hash = "2000000000000000000000000000000000000000000000000000000000000001";
        let voter_a = iroh::SecretKey::generate().public().to_string();
        let voter_b = iroh::SecretKey::generate().public().to_string();

        upsert_blob(&db, hash, Some("notes.pdf"), 128, false, Some(&voter_a)).unwrap();

        // Vote helpers: cast, list, remove for both Delete and Keep kinds
        assert_eq!(cast_delete_vote(&db, hash, &voter_a).unwrap(), 1);
        assert_eq!(cast_delete_vote(&db, hash, &voter_b).unwrap(), 2);
        assert_eq!(get_delete_votes(&db, hash).unwrap().len(), 2);
        assert_eq!(remove_delete_vote(&db, hash, &voter_a).unwrap(), 1);
        assert_eq!(get_delete_votes(&db, hash).unwrap().len(), 1);

        assert_eq!(cast_keep_vote(&db, hash, &voter_a).unwrap(), 1);
        assert_eq!(get_keep_votes(&db, hash).unwrap().len(), 1);
        assert_eq!(remove_keep_vote(&db, hash, &voter_a).unwrap(), 0);
        assert!(get_keep_votes(&db, hash).unwrap().is_empty());

        // Star helpers: is_starred and toggle_star
        assert!(!is_starred(&db, hash).unwrap());
        assert!(toggle_star(&db, hash).unwrap());
        assert!(is_starred(&db, hash).unwrap());
        assert!(!toggle_star(&db, hash).unwrap());
        assert!(!is_starred(&db, hash).unwrap());

        // Quarantine auto-expiry helper across is_quarantined, list_all_blobs_filtered_for_node,
        // and list_sync_catalog_entries
        let expired_at = now_unix() - 10;
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                params![expired_at, hash],
            )
            .unwrap();
        }
        assert!(!is_quarantined(&db, hash).unwrap());

        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                params![expired_at, hash],
            )
            .unwrap();
        }
        let entries = list_sync_catalog_entries(&db, &voter_a, 10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hash, hash);
    }

    #[test]
    fn quarantine_clearance_blocks_61min_bypass_and_pre_quarantine_upvotes_and_requires_quorum() {
        let (_dir, db) = make_db();
        let hash = "3000000000000000000000000000000000000000000000000000000000000001";
        let other_hash = "3000000000000000000000000000000000000000000000000000000000000002";
        upsert_blob(&db, hash, Some("malware.pdf"), 1024, false, Some("uploader")).unwrap();
        upsert_blob(&db, other_hash, Some("other.pdf"), 512, false, Some("other")).unwrap();

        let now = now_unix();
        // Simulate quarantine triggered 61 minutes ago (3660s ago, still active for ~7 days)
        let quarantined_at = now - (QUARANTINE_REPORT_WINDOW_SECS + 60);
        let expires_at = quarantined_at + QUARANTINE_DURATION_SECS;

        {
            let conn = db.lock();
            // Seed 30 pre-quarantine upvotes (voted_at < quarantined_at)
            for i in 0..30 {
                conn.execute(
                    "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at)
                     VALUES(?1, ?2, 1, ?3)",
                    params![hash, format!("pre_voter_{i}"), quarantined_at - 120],
                )
                .unwrap();
            }
            // Seed the 5 triggering reports from 61 minutes ago
            for i in 0..5 {
                conn.execute(
                    "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                     VALUES(?1, ?2, ?3, 'malware')",
                    params![hash, format!("trigger_rep_{i}"), quarantined_at],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                params![expires_at, hash],
            )
            .unwrap();
        }

        // Reporting another file after 61 minutes must NOT prune triggering reports of actively quarantined `hash`
        report_dangerous(&db, other_hash, "unrelated_reporter", Some("spam")).unwrap();
        let retained_reports: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM quarantine_reports WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            retained_reports, 5,
            "triggering reports for an actively quarantined file must not be pruned after 61 minutes"
        );

        // (a) A downvote (-1) or a single upvote (+1) 61 minutes later must NOT clear quarantine,
        // and (b) the 30 pre-quarantine upvotes must NOT count toward clearing quarantine.
        rate_file(&db, hash, "downvoter_1", -1).unwrap();
        assert!(
            is_quarantined(&db, hash).unwrap(),
            "downvote must never clear an active quarantine"
        );

        rate_file(&db, hash, "post_voter_1", 1).unwrap();
        assert!(
            is_quarantined(&db, hash).unwrap(),
            "single post-quarantine upvote (even with 30 pre-quarantine upvotes) must not clear quarantine"
        );

        // 19 post-quarantine upvotes vs 5 reports -> 19 / 24 = 79.17% < 80% -> still quarantined
        for i in 2..=19 {
            rate_file(&db, hash, &format!("post_voter_{i}"), 1).unwrap();
        }
        assert!(
            is_quarantined(&db, hash).unwrap(),
            "19/24 (79.17%) post-quarantine upvotes must not clear quarantine"
        );

        // (c) 20th post-quarantine upvote vs 5 reports -> 20 / 25 = 80.0% >= 80% with quorum >= 5 -> clears!
        rate_file(&db, hash, "post_voter_20", 1).unwrap();
        assert!(
            !is_quarantined(&db, hash).unwrap(),
            "20/25 (80%) post-quarantine upvotes with quorum >= 5 must clear quarantine"
        );
    }

    #[test]
    fn f06_rejected_batch_entries_and_record_peer_seed_do_not_pollute_metadata_tables() {
        let (_dir, db) = make_db();
        let owner_sk = iroh::SecretKey::generate();
        let owner_id = owner_sk.public().to_string();
        let sender_id = iroh::SecretKey::generate().public().to_string();

        let h_blocked = "4000000000000000000000000000000000000000000000000000000000000001";
        let h_tombstoned = "4000000000000000000000000000000000000000000000000000000000000002";
        let h_existing = "4000000000000000000000000000000000000000000000000000000000000003";
        let h_colliding = "4000000000000000000000000000000000000000000000000000000000000004";
        let h_absent = "4000000000000000000000000000000000000000000000000000000000000005";

        block_blob(&db, h_blocked, Some("blocked")).unwrap();
        let tomb = DeletionTombstone::create_signed(
            h_tombstoned.to_string(),
            owner_id.clone(),
            now_unix() - 10,
            &owner_sk,
        );
        assert!(record_deletion_tombstone_local(&db, &tomb).unwrap());
        upsert_blob(&db, h_existing, Some("taken/path.pdf"), 128, false, Some(&owner_id)).unwrap();

        // Batch ingest rejected records (blocked, tombstoned, path collision) carrying votes & is_cached=true
        let rejected_records = vec![
            BlobRecord {
                hash: h_blocked.to_string(),
                name: Some("blocked.pdf".to_string()),
                size_bytes: 128,
                owner_node_id: Some(sender_id.clone()),
                delete_votes: vec![sender_id.clone()],
                keep_votes: vec![sender_id.clone()],
                is_cached: true,
                ..Default::default()
            },
            BlobRecord {
                hash: h_tombstoned.to_string(),
                name: Some("tombstoned.pdf".to_string()),
                size_bytes: 128,
                owner_node_id: Some(sender_id.clone()),
                delete_votes: vec![sender_id.clone()],
                keep_votes: vec![sender_id.clone()],
                is_cached: true,
                ..Default::default()
            },
            BlobRecord {
                hash: h_colliding.to_string(),
                name: Some("taken/path.pdf".to_string()),
                size_bytes: 128,
                owner_node_id: Some(sender_id.clone()),
                delete_votes: vec![sender_id.clone()],
                keep_votes: vec![sender_id.clone()],
                is_cached: true,
                ..Default::default()
            },
        ];
        ingest_remote_catalog_batch(&db, rejected_records, Some(&sender_id)).unwrap();

        // Direct record_peer_seed on an absent hash must be ignored
        record_peer_seed(&db, h_absent, &sender_id).unwrap();

        for h in [h_blocked, h_tombstoned, h_colliding, h_absent] {
            assert!(get_blob(&db, h).unwrap().is_none());
            assert!(get_delete_votes(&db, h).unwrap().is_empty());
            assert!(get_keep_votes(&db, h).unwrap().is_empty());
            assert_eq!(get_seed_count(&db, h, None, false).unwrap(), 0);
        }
    }

    #[test]
    fn upsert_blob_preserves_and_upgrades_is_pinned() {
        let (_dir, db) = make_db();
        let owner_id = iroh::SecretKey::generate().public().to_string();
        let hash = "5000000000000000000000000000000000000000000000000000000000000001";

        // Insert unpinned blob
        upsert_blob(&db, hash, Some("slides.pdf"), 1024, false, Some(&owner_id)).unwrap();
        assert!(!get_blob(&db, hash).unwrap().unwrap().is_pinned);

        // Re-upserting with is_pinned = true must upgrade is_pinned to true
        upsert_blob(&db, hash, Some("slides.pdf"), 1024, true, Some(&owner_id)).unwrap();
        assert!(
            get_blob(&db, hash).unwrap().unwrap().is_pinned,
            "upsert_blob with is_pinned=true must upgrade existing unpinned blob"
        );

        // Re-upserting with is_pinned = false (or remote catalog sync update) must preserve is_pinned = true
        upsert_blob(&db, hash, Some("slides_v2.pdf"), 2048, false, Some(&owner_id)).unwrap();
        let rec = get_blob(&db, hash).unwrap().unwrap();
        assert!(
            rec.is_pinned,
            "upsert_blob with is_pinned=false must not downgrade an already pinned blob"
        );
        assert_eq!(rec.name.as_deref(), Some("slides_v2.pdf"));
        assert_eq!(rec.size_bytes, 2048);
    }

    #[test]
    fn recursive_folder_delete_rejects_null_and_empty_owner_files() {
        let (_dir, db) = make_db();
        let our_id = iroh::SecretKey::generate().public().to_string();

        // NULL owner row inside folder
        upsert_blob(&db, "null_owner_hash", Some("LegacyNull/file.pdf"), 64, false, None).unwrap();
        let err_null = delete_virtual_folder_recursive(&db, "LegacyNull", Some(&our_id), None)
            .expect_err("NULL-owner files must be rejected fail-closed by delete_virtual_folder_recursive");
        assert!(err_null.to_string().contains("other peers"));
        assert!(get_blob(&db, "null_owner_hash").unwrap().is_some());

        // Empty-string owner row inside folder
        upsert_blob(&db, "empty_owner_hash", Some("LegacyEmpty/file.pdf"), 64, false, Some("")).unwrap();
        let err_empty = delete_virtual_folder_recursive(&db, "LegacyEmpty", Some(&our_id), None)
            .expect_err("empty-owner files must be rejected fail-closed by delete_virtual_folder_recursive");
        assert!(err_empty.to_string().contains("other peers"));
        assert!(get_blob(&db, "empty_owner_hash").unwrap().is_some());
    }

    #[test]
    fn open_swarm_downgrades_delete_and_quarantine_votes_to_warning_badges_only() {
        let (_dir, db) = make_db();
        assert!(db.is_open_swarm());

        let hash = "6000000000000000000000000000000000000000000000000000000000000001";
        upsert_blob(&db, hash, Some("open_notes.pdf"), 1024, false, Some("uploader")).unwrap();

        // 5 ephemeral delete votes on open swarm record badges but NEVER schedule or purge deletion.
        for i in 0..5 {
            cast_delete_vote(&db, hash, &format!("sybil_del_{i}")).unwrap();
        }
        let rec = get_blob(&db, hash).unwrap().unwrap();
        assert_eq!(rec.delete_votes.len(), 5);
        assert_eq!(rec.deletion_scheduled_at, None);
        assert!(matches!(
            evaluate_deletion_schedule(&db, hash).unwrap(),
            DeletionScheduleStatus::Safe
        ));

        // Even if deletion_scheduled_at was somehow backdated, open-swarm evaluation clears it.
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET deletion_scheduled_at = 1 WHERE hash = ?1",
                params![hash],
            )
            .unwrap();
        }
        assert!(matches!(
            evaluate_deletion_schedule(&db, hash).unwrap(),
            DeletionScheduleStatus::Safe
        ));
        assert!(get_blob(&db, hash).unwrap().unwrap().deletion_scheduled_at.is_none());

        // 6 ephemeral quarantine reports on open swarm record warning badges (`report_count == 6`)
        // without setting `is_quarantined = 1`.
        for i in 0..6 {
            let status = report_dangerous(&db, hash, &format!("sybil_rep_{i}"), Some("spam")).unwrap();
            assert!(!status.is_quarantined);
            assert_eq!(status.report_count, (i + 1) as u32);
        }
        assert!(!is_quarantined(&db, hash).unwrap());
        let q_info = get_quarantine_info(&db, hash).unwrap();
        assert!(!q_info.is_quarantined);
        assert_eq!(q_info.report_count, 6);
    }

    #[test]
    fn remote_virtual_folder_sybil_eviction_protects_local_and_nonempty_folders() {
        let (_dir, db) = make_db();
        let local_id = iroh::SecretKey::generate().public().to_string();
        let sybil_hog = iroh::SecretKey::generate().public().to_string();
        let small_peer = iroh::SecretKey::generate().public().to_string();
        let legit_peer = iroh::SecretKey::generate().public().to_string();

        // 1 local folder + 1 non-empty remote folder + 1 small peer empty folder + 3 sybil hog empty folders = 6
        create_virtual_folder_with_limits(&db, "LocalMine", Some(&local_id), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "HasFile", Some(&sybil_hog), None, None).unwrap();
        upsert_blob(&db, "blob_in_folder", Some("HasFile/doc.pdf"), 128, false, Some(&sybil_hog)).unwrap();
        create_virtual_folder_with_limits(&db, "SmallPeerDir", Some(&small_peer), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "Sybil1", Some(&sybil_hog), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "Sybil2", Some(&sybil_hog), None, None).unwrap();
        create_virtual_folder_with_limits(&db, "Sybil3", Some(&sybil_hog), None, None).unwrap();
        assert_eq!(list_virtual_folders(&db).unwrap().len(), 6);

        // Global cap = 6; legit_peer creates a 2-segment folder -> must evict 2 of sybil_hog's empty folders first.
        create_remote_virtual_folder_with_limits(
            &db,
            "Legit/Week1",
            &legit_peer,
            Some(&local_id),
            6,
            5,
        )
        .unwrap();

        let folders = list_virtual_folders(&db).unwrap();
        assert_eq!(folders.len(), 6);
        assert!(folders.contains(&"LocalMine".to_string()), "local folder must never be evicted");
        assert!(folders.contains(&"HasFile".to_string()), "non-empty folder must never be evicted");
        assert!(folders.contains(&"SmallPeerDir".to_string()), "smaller peer must be preserved over hog");
        assert!(folders.contains(&"Legit".to_string()));
        assert!(folders.contains(&"Legit/Week1".to_string()));
    }

    #[test]
    fn sender_uncached_quota_map_evicts_under_quota_sybils_without_blocking_new_peers() {
        let mut map = std::collections::HashMap::new();
        let now = 10_000i64;

        // Fill map with 1 saturated abuser (at bulk cap) and MAX_TRACKED_CATALOG_SENDERS - 1 single-request Sybils.
        map.insert("abuser".to_string(), (now - 100, MAX_BULK_UNCACHED_PER_SENDER_PER_HOUR));
        for i in 0..(MAX_TRACKED_CATALOG_SENDERS - 1) {
            map.insert(format!("sybil_{i}"), (now - 50 + (i as i64 % 20), 1));
        }
        assert_eq!(map.len(), MAX_TRACKED_CATALOG_SENDERS);

        // A new legitimate peer MUST be allowed by evicting an oldest under-quota Sybil.
        assert!(
            check_and_consume_sender_uncached_quota(&mut map, "legit_peer", now, true),
            "new peer must not be locked out when 4096 under-quota Sybils fill sender map"
        );
        assert_eq!(map.len(), MAX_TRACKED_CATALOG_SENDERS);
        assert!(map.contains_key("legit_peer"));
        // Saturated abuser MUST keep its hourly ban and not be evicted.
        assert!(map.contains_key("abuser"));
        assert!(!check_and_consume_sender_uncached_quota(&mut map, "abuser", now, true));
    }

    #[test]
    fn seeding_receipts_enforces_caps_and_orphan_and_expiry_rejection() {
        let (_dir, db) = make_db();
        let now = now_unix();
        let h1 = "7000000000000000000000000000000000000000000000000000000000000001";
        let h2 = "7000000000000000000000000000000000000000000000000000000000000002";
        upsert_blob(&db, h1, Some("a.pdf"), 100, false, Some("seeder_a")).unwrap();
        upsert_blob(&db, h2, Some("b.pdf"), 100, false, Some("seeder_a")).unwrap();

        // Orphan hash is rejected.
        store_seeding_receipt_with_limits(&db, "missing_hash", "seeder_a", "recip_0", 100, now, "sig0", 2, 3, 4).unwrap();
        // Expired receipt (>14d) is rejected.
        store_seeding_receipt_with_limits(&db, h1, "seeder_a", "recip_exp", 100, now - SEEDING_RECEIPT_TTL_SECS - 10, "sig_exp", 2, 3, 4).unwrap();

        // Per-hash cap = 2: 3rd ephemeral recipient for h1 is dropped.
        store_seeding_receipt_with_limits(&db, h1, "seeder_a", "recip_1", 100, now, "sig1", 2, 3, 4).unwrap();
        store_seeding_receipt_with_limits(&db, h1, "seeder_a", "recip_2", 100, now, "sig2", 2, 3, 4).unwrap();
        store_seeding_receipt_with_limits(&db, h1, "seeder_a", "recip_3", 100, now, "sig3", 2, 3, 4).unwrap();
        assert_eq!(count_verified_receipts_for_seeder(&db, "seeder_a", now - 60).unwrap(), 2);

        // Per-seeder cap = 3 across h1 + h2: 4th receipt for seeder_a on h2 is dropped.
        store_seeding_receipt_with_limits(&db, h2, "seeder_a", "recip_4", 100, now, "sig4", 2, 3, 4).unwrap();
        store_seeding_receipt_with_limits(&db, h2, "seeder_a", "recip_5", 100, now, "sig5", 2, 3, 4).unwrap();
        assert_eq!(count_verified_receipts_for_seeder(&db, "seeder_a", now - 60).unwrap(), 3);

        // Global cap = 4: seeder_b gets 1 slot on h2, then 5th global receipt is dropped.
        store_seeding_receipt_with_limits(&db, h2, "seeder_b", "recip_6", 100, now, "sig6", 2, 3, 4).unwrap();
        store_seeding_receipt_with_limits(&db, h2, "seeder_c", "recip_7", 100, now, "sig7", 2, 3, 4).unwrap();
        let total: i64 = db.lock().query_row("SELECT COUNT(*) FROM seeding_receipts", [], |r| r.get(0)).unwrap();
        assert_eq!(total, 4);

        // delete_blob cleans seeding_receipts for deleted hash.
        delete_blob(&db, h1).unwrap();
        let h1_left: i64 = db.lock().query_row("SELECT COUNT(*) FROM seeding_receipts WHERE hash = ?1", params![h1], |r| r.get(0)).unwrap();
        assert_eq!(h1_left, 0);
    }

    #[test]
    fn peer_versions_enforces_row_cap_and_prunes_stale_entries() {
        let (_dir, db) = make_db();
        let now = now_unix();

        // Insert 2 stale rows and 1 active row directly.
        {
            let conn = db.lock();
            conn.execute("INSERT INTO peer_versions(node_id, app_version, last_seen_at) VALUES('stale_1', '0.3.1', ?1)", params![now - PEER_VERSION_ACTIVE_WINDOW_SECS - 100]).unwrap();
            conn.execute("INSERT INTO peer_versions(node_id, app_version, last_seen_at) VALUES('stale_2', '0.3.1', ?1)", params![now - PEER_VERSION_ACTIVE_WINDOW_SECS - 50]).unwrap();
            conn.execute("INSERT INTO peer_versions(node_id, app_version, last_seen_at) VALUES('active_1', '0.3.2', ?1)", params![now - 10]).unwrap();
        }

        // Max rows = 3 -> inserting active_2 prunes stale_1 & stale_2 first, preserving active_1.
        record_peer_version_with_limit(&db, "active_2", "0.3.2", 3).unwrap();
        record_peer_version_with_limit(&db, "active_3", "0.3.2", 3).unwrap();
        record_peer_version_with_limit(&db, "active_4", "0.3.2", 3).unwrap();

        let count: i64 = db.lock().query_row("SELECT COUNT(*) FROM peer_versions", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 3, "peer_versions must never exceed row cap");
    }

    #[test]
    fn votes_seeds_caps_and_recursive_folder_delete_cleanup() {
        let (_dir, db) = make_db();
        let owner = iroh::SecretKey::generate().public().to_string();
        let h1 = "8000000000000000000000000000000000000000000000000000000000000001";
        let h2 = "8000000000000000000000000000000000000000000000000000000000000002";
        upsert_blob(&db, h1, Some("Course/file1.pdf"), 128, false, Some(&owner)).unwrap();
        upsert_blob(&db, h2, Some("Other/file2.pdf"), 128, false, Some(&owner)).unwrap();

        // Delete vote cap (max_per_hash = 2, max_global = 3): remote 3rd vote dropped, local vote evicts oldest.
        assert_eq!(mutate_vote_with_limits(&db, h1, "v1", VoteKind::Delete, VoteMutation::Cast, 2, 3, false).unwrap(), 1);
        assert_eq!(mutate_vote_with_limits(&db, h1, "v2", VoteKind::Delete, VoteMutation::Cast, 2, 3, false).unwrap(), 2);
        assert_eq!(mutate_vote_with_limits(&db, h1, "v3", VoteKind::Delete, VoteMutation::Cast, 2, 3, false).unwrap(), 2);
        assert_eq!(mutate_vote_with_limits(&db, h1, "local_voter", VoteKind::Delete, VoteMutation::Cast, 2, 3, true).unwrap(), 2);
        assert!(get_delete_votes(&db, h1).unwrap().contains(&"local_voter".to_string()));

        // Seed cap (max_per_hash = 2, max_global = 3): bounded per hash and globally.
        record_peer_seed_with_limits(&db, h1, "s1", 2, 3).unwrap();
        record_peer_seed_with_limits(&db, h1, "s2", 2, 3).unwrap();
        record_peer_seed_with_limits(&db, h1, "s3", 2, 3).unwrap();
        let h1_seeds: i64 = db.lock().query_row("SELECT COUNT(*) FROM file_seeds WHERE hash = ?1", params![h1], |r| r.get(0)).unwrap();
        assert_eq!(h1_seeds, 2);

        // Attach keep vote + seeding receipt to h1, then delete folder recursively and assert ALL metadata rows are gone.
        cast_keep_vote(&db, h1, "k1").unwrap();
        store_seeding_receipt(&db, h1, &owner, "recip_x", 128, now_unix(), "sigx").unwrap();
        let (deleted_hashes, _) = delete_virtual_folder_recursive(&db, "Course", Some(&owner), None).unwrap();
        assert_eq!(deleted_hashes, vec![h1.to_string()]);
        let conn = db.lock();
        for table in ["file_delete_votes", "file_keep_votes", "file_seeds", "seeding_receipts"] {
            let left: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table} WHERE hash = ?1"), params![h1], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0, "delete_virtual_folder_recursive must purge {table}");
        }
    }
}
