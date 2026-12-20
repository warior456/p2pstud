// src-tauri/src/p2p/sync.rs
// Workspace catalog synchronization protocol across swarm peers over QUIC.
// ALPN: /p2pstud/sync/1

use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use iroh::{Endpoint, EndpointAddr, PublicKey, SecretKey, Signature};
use iroh::protocol::ProtocolHandler;
use serde::{Deserialize, Serialize};

use crate::storage::blob_tracker::{
    cast_delete_vote, cast_keep_vote, delete_blob, get_blob, ingest_remote_catalog_batch,
    ingest_remote_tombstones_batch, list_sync_catalog_entries, list_tombstones_limited,
    record_peer_seed, remove_delete_vote, remove_keep_vote, remove_peer_seed, rename_blob,
    upsert_remote_catalog_blob, BlobRecord, DeletionTombstone,
};
pub use crate::storage::blob_tracker::CompactCatalogEntry;
use crate::storage::db::Database;

pub const DEFAULT_SYNC_ALPN: &[u8] = b"/p2pstud/sync/1";
pub const SYNC_ALPN: &[u8] = b"/p2pstud/sync/1";
pub const SYNC_BATCH_LIMIT: usize = 500;

/// Compute the QUIC ALPN for catalog sync from a workspace/network secret string.
/// If blank, uses DEFAULT_SYNC_ALPN.
/// Otherwise derives a unique 16-hex ALPN suffix to isolate the swarm from other networks.
pub fn derive_sync_alpn(secret: &str) -> Vec<u8> {
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        let hash = iroh_blobs::Hash::new(format!("p2pstud-net-secret:{trimmed}").as_bytes());
        let short = &hash.to_hex()[..16];
        return format!("/p2pstud/sync/1/{short}").into_bytes();
    }
    DEFAULT_SYNC_ALPN.to_vec()
}

/// Compute the QUIC ALPN for catalog sync based on the workspace secret.
/// If no secret is configured, uses DEFAULT_SYNC_ALPN.
/// If a secret is set, derives a unique 16-hex ALPN suffix to isolate the swarm from other networks.
pub fn get_sync_alpn(db: &Database) -> Vec<u8> {
    if let Ok(Some(secret)) = db.get_setting("network_secret") {
        return derive_sync_alpn(&secret);
    }
    DEFAULT_SYNC_ALPN.to_vec()
}

fn is_valid_blob_hash(h: &str) -> bool {
    crate::storage::path_utils::is_valid_blob_hash(h) && h.parse::<iroh_blobs::Hash>().is_ok()
}

fn is_valid_app_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

fn sanitize_incoming_name(name: Option<&str>) -> Option<String> {
    name.and_then(|n| crate::storage::path_utils::sanitize_virtual_path(n).ok())
}

/// Normalize and validate `owner_node_id` on incoming remote catalog records.
///
/// - Valid non-empty `owner_node_id` values are canonicalized via `iroh::PublicKey`.
/// - Omitted (`None` or empty) `owner_node_id` falls back to canonical `sender_peer_id`.
/// - Records with invalid non-empty `owner_node_id` or no valid effective owner are dropped.
fn normalize_remote_catalog_records(
    records: Vec<BlobRecord>,
    sender_peer_id: Option<&str>,
) -> Vec<BlobRecord> {
    let raw_sender = sender_peer_id.map(str::trim).filter(|s| !s.is_empty());
    let canon_sender = match raw_sender {
        Some(s) => match s.parse::<PublicKey>() {
            Ok(pk) => Some(pk.to_string()),
            Err(_) => return Vec::new(),
        },
        None => None,
    };

    records
        .into_iter()
        .filter_map(|mut r| {
            let normalized_owner = match r
                .owner_node_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw_owner) => raw_owner.parse::<PublicKey>().ok().map(|pk| pk.to_string()),
                None => canon_sender.clone(),
            }?;
            r.owner_node_id = Some(normalized_owner);
            Some(r)
        })
        .collect()
}

/// Catalog synchronization messages exchanged between peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncMessage {
    /// Full catalog sync containing all workspace records known to the node.
    CatalogDump(Vec<BlobRecord>),
    /// Notification that a new file was uploaded to the workspace.
    FileAdded(BlobRecord),
    /// Notification that a file was removed from the workspace by its authorized owner.
    FileDeleted {
        hash: String,
        deleter_node_id: String,
    },
    /// Authoritative cryptographically signed deletion tombstone from the file's verified owner.
    FileDeletedTombstone(crate::storage::blob_tracker::DeletionTombstone),
    /// Batch of deletion tombstones exchanged during synchronization.
    TombstoneDump(Vec<crate::storage::blob_tracker::DeletionTombstone>),
    /// A peer voted to mark a file for deletion.
    FileVoteDelete {
        hash: String,
        voter_node_id: String,
    },
    /// A peer retracted their vote to delete a file.
    FileUnvoteDelete {
        hash: String,
        voter_node_id: String,
    },
    /// A peer voted to KEEP / DEFEND a file against deletion.
    FileVoteKeep {
        hash: String,
        voter_node_id: String,
    },
    /// A peer retracted their vote to keep a file.
    FileUnvoteKeep {
        hash: String,
        voter_node_id: String,
    },
    /// A file's path/name was moved or updated.
    FileMoved {
        hash: String,
        new_name: String,
    },
    /// A node started hosting / seeding a blob (downloaded or uploaded).
    FileSeeded {
        hash: String,
        seeder_node_id: String,
    },
    /// A node stopped hosting a blob (e.g. evicted local cache).
    FileUnseeded {
        hash: String,
        seeder_node_id: String,
    },
    /// A peer rated a file (+1, 0, or -1).
    FileRated {
        hash: String,
        voter_node_id: String,
        rating: i8,
    },
    /// A peer reported a file as dangerous.
    FileQuarantineReport {
        hash: String,
        reporter_node_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Bilateral cryptographic receipt proving chunks were served by a seeder to a recipient.
    SeedingReceipt {
        hash: String,
        seeder_node_id: String,
        recipient_node_id: String,
        bytes_transferred: u64,
        issued_at: i64,
        signature_hex: String,
    },
    /// A virtual folder was created in the workspace.
    FolderCreated {
        path: String,
    },
    /// An empty virtual folder was deleted from the workspace.
    FolderDeleted {
        path: String,
    },
    /// Announce node application version for swarm statistics and median tracking.
    NodeAnnounce {
        node_id: String,
        app_version: String,
    },
    /// Initiator sends deterministic BLAKE3 digests of its top-500 catalog entries and tombstones
    /// to skip redundant sync payloads when both peers match.
    CatalogDigestCheck {
        catalog_digest: String,
        tombstone_digest: String,
    },
    /// Responder reports whether its top-500 catalog and tombstone digests match the initiator's.
    CatalogDigestReply {
        catalog_matches: bool,
        tombstone_matches: bool,
    },
    /// Compact catalog sync carrying only the 7 consumed fields per record (capped at 500).
    CompactCatalogDump(Vec<CompactCatalogEntry>),
    /// Private-swarm mutual authentication challenge proving knowledge of `network_secret`,
    /// bound to both endpoint IDs and a fresh 32-byte nonce.
    SwarmAuthChallenge {
        nonce_hex: String,
        client_mac_hex: String,
    },
    /// Private-swarm mutual authentication response proving the responder knows `network_secret`.
    SwarmAuthResponse {
        server_mac_hex: String,
    },
}

/// Compute a deterministic BLAKE3 digest over the canonical top-500 sync catalog entries.
/// Entries are sorted by `hash` ascending so the digest is independent of `last_accessed_at` order,
/// and includes `is_cached`, `voted_delete`, and `voted_keep` so cache or vote changes always
/// trigger a sync update.
pub fn compute_catalog_digest(entries: &[CompactCatalogEntry]) -> String {
    let mut sorted: Vec<&CompactCatalogEntry> = entries.iter().take(SYNC_BATCH_LIMIT).collect();
    sorted.sort_by(|a, b| a.hash.cmp(&b.hash));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"p2pstud:catalog-digest:v1\0");
    hasher.update(&(sorted.len() as u64).to_le_bytes());
    for entry in sorted {
        hasher.update(&(entry.hash.len() as u64).to_le_bytes());
        hasher.update(entry.hash.as_bytes());
        match entry.name.as_deref() {
            Some(name) => {
                hasher.update(&[1u8]);
                hasher.update(&(name.len() as u64).to_le_bytes());
                hasher.update(name.as_bytes());
            }
            None => {
                hasher.update(&[0u8]);
            }
        }
        hasher.update(&entry.size_bytes.to_le_bytes());
        match entry.owner_node_id.as_deref() {
            Some(owner) => {
                let canon = crate::storage::db::to_canonical_node_id(owner);
                hasher.update(&[1u8]);
                hasher.update(&(canon.len() as u64).to_le_bytes());
                hasher.update(canon.as_bytes());
            }
            None => {
                hasher.update(&[0u8]);
            }
        }
        hasher.update(&[
            u8::from(entry.is_cached),
            u8::from(entry.voted_delete),
            u8::from(entry.voted_keep),
        ]);
    }
    hasher.finalize().to_hex().to_string()
}

/// Compute a deterministic BLAKE3 digest over the canonical top-500 tombstone hashes.
pub fn compute_tombstone_digest(tombstones: &[DeletionTombstone]) -> String {
    let mut hashes: Vec<&str> = tombstones
        .iter()
        .take(SYNC_BATCH_LIMIT)
        .map(|t| t.hash.as_str())
        .collect();
    hashes.sort_unstable();

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"p2pstud:tombstone-digest:v1\0");
    hasher.update(&(hashes.len() as u64).to_le_bytes());
    for hash in hashes {
        hasher.update(&(hash.len() as u64).to_le_bytes());
        hasher.update(hash.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

async fn load_sync_catalog_entries(
    db: &Database,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    our_node_id: &str,
) -> Result<Vec<CompactCatalogEntry>> {
    let mut entries = list_sync_catalog_entries(db, our_node_id, SYNC_BATCH_LIMIT)?;
    if let Some(s) = store {
        if !entries.is_empty() {
            let hashes: Vec<Option<iroh_blobs::Hash>> = entries
                .iter()
                .map(|entry| entry.hash.parse::<iroh_blobs::Hash>().ok())
                .collect();
            let store = s.clone();
            let statuses = map_bounded_concurrent(
                hashes,
                DEFAULT_BLOB_STATUS_CONCURRENCY,
                move |parsed_opt| {
                    let store = store.clone();
                    async move {
                        match parsed_opt {
                            Some(parsed) => Some(matches!(
                                store.blobs().status(parsed).await,
                                Ok(iroh_blobs::api::blobs::BlobStatus::Complete { .. })
                            )),
                            None => None,
                        }
                    }
                },
            )
            .await;
            for (entry, cached_opt) in entries.iter_mut().zip(statuses) {
                if let Some(is_cached) = cached_opt {
                    entry.is_cached = is_cached;
                }
            }
        }
    }
    Ok(entries)
}

async fn apply_compact_catalog_entries(
    db: &Arc<Database>,
    mut remote_entries: Vec<CompactCatalogEntry>,
    sender_peer_id: Option<&str>,
) {
    // SECURITY: Cap batch size to defend against memory exhaustion and SQLite write lockouts
    remote_entries.truncate(SYNC_BATCH_LIMIT);
    let sender = sender_peer_id.map(str::to_string);
    let db_clone = db.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let sender_id_for_record = sender.as_deref().unwrap_or("");
        let records: Vec<BlobRecord> = remote_entries
            .into_iter()
            .map(|e| e.into_legacy_blob_record(sender_id_for_record))
            .collect();
        let normalized = normalize_remote_catalog_records(records, sender.as_deref());
        ingest_remote_catalog_batch(&db_clone, normalized, sender.as_deref())
    })
    .await;
}

async fn apply_remote_tombstones(
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    mut remote_tombstones: Vec<DeletionTombstone>,
) -> usize {
    // SECURITY: Cap batch size to defend against memory exhaustion and SQLite write lockouts
    remote_tombstones.truncate(SYNC_BATCH_LIMIT);
    let db_clone = db.clone();
    let accepted_hashes = tokio::task::spawn_blocking(move || {
        ingest_remote_tombstones_batch(&db_clone, remote_tombstones)
    })
    .await
    .ok()
    .and_then(|res| res.ok())
    .unwrap_or_default();
    let applied = accepted_hashes.len();
    if let Some(s) = store {
        for hash in accepted_hashes {
            let _ = s.tags().delete(hash.as_bytes()).await;
        }
    }
    applied
}

/// Derive a dedicated 32-byte keyed-BLAKE3 authentication key from `network_secret`.
fn derive_swarm_auth_key(secret: &str) -> [u8; 32] {
    blake3::derive_key("p2pstud-swarm-auth-v1", secret.trim().as_bytes())
}

/// Compute a keyed-BLAKE3 MAC bound to `role` ("client" | "server"), canonical client/server IDs,
/// and the per-handshake nonce.
pub fn compute_swarm_auth_mac(
    secret: &str,
    role: &str,
    client_id: &str,
    server_id: &str,
    nonce: &[u8],
) -> [u8; 32] {
    let key = derive_swarm_auth_key(secret);
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(role.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(crate::storage::db::to_canonical_node_id(client_id).as_bytes());
    hasher.update(&[0u8]);
    hasher.update(crate::storage::db::to_canonical_node_id(server_id).as_bytes());
    hasher.update(&[0u8]);
    hasher.update(nonce);
    *hasher.finalize().as_bytes()
}

/// Constant-time verification of a private-swarm authentication MAC.
pub fn verify_swarm_auth_mac(
    secret: &str,
    role: &str,
    client_id: &str,
    server_id: &str,
    nonce: &[u8],
    mac_hex: &str,
) -> bool {
    let Ok(decoded) = hex::decode(mac_hex) else {
        return false;
    };
    if decoded.len() != 32 {
        return false;
    }
    let mut expected_arr = [0u8; 32];
    expected_arr.copy_from_slice(&decoded);
    let expected = blake3::Hash::from_bytes(expected_arr);
    let computed = blake3::Hash::from_bytes(compute_swarm_auth_mac(
        secret, role, client_id, server_id, nonce,
    ));
    computed == expected
}

/// Helper function to generate conflict-resolved filename preserving extension.
pub fn resolve_path_conflict(original_path: &str, short_id: &str) -> String {
    if let Some((base, ext)) = original_path.rsplit_once('.') {
        format!("{base} ({short_id}).{ext}")
    } else {
        format!("{original_path} ({short_id})")
    }
}

/// Return the canonical network/swarm domain string derived from the active sync ALPN (AUDIT-18).
pub fn get_network_domain(db: &Database) -> String {
    String::from_utf8_lossy(&get_sync_alpn(db)).into_owned()
}

pub fn create_receipt_payload(
    hash: &str,
    seeder: &str,
    recipient: &str,
    bytes: u64,
    issued_at: i64,
) -> String {
    create_receipt_payload_for_network("/p2pstud/sync/1", hash, seeder, recipient, bytes, issued_at)
}

pub fn create_receipt_payload_for_network(
    network_id: &str,
    hash: &str,
    seeder: &str,
    recipient: &str,
    bytes: u64,
    issued_at: i64,
) -> String {
    format!("receipt:{network_id}:{hash}:{seeder}:{recipient}:{bytes}:{issued_at}")
}

pub fn sign_receipt(secret_key: &SecretKey, payload: &str) -> String {
    let sig = secret_key.sign(payload.as_bytes());
    let bytes = sig.to_bytes();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn verify_receipt_signature(
    recipient_node_id: &str,
    payload: &str,
    signature_hex: &str,
) -> bool {
    let Ok(pub_key) = recipient_node_id.parse::<PublicKey>() else {
        return false;
    };
    // SECURITY (AUDIT-41): Use hex::decode instead of byte-slicing UTF-8 strings (avoids panic on multi-byte chars).
    let Ok(decoded) = hex::decode(signature_hex) else {
        return false;
    };
    if decoded.len() != 64 {
        return false;
    }
    let mut sig_bytes = [0u8; 64];
    sig_bytes.copy_from_slice(&decoded);
    let sig = Signature::from_bytes(&sig_bytes);
    pub_key.verify(payload.as_bytes(), &sig).is_ok()
}

/// Protocol handler registered on the Iroh Router for incoming catalog sync streams.
#[derive(Debug, Clone)]
pub struct CatalogSyncHandler {
    db: Arc<Database>,
    store: Option<iroh_blobs::store::fs::FsStore>,
    our_node_id: String,
    expected_alpn: Vec<u8>,
}

impl CatalogSyncHandler {
    pub fn new(db: Arc<Database>, store: Option<iroh_blobs::store::fs::FsStore>, our_node_id: String) -> Self {
        let expected_alpn = get_sync_alpn(&db);
        Self {
            db,
            store,
            our_node_id,
            expected_alpn,
        }
    }

    /// Process an incoming message and update local SQLite catalog.
    pub async fn handle_message(&self, msg: SyncMessage, sender_peer_id: Option<&str>) -> Result<Option<SyncMessage>> {
        match msg {
            SyncMessage::CatalogDump(mut remote_records) => {
                // SECURITY: Cap batch size to defend against memory exhaustion and SQLite write lockouts
                remote_records.truncate(SYNC_BATCH_LIMIT);
                let db = self.db.clone();
                let sender = sender_peer_id.map(str::to_string);
                let _ = tokio::task::spawn_blocking(move || {
                    let normalized = normalize_remote_catalog_records(remote_records, sender.as_deref());
                    ingest_remote_catalog_batch(&db, normalized, sender.as_deref())
                })
                .await;
                // Respond with our own catalog dump built from the lean SQL-limited query (capped to 500, AUDIT-07)
                let my_entries = load_sync_catalog_entries(&self.db, self.store.as_ref(), &self.our_node_id)
                    .await
                    .unwrap_or_default();
                let my_records: Vec<BlobRecord> = my_entries
                    .into_iter()
                    .map(|e| e.into_legacy_blob_record(&self.our_node_id))
                    .collect();
                if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                    record_peer_synced(peer_id);
                }
                Ok(Some(SyncMessage::CatalogDump(my_records)))
            }
            SyncMessage::CatalogDigestCheck {
                catalog_digest,
                tombstone_digest,
            } => {
                let my_entries = load_sync_catalog_entries(&self.db, self.store.as_ref(), &self.our_node_id)
                    .await
                    .unwrap_or_default();
                let my_tombstones = list_tombstones_limited(&self.db, SYNC_BATCH_LIMIT).unwrap_or_default();
                let my_catalog_digest = compute_catalog_digest(&my_entries);
                let my_tombstone_digest = compute_tombstone_digest(&my_tombstones);
                let catalog_matches = my_catalog_digest == catalog_digest;
                let tombstone_matches = my_tombstone_digest == tombstone_digest;
                if catalog_matches && tombstone_matches {
                    if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                        record_peer_synced(peer_id);
                    }
                }
                Ok(Some(SyncMessage::CatalogDigestReply {
                    catalog_matches,
                    tombstone_matches,
                }))
            }
            SyncMessage::CatalogDigestReply { .. } => Ok(None),
            SyncMessage::CompactCatalogDump(remote_entries) => {
                apply_compact_catalog_entries(&self.db, remote_entries, sender_peer_id).await;
                let my_entries = load_sync_catalog_entries(&self.db, self.store.as_ref(), &self.our_node_id)
                    .await
                    .unwrap_or_default();
                if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                    record_peer_synced(peer_id);
                }
                Ok(Some(SyncMessage::CompactCatalogDump(my_entries)))
            }
            SyncMessage::FileAdded(r) => {
                if !is_valid_blob_hash(&r.hash) {
                    return Ok(None);
                }
                // SECURITY (AUDIT-28): Allow upsert_remote_catalog_blob to purge unauthorized tombstones.
                // SECURITY (AUDIT-29): Bind FileAdded owner_node_id to authenticated sender_peer_id
                // so a peer cannot spoof another user's identity on first insert.
                let effective_owner_owned =
                    crate::storage::blob_tracker::canonicalize_valid_public_key(sender_peer_id)
                        .or_else(|| {
                            crate::storage::blob_tracker::canonicalize_valid_public_key(
                                r.owner_node_id.as_deref(),
                            )
                        });
                let effective_owner = effective_owner_owned.as_deref();
                let capped_size = r.size_bytes.min(10 * 1024 * 1024 * 1024);
                let clean_name = sanitize_incoming_name(r.name.as_deref());

                if let Some(target_name) = clean_name.as_deref() {
                    let existing: Option<String> = {
                        let conn = self.db.lock();
                        use rusqlite::OptionalExtension;
                        conn.query_row(
                            "SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1",
                            rusqlite::params![target_name],
                            |row| row.get(0),
                        )
                        .optional()
                        .unwrap_or(None)
                    };

                    if let Some(local_hash) = existing {
                        if local_hash != r.hash {
                            // SECURITY (AUDIT-05): Never displace an existing local file's path
                            // based on an untrusted remote timestamp. Rename the incoming entry instead.
                            let sender_short = sender_peer_id
                                .map(|s| &s[..8.min(s.len())])
                                .unwrap_or("peer");
                            let new_incoming_name = resolve_path_conflict(target_name, sender_short);
                            let _ = upsert_remote_catalog_blob(
                                &self.db,
                                &r.hash,
                                Some(&new_incoming_name),
                                capped_size,
                                effective_owner,
                                sender_peer_id,
                            );
                        } else {
                            let _ = upsert_remote_catalog_blob(
                                &self.db,
                                &r.hash,
                                Some(target_name),
                                capped_size,
                                effective_owner,
                                sender_peer_id,
                            );
                        }
                    } else {
                        let _ = upsert_remote_catalog_blob(
                            &self.db,
                            &r.hash,
                            Some(target_name),
                            capped_size,
                            effective_owner,
                            sender_peer_id,
                        );
                    }
                }

                if let Some(peer_id) = sender_peer_id {
                    for voter in r.delete_votes.into_iter().take(64) {
                        if crate::storage::db::is_matching_node_id(peer_id, &voter) {
                            let _ = cast_delete_vote(&self.db, &r.hash, peer_id);
                            break;
                        }
                    }
                    for voter in r.keep_votes.into_iter().take(64) {
                        if crate::storage::db::is_matching_node_id(peer_id, &voter) {
                            let _ = cast_keep_vote(&self.db, &r.hash, peer_id);
                            break;
                        }
                    }
                    let _ = record_peer_seed(&self.db, &r.hash, peer_id);
                }
                Ok(None)
            }
            SyncMessage::FileDeleted { hash, deleter_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                // SECURITY: ONLY allow deletion if the deleter is the legitimate owner of the file!
                // Non-owners CANNOT unilaterally delete files across peers; they must cast delete votes.
                if let Ok(Some(blob)) = get_blob(&self.db, &hash) {
                    let is_owner = blob
                        .owner_node_id
                        .as_deref()
                        .map(|o| crate::storage::db::is_matching_node_id(o, &deleter_node_id))
                        .unwrap_or(false);
                    // SECURITY (AUDIT-60): Fail closed when sender_peer_id is None.
                    let sender_matches = sender_peer_id
                        .map(|s| crate::storage::db::is_matching_node_id(s, &deleter_node_id))
                        .unwrap_or(false);
                    if is_owner && sender_matches {
                        let _ = delete_blob(&self.db, &hash);
                    } else {
                        tracing::warn!(
                            hash = %hash,
                            deleter = %deleter_node_id,
                            sender = ?sender_peer_id,
                            "Rejected unauthorized unilateral FileDeleted message from non-owner"
                        );
                    }
                }
                Ok(None)
            }
            SyncMessage::FileDeletedTombstone(tombstone) => {
                if !is_valid_blob_hash(&tombstone.hash) {
                    return Ok(None);
                }
                let hash_clone = tombstone.hash.clone();
                if crate::storage::blob_tracker::record_deletion_tombstone(&self.db, &tombstone).unwrap_or(false) {
                    if let Some(ref s) = self.store {
                        let _ = s.tags().delete(hash_clone.as_bytes()).await;
                    }
                }
                Ok(None)
            }
            SyncMessage::TombstoneDump(remote_tombstones) => {
                let _ = apply_remote_tombstones(&self.db, self.store.as_ref(), remote_tombstones).await;
                let my_tombstones = list_tombstones_limited(&self.db, SYNC_BATCH_LIMIT).unwrap_or_default();
                Ok(Some(SyncMessage::TombstoneDump(my_tombstones)))
            }
            SyncMessage::FileVoteDelete {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) || get_blob(&self.db, &hash).ok().flatten().is_none() {
                    return Ok(None);
                }
                // SECURITY (AUDIT-04): Always pass canonical authenticated sender_peer_id, never the wire string
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                    let _ = cast_delete_vote(&self.db, &hash, peer_id);
                } else {
                    tracing::warn!(
                        hash = %hash,
                        voter = %voter_node_id,
                        sender = ?sender_peer_id,
                        "Rejected spoofed FileVoteDelete message"
                    );
                }
                Ok(None)
            }
            SyncMessage::FileUnvoteDelete {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                    let _ = remove_delete_vote(&self.db, &hash, peer_id);
                } else {
                    tracing::warn!(
                        hash = %hash,
                        voter = %voter_node_id,
                        sender = ?sender_peer_id,
                        "Rejected spoofed FileUnvoteDelete message"
                    );
                }
                Ok(None)
            }
            SyncMessage::FileVoteKeep {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) || get_blob(&self.db, &hash).ok().flatten().is_none() {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                    let _ = cast_keep_vote(&self.db, &hash, peer_id);
                } else {
                    tracing::warn!(
                        hash = %hash,
                        voter = %voter_node_id,
                        sender = ?sender_peer_id,
                        "Rejected spoofed FileVoteKeep message"
                    );
                }
                Ok(None)
            }
            SyncMessage::FileUnvoteKeep {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                    let _ = remove_keep_vote(&self.db, &hash, peer_id);
                } else {
                    tracing::warn!(
                        hash = %hash,
                        voter = %voter_node_id,
                        sender = ?sender_peer_id,
                        "Rejected spoofed FileUnvoteKeep message"
                    );
                }
                Ok(None)
            }
            SyncMessage::FileMoved { hash, new_name } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                // SECURITY: Only the file's owner can move or rename it, and target path must be sanitized
                if let Ok(Some(blob)) = get_blob(&self.db, &hash) {
                    let is_owner = sender_peer_id
                        .map(|s| {
                            blob.owner_node_id
                                .as_deref()
                                .map(|o| crate::storage::db::is_matching_node_id(o, s))
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if is_owner {
                        if let Ok(clean_path) = crate::storage::path_utils::sanitize_virtual_path(&new_name) {
                            let _ = rename_blob(&self.db, &hash, &clean_path);
                        } else {
                            tracing::warn!(hash = %hash, new_name = %new_name, "Rejected FileMoved with invalid path");
                        }
                    } else {
                        tracing::warn!(
                            hash = %hash,
                            sender = ?sender_peer_id,
                            owner = ?blob.owner_node_id,
                            "Rejected unauthorized FileMoved message from non-owner"
                        );
                    }
                }
                Ok(None)
            }
            SyncMessage::FileSeeded { hash, seeder_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                // SECURITY (AUDIT-06): Bind seeder identity strictly to authenticated QUIC peer
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &seeder_node_id)) {
                    let _ = record_peer_seed(&self.db, &hash, peer_id);
                }
                Ok(None)
            }
            SyncMessage::FileUnseeded { hash, seeder_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &seeder_node_id)) {
                    let _ = remove_peer_seed(&self.db, &hash, peer_id);
                }
                Ok(None)
            }
            SyncMessage::FileRated {
                hash,
                voter_node_id,
                rating,
            } => {
                if !is_valid_blob_hash(&hash) || get_blob(&self.db, &hash).ok().flatten().is_none() {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                    let _ = crate::storage::blob_tracker::rate_file(&self.db, &hash, peer_id, rating);
                }
                Ok(None)
            }
            SyncMessage::FileQuarantineReport {
                hash,
                reporter_node_id,
                reason,
            } => {
                if !is_valid_blob_hash(&hash) || get_blob(&self.db, &hash).ok().flatten().is_none() {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &reporter_node_id)) {
                    let _ = crate::storage::blob_tracker::report_dangerous(
                        &self.db,
                        &hash,
                        peer_id,
                        reason.as_deref(),
                    );
                }
                Ok(None)
            }
            SyncMessage::SeedingReceipt {
                hash,
                seeder_node_id,
                recipient_node_id,
                bytes_transferred,
                issued_at,
                signature_hex,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                // SECURITY (AUDIT-46): Validate seeder_node_id is a real Ed25519 PublicKey and
                // bind sender_peer_id to either the seeder or recipient to prevent third-party flooding.
                if seeder_node_id.parse::<PublicKey>().is_err() {
                    tracing::warn!("Discarded seeding receipt with invalid seeder_node_id");
                    return Ok(None);
                }
                let sender_authorized = sender_peer_id
                    .map(|s| {
                        crate::storage::db::is_matching_node_id(s, &seeder_node_id)
                            || crate::storage::db::is_matching_node_id(s, &recipient_node_id)
                    })
                    .unwrap_or(false);
                if !sender_authorized {
                    tracing::warn!("Discarded seeding receipt from unrelated third-party sender");
                    return Ok(None);
                }
                // 1. Self-dealing check (AUDIT-18): compare canonicalized node IDs (case/encoding safe)
                if crate::storage::db::is_matching_node_id(&recipient_node_id, &seeder_node_id) {
                    tracing::warn!("Discarded self-dealing seeding receipt");
                    return Ok(None);
                }

                // 2. Must exist in workspace catalog and bytes_transferred must not exceed actual blob size (AUDIT-18)
                let Some(blob) = get_blob(&self.db, &hash).unwrap_or(None) else {
                    return Ok(None);
                };
                if bytes_transferred == 0 || bytes_transferred > blob.size_bytes {
                    tracing::warn!(
                        bytes_transferred,
                        blob_size = blob.size_bytes,
                        "Discarded seeding receipt with invalid bytes_transferred"
                    );
                    return Ok(None);
                }

                // 3. Validate issued_at skew (no >5m future timestamps, no >14d stale receipts — AUDIT-18)
                let now = crate::storage::blob_tracker::now_unix();
                if issued_at > now.saturating_add(300) || issued_at < now.saturating_sub(14 * 86400) {
                    tracing::warn!(issued_at, now, "Discarded seeding receipt outside valid timestamp window");
                    return Ok(None);
                }

                // 4. Cryptographic signature check bound to active network domain (AUDIT-18)
                let net_domain = get_network_domain(&self.db);
                let payload = create_receipt_payload_for_network(
                    &net_domain,
                    &hash,
                    &seeder_node_id,
                    &recipient_node_id,
                    bytes_transferred,
                    issued_at,
                );
                if verify_receipt_signature(&recipient_node_id, &payload, &signature_hex) {
                    let _ = crate::storage::blob_tracker::store_seeding_receipt(
                        &self.db,
                        &hash,
                        &seeder_node_id,
                        &recipient_node_id,
                        bytes_transferred,
                        issued_at,
                        &signature_hex,
                    );
                    tracing::info!(seeder = %seeder_node_id, recipient = %recipient_node_id, "Verified and stored bilateral seeding receipt");
                } else {
                    tracing::warn!("Discarded seeding receipt with invalid or cross-network signature");
                }

                // TODO(governance): When receipt-based governance is enforced, nodes with 0 verified receipts
                // within 14 days will have no vote weight. For now, log this count alongside votes but do NOT
                // reject votes based on receipt count.

                Ok(None)
            }
            SyncMessage::FolderCreated { path } => {
                // SECURITY (AUDIT-06, AUDIT-46): Sanitize folder path and cap total virtual folders
                const MAX_VIRTUAL_FOLDERS: usize = 500;
                if let Ok(clean) = crate::storage::path_utils::sanitize_virtual_path(&path) {
                    let count = crate::storage::blob_tracker::list_virtual_folders(&self.db)
                        .map(|v| v.len())
                        .unwrap_or(MAX_VIRTUAL_FOLDERS);
                    if count < MAX_VIRTUAL_FOLDERS {
                        let _ = crate::storage::blob_tracker::create_virtual_folder(&self.db, &clean);
                    }
                } else {
                    tracing::warn!(path = %path, "Rejected FolderCreated with invalid path");
                }
                Ok(None)
            }
            SyncMessage::FolderDeleted { path } => {
                // SECURITY (AUDIT-06): Sanitize path and enforce check_folder_empty before deletion
                if let Ok(clean) = crate::storage::path_utils::sanitize_virtual_path(&path) {
                    let _ = crate::storage::blob_tracker::delete_virtual_folder(&self.db, &clean);
                } else {
                    tracing::warn!(path = %path, "Rejected FolderDeleted with invalid path");
                }
                Ok(None)
            }
            SyncMessage::NodeAnnounce { node_id: _, app_version } => {
                // SECURITY (AUDIT-06): Always bind version announcements to authenticated sender_peer_id
                if let Some(peer_id) = sender_peer_id {
                    if is_valid_app_version(&app_version) {
                        let _ = crate::storage::blob_tracker::record_peer_version(&self.db, peer_id, &app_version);
                    }
                }
                let my_version = env!("CARGO_PKG_VERSION").to_string();
                Ok(Some(SyncMessage::NodeAnnounce {
                    node_id: self.our_node_id.clone(),
                    app_version: my_version,
                }))
            }
            SyncMessage::SwarmAuthChallenge {
                nonce_hex,
                client_mac_hex,
            } => {
                let Some(peer_id) = sender_peer_id else {
                    anyhow::bail!("Missing authenticated sender_peer_id for SwarmAuthChallenge");
                };
                let secret = self
                    .db
                    .get_setting("network_secret")
                    .unwrap_or_default()
                    .unwrap_or_default();
                if secret.trim().is_empty() {
                    anyhow::bail!("SwarmAuthChallenge rejected on open swarm");
                }
                let nonce = hex::decode(&nonce_hex)
                    .map_err(|_| anyhow::anyhow!("Invalid SwarmAuthChallenge nonce hex"))?;
                if nonce.len() != 32 {
                    anyhow::bail!("Invalid SwarmAuthChallenge nonce length");
                }
                if !verify_swarm_auth_mac(
                    &secret,
                    "client",
                    peer_id,
                    &self.our_node_id,
                    &nonce,
                    &client_mac_hex,
                ) {
                    anyhow::bail!("Invalid SwarmAuthChallenge client MAC");
                }
                let server_mac =
                    compute_swarm_auth_mac(&secret, "server", peer_id, &self.our_node_id, &nonce);
                Ok(Some(SyncMessage::SwarmAuthResponse {
                    server_mac_hex: hex::encode(server_mac),
                }))
            }
            SyncMessage::SwarmAuthResponse { .. } => Ok(None),
        }
    }
}

impl ProtocolHandler for CatalogSyncHandler {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            // SECURITY (AUDIT-27): Reject connections on stale routers after a network switch.
            if this.expected_alpn != get_sync_alpn(&this.db) {
                connection.close(4u32.into(), b"network_switched");
                return Ok(());
            }

            let remote_id = connection.remote_id();
            let sender_peer = Some(remote_id.to_string());

            // Loop to accept all incoming bi-directional streams on this connection
            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                if this.expected_alpn != get_sync_alpn(&this.db) {
                    connection.close(4u32.into(), b"network_switched");
                    break;
                }
                if !check_peer_sync_rate_limit(remote_id) {
                    tracing::warn!(remote = %remote_id, "Catalog sync rate limit exceeded; rejecting stream");
                    let _ = send.finish();
                    continue;
                }
                let Ok(permit) = sync_stream_semaphore().clone().try_acquire_owned() else {
                    tracing::warn!(remote = %remote_id, "Global sync concurrency limit reached; rejecting stream");
                    let _ = send.finish();
                    continue;
                };
                let this = this.clone();
                let sender_peer = sender_peer.clone();
                let is_private_swarm = this.expected_alpn != DEFAULT_SYNC_ALPN;
                tokio::spawn(async move {
                    let _permit = permit;
                    let io_timeout = std::time::Duration::from_secs(15);
                    if let Ok(Ok(bytes)) =
                        tokio::time::timeout(io_timeout, recv.read_to_end(2 * 1024 * 1024)).await
                    {
                        crate::p2p::bandwidth::record_global_download(bytes.len() as u64);
                        if let Ok(msg) = serde_json::from_slice::<SyncMessage>(&bytes) {
                            if is_private_swarm {
                                if matches!(msg, SyncMessage::SwarmAuthChallenge { .. }) {
                                    match this.handle_message(msg, sender_peer.as_deref()).await {
                                        Ok(Some(reply)) => {
                                            // Peer proved knowledge of `network_secret` bound to both EndpointIds.
                                            register_active_peer(remote_id);
                                            record_authenticated_swarm_peer(remote_id);
                                            if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                                let len = reply_bytes.len() as u64;
                                                if tokio::time::timeout(io_timeout, send.write_all(&reply_bytes))
                                                    .await
                                                    .is_ok()
                                                {
                                                    crate::p2p::bandwidth::record_global_upload(len);
                                                }
                                            }
                                        }
                                        _ => {
                                            tracing::warn!(
                                                remote = %remote_id,
                                                "Rejected unauthenticated private-swarm auth challenge"
                                            );
                                        }
                                    }
                                } else if is_authenticated_swarm_peer(remote_id) {
                                    if let Ok(Some(reply)) = this.handle_message(msg, sender_peer.as_deref()).await {
                                        if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                            let len = reply_bytes.len() as u64;
                                            if tokio::time::timeout(io_timeout, send.write_all(&reply_bytes))
                                                .await
                                                .is_ok()
                                            {
                                                crate::p2p::bandwidth::record_global_upload(len);
                                            }
                                        }
                                    }
                                } else {
                                    tracing::warn!(
                                        remote = %remote_id,
                                        "Rejected unauthenticated sync message on private swarm"
                                    );
                                }
                            } else {
                                // SECURITY (AUDIT-43): Register peer only after a valid SyncMessage is parsed
                                // on the active sync ALPN (prevents empty-connection Sybil eviction).
                                register_active_peer(remote_id);
                                record_authenticated_swarm_peer(remote_id);
                                if let Ok(Some(reply)) = this.handle_message(msg, sender_peer.as_deref()).await {
                                    if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                        let len = reply_bytes.len() as u64;
                                        if tokio::time::timeout(io_timeout, send.write_all(&reply_bytes))
                                            .await
                                            .is_ok()
                                        {
                                            crate::p2p::bandwidth::record_global_upload(len);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let _ = send.finish();
                });
            }
            Ok(())
        }
    }
}

/// Global concurrency cap on in-flight incoming catalog sync stream handlers (AUDIT-07).
fn sync_stream_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

#[derive(Debug, Clone, Copy)]
struct ActivePeerEntry {
    peer_id: iroh::EndpointId,
    /// True once this peer completed a catalog sync or outbound verified handshake.
    /// Unsolicited incoming peers (`verified_sync == false`) cannot evict established peers.
    verified_sync: bool,
    last_seen: std::time::Instant,
}

static ACTIVE_SWARM_PEERS: std::sync::RwLock<Vec<ActivePeerEntry>> = std::sync::RwLock::new(Vec::new());

/// Dedicated bounded LRU map of peers authenticated on the active swarm `sync_alpn`.
/// Kept separate from `ACTIVE_SWARM_PEERS` (max 128 broadcast list) so transient broadcast
/// timeouts or >128-peer swarms never lock out legitimate private-swarm blob downloads.
type AuthPeerMap = std::collections::HashMap<iroh::EndpointId, std::time::Instant>;

fn authenticated_swarm_peers() -> &'static std::sync::RwLock<AuthPeerMap> {
    static AUTH_PEERS: std::sync::OnceLock<std::sync::RwLock<AuthPeerMap>> =
        std::sync::OnceLock::new();
    AUTH_PEERS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

pub fn record_authenticated_swarm_peer(peer_id: iroh::EndpointId) {
    const MAX_AUTHENTICATED_PEERS: usize = 2048;
    if let Ok(mut lock) = authenticated_swarm_peers().write() {
        let now = std::time::Instant::now();
        if !lock.contains_key(&peer_id) && lock.len() >= MAX_AUTHENTICATED_PEERS {
            if let Some(oldest) = lock.iter().min_by_key(|(_, ts)| **ts).map(|(k, _)| *k) {
                lock.remove(&oldest);
            }
        }
        lock.insert(peer_id, now);
    }
}

type PeerRateLimiterMap = std::collections::HashMap<iroh::EndpointId, (u32, std::time::Instant)>;

fn peer_sync_rate_limiter() -> &'static std::sync::Mutex<PeerRateLimiterMap> {
    static LIMITER: std::sync::OnceLock<std::sync::Mutex<PeerRateLimiterMap>> =
        std::sync::OnceLock::new();
    LIMITER.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn check_peer_sync_rate_limit(peer_id: iroh::EndpointId) -> bool {
    const MAX_STREAMS_PER_WINDOW: u32 = 40;
    const WINDOW_DURATION: std::time::Duration = std::time::Duration::from_secs(10);
    const MAX_TRACKED_PEERS: usize = 4096;

    // SECURITY (AUDIT-07): Fail closed on poisoned mutex rather than bypassing rate limit.
    let mut lock = match peer_sync_rate_limiter().lock() {
        Ok(guard) => guard,
        Err(_) => return false,
    };

    let now = std::time::Instant::now();
    // Periodically evict stale entries to bound memory usage under ephemeral-key floods.
    if lock.len() >= 1024 {
        lock.retain(|_, (_, ts)| now.duration_since(*ts) <= WINDOW_DURATION * 2);
    }
    if !lock.contains_key(&peer_id) && lock.len() >= MAX_TRACKED_PEERS {
        // SECURITY (AUDIT-43): Evict oldest tracked entry (LRU) rather than globally locking out
        // all new legitimate peers under ephemeral-key floods.
        if let Some(oldest_key) = lock
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| *k)
        {
            lock.remove(&oldest_key);
        }
    }

    let entry = lock.entry(peer_id).or_insert((0, now));
    if now.duration_since(entry.1) > WINDOW_DURATION {
        *entry = (1, now);
        true
    } else if entry.0 < MAX_STREAMS_PER_WINDOW {
        entry.0 += 1;
        true
    } else {
        false
    }
}

fn register_active_peer_in(
    entries: &mut Vec<ActivePeerEntry>,
    peer_id: iroh::EndpointId,
    verified_sync: bool,
    now: std::time::Instant,
) {
    const MAX_ACTIVE_SWARM_PEERS: usize = 128;
    if let Some(existing) = entries.iter_mut().find(|e| e.peer_id == peer_id) {
        existing.last_seen = now;
        if verified_sync {
            existing.verified_sync = true;
        }
        return;
    }
    if entries.len() >= MAX_ACTIVE_SWARM_PEERS {
        // SECURITY (TRACK-6): Prefer evicting the stalest unverified peer so Sybil
        // floods cannot evict established peers that have completed catalog syncs.
        let unverified_victim = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.verified_sync)
            .min_by_key(|(_, e)| e.last_seen)
            .map(|(idx, _)| idx);
        if let Some(idx) = unverified_victim {
            entries.remove(idx);
        } else if verified_sync {
            if let Some((idx, _)) = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_seen)
            {
                entries.remove(idx);
            }
        } else {
            // All 128 slots are held by established verified peers; reject unsolicited admission.
            return;
        }
    }
    entries.push(ActivePeerEntry {
        peer_id,
        verified_sync,
        last_seen: now,
    });
}

fn register_active_peer_with_tier(peer_id: iroh::EndpointId, verified_sync: bool) {
    let now = std::time::Instant::now();
    if let Ok(mut lock) = ACTIVE_SWARM_PEERS.write() {
        register_active_peer_in(&mut lock, peer_id, verified_sync, now);
    }
}

pub fn register_active_peer(peer_id: iroh::EndpointId) {
    register_active_peer_with_tier(peer_id, false);
}

pub fn register_verified_active_peer(peer_id: iroh::EndpointId) {
    register_active_peer_with_tier(peer_id, true);
}

pub fn unregister_active_peer(peer_id: iroh::EndpointId) {
    if let Ok(mut lock) = ACTIVE_SWARM_PEERS.write() {
        lock.retain(|entry| entry.peer_id != peer_id);
    }
}

/// Default shared cooldown window between background catalog syncs for the same peer.
pub const DEFAULT_PEER_SYNC_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(55);

/// Maximum number of peers tracked in the in-memory sync cooldown registry.
const MAX_PEER_SYNC_STATES: usize = 2048;

/// Outcome of a guarded background catalog sync attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerSyncOutcome {
    /// A catalog sync was executed and completed successfully.
    Synced,
    /// Skipped because the peer was synced within the shared cooldown window.
    SkippedCooldown,
    /// Skipped because another background sync for this peer is already in flight.
    SkippedInFlight,
}

#[derive(Debug, Clone, Copy)]
struct PeerSyncState {
    last_synced_at: Option<std::time::Instant>,
    in_flight: bool,
    in_flight_token: Option<u64>,
    updated_at: std::time::Instant,
}

#[derive(Debug, Default)]
struct PeerSyncRegistry {
    entries: std::collections::HashMap<iroh::EndpointId, PeerSyncState>,
    next_token: u64,
}

impl PeerSyncRegistry {
    fn evict_oldest_if_needed(&mut self, peer_id: &iroh::EndpointId) {
        if self.entries.contains_key(peer_id) || self.entries.len() < MAX_PEER_SYNC_STATES {
            return;
        }
        // Prefer evicting the oldest non-in-flight entry so active sync guards are preserved.
        let oldest = self
            .entries
            .iter()
            .filter(|(_, st)| !st.in_flight)
            .min_by_key(|(_, st)| st.updated_at)
            .or_else(|| self.entries.iter().min_by_key(|(_, st)| st.updated_at))
            .map(|(k, _)| *k);
        if let Some(key) = oldest {
            self.entries.remove(&key);
        }
    }

    fn is_due_at(
        &self,
        peer_id: &iroh::EndpointId,
        cooldown: std::time::Duration,
        now: std::time::Instant,
    ) -> bool {
        match self.entries.get(peer_id) {
            Some(st) if st.in_flight => false,
            Some(st) => match st.last_synced_at {
                Some(last) => now.saturating_duration_since(last) >= cooldown,
                None => true,
            },
            None => true,
        }
    }

    fn try_acquire_at(
        &mut self,
        peer_id: iroh::EndpointId,
        cooldown: std::time::Duration,
        now: std::time::Instant,
    ) -> std::result::Result<u64, PeerSyncOutcome> {
        if let Some(st) = self.entries.get(&peer_id) {
            if st.in_flight {
                return Err(PeerSyncOutcome::SkippedInFlight);
            }
            if let Some(last) = st.last_synced_at {
                if now.saturating_duration_since(last) < cooldown {
                    return Err(PeerSyncOutcome::SkippedCooldown);
                }
            }
        }

        self.evict_oldest_if_needed(&peer_id);
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;

        let entry = self.entries.entry(peer_id).or_insert(PeerSyncState {
            last_synced_at: None,
            in_flight: false,
            in_flight_token: None,
            updated_at: now,
        });
        entry.in_flight = true;
        entry.in_flight_token = Some(token);
        entry.updated_at = now;
        Ok(token)
    }

    fn record_synced_at(&mut self, peer_id: iroh::EndpointId, now: std::time::Instant) {
        self.evict_oldest_if_needed(&peer_id);
        let entry = self.entries.entry(peer_id).or_insert(PeerSyncState {
            last_synced_at: None,
            in_flight: false,
            in_flight_token: None,
            updated_at: now,
        });
        entry.last_synced_at = Some(now);
        entry.updated_at = now;
    }

    fn release(&mut self, peer_id: &iroh::EndpointId, token: u64) {
        let should_remove = if let Some(st) = self.entries.get_mut(peer_id) {
            if st.in_flight_token == Some(token) {
                st.in_flight = false;
                st.in_flight_token = None;
                st.last_synced_at.is_none()
            } else {
                false
            }
        } else {
            false
        };
        if should_remove {
            self.entries.remove(peer_id);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

fn peer_sync_states() -> &'static std::sync::Mutex<PeerSyncRegistry> {
    static SYNC_STATES: std::sync::OnceLock<std::sync::Mutex<PeerSyncRegistry>> =
        std::sync::OnceLock::new();
    SYNC_STATES.get_or_init(|| std::sync::Mutex::new(PeerSyncRegistry::default()))
}

/// RAII guard that clears the per-peer `in_flight` flag when dropped (including on error,
/// timeout cancellation, task abort, or panic).
#[derive(Debug)]
struct PeerSyncGuard {
    peer_id: iroh::EndpointId,
    token: u64,
}

impl Drop for PeerSyncGuard {
    fn drop(&mut self) {
        let mut lock = peer_sync_states()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lock.release(&self.peer_id, self.token);
    }
}

fn try_acquire_peer_sync_guard(
    peer_id: iroh::EndpointId,
    cooldown: std::time::Duration,
) -> std::result::Result<PeerSyncGuard, PeerSyncOutcome> {
    let now = std::time::Instant::now();
    let mut lock = match peer_sync_states().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let token = lock.try_acquire_at(peer_id, cooldown, now)?;
    Ok(PeerSyncGuard { peer_id, token })
}

/// Record that a catalog sync with `peer_id` completed successfully right now.
pub fn record_peer_synced(peer_id: iroh::EndpointId) {
    let now = std::time::Instant::now();
    let mut lock = peer_sync_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    lock.record_synced_at(peer_id, now);
    drop(lock);
    register_verified_active_peer(peer_id);
}

/// Fast non-mutating check whether a peer is currently eligible for a background sync.
pub fn is_peer_sync_due(peer_id: iroh::EndpointId, cooldown: std::time::Duration) -> bool {
    let now = std::time::Instant::now();
    match peer_sync_states().lock() {
        Ok(lock) => lock.is_due_at(&peer_id, cooldown, now),
        Err(poisoned) => poisoned.into_inner().is_due_at(&peer_id, cooldown, now),
    }
}

/// Clear all registered active & authenticated swarm peers (called on network switch, AUDIT-27).
pub fn clear_active_peers() {
    if let Ok(mut lock) = ACTIVE_SWARM_PEERS.write() {
        lock.clear();
    }
    if let Ok(mut lock) = authenticated_swarm_peers().write() {
        lock.clear();
    }
    let mut lock = peer_sync_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    lock.clear();
}

/// Check whether `peer_id` has authenticated on the active swarm sync ALPN (AUDIT-27).
pub fn is_authenticated_swarm_peer(peer_id: iroh::EndpointId) -> bool {
    if let Ok(lock) = authenticated_swarm_peers().read() {
        if lock.contains_key(&peer_id) {
            return true;
        }
    }
    if let Ok(lock) = ACTIVE_SWARM_PEERS.read() {
        lock.iter().any(|entry| entry.peer_id == peer_id)
    } else {
        false
    }
}

/// Perform mutual keyed-BLAKE3 challenge-response over an established sync connection
/// on private swarms (`network_secret` non-empty).
/// Returns `Ok(())` immediately on open swarms.
pub async fn perform_private_swarm_auth(
    connection: &iroh::endpoint::Connection,
    db: &Database,
    our_node_id: iroh::EndpointId,
    peer_id: iroh::EndpointId,
    io_timeout: std::time::Duration,
) -> Result<()> {
    let secret = db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    if secret.trim().is_empty() {
        return Ok(());
    }

    let my_id_str = our_node_id.to_string();
    let peer_id_str = peer_id.to_string();
    let nonce = SecretKey::generate().to_bytes();
    let client_mac = compute_swarm_auth_mac(&secret, "client", &my_id_str, &peer_id_str, &nonce);

    let (mut send, mut recv) = tokio::time::timeout(io_timeout, connection.open_bi())
        .await
        .map_err(|_| anyhow::anyhow!("Timed out opening private-swarm auth stream"))??;

    let challenge = SyncMessage::SwarmAuthChallenge {
        nonce_hex: hex::encode(nonce),
        client_mac_hex: hex::encode(client_mac),
    };
    let bytes = serde_json::to_vec(&challenge)?;
    tokio::time::timeout(io_timeout, send.write_all(&bytes))
        .await
        .map_err(|_| anyhow::anyhow!("Timed out writing private-swarm auth challenge"))??;
    let _ = send.finish();

    let reply_bytes = tokio::time::timeout(io_timeout, recv.read_to_end(16 * 1024))
        .await
        .map_err(|_| anyhow::anyhow!("Timed out reading private-swarm auth response"))??;

    let SyncMessage::SwarmAuthResponse { server_mac_hex } =
        serde_json::from_slice::<SyncMessage>(&reply_bytes)
            .map_err(|_| anyhow::anyhow!("Invalid private-swarm auth response payload"))?
    else {
        anyhow::bail!("Unexpected message during private-swarm auth handshake");
    };

    if !verify_swarm_auth_mac(
        &secret,
        "server",
        &my_id_str,
        &peer_id_str,
        &nonce,
        &server_mac_hex,
    ) {
        anyhow::bail!("Remote peer failed private-swarm authentication");
    }

    Ok(())
}

/// On private swarms (`network_secret` set), perform a mutual `SwarmAuthChallenge` handshake
/// over the active private `sync_alpn` before dialing `iroh_blobs::ALPN`, so both peers verify
/// knowledge of `network_secret` even for transitive seeders or after a peer restart.
pub async fn ensure_private_swarm_auth(
    endpoint: &Endpoint,
    db: &Database,
    peer_id: iroh::EndpointId,
) {
    let alpn = get_sync_alpn(db);
    if alpn == DEFAULT_SYNC_ALPN {
        return;
    }
    let peer_addr = crate::p2p::network_profile::sanitize_endpoint_addr(
        db,
        EndpointAddr::from(peer_id),
        endpoint.addr().relay_urls().cloned(),
    );
    let handshake_timeout = std::time::Duration::from_secs(5);
    let our_id = endpoint.id();
    let _ = tokio::time::timeout(handshake_timeout, async move {
        if let Ok(conn) = endpoint.connect(peer_addr, &alpn).await {
            if perform_private_swarm_auth(&conn, db, our_id, peer_id, handshake_timeout)
                .await
                .is_ok()
            {
                record_authenticated_swarm_peer(peer_id);
            } else {
                conn.close(2u32.into(), b"unauthorized_swarm_peer");
            }
        }
    })
    .await;
}

/// Rate limit incoming blob connections per peer (AUDIT-27).
pub fn check_peer_blob_rate_limit(peer_id: iroh::EndpointId) -> bool {
    check_peer_sync_rate_limit(peer_id)
}

/// Retrieve all currently registered active peer endpoint IDs.
pub fn get_active_peer_ids() -> Vec<iroh::EndpointId> {
    if let Ok(lock) = ACTIVE_SWARM_PEERS.read() {
        lock.iter().map(|entry| entry.peer_id).collect()
    } else {
        Vec::new()
    }
}

/// Default concurrency limit for bounded parallel peer syncs and lookups.
pub const DEFAULT_PEER_SYNC_CONCURRENCY: usize = 8;

/// Default per-peer timeout for bounded parallel peer syncs and rendezvous dials.
pub const DEFAULT_PEER_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Default concurrency limit for bounded parallel blob status checks.
pub const DEFAULT_BLOB_STATUS_CONCURRENCY: usize = 24;

/// Execute an async operation across `items` with bounded concurrency (`max_concurrency`)
/// and an optional per-item timeout (`per_item_timeout`) using `tokio::sync::Semaphore`
/// and `tokio::task::JoinSet`.
///
/// The semaphore permit is acquired before starting the per-item timeout so queued items
/// are not penalized while waiting for a concurrency slot.
pub async fn run_bounded_concurrent<T, F, Fut>(
    items: impl IntoIterator<Item = T>,
    max_concurrency: usize,
    per_item_timeout: Option<std::time::Duration>,
    op: F,
) where
    T: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let items: Vec<T> = items.into_iter().collect();
    if items.is_empty() {
        return;
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(max_concurrency.max(1)));
    let op = Arc::new(op);
    let mut set = tokio::task::JoinSet::new();

    for item in items {
        let sem_clone = sem.clone();
        let op_clone = op.clone();
        set.spawn(async move {
            let Ok(_permit) = sem_clone.acquire_owned().await else {
                return;
            };
            match per_item_timeout {
                Some(timeout) => {
                    let _ = tokio::time::timeout(timeout, op_clone(item)).await;
                }
                None => {
                    op_clone(item).await;
                }
            }
        });
    }

    while set.join_next().await.is_some() {}
}

/// Map an async operation across `items` with bounded concurrency (`max_concurrency`),
/// preserving input order in the returned `Vec`.
pub async fn map_bounded_concurrent<T, R, F, Fut>(
    items: impl IntoIterator<Item = T>,
    max_concurrency: usize,
    op: F,
) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + Send + 'static,
{
    let items: Vec<T> = items.into_iter().collect();
    let count = items.len();
    if count == 0 {
        return Vec::new();
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(max_concurrency.max(1)));
    let op = Arc::new(op);
    let mut set = tokio::task::JoinSet::new();

    for (idx, item) in items.into_iter().enumerate() {
        let sem_clone = sem.clone();
        let op_clone = op.clone();
        set.spawn(async move {
            let _permit = sem_clone
                .acquire_owned()
                .await
                .expect("semaphore should not be closed");
            (idx, op_clone(item).await)
        });
    }

    let mut ordered: Vec<Option<R>> = (0..count).map(|_| None).collect();
    while let Some(res) = set.join_next().await {
        if let Ok((idx, value)) = res {
            ordered[idx] = Some(value);
        }
    }

    ordered.into_iter().flatten().collect()
}

/// Fan out `sync_catalog_with_peer` across `peer_addrs` with bounded concurrency and
/// per-peer timeouts so slow or unresponsive peers do not block remaining peers.
pub async fn sync_catalog_with_peers(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addrs: Vec<EndpointAddr>,
    max_concurrency: usize,
    per_peer_timeout: std::time::Duration,
) {
    if peer_addrs.is_empty() {
        return;
    }

    let endpoint = endpoint.clone();
    let db = db.clone();
    let store = store.cloned();

    run_bounded_concurrent(
        peer_addrs,
        max_concurrency,
        Some(per_peer_timeout),
        move |addr| {
            let endpoint = endpoint.clone();
            let db = db.clone();
            let store = store.clone();
            async move {
                let _ = sync_catalog_with_peer(&endpoint, &db, store.as_ref(), addr).await;
            }
        },
    )
    .await;
}

/// Fan out `sync_catalog_with_peer_if_due` across `peer_addrs` with bounded concurrency,
/// per-peer timeouts, and the shared per-peer cooldown / `in_flight` guard for background loops.
pub async fn sync_catalog_with_peers_if_due(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addrs: Vec<EndpointAddr>,
    max_concurrency: usize,
    per_peer_timeout: std::time::Duration,
) {
    if peer_addrs.is_empty() {
        return;
    }

    let endpoint = endpoint.clone();
    let db = db.clone();
    let store = store.cloned();

    run_bounded_concurrent(
        peer_addrs,
        max_concurrency,
        Some(per_peer_timeout),
        move |addr| {
            let endpoint = endpoint.clone();
            let db = db.clone();
            let store = store.clone();
            async move {
                let _ = sync_catalog_with_peer_if_due(&endpoint, &db, store.as_ref(), addr).await;
            }
        },
    )
    .await;
}

/// Populate `is_cached` on each catalog record using bounded-parallel `store.blobs().status()` calls.
pub async fn populate_records_is_cached(
    store: &iroh_blobs::store::fs::FsStore,
    records: &mut [BlobRecord],
) {
    if records.is_empty() {
        return;
    }

    let hashes: Vec<Option<iroh_blobs::Hash>> = records
        .iter()
        .map(|rec| rec.hash.parse::<iroh_blobs::Hash>().ok())
        .collect();
    let store = store.clone();

    let statuses = map_bounded_concurrent(hashes, DEFAULT_BLOB_STATUS_CONCURRENCY, move |parsed_opt| {
        let store = store.clone();
        async move {
            match parsed_opt {
                Some(parsed) => Some(matches!(
                    store.blobs().status(parsed).await,
                    Ok(iroh_blobs::api::blobs::BlobStatus::Complete { .. })
                )),
                None => None,
            }
        }
    })
    .await;

    for (rec, cached_opt) in records.iter_mut().zip(statuses) {
        if let Some(is_cached) = cached_opt {
            rec.is_cached = is_cached;
        }
    }
}

/// Perform a bi-directional catalog exchange with a remote peer.
pub async fn sync_catalog_with_peer(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addr: EndpointAddr,
) -> Result<()> {
    let peer_addr = crate::p2p::network_profile::sanitize_endpoint_addr(
        db,
        peer_addr,
        endpoint.addr().relay_urls().cloned(),
    );
    let peer_id_str = peer_addr.id.to_string();
    let alpn = get_sync_alpn(db);
    let connect_timeout = std::time::Duration::from_secs(10);
    let io_timeout = std::time::Duration::from_secs(15);

    // SECURITY (AUDIT-32): Bound connect and all stream I/O with explicit timeouts so a
    // stalling peer cannot permanently freeze background discovery/anti-entropy loops.
    let connection = match tokio::time::timeout(connect_timeout, endpoint.connect(peer_addr.clone(), &alpn)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            unregister_active_peer(peer_addr.id);
            return Err(e.into());
        }
        Err(_) => {
            unregister_active_peer(peer_addr.id);
            anyhow::bail!("Timed out connecting to peer {peer_id_str}");
        }
    };

    // SECURITY: On private swarms, verify mutual knowledge of `network_secret` bound to both
    // endpoint IDs BEFORE marking the peer authenticated or transmitting TombstoneDump/CatalogDump.
    if alpn != DEFAULT_SYNC_ALPN {
        if let Err(e) = perform_private_swarm_auth(&connection, db, endpoint.id(), peer_addr.id, io_timeout).await {
            tracing::warn!(peer = %peer_id_str, error = %e, "Rejected unauthenticated private-swarm peer during sync");
            unregister_active_peer(peer_addr.id);
            connection.close(2u32.into(), b"unauthorized_swarm_peer");
            return Err(e);
        }
    }

    register_active_peer(peer_addr.id);
    record_authenticated_swarm_peer(peer_addr.id);

    // Run NodeAnnounce and CatalogDigestCheck concurrently over separate QUIC streams,
    // then run TombstoneDump (if needed) strictly before CompactCatalogDump/CatalogDump
    // so legitimate owner deletions purge before catalog records merge.
    let my_node_id = endpoint.id().to_string();
    let my_version = env!("CARGO_PKG_VERSION").to_string();
    let announce_fut = async {
        if let Ok(Ok((mut ann_send, mut ann_recv))) =
            tokio::time::timeout(io_timeout, connection.open_bi()).await
        {
            let ann_msg = SyncMessage::NodeAnnounce {
                node_id: my_node_id.clone(),
                app_version: my_version,
            };
            if let Ok(ann_bytes) = serde_json::to_vec(&ann_msg) {
                let _ = tokio::time::timeout(io_timeout, ann_send.write_all(&ann_bytes)).await;
                let _ = ann_send.finish();
                if let Ok(Ok(reply)) =
                    tokio::time::timeout(io_timeout, ann_recv.read_to_end(64 * 1024)).await
                {
                    if let Ok(SyncMessage::NodeAnnounce {
                        node_id: _,
                        app_version,
                    }) = serde_json::from_slice(&reply)
                    {
                        if is_valid_app_version(&app_version) {
                            let _ = crate::storage::blob_tracker::record_peer_version(
                                db,
                                &peer_id_str,
                                &app_version,
                            );
                        }
                    } else {
                        let _ = crate::storage::blob_tracker::record_peer_version(
                            db,
                            &peer_id_str,
                            "0.1.0",
                        );
                    }
                } else {
                    let _ =
                        crate::storage::blob_tracker::record_peer_version(db, &peer_id_str, "0.1.0");
                }
            }
        } else {
            let _ = crate::storage::blob_tracker::record_peer_version(db, &peer_id_str, "0.1.0");
        }
    };

    let digest_fut = async {
        // Load local top-500 tombstones and lean catalog entries once for digest negotiation
        let my_tombstones = list_tombstones_limited(db, SYNC_BATCH_LIMIT).unwrap_or_default();
        let my_entries = load_sync_catalog_entries(db, store, &my_node_id).await?;
        let my_catalog_digest = compute_catalog_digest(&my_entries);
        let my_tombstone_digest = compute_tombstone_digest(&my_tombstones);

        // 1. Attempt 1-RTT digest negotiation with updated peers.
        // Older peers fail JSON deserialization of CatalogDigestCheck and close the stream with 0 bytes,
        // which triggers automatic fallback to legacy TombstoneDump + CatalogDump streams.
        let mut digest_reply: Option<(bool, bool)> = None;
        if let Ok(Ok((mut d_send, mut d_recv))) =
            tokio::time::timeout(io_timeout, connection.open_bi()).await
        {
            let d_msg = SyncMessage::CatalogDigestCheck {
                catalog_digest: my_catalog_digest,
                tombstone_digest: my_tombstone_digest,
            };
            if let Ok(d_bytes) = serde_json::to_vec(&d_msg) {
                let d_len = d_bytes.len() as u64;
                if tokio::time::timeout(io_timeout, d_send.write_all(&d_bytes))
                    .await
                    .is_ok()
                {
                    crate::p2p::bandwidth::record_global_upload(d_len);
                    let _ = d_send.finish();
                    if let Ok(Ok(d_reply_bytes)) =
                        tokio::time::timeout(io_timeout, d_recv.read_to_end(64 * 1024)).await
                    {
                        if !d_reply_bytes.is_empty() {
                            crate::p2p::bandwidth::record_global_download(
                                d_reply_bytes.len() as u64,
                            );
                            if let Ok(SyncMessage::CatalogDigestReply {
                                catalog_matches,
                                tombstone_matches,
                            }) = serde_json::from_slice::<SyncMessage>(&d_reply_bytes)
                            {
                                digest_reply = Some((catalog_matches, tombstone_matches));
                            }
                        }
                    }
                }
            }
        }

        Ok::<_, anyhow::Error>((my_tombstones, my_entries, digest_reply))
    };

    let ((), digest_res) = tokio::join!(announce_fut, digest_fut);
    let (my_tombstones, mut my_entries, digest_reply) = digest_res?;

    let (use_legacy_fallback, need_tombstones, need_catalog) = match digest_reply {
        Some((catalog_matches, tombstone_matches)) => (false, !tombstone_matches, !catalog_matches),
        None => (true, true, true),
    };

    if !need_tombstones && !need_catalog {
        record_peer_synced(peer_addr.id);
        return Ok(());
    }

    // 2. Synchronize cryptographically signed deletion tombstones first when needed
    // so any files deleted by their legitimate owners are purged locally and remotely before catalog exchange
    if need_tombstones {
        if let Ok(Ok((mut t_send, mut t_recv))) = tokio::time::timeout(io_timeout, connection.open_bi()).await {
            let t_msg = SyncMessage::TombstoneDump(my_tombstones);
            if let Ok(t_bytes) = serde_json::to_vec(&t_msg) {
                let t_len = t_bytes.len() as u64;
                if tokio::time::timeout(io_timeout, t_send.write_all(&t_bytes)).await.is_ok() {
                    crate::p2p::bandwidth::record_global_upload(t_len);
                }
                let _ = t_send.finish();
                if let Ok(Ok(t_reply_bytes)) = tokio::time::timeout(io_timeout, t_recv.read_to_end(1024 * 1024)).await {
                    crate::p2p::bandwidth::record_global_download(t_reply_bytes.len() as u64);
                    if let Ok(SyncMessage::TombstoneDump(remote_tombstones)) =
                        serde_json::from_slice::<SyncMessage>(&t_reply_bytes)
                    {
                        let applied = apply_remote_tombstones(db, store, remote_tombstones).await;
                        if applied > 0 && need_catalog {
                            my_entries = load_sync_catalog_entries(db, store, &my_node_id).await?;
                        }
                    }
                }
            }
        }
    }

    if !need_catalog {
        record_peer_synced(peer_addr.id);
        return Ok(());
    }

    let (mut send, mut recv) = tokio::time::timeout(io_timeout, connection.open_bi())
        .await
        .map_err(|_| anyhow::anyhow!("Timed out opening catalog sync stream"))??;

    if use_legacy_fallback {
        // Legacy peer fallback: send CatalogDump built from the lean SQL-limited query
        let my_records: Vec<BlobRecord> = my_entries
            .into_iter()
            .map(|e| e.into_legacy_blob_record(&my_node_id))
            .collect();
        let msg = SyncMessage::CatalogDump(my_records);
        let bytes = serde_json::to_vec(&msg)?;

        let len = bytes.len() as u64;
        tokio::time::timeout(io_timeout, send.write_all(&bytes))
            .await
            .map_err(|_| anyhow::anyhow!("Timed out writing catalog sync payload"))??;
        crate::p2p::bandwidth::record_global_upload(len);
        let _ = send.finish();

        // Read the remote legacy catalog response (preserving 2 MB limit)
        if let Ok(Ok(reply_bytes)) = tokio::time::timeout(io_timeout, recv.read_to_end(2 * 1024 * 1024)).await {
            crate::p2p::bandwidth::record_global_download(reply_bytes.len() as u64);
            if let Ok(SyncMessage::CatalogDump(mut remote_records)) =
                serde_json::from_slice::<SyncMessage>(&reply_bytes)
            {
                remote_records.truncate(SYNC_BATCH_LIMIT);
                let db_clone = db.clone();
                let peer_id_clone = peer_id_str.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let normalized =
                        normalize_remote_catalog_records(remote_records, Some(&peer_id_clone));
                    ingest_remote_catalog_batch(&db_clone, normalized, Some(&peer_id_clone))
                })
                .await;
            }
        }
    } else {
        // Modern peer path: send compact 7-field catalog entries
        let msg = SyncMessage::CompactCatalogDump(my_entries);
        let bytes = serde_json::to_vec(&msg)?;

        let len = bytes.len() as u64;
        tokio::time::timeout(io_timeout, send.write_all(&bytes))
            .await
            .map_err(|_| anyhow::anyhow!("Timed out writing compact catalog sync payload"))??;
        crate::p2p::bandwidth::record_global_upload(len);
        let _ = send.finish();

        // Read the remote compact catalog response (preserving 2 MB limit)
        if let Ok(Ok(reply_bytes)) = tokio::time::timeout(io_timeout, recv.read_to_end(2 * 1024 * 1024)).await {
            crate::p2p::bandwidth::record_global_download(reply_bytes.len() as u64);
            if let Ok(SyncMessage::CompactCatalogDump(remote_entries)) =
                serde_json::from_slice::<SyncMessage>(&reply_bytes)
            {
                apply_compact_catalog_entries(db, remote_entries, Some(&peer_id_str)).await;
            }
        }
    }

    record_peer_synced(peer_addr.id);
    Ok(())
}

/// Guarded background entry point for catalog synchronization with a shared per-peer cooldown
/// (`DEFAULT_PEER_SYNC_COOLDOWN`) and `in_flight` deduplication.
///
/// Use `sync_catalog_with_peer` directly for explicit user-triggered refreshes.
pub async fn sync_catalog_with_peer_if_due(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addr: EndpointAddr,
) -> Result<PeerSyncOutcome> {
    sync_catalog_with_peer_if_due_with_cooldown(
        endpoint,
        db,
        store,
        peer_addr,
        DEFAULT_PEER_SYNC_COOLDOWN,
    )
    .await
}

/// Guarded background catalog sync with an explicit cooldown window.
pub async fn sync_catalog_with_peer_if_due_with_cooldown(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addr: EndpointAddr,
    cooldown: std::time::Duration,
) -> Result<PeerSyncOutcome> {
    let _guard = match try_acquire_peer_sync_guard(peer_addr.id, cooldown) {
        Ok(guard) => guard,
        Err(skipped) => {
            tracing::debug!(
                peer = %peer_addr.id,
                outcome = ?skipped,
                "Skipping background catalog sync due to shared cooldown/in-flight guard"
            );
            return Ok(skipped);
        }
    };

    // Mutex is NOT held across `.await`; `_guard` releases `in_flight` on drop (including error/timeout/panic).
    sync_catalog_with_peer(endpoint, db, store, peer_addr).await?;
    Ok(PeerSyncOutcome::Synced)
}

/// Broadcast a catalog mutation event to all actively connected swarm peers.
pub async fn broadcast_catalog_event(endpoint: &Endpoint, alpn: &[u8], msg: SyncMessage) {
    broadcast_catalog_event_inner(endpoint, None, alpn, msg).await;
}

/// Broadcast a catalog mutation event to all actively connected swarm peers, performing
/// mutual private-swarm authentication when `network_secret` is configured so broadcasts
/// succeed even after a remote peer restarts.
pub async fn broadcast_catalog_event_with_db(
    endpoint: &Endpoint,
    db: &Database,
    alpn: &[u8],
    msg: SyncMessage,
) {
    let secret = db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    let opt_secret = if secret.trim().is_empty() {
        None
    } else {
        Some(secret)
    };
    broadcast_catalog_event_inner(endpoint, opt_secret, alpn, msg).await;
}

async fn broadcast_catalog_event_inner(
    endpoint: &Endpoint,
    network_secret: Option<String>,
    alpn: &[u8],
    msg: SyncMessage,
) {
    let bytes = match serde_json::to_vec(&msg) {
        Ok(b) => b,
        Err(_) => return,
    };

    let alpn_vec = alpn.to_vec();
    let peers: Vec<iroh::EndpointId> = get_active_peer_ids();

    // SECURITY (AUDIT-11, AUDIT-30): Use the atomic Campus Stealth flag rather than checking
    // local_addr.ip_addrs(), which still contains local bound socket IPs under AddrFilter::relay_only().
    let local_addr = endpoint.addr();
    let relay_only = crate::p2p::network_profile::is_campus_stealth_active();
    let local_relays: Vec<iroh::RelayUrl> = local_addr.relay_urls().cloned().collect();
    let our_id = endpoint.id();

    for peer_id in peers {
        let mut peer_addr = EndpointAddr::new(peer_id);
        if relay_only {
            if local_relays.is_empty() {
                if let Ok(eu) = crate::p2p::relay::EU_RELAY_URL.parse::<iroh::RelayUrl>() {
                    peer_addr = peer_addr.with_relay_url(eu);
                }
            } else {
                for r in &local_relays {
                    peer_addr = peer_addr.with_relay_url(r.clone());
                }
            }
        }
        let ep = endpoint.clone();
        let payload = bytes.clone();
        let proto = alpn_vec.clone();
        let secret_opt = network_secret.clone();
        tokio::spawn(async move {
            let task_timeout = std::time::Duration::from_secs(10);
            let res = tokio::time::timeout(task_timeout, async move {
                if let Ok(conn) = ep.connect(peer_addr, &proto).await {
                    if let Some(ref secret) = secret_opt {
                        let my_id_str = our_id.to_string();
                        let peer_id_str = peer_id.to_string();
                        let nonce = SecretKey::generate().to_bytes();
                        let client_mac = compute_swarm_auth_mac(
                            secret,
                            "client",
                            &my_id_str,
                            &peer_id_str,
                            &nonce,
                        );
                        let auth_ok = async {
                            let (mut auth_send, mut auth_recv) = conn.open_bi().await.ok()?;
                            let challenge = SyncMessage::SwarmAuthChallenge {
                                nonce_hex: hex::encode(nonce),
                                client_mac_hex: hex::encode(client_mac),
                            };
                            let challenge_bytes = serde_json::to_vec(&challenge).ok()?;
                            auth_send.write_all(&challenge_bytes).await.ok()?;
                            let _ = auth_send.finish();
                            let reply_bytes = auth_recv.read_to_end(16 * 1024).await.ok()?;
                            let SyncMessage::SwarmAuthResponse { server_mac_hex } =
                                serde_json::from_slice::<SyncMessage>(&reply_bytes).ok()?
                            else {
                                return None;
                            };
                            if verify_swarm_auth_mac(
                                secret,
                                "server",
                                &my_id_str,
                                &peer_id_str,
                                &nonce,
                                &server_mac_hex,
                            ) {
                                Some(())
                            } else {
                                None
                            }
                        }
                        .await
                        .is_some();
                        if !auth_ok {
                            conn.close(2u32.into(), b"unauthorized_swarm_peer");
                            return false;
                        }
                        record_authenticated_swarm_peer(peer_id);
                    }
                    if let Ok((mut send, _)) = conn.open_bi().await {
                        let len = payload.len() as u64;
                        let _ = send.write_all(&payload).await;
                        crate::p2p::bandwidth::record_global_upload(len);
                        let _ = send.finish();
                    }
                    true
                } else {
                    false
                }
            })
            .await;
            if !matches!(res, Ok(true)) {
                unregister_active_peer(peer_id);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_sync_alpn_derivation() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        // Default when secret is unset
        let default_alpn = get_sync_alpn(&db);
        assert_eq!(default_alpn, b"/p2pstud/sync/1");

        // When secret is configured
        db.set_setting("network_secret", "course-math-2026").unwrap();
        let math_alpn = get_sync_alpn(&db);
        assert!(math_alpn.starts_with(b"/p2pstud/sync/1/"));
        assert_ne!(math_alpn, default_alpn);

        // Different secret produces different ALPN
        db.set_setting("network_secret", "course-cs-2026").unwrap();
        let cs_alpn = get_sync_alpn(&db);
        assert_ne!(math_alpn, cs_alpn);

        // Whitespace is trimmed
        db.set_setting("network_secret", "  course-math-2026  ").unwrap();
        assert_eq!(get_sync_alpn(&db), math_alpn);
    }

    #[test]
    fn test_blob_hash_validation() {
        assert!(is_valid_blob_hash("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
        assert!(!is_valid_blob_hash("invalid"));
        assert!(!is_valid_blob_hash(""));
        assert!(!is_valid_blob_hash("../../../etc/passwd"));
    }

    #[test]
    fn test_seeding_receipt_signing_and_verification() {
        let recipient_key = SecretKey::generate();
        let recipient_node_id = recipient_key.public().to_string();
        let seeder_key = SecretKey::generate();
        let seeder_node_id = seeder_key.public().to_string();

        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let payload = create_receipt_payload(hash, &seeder_node_id, &recipient_node_id, 1048576, 1700000000);

        let signature_hex = sign_receipt(&recipient_key, &payload);
        assert_eq!(signature_hex.len(), 128);

        // Verification with correct key succeeds
        assert!(verify_receipt_signature(&recipient_node_id, &payload, &signature_hex));

        // Tampered payload fails
        let tampered_payload = create_receipt_payload(hash, &seeder_node_id, &recipient_node_id, 2048576, 1700000000);
        assert!(!verify_receipt_signature(&recipient_node_id, &tampered_payload, &signature_hex));

        // Wrong signer key fails
        assert!(!verify_receipt_signature(&seeder_node_id, &payload, &signature_hex));
    }

    #[tokio::test]
    async fn test_offline_conflict_resolution_older_wins() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let handler = CatalogSyncHandler::new(db.clone(), None, "nodeA".to_string());

        let local_hash = "0000000000000000000000000000000000000000000000000000000000000001";
        let incoming_hash = "0000000000000000000000000000000000000000000000000000000000000002";

        // Local file created at timestamp 2000
        crate::storage::blob_tracker::upsert_blob(&db, local_hash, Some("notes.pdf"), 500, false, Some("nodeA")).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET last_accessed_at = 2000, catalog_first_seen_at = 2000 WHERE hash = ?1",
                rusqlite::params![local_hash],
            ).unwrap();
        }

        let node_b_id = SecretKey::generate().public().to_string();

        // Incoming file created earlier at timestamp 1000 with same name "notes.pdf"
        let incoming_record = BlobRecord {
            hash: incoming_hash.to_string(),
            name: Some("notes.pdf".to_string()),
            size_bytes: 600,
            last_accessed_at: 1000,
            is_pinned: false,
            owner_node_id: Some(node_b_id.clone()),
            catalog_first_seen_at: Some(1000),
            ..Default::default()
        };

        let _ = handler.handle_message(SyncMessage::FileAdded(incoming_record), Some(&node_b_id)).await;

        // SECURITY (AUDIT-05): Existing local file keeps its original path; untrusted remote
        // peer cannot hijack or displace it by forging an older timestamp.
        let local_blob = get_blob(&db, local_hash).unwrap().unwrap();
        assert_eq!(local_blob.name.as_deref(), Some("notes.pdf"));

        // Incoming conflicting file is deterministically renamed with the sender's short ID
        let incoming_blob = get_blob(&db, incoming_hash).unwrap().unwrap();
        let incoming_name = incoming_blob.name.unwrap();
        assert!(incoming_name.starts_with("notes (") && incoming_name.ends_with(").pdf"));
    }

    #[test]
    fn test_peer_sync_rate_limiter_blocks_burst() {
        let peer_a = SecretKey::generate().public();
        let peer_b = SecretKey::generate().public();

        // First 40 streams from peer_a within the 10s window are allowed
        for i in 0..40 {
            assert!(
                check_peer_sync_rate_limit(peer_a),
                "Stream {i} should be allowed within burst limit"
            );
        }
        // 41st stream from peer_a is throttled
        assert!(!check_peer_sync_rate_limit(peer_a));

        // Independent peer_b is not affected
        assert!(check_peer_sync_rate_limit(peer_b));
    }

    #[tokio::test]
    async fn audit_04_and_06_sync_vote_canonicalization_and_folder_guards() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        crate::storage::blob_tracker::upsert_blob(&db, hash, Some("Course/notes.pdf"), 1024, false, Some("owner_x")).unwrap();
        crate::storage::blob_tracker::create_virtual_folder(&db, "Course").unwrap();

        // AUDIT-04: Single peer sending case/whitespace variants of its ID only gets 1 delete vote
        let sender = SecretKey::generate().public().to_string();
        let _ = handler
            .handle_message(
                SyncMessage::FileVoteDelete {
                    hash: hash.to_string(),
                    voter_node_id: sender.clone(),
                },
                Some(&sender),
            )
            .await;
        let _ = handler
            .handle_message(
                SyncMessage::FileVoteDelete {
                    hash: hash.to_string(),
                    voter_node_id: format!("  {}  ", sender.to_ascii_uppercase()),
                },
                Some(&sender),
            )
            .await;
        let rec = get_blob(&db, hash).unwrap().unwrap();
        assert_eq!(rec.delete_votes.len(), 1);

        // AUDIT-06: FolderDeleted on non-empty folder must NOT remove it
        let _ = handler
            .handle_message(
                SyncMessage::FolderDeleted {
                    path: "Course".to_string(),
                },
                Some(&sender),
            )
            .await;
        let folders = crate::storage::blob_tracker::list_virtual_folders(&db).unwrap();
        assert!(folders.contains(&"Course".to_string()));

        // AUDIT-06: Spoofed NodeAnnounce records authenticated sender, not forged node_id
        let _ = handler
            .handle_message(
                SyncMessage::NodeAnnounce {
                    node_id: "forged_fake_peer".to_string(),
                    app_version: "0.1.59".to_string(),
                },
                Some(&sender),
            )
            .await;
        let conn = db.lock();
        let forged_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM peer_versions WHERE node_id = 'forged_fake_peer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(forged_count, 0);
    }

    #[test]
    fn test_catalog_digest_determinism_and_sensitivity() {
        let entry_a = CompactCatalogEntry {
            hash: "0000000000000000000000000000000000000000000000000000000000000001".to_string(),
            name: Some("Math/notes.pdf".to_string()),
            size_bytes: 1024,
            owner_node_id: Some("owner_a".to_string()),
            is_cached: false,
            voted_delete: false,
            voted_keep: false,
        };
        let entry_b = CompactCatalogEntry {
            hash: "0000000000000000000000000000000000000000000000000000000000000002".to_string(),
            name: Some("Physics/lab.pdf".to_string()),
            size_bytes: 2048,
            owner_node_id: Some("owner_b".to_string()),
            is_cached: true,
            voted_delete: false,
            voted_keep: false,
        };

        // Order independence (e.g. different last_accessed_at ordering on two peers)
        let digest_ab = compute_catalog_digest(&[entry_a.clone(), entry_b.clone()]);
        let digest_ba = compute_catalog_digest(&[entry_b.clone(), entry_a.clone()]);
        assert_eq!(digest_ab, digest_ba);

        // Changing is_cached must change the digest
        let mut cached_flip = entry_a.clone();
        cached_flip.is_cached = true;
        assert_ne!(digest_ab, compute_catalog_digest(&[cached_flip, entry_b.clone()]));

        // Changing voted_delete must change the digest
        let mut delete_vote_flip = entry_a.clone();
        delete_vote_flip.voted_delete = true;
        assert_ne!(
            digest_ab,
            compute_catalog_digest(&[delete_vote_flip, entry_b.clone()])
        );

        // Changing voted_keep must change the digest
        let mut keep_vote_flip = entry_a.clone();
        keep_vote_flip.voted_keep = true;
        assert_ne!(digest_ab, compute_catalog_digest(&[keep_vote_flip, entry_b]));

        // Tombstone digest order-independence and sensitivity
        let t1 = DeletionTombstone {
            hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            owner_node_id: "owner_a".to_string(),
            deleted_at: 100,
            signature: "00".repeat(64),
        };
        let t2 = DeletionTombstone {
            hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            owner_node_id: "owner_b".to_string(),
            deleted_at: 200,
            signature: "11".repeat(64),
        };
        assert_eq!(
            compute_tombstone_digest(&[t1.clone(), t2.clone()]),
            compute_tombstone_digest(&[t2, t1.clone()])
        );
        assert_ne!(compute_tombstone_digest(&[t1]), compute_tombstone_digest(&[]));
    }

    #[derive(Debug, Default)]
    struct SyncStats {
        digest_checks: std::sync::atomic::AtomicUsize,
        compact_dumps: std::sync::atomic::AtomicUsize,
        catalog_dumps: std::sync::atomic::AtomicUsize,
        tombstone_dumps: std::sync::atomic::AtomicUsize,
        unknown_closed: std::sync::atomic::AtomicUsize,
        sync_wire_bytes: std::sync::atomic::AtomicUsize,
    }

    /// Test ProtocolHandler wrapper that delegates to `CatalogSyncHandler` while counting
    /// message types and non-NodeAnnounce wire bytes.
    #[derive(Debug, Clone)]
    struct CountingSyncHandler {
        inner: CatalogSyncHandler,
        stats: Arc<SyncStats>,
    }

    impl ProtocolHandler for CountingSyncHandler {
        fn accept(
            &self,
            connection: iroh::endpoint::Connection,
        ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
            let inner = self.inner.clone();
            let stats = self.stats.clone();
            async move {
                let remote_id = connection.remote_id();
                let sender_peer = Some(remote_id.to_string());
                while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                    let inner = inner.clone();
                    let stats = stats.clone();
                    let sender_peer = sender_peer.clone();
                    tokio::spawn(async move {
                        if let Ok(bytes) = recv.read_to_end(2 * 1024 * 1024).await {
                            if let Ok(msg) = serde_json::from_slice::<SyncMessage>(&bytes) {
                                use std::sync::atomic::Ordering::SeqCst;
                                let is_announce = matches!(msg, SyncMessage::NodeAnnounce { .. });
                                match &msg {
                                    SyncMessage::CatalogDigestCheck { .. } => {
                                        stats.digest_checks.fetch_add(1, SeqCst);
                                    }
                                    SyncMessage::CompactCatalogDump(_) => {
                                        stats.compact_dumps.fetch_add(1, SeqCst);
                                    }
                                    SyncMessage::CatalogDump(_) => {
                                        stats.catalog_dumps.fetch_add(1, SeqCst);
                                    }
                                    SyncMessage::TombstoneDump(_) => {
                                        stats.tombstone_dumps.fetch_add(1, SeqCst);
                                    }
                                    _ => {}
                                }
                                if !is_announce {
                                    stats.sync_wire_bytes.fetch_add(bytes.len(), SeqCst);
                                }
                                if let Ok(Some(reply)) =
                                    inner.handle_message(msg, sender_peer.as_deref()).await
                                {
                                    if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                        if !is_announce {
                                            stats.sync_wire_bytes.fetch_add(reply_bytes.len(), SeqCst);
                                        }
                                        let _ = send.write_all(&reply_bytes).await;
                                    }
                                }
                            }
                        }
                        let _ = send.finish();
                    });
                }
                Ok(())
            }
        }
    }

    /// Simulates an older peer that only understands legacy sync messages (`NodeAnnounce`,
    /// `TombstoneDump`, `CatalogDump`) and closes the stream with 0 bytes on unknown variants
    /// like `CatalogDigestCheck` (mirroring pre-change `sync.rs:L742-L760`).
    #[derive(Debug, Clone)]
    struct LegacyOnlySyncHandler {
        inner: CatalogSyncHandler,
        stats: Arc<SyncStats>,
    }

    impl ProtocolHandler for LegacyOnlySyncHandler {
        fn accept(
            &self,
            connection: iroh::endpoint::Connection,
        ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
            let inner = self.inner.clone();
            let stats = self.stats.clone();
            async move {
                let remote_id = connection.remote_id();
                let sender_peer = Some(remote_id.to_string());
                while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                    let inner = inner.clone();
                    let stats = stats.clone();
                    let sender_peer = sender_peer.clone();
                    tokio::spawn(async move {
                        use std::sync::atomic::Ordering::SeqCst;
                        if let Ok(bytes) = recv.read_to_end(2 * 1024 * 1024).await {
                            if let Ok(msg) = serde_json::from_slice::<SyncMessage>(&bytes) {
                                match &msg {
                                    SyncMessage::CatalogDigestCheck { .. }
                                    | SyncMessage::CatalogDigestReply { .. }
                                    | SyncMessage::CompactCatalogDump(_) => {
                                        // Simulate legacy peer failing serde_json::from_slice and closing with 0 bytes
                                        stats.unknown_closed.fetch_add(1, SeqCst);
                                        let _ = send.finish();
                                        return;
                                    }
                                    SyncMessage::CatalogDump(_) => {
                                        stats.catalog_dumps.fetch_add(1, SeqCst);
                                    }
                                    SyncMessage::TombstoneDump(_) => {
                                        stats.tombstone_dumps.fetch_add(1, SeqCst);
                                    }
                                    _ => {}
                                }
                                if let Ok(Some(reply)) =
                                    inner.handle_message(msg, sender_peer.as_deref()).await
                                {
                                    if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                        let _ = send.write_all(&reply_bytes).await;
                                    }
                                }
                            }
                        }
                        let _ = send.finish();
                    });
                }
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn test_matching_500_file_catalogs_skip_full_transfer_over_quic() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;
        use std::sync::atomic::Ordering::SeqCst;

        let dir_a = TempDir::new().unwrap();
        let db_a = Arc::new(Database::open(&dir_a.path().join("a.db")).unwrap());
        let dir_b = TempDir::new().unwrap();
        let db_b = Arc::new(Database::open(&dir_b.path().join("b.db")).unwrap());
        db_b.set_setting("network_profile_override", "trusted").unwrap();

        let endpoint_a = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let endpoint_b = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let owner_id = endpoint_a.id().to_string();
        let now = crate::storage::blob_tracker::now_unix();
        // Insert identical 500 files into both DBs, but with reversed last_accessed_at order
        for (db, reverse) in [(&db_a, false), (&db_b, true)] {
            let conn = db.lock();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let mut stmt = conn
                .prepare(
                    "INSERT INTO local_blobs(hash, name, size_bytes, last_accessed_at, is_pinned, owner_node_id, written_at, catalog_first_seen_at)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?4, ?4)",
                )
                .unwrap();
            for i in 0..500usize {
                let hash = format!("{i:064x}");
                let name = format!("Notes/File_{i:04}.pdf");
                let ts = if reverse {
                    now - i as i64
                } else {
                    now - (500 - i) as i64
                };
                stmt.execute(rusqlite::params![hash, name, (i as i64 + 1) * 512, ts, owner_id])
                    .unwrap();
            }
            conn.execute_batch("COMMIT").unwrap();
        }

        let stats = Arc::new(SyncStats::default());
        let handler_a = CountingSyncHandler {
            inner: CatalogSyncHandler::new(db_a.clone(), None, endpoint_a.id().to_string()),
            stats: stats.clone(),
        };
        let alpn = get_sync_alpn(&db_a);
        let router_a = Router::builder(endpoint_a.clone())
            .accept(alpn, handler_a)
            .spawn();

        sync_catalog_with_peer(&endpoint_b, &db_b, None, endpoint_a.addr())
            .await
            .unwrap();

        assert_eq!(stats.digest_checks.load(SeqCst), 1);
        assert_eq!(stats.tombstone_dumps.load(SeqCst), 0);
        assert_eq!(stats.compact_dumps.load(SeqCst), 0);
        assert_eq!(stats.catalog_dumps.load(SeqCst), 0);
        let wire_bytes = stats.sync_wire_bytes.load(SeqCst);
        assert!(
            wire_bytes > 0 && wire_bytes < 1024,
            "Matching 500-file sync must transfer < 1 KB, transferred {wire_bytes} bytes"
        );

        let _ = router_a.shutdown().await;
    }

    #[tokio::test]
    async fn test_differing_catalogs_exchange_compact_entries_and_converge_over_quic() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;
        use std::sync::atomic::Ordering::SeqCst;

        let dir_a = TempDir::new().unwrap();
        let db_a = Arc::new(Database::open(&dir_a.path().join("a.db")).unwrap());
        let dir_b = TempDir::new().unwrap();
        let db_b = Arc::new(Database::open(&dir_b.path().join("b.db")).unwrap());
        db_b.set_setting("network_profile_override", "trusted").unwrap();

        let endpoint_a = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let endpoint_b = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let id_a = endpoint_a.id().to_string();
        let id_b = endpoint_b.id().to_string();

        let hash_a = "1111111111111111111111111111111111111111111111111111111111111111";
        let hash_b = "2222222222222222222222222222222222222222222222222222222222222222";
        crate::storage::blob_tracker::upsert_blob(&db_a, hash_a, Some("A.pdf"), 1234, false, Some(&id_a)).unwrap();
        cast_delete_vote(&db_a, hash_a, &id_a).unwrap();

        crate::storage::blob_tracker::upsert_blob(&db_b, hash_b, Some("B.pdf"), 5678, false, Some(&id_b)).unwrap();
        cast_keep_vote(&db_b, hash_b, &id_b).unwrap();

        let stats = Arc::new(SyncStats::default());
        let handler_a = CountingSyncHandler {
            inner: CatalogSyncHandler::new(db_a.clone(), None, id_a.clone()),
            stats: stats.clone(),
        };
        let alpn = get_sync_alpn(&db_a);
        let router_a = Router::builder(endpoint_a.clone())
            .accept(alpn, handler_a)
            .spawn();

        sync_catalog_with_peer(&endpoint_b, &db_b, None, endpoint_a.addr())
            .await
            .unwrap();

        assert_eq!(stats.digest_checks.load(SeqCst), 1);
        assert_eq!(stats.compact_dumps.load(SeqCst), 1);
        assert_eq!(stats.catalog_dumps.load(SeqCst), 0);
        assert_eq!(stats.tombstone_dumps.load(SeqCst), 0);

        // Both peers converged to have both files and each other's authenticated votes
        let a_on_b = get_blob(&db_b, hash_a).unwrap().unwrap();
        assert_eq!(a_on_b.name.as_deref(), Some("A.pdf"));
        assert!(a_on_b.delete_votes.iter().any(|v| crate::storage::db::is_matching_node_id(v, &id_a)));

        let b_on_a = get_blob(&db_a, hash_b).unwrap().unwrap();
        assert_eq!(b_on_a.name.as_deref(), Some("B.pdf"));
        assert!(b_on_a.keep_votes.iter().any(|v| crate::storage::db::is_matching_node_id(v, &id_b)));

        let _ = router_a.shutdown().await;
    }

    #[tokio::test]
    async fn test_legacy_peer_fallback_converges_over_quic() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;
        use std::sync::atomic::Ordering::SeqCst;

        let dir_a = TempDir::new().unwrap();
        let db_a = Arc::new(Database::open(&dir_a.path().join("a.db")).unwrap());
        let dir_b = TempDir::new().unwrap();
        let db_b = Arc::new(Database::open(&dir_b.path().join("b.db")).unwrap());
        db_b.set_setting("network_profile_override", "trusted").unwrap();

        let sk_a = SecretKey::generate();
        let endpoint_a = Endpoint::builder(presets::N0)
            .secret_key(sk_a.clone())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let endpoint_b = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let id_a = endpoint_a.id().to_string();
        let id_b = endpoint_b.id().to_string();

        let hash_a = "3333333333333333333333333333333333333333333333333333333333333333";
        let hash_b = "4444444444444444444444444444444444444444444444444444444444444444";
        let hash_deleted = "5555555555555555555555555555555555555555555555555555555555555555";

        crate::storage::blob_tracker::upsert_blob(&db_a, hash_a, Some("LegacyA.pdf"), 1111, false, Some(&id_a)).unwrap();
        // Node B has a file that Node A legitimately tombstoned, plus Node B's own file
        crate::storage::blob_tracker::upsert_blob(&db_b, hash_deleted, Some("OldDeleted.pdf"), 999, false, Some(&id_a)).unwrap();
        crate::storage::blob_tracker::upsert_blob(&db_b, hash_b, Some("ModernB.pdf"), 2222, false, Some(&id_b)).unwrap();

        let tombstone = DeletionTombstone::create_signed(
            hash_deleted.to_string(),
            id_a.clone(),
            crate::storage::blob_tracker::now_unix(),
            &sk_a,
        );
        crate::storage::blob_tracker::upsert_blob(&db_a, hash_deleted, Some("OldDeleted.pdf"), 999, false, Some(&id_a)).unwrap();
        assert!(crate::storage::blob_tracker::record_deletion_tombstone(&db_a, &tombstone).unwrap());

        let stats = Arc::new(SyncStats::default());
        let legacy_handler = LegacyOnlySyncHandler {
            inner: CatalogSyncHandler::new(db_a.clone(), None, id_a.clone()),
            stats: stats.clone(),
        };
        let alpn = get_sync_alpn(&db_a);
        let router_a = Router::builder(endpoint_a.clone())
            .accept(alpn, legacy_handler)
            .spawn();

        // Updated initiator (Node B) syncs with LegacyOnlySyncHandler (Node A)
        sync_catalog_with_peer(&endpoint_b, &db_b, None, endpoint_a.addr())
            .await
            .unwrap();

        // Digest check was rejected by legacy peer (0-byte close), triggering legacy TombstoneDump + CatalogDump
        assert_eq!(stats.unknown_closed.load(SeqCst), 1);
        assert_eq!(stats.tombstone_dumps.load(SeqCst), 1);
        assert_eq!(stats.catalog_dumps.load(SeqCst), 1);

        // Both peers converged: both have LegacyA.pdf & ModernB.pdf, and OldDeleted.pdf is purged on Node B
        assert!(get_blob(&db_b, hash_a).unwrap().is_some());
        assert!(get_blob(&db_a, hash_b).unwrap().is_some());
        assert!(get_blob(&db_b, hash_deleted).unwrap().is_none());
        assert!(crate::storage::blob_tracker::is_blob_tombstoned(&db_b, hash_deleted).unwrap());

        let _ = router_a.shutdown().await;
    }

    fn global_sync_state_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[tokio::test]
    async fn test_peer_sync_cooldown_suppresses_within_window_and_allows_after() {
        let _test_guard = global_sync_state_test_lock().lock().await;
        let peer = SecretKey::generate().public();
        let cooldown = std::time::Duration::from_millis(60);

        // Brand-new peer is immediately eligible
        assert!(is_peer_sync_due(peer, cooldown));
        {
            let _guard = try_acquire_peer_sync_guard(peer, cooldown)
                .expect("first sync for new peer must acquire guard");
            record_peer_synced(peer);
        }

        // Immediately after completion, peer is suppressed within cooldown
        assert!(!is_peer_sync_due(peer, cooldown));
        assert_eq!(
            try_acquire_peer_sync_guard(peer, cooldown).unwrap_err(),
            PeerSyncOutcome::SkippedCooldown
        );

        // After cooldown elapses, peer becomes eligible again
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        assert!(is_peer_sync_due(peer, cooldown));
        let _guard2 = try_acquire_peer_sync_guard(peer, cooldown)
            .expect("peer must be eligible after cooldown expires");
    }

    #[tokio::test]
    async fn test_peer_sync_in_flight_deduplicates_concurrent_triggers() {
        let _test_guard = global_sync_state_test_lock().lock().await;
        let peer = SecretKey::generate().public();
        let cooldown = DEFAULT_PEER_SYNC_COOLDOWN;

        let guard = try_acquire_peer_sync_guard(peer, cooldown)
            .expect("first trigger must acquire in-flight guard");
        assert!(!is_peer_sync_due(peer, cooldown));

        // Simultaneous second trigger for the same peer is deduplicated
        assert_eq!(
            try_acquire_peer_sync_guard(peer, cooldown).unwrap_err(),
            PeerSyncOutcome::SkippedInFlight
        );

        // Independent peer is unaffected
        let other_peer = SecretKey::generate().public();
        let _other_guard = try_acquire_peer_sync_guard(other_peer, cooldown)
            .expect("independent peer must not be blocked");

        drop(guard);
    }

    #[tokio::test]
    async fn test_peer_sync_guard_releases_on_error_and_drop() {
        let _test_guard = global_sync_state_test_lock().lock().await;
        let peer = SecretKey::generate().public();
        let cooldown = DEFAULT_PEER_SYNC_COOLDOWN;

        // Simulate a failed/timed-out sync: guard is acquired and dropped without calling record_peer_synced
        {
            let _guard = try_acquire_peer_sync_guard(peer, cooldown)
                .expect("must acquire guard before simulated failure");
            assert_eq!(
                try_acquire_peer_sync_guard(peer, cooldown).unwrap_err(),
                PeerSyncOutcome::SkippedInFlight
            );
        }

        // Guard drop released in_flight without recording last_synced_at, so retry is immediate
        assert!(is_peer_sync_due(peer, cooldown));
        let _retry_guard = try_acquire_peer_sync_guard(peer, cooldown)
            .expect("retry after failed sync must acquire guard immediately");
    }

    #[tokio::test]
    async fn test_clear_active_peers_resets_sync_cooldown_state() {
        let _test_guard = global_sync_state_test_lock().lock().await;
        let peer = SecretKey::generate().public();
        let cooldown = DEFAULT_PEER_SYNC_COOLDOWN;

        record_peer_synced(peer);
        assert_eq!(
            try_acquire_peer_sync_guard(peer, cooldown).unwrap_err(),
            PeerSyncOutcome::SkippedCooldown
        );

        // Switching networks calls clear_active_peers(), which must clear cooldown suppression
        clear_active_peers();
        assert!(is_peer_sync_due(peer, cooldown));

        // Also verify stale guard from before clear_active_peers() cannot clear a new guard
        let stale_guard = try_acquire_peer_sync_guard(peer, cooldown).unwrap();
        clear_active_peers();
        let fresh_guard = try_acquire_peer_sync_guard(peer, cooldown)
            .expect("new swarm must acquire guard even if old guard is still alive");
        drop(stale_guard);
        assert_eq!(
            try_acquire_peer_sync_guard(peer, cooldown).unwrap_err(),
            PeerSyncOutcome::SkippedInFlight,
            "dropping stale guard from previous swarm must not release fresh guard"
        );
        drop(fresh_guard);
    }

    #[tokio::test]
    async fn test_incoming_catalog_dump_records_peer_synced() {
        let _test_guard = global_sync_state_test_lock().lock().await;
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let peer = SecretKey::generate().public();
        let peer_str = peer.to_string();
        assert!(is_peer_sync_due(peer, DEFAULT_PEER_SYNC_COOLDOWN));

        let reply = handler
            .handle_message(SyncMessage::CatalogDump(vec![]), Some(&peer_str))
            .await
            .unwrap();
        assert!(matches!(reply, Some(SyncMessage::CatalogDump(_))));

        // Incoming CatalogDump updates last_synced_at, preventing immediate reciprocal sync storm
        assert_eq!(
            try_acquire_peer_sync_guard(peer, DEFAULT_PEER_SYNC_COOLDOWN).unwrap_err(),
            PeerSyncOutcome::SkippedCooldown
        );
    }

    #[test]
    fn test_peer_sync_registry_bounded_to_2048_entries() {
        let mut reg = PeerSyncRegistry::default();
        let base = std::time::Instant::now();

        let oldest_peer = SecretKey::generate().public();
        reg.record_synced_at(oldest_peer, base);

        let in_flight_peer = SecretKey::generate().public();
        let _tok = reg
            .try_acquire_at(
                in_flight_peer,
                DEFAULT_PEER_SYNC_COOLDOWN,
                base + std::time::Duration::from_secs(1),
            )
            .unwrap();

        for i in 2..MAX_PEER_SYNC_STATES {
            let p = SecretKey::generate().public();
            reg.record_synced_at(p, base + std::time::Duration::from_secs(i as u64));
        }
        assert_eq!(reg.entries.len(), MAX_PEER_SYNC_STATES);

        // Inserting one more peer evicts oldest_peer (not in_flight_peer) and keeps cap at 2048
        let extra_peer = SecretKey::generate().public();
        reg.record_synced_at(
            extra_peer,
            base + std::time::Duration::from_secs(MAX_PEER_SYNC_STATES as u64 + 1),
        );
        assert_eq!(reg.entries.len(), MAX_PEER_SYNC_STATES);
        assert!(!reg.entries.contains_key(&oldest_peer));
        assert!(reg.entries.contains_key(&in_flight_peer));
        assert!(reg.entries.contains_key(&extra_peer));
    }

    #[test]
    fn test_overlapping_background_loops_5min_simulation() {
        // Simulate 5 minutes (0..=300s) of overlapping background triggers for one connected peer:
        // - Anti-entropy: every 60s (t = 0, 60, 120, 180, 240, 300)
        // - Rendezvous:   every 60s (t = 10, 70, 130, 190, 250)
        // - LAN discovery: every 30s (t = 5, 35, 65, 95, 125, 155, 185, 215, 245, 275)
        let peer = SecretKey::generate().public();
        let base = std::time::Instant::now();
        let cooldown = DEFAULT_PEER_SYNC_COOLDOWN; // 55s

        let mut events: Vec<(u64, &str)> = Vec::new();
        for t in (0..=300).step_by(60) {
            events.push((t, "anti_entropy"));
        }
        for t in (10..=300).step_by(60) {
            events.push((t, "rendezvous"));
        }
        for t in (5..=300).step_by(30) {
            events.push((t, "lan_discovery"));
        }
        events.sort_by_key(|(t, _)| *t);

        let baseline_unthrottled_calls = events.len();
        assert!(
            baseline_unthrottled_calls >= 20,
            "Expected ~21 unthrottled background sync triggers in 5 minutes (~4/min)"
        );

        let mut reg = PeerSyncRegistry::default();
        let mut guarded_syncs = 0usize;
        let mut last_sync_t: Option<u64> = None;

        for (t, _source) in events {
            let now = base + std::time::Duration::from_secs(t);
            if let Ok(tok) = reg.try_acquire_at(peer, cooldown, now) {
                if let Some(prev) = last_sync_t {
                    assert!(
                        t - prev >= cooldown.as_secs(),
                        "Sync at t={t}s violated cooldown after prev={prev}s"
                    );
                }
                reg.record_synced_at(peer, now);
                reg.release(&peer, tok);
                guarded_syncs += 1;
                last_sync_t = Some(t);
            }
        }

        // At most 1 sync per 55s cooldown window across 300s (<= 6 syncs vs 21 unthrottled)
        assert!(
            guarded_syncs <= 6,
            "Expected <= 6 guarded syncs in 5 minutes, got {guarded_syncs}"
        );

        // Manual refresh bypasses cooldown and updates last_synced_at
        let manual_t = base + std::time::Duration::from_secs(305);
        assert_eq!(
            reg.try_acquire_at(peer, cooldown, manual_t).unwrap_err(),
            PeerSyncOutcome::SkippedCooldown
        );
        // Direct manual sync succeeds and refreshes last_synced_at
        reg.record_synced_at(peer, manual_t);
        assert_eq!(
            reg.try_acquire_at(peer, cooldown, base + std::time::Duration::from_secs(330))
                .unwrap_err(),
            PeerSyncOutcome::SkippedCooldown
        );
    }

    #[tokio::test]
    async fn test_bounded_peer_sync_fanout_benchmark_and_regression() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        // 16 peers total: 2 unresponsive peers that stall beyond per-peer timeout,
        // and 14 responsive peers that complete quickly.
        let peers: Vec<usize> = (0..16).collect();
        let per_peer_timeout = Duration::from_millis(80);
        let responsive_delay = Duration::from_millis(15);
        let stalled_delay = Duration::from_millis(250);

        // Baseline: sequential execution
        let seq_start = Instant::now();
        let mut seq_completed = 0usize;
        for &peer in &peers {
            let is_stalled = peer == 0 || peer == 1;
            let delay = if is_stalled { stalled_delay } else { responsive_delay };
            if tokio::time::timeout(per_peer_timeout, tokio::time::sleep(delay))
                .await
                .is_ok()
            {
                seq_completed += 1;
            }
        }
        let seq_elapsed = seq_start.elapsed();
        assert_eq!(seq_completed, 14);

        // Post-fix: bounded parallel fan-out with DEFAULT_PEER_SYNC_CONCURRENCY (8)
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let par_start = Instant::now();
        run_bounded_concurrent(
            peers,
            DEFAULT_PEER_SYNC_CONCURRENCY,
            Some(per_peer_timeout),
            {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                let completed = completed.clone();
                move |peer| {
                    let in_flight = in_flight.clone();
                    let max_in_flight = max_in_flight.clone();
                    let completed = completed.clone();
                    async move {
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        let is_stalled = peer == 0 || peer == 1;
                        let delay = if is_stalled { stalled_delay } else { responsive_delay };
                        tokio::time::sleep(delay).await;
                        completed.fetch_add(1, Ordering::SeqCst);
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            },
        )
        .await;
        let par_elapsed = par_start.elapsed();

        let observed_max = max_in_flight.load(Ordering::SeqCst);
        let observed_completed = completed.load(Ordering::SeqCst);
        eprintln!(
            "[benchmark] 16-peer sync (2 stalled): sequential={:?}, bounded_parallel(limit={})={:?}, max_in_flight={}",
            seq_elapsed, DEFAULT_PEER_SYNC_CONCURRENCY, par_elapsed, observed_max
        );

        assert_eq!(
            observed_completed, 14,
            "all 14 responsive peers must complete while 2 stalled peers time out"
        );
        assert!(
            observed_max <= DEFAULT_PEER_SYNC_CONCURRENCY,
            "in-flight peers ({observed_max}) must not exceed semaphore limit ({DEFAULT_PEER_SYNC_CONCURRENCY})"
        );
        assert!(
            observed_max >= 2,
            "regression: peer syncs executed sequentially (max_in_flight={observed_max})"
        );
        assert!(
            par_elapsed * 2 < seq_elapsed,
            "bounded parallel peer sync ({par_elapsed:?}) must be >2x faster than sequential ({seq_elapsed:?})"
        );
    }

    #[tokio::test]
    async fn test_blob_status_fanout_500_records_benchmark_and_regression() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let items: Vec<usize> = (0..500).collect();
        let lookup_latency = Duration::from_millis(1);

        // Baseline: sequential 500-record status lookup
        let seq_start = Instant::now();
        let mut seq_results = Vec::with_capacity(items.len());
        for &i in &items {
            tokio::time::sleep(lookup_latency).await;
            seq_results.push(i % 3 == 0);
        }
        let seq_elapsed = seq_start.elapsed();

        // Post-fix: bounded parallel 500-record status lookup (concurrency 24)
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let par_start = Instant::now();
        let par_results = map_bounded_concurrent(items, DEFAULT_BLOB_STATUS_CONCURRENCY, {
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            move |i| {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(lookup_latency).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    i % 3 == 0
                }
            }
        })
        .await;
        let par_elapsed = par_start.elapsed();

        let observed_max = max_in_flight.load(Ordering::SeqCst);
        eprintln!(
            "[benchmark] 500-blob status check: sequential={:?}, bounded_parallel(limit={})={:?}, max_in_flight={}",
            seq_elapsed, DEFAULT_BLOB_STATUS_CONCURRENCY, par_elapsed, observed_max
        );

        assert_eq!(par_results, seq_results, "parallel results must match sequential order and values");
        assert!(
            observed_max <= DEFAULT_BLOB_STATUS_CONCURRENCY,
            "in-flight status checks ({observed_max}) must not exceed semaphore limit ({DEFAULT_BLOB_STATUS_CONCURRENCY})"
        );
        assert!(
            observed_max >= 4,
            "regression: blob status checks executed sequentially (max_in_flight={observed_max})"
        );
        assert!(
            par_elapsed * 3 <= seq_elapsed,
            "bounded parallel 500-blob status check ({par_elapsed:?}) must be at least 3x faster than sequential ({seq_elapsed:?})"
        );
    }

    #[tokio::test]
    async fn test_populate_records_is_cached_matches_store_for_500_records() {
        let dir = TempDir::new().unwrap();
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();

        let mut records = Vec::with_capacity(500);
        let mut expected_cached = Vec::with_capacity(500);

        // Add 25 real blobs to the FsStore and 474 uncached valid hashes + 1 invalid hash
        for i in 0..500usize {
            if i < 25 {
                let payload = format!("blob-payload-{i}").into_bytes();
                let outcome = store.blobs().add_bytes(payload).await.unwrap();
                records.push(BlobRecord {
                    hash: outcome.hash.to_string(),
                    name: Some(format!("file_{i}.txt")),
                    size_bytes: 16,
                    is_cached: false,
                    ..Default::default()
                });
                expected_cached.push(true);
            } else if i == 499 {
                records.push(BlobRecord {
                    hash: "not-a-valid-hash".to_string(),
                    name: Some("invalid.txt".to_string()),
                    is_cached: true, // Should remain untouched when hash parse fails
                    ..Default::default()
                });
                expected_cached.push(true);
            } else {
                let fake_hash = blake3::hash(format!("missing-blob-{i}").as_bytes()).to_hex().to_string();
                records.push(BlobRecord {
                    hash: fake_hash,
                    name: Some(format!("missing_{i}.txt")),
                    size_bytes: 16,
                    is_cached: true, // Should flip to false since not in store
                    ..Default::default()
                });
                expected_cached.push(false);
            }
        }

        populate_records_is_cached(&store, &mut records).await;
        let actual_cached: Vec<bool> = records.iter().map(|r| r.is_cached).collect();
        assert_eq!(actual_cached, expected_cached);
    }

    #[tokio::test]
    async fn test_map_bounded_concurrent_preserves_order_and_bounds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        // Earlier items intentionally sleep longer so completion order differs from input order.
        let inputs: Vec<usize> = (0..12).collect();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let outputs = map_bounded_concurrent(inputs.clone(), 4, {
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            move |i| {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(cur, Ordering::SeqCst);
                    let delay_ms = (12 - i) as u64 * 3;
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    format!("peer-{i}")
                }
            }
        })
        .await;

        let expected: Vec<String> = (0..12).map(|i| format!("peer-{i}")).collect();
        assert_eq!(outputs, expected);
        let observed_max = max_in_flight.load(Ordering::SeqCst);
        assert!((2..=4).contains(&observed_max));
    }

    #[tokio::test]
    async fn test_sync_catalog_with_peer_concurrent_announce_tombstone_then_catalog() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;

        let dir_a = TempDir::new().unwrap();
        let db_a = Arc::new(Database::open(&dir_a.path().join("db_a.db")).unwrap());
        db_a.set_setting("network_profile_override", "trusted").unwrap();
        let store_a = iroh_blobs::store::fs::FsStore::load(dir_a.path().join("blobs"))
            .await
            .unwrap();
        let secret_a = SecretKey::generate();
        let endpoint_a = Endpoint::builder(presets::N0)
            .secret_key(secret_a.clone())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let dir_b = TempDir::new().unwrap();
        let db_b = Arc::new(Database::open(&dir_b.path().join("db_b.db")).unwrap());
        db_b.set_setting("network_profile_override", "trusted").unwrap();
        let store_b = iroh_blobs::store::fs::FsStore::load(dir_b.path().join("blobs"))
            .await
            .unwrap();
        let secret_b = SecretKey::generate();
        let endpoint_b = Endpoint::builder(presets::N0)
            .secret_key(secret_b.clone())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let node_a_id = endpoint_a.id().to_string();
        let node_b_id = endpoint_b.id().to_string();

        // Node A has two blobs: one live blob owned by A, and one blob owned by B that B has tombstoned.
        let live_outcome = store_a
            .blobs()
            .add_bytes(b"live-catalog-file".to_vec())
            .await
            .unwrap();
        let live_hash = live_outcome.hash.to_string();
        crate::storage::blob_tracker::upsert_blob(
            &db_a,
            &live_hash,
            Some("lecture1.pdf"),
            17,
            false,
            Some(&node_a_id),
        )
        .unwrap();

        let deleted_outcome = store_a
            .blobs()
            .add_bytes(b"deleted-by-owner-b".to_vec())
            .await
            .unwrap();
        let deleted_hash = deleted_outcome.hash.to_string();
        crate::storage::blob_tracker::upsert_blob(
            &db_a,
            &deleted_hash,
            Some("obsolete.pdf"),
            18,
            false,
            Some(&node_b_id),
        )
        .unwrap();

        // Node B has a signed owner deletion tombstone for `deleted_hash`.
        let tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed(
            deleted_hash.clone(),
            node_b_id.clone(),
            1_700_000_000,
            &secret_b,
        );
        assert!(crate::storage::blob_tracker::record_deletion_tombstone(&db_b, &tombstone).unwrap());

        let sync_alpn = get_sync_alpn(&db_a);
        let handler_a = Arc::new(CatalogSyncHandler::new(
            db_a.clone(),
            Some(store_a.clone()),
            node_a_id.clone(),
        ));
        let _router_a = Router::builder(endpoint_a.clone())
            .accept(sync_alpn.clone(), handler_a)
            .spawn();

        // Node B syncs with Node A: NodeAnnounce + TombstoneDump run concurrently,
        // then CatalogDump runs after TombstoneDump completes.
        sync_catalog_with_peer(&endpoint_b, &db_b, Some(&store_b), endpoint_a.addr())
            .await
            .unwrap();

        // 1. NodeAnnounce succeeded on both sides
        let count_b: i64 = {
            let conn = db_b.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM peer_versions WHERE node_id = ?1",
                rusqlite::params![&node_a_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count_b, 1, "Node B should record Node A version via NodeAnnounce");

        let count_a: i64 = {
            let conn = db_a.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM peer_versions WHERE node_id = ?1",
                rusqlite::params![&node_b_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count_a, 1, "Node A should record Node B version via NodeAnnounce");

        // 2. TombstoneDump purged `deleted_hash` on Node A before CatalogDump merged
        assert!(
            crate::storage::blob_tracker::is_blob_tombstoned(&db_a, &deleted_hash).unwrap(),
            "Node A must record owner deletion tombstone"
        );
        assert!(
            get_blob(&db_a, &deleted_hash).unwrap().is_none(),
            "Node A must purge tombstoned blob before CatalogDump"
        );
        assert!(
            get_blob(&db_b, &deleted_hash).unwrap().is_none(),
            "Node B must not resurrect its tombstoned blob from CatalogDump"
        );

        // 3. CatalogDump synced `live_hash` with accurate is_cached -> peer seed recorded on Node B
        let synced_live = get_blob(&db_b, &live_hash)
            .unwrap()
            .expect("Node B must receive live_hash from CatalogDump");
        assert_eq!(synced_live.name.as_deref(), Some("lecture1.pdf"));
        assert!(
            synced_live.seed_count >= 1,
            "Node B must record Node A as a seed because populate_records_is_cached marked live_hash cached"
        );
    }

    #[tokio::test]
    async fn private_swarm_auth_challenge_verifies_secret_and_endpoint_binding() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("auth_test.db")).unwrap());
        let secret = "top-secret-swarm-2026";
        db.set_setting("network_secret", secret).unwrap();

        let client_id = SecretKey::generate().public().to_string();
        let server_id = SecretKey::generate().public().to_string();
        let other_id = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, server_id.clone());

        let nonce = SecretKey::generate().to_bytes();
        let valid_client_mac =
            compute_swarm_auth_mac(secret, "client", &client_id, &server_id, &nonce);

        // 1. Valid challenge returns valid server MAC
        let reply = handler
            .handle_message(
                SyncMessage::SwarmAuthChallenge {
                    nonce_hex: hex::encode(nonce),
                    client_mac_hex: hex::encode(valid_client_mac),
                },
                Some(&client_id),
            )
            .await
            .expect("valid challenge must succeed")
            .expect("must return SwarmAuthResponse");

        match reply {
            SyncMessage::SwarmAuthResponse { server_mac_hex } => {
                assert!(verify_swarm_auth_mac(
                    secret,
                    "server",
                    &client_id,
                    &server_id,
                    &nonce,
                    &server_mac_hex
                ));
                // Server MAC must not verify under swapped roles or wrong peer ID
                assert!(!verify_swarm_auth_mac(
                    secret,
                    "client",
                    &client_id,
                    &server_id,
                    &nonce,
                    &server_mac_hex
                ));
                assert!(!verify_swarm_auth_mac(
                    secret,
                    "server",
                    &other_id,
                    &server_id,
                    &nonce,
                    &server_mac_hex
                ));
            }
            other => panic!("Expected SwarmAuthResponse, got {other:?}"),
        }

        // 2. Wrong secret fails
        let wrong_secret_mac =
            compute_swarm_auth_mac("wrong-secret", "client", &client_id, &server_id, &nonce);
        assert!(handler
            .handle_message(
                SyncMessage::SwarmAuthChallenge {
                    nonce_hex: hex::encode(nonce),
                    client_mac_hex: hex::encode(wrong_secret_mac),
                },
                Some(&client_id),
            )
            .await
            .is_err());

        // 3. Replay from a different EndpointId fails (bound to sender_peer_id)
        assert!(handler
            .handle_message(
                SyncMessage::SwarmAuthChallenge {
                    nonce_hex: hex::encode(nonce),
                    client_mac_hex: hex::encode(valid_client_mac),
                },
                Some(&other_id),
            )
            .await
            .is_err());

        // 4. Short nonce fails
        assert!(handler
            .handle_message(
                SyncMessage::SwarmAuthChallenge {
                    nonce_hex: hex::encode([1u8; 8]),
                    client_mac_hex: hex::encode(valid_client_mac),
                },
                Some(&client_id),
            )
            .await
            .is_err());
    }

    #[test]
    fn test_authenticated_swarm_peers_record_check_and_clear() {
        let _guard = global_sync_state_test_lock().blocking_lock();
        clear_active_peers();

        let peer_auth = SecretKey::generate().public();
        let peer_active = SecretKey::generate().public();
        let peer_unknown = SecretKey::generate().public();

        assert!(!is_authenticated_swarm_peer(peer_auth));
        assert!(!is_authenticated_swarm_peer(peer_active));
        assert!(!is_authenticated_swarm_peer(peer_unknown));

        // Recording in authenticated_swarm_peers authorizes peer_auth
        record_authenticated_swarm_peer(peer_auth);
        assert!(is_authenticated_swarm_peer(peer_auth));
        assert!(!is_authenticated_swarm_peer(peer_unknown));

        // Registering in ACTIVE_SWARM_PEERS also authorizes peer_active
        register_active_peer(peer_active);
        assert!(is_authenticated_swarm_peer(peer_active));
        assert!(get_active_peer_ids().contains(&peer_active));

        // clear_active_peers clears BOTH ACTIVE_SWARM_PEERS and authenticated_swarm_peers
        clear_active_peers();
        assert!(!is_authenticated_swarm_peer(peer_auth));
        assert!(!is_authenticated_swarm_peer(peer_active));
        assert!(get_active_peer_ids().is_empty());
    }

    #[test]
    fn test_authenticated_swarm_peers_2048_lru_eviction() {
        let _guard = global_sync_state_test_lock().blocking_lock();
        clear_active_peers();

        let oldest_peer = SecretKey::generate().public();
        let refreshed_peer = SecretKey::generate().public();
        record_authenticated_swarm_peer(oldest_peer);
        record_authenticated_swarm_peer(refreshed_peer);

        // Set deterministic past timestamps so timer granularity cannot cause ties
        {
            let mut lock = authenticated_swarm_peers().write().unwrap();
            let now = std::time::Instant::now();
            if let Some(ts) = lock.get_mut(&oldest_peer) {
                *ts = now - std::time::Duration::from_secs(120);
            }
            if let Some(ts) = lock.get_mut(&refreshed_peer) {
                *ts = now - std::time::Duration::from_secs(110);
            }
        }

        // Fill remaining 2046 slots to hit exact cap of 2048
        let mut middle_peers = Vec::with_capacity(2046);
        for _ in 0..2046 {
            let p = SecretKey::generate().public();
            record_authenticated_swarm_peer(p);
            middle_peers.push(p);
        }
        assert_eq!(authenticated_swarm_peers().read().unwrap().len(), 2048);

        // Refreshing an existing peer updates its timestamp and does not evict anyone
        record_authenticated_swarm_peer(refreshed_peer);
        assert_eq!(authenticated_swarm_peers().read().unwrap().len(), 2048);
        assert!(is_authenticated_swarm_peer(oldest_peer));
        assert!(is_authenticated_swarm_peer(refreshed_peer));

        // Inserting the 2049th unique peer must evict oldest_peer while keeping refreshed_peer
        let newest_peer = SecretKey::generate().public();
        record_authenticated_swarm_peer(newest_peer);
        assert_eq!(authenticated_swarm_peers().read().unwrap().len(), 2048);
        assert!(
            !is_authenticated_swarm_peer(oldest_peer),
            "Oldest peer must be evicted at 2048-peer LRU cap"
        );
        assert!(
            is_authenticated_swarm_peer(refreshed_peer),
            "Recently refreshed peer must survive LRU eviction"
        );
        assert!(is_authenticated_swarm_peer(newest_peer));

        clear_active_peers();
    }

    #[tokio::test]
    async fn test_handle_message_catalog_dump_upserts_valid_and_enforces_sender_votes() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let local_id = SecretKey::generate().public().to_string();
        let sender_id = SecretKey::generate().public().to_string();
        let spoofed_voter = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, local_id.clone());

        let local_hash = "1111111111111111111111111111111111111111111111111111111111111111";
        let remote_cached_hash = "2222222222222222222222222222222222222222222222222222222222222222";
        let remote_uncached_hash = "3333333333333333333333333333333333333333333333333333333333333333";

        crate::storage::blob_tracker::upsert_blob(
            &db,
            local_hash,
            Some("local/syllabus.pdf"),
            2048,
            false,
            Some(&local_id),
        )
        .unwrap();

        let dump = vec![
            // Invalid hash must be skipped
            BlobRecord {
                hash: "not-a-valid-hash".to_string(),
                name: Some("bad.pdf".to_string()),
                size_bytes: 100,
                ..Default::default()
            },
            // Valid cached record with one legitimate voter and one spoofed voter
            BlobRecord {
                hash: remote_cached_hash.to_string(),
                name: Some("Math/lecture1.pdf".to_string()),
                size_bytes: 4096,
                owner_node_id: Some(sender_id.clone()),
                is_cached: true,
                delete_votes: vec![spoofed_voter.clone(), sender_id.clone()],
                keep_votes: vec![spoofed_voter.clone()],
                ..Default::default()
            },
            // Valid uncached record
            BlobRecord {
                hash: remote_uncached_hash.to_string(),
                name: Some("Math/lecture2.pdf".to_string()),
                size_bytes: 1024,
                owner_node_id: Some(sender_id.clone()),
                is_cached: false,
                ..Default::default()
            },
        ];

        let reply = handler
            .handle_message(SyncMessage::CatalogDump(dump), Some(&sender_id))
            .await
            .unwrap();

        // Must reply with a CatalogDump containing our catalog
        match reply {
            Some(SyncMessage::CatalogDump(records)) => {
                assert!(records.iter().any(|r| r.hash == local_hash));
                assert!(records.iter().any(|r| r.hash == remote_cached_hash));
            }
            other => panic!("Expected CatalogDump reply, got {:?}", other),
        }

        // Invalid hash was ignored
        assert!(get_blob(&db, "not-a-valid-hash").unwrap().is_none());

        // Cached remote blob was upserted, only sender's own vote accepted, and peer seed recorded
        let cached = get_blob(&db, remote_cached_hash).unwrap().unwrap();
        assert_eq!(cached.name.as_deref(), Some("Math/lecture1.pdf"));
        assert_eq!(cached.delete_votes, vec![sender_id.clone()]);
        assert!(cached.keep_votes.is_empty(), "Spoofed keep_vote must be ignored");
        assert_eq!(
            crate::storage::blob_tracker::get_seed_count(&db, remote_cached_hash, Some(&local_id), false)
                .unwrap(),
            1
        );

        // Uncached remote blob was upserted without recording sender as a seeder
        let uncached = get_blob(&db, remote_uncached_hash).unwrap().unwrap();
        assert_eq!(uncached.name.as_deref(), Some("Math/lecture2.pdf"));
        assert_eq!(
            crate::storage::blob_tracker::get_seed_count(&db, remote_uncached_hash, Some(&local_id), false)
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn test_handle_message_tombstone_dump_applies_valid_and_rejects_forged() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let owner_key = SecretKey::generate();
        let owner_id = owner_key.public().to_string();
        let attacker_key = SecretKey::generate();
        let attacker_id = attacker_key.public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let valid_hash = "4444444444444444444444444444444444444444444444444444444444444444";
        let protected_hash = "5555555555555555555555555555555555555555555555555555555555555555";
        let now = crate::storage::blob_tracker::now_unix();

        crate::storage::blob_tracker::upsert_blob(
            &db,
            valid_hash,
            Some("to_delete.pdf"),
            1000,
            false,
            Some(&owner_id),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            protected_hash,
            Some("keep_me.pdf"),
            1000,
            false,
            Some(&owner_id),
        )
        .unwrap();

        let valid_tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed(
            valid_hash.to_string(),
            owner_id.clone(),
            now,
            &owner_key,
        );
        // Non-owner signed tombstone for protected_hash must be rejected
        let non_owner_tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed(
            protected_hash.to_string(),
            attacker_id.clone(),
            now,
            &attacker_key,
        );
        // Invalid hash tombstone must be skipped
        let invalid_hash_tombstone = crate::storage::blob_tracker::DeletionTombstone::create_signed(
            "bad-hash".to_string(),
            owner_id.clone(),
            now,
            &owner_key,
        );

        let reply = handler
            .handle_message(
                SyncMessage::TombstoneDump(vec![
                    valid_tombstone.clone(),
                    non_owner_tombstone,
                    invalid_hash_tombstone,
                ]),
                Some(&owner_id),
            )
            .await
            .unwrap();

        // Valid tombstone purged valid_hash and is returned in TombstoneDump reply
        assert!(get_blob(&db, valid_hash).unwrap().is_none());
        assert!(crate::storage::blob_tracker::is_blob_tombstoned(&db, valid_hash).unwrap());

        // Non-owner tombstone must NOT delete protected_hash
        assert!(get_blob(&db, protected_hash).unwrap().is_some());
        assert!(!crate::storage::blob_tracker::is_blob_tombstoned(&db, protected_hash).unwrap());

        match reply {
            Some(SyncMessage::TombstoneDump(tombstones)) => {
                assert_eq!(tombstones.len(), 1);
                assert_eq!(tombstones[0].hash, valid_hash);
            }
            other => panic!("Expected TombstoneDump reply, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_handle_message_file_deleted_and_file_moved_owner_checks() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let owner_id = SecretKey::generate().public().to_string();
        let other_id = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let hash = "6666666666666666666666666666666666666666666666666666666666666666";
        crate::storage::blob_tracker::upsert_blob(
            &db,
            hash,
            Some("Course/original.pdf"),
            512,
            false,
            Some(&owner_id),
        )
        .unwrap();

        // FileMoved: fail-closed when sender_peer_id is None
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: hash.to_string(),
                    new_name: "Course/hijacked.pdf".to_string(),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, hash).unwrap().unwrap().name.as_deref(),
            Some("Course/original.pdf")
        );

        // FileMoved: non-owner rejected
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: hash.to_string(),
                    new_name: "Course/hijacked.pdf".to_string(),
                },
                Some(&other_id),
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, hash).unwrap().unwrap().name.as_deref(),
            Some("Course/original.pdf")
        );

        // FileMoved: traversal path rejected even from legitimate owner
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: hash.to_string(),
                    new_name: "../escape.pdf".to_string(),
                },
                Some(&owner_id),
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, hash).unwrap().unwrap().name.as_deref(),
            Some("Course/original.pdf")
        );

        // FileMoved: legitimate owner with valid path succeeds
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: hash.to_string(),
                    new_name: "Course/renamed.pdf".to_string(),
                },
                Some(&owner_id),
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, hash).unwrap().unwrap().name.as_deref(),
            Some("Course/renamed.pdf")
        );

        // FileDeleted: fail-closed when sender_peer_id is None (even if deleter_node_id == owner)
        handler
            .handle_message(
                SyncMessage::FileDeleted {
                    hash: hash.to_string(),
                    deleter_node_id: owner_id.clone(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());

        // FileDeleted: mismatched sender_peer_id (attacker claiming owner's deleter_node_id) rejected
        handler
            .handle_message(
                SyncMessage::FileDeleted {
                    hash: hash.to_string(),
                    deleter_node_id: owner_id.clone(),
                },
                Some(&other_id),
            )
            .await
            .unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());

        // FileDeleted: non-owner deleter_node_id rejected
        handler
            .handle_message(
                SyncMessage::FileDeleted {
                    hash: hash.to_string(),
                    deleter_node_id: other_id.clone(),
                },
                Some(&other_id),
            )
            .await
            .unwrap();
        assert!(get_blob(&db, hash).unwrap().is_some());

        // FileDeleted: legitimate owner with matching sender_peer_id deletes the blob
        handler
            .handle_message(
                SyncMessage::FileDeleted {
                    hash: hash.to_string(),
                    deleter_node_id: owner_id.clone(),
                },
                Some(&owner_id),
            )
            .await
            .unwrap();
        assert!(get_blob(&db, hash).unwrap().is_none());
    }

    #[tokio::test]
    async fn test_handle_message_seeding_receipt_validation() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        db.set_setting("network_secret", "receipt-swarm-secret").unwrap();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let seeder_key = SecretKey::generate();
        let seeder_id = seeder_key.public().to_string();
        let recipient_key = SecretKey::generate();
        let recipient_id = recipient_key.public().to_string();
        let third_party_id = SecretKey::generate().public().to_string();

        let hash = "7777777777777777777777777777777777777777777777777777777777777777";
        let unknown_hash = "8888888888888888888888888888888888888888888888888888888888888888";
        let blob_size = 10_000u64;
        crate::storage::blob_tracker::upsert_blob(
            &db,
            hash,
            Some("slides.pdf"),
            blob_size,
            false,
            Some(&seeder_id),
        )
        .unwrap();

        let now = crate::storage::blob_tracker::now_unix();
        let net_domain = get_network_domain(&db);

        let make_signed_msg = |h: &str, seeder: &str, recipient: &str, bytes: u64, ts: i64, domain: &str, key: &SecretKey| {
            let payload = create_receipt_payload_for_network(domain, h, seeder, recipient, bytes, ts);
            let sig = sign_receipt(key, &payload);
            SyncMessage::SeedingReceipt {
                hash: h.to_string(),
                seeder_node_id: seeder.to_string(),
                recipient_node_id: recipient.to_string(),
                bytes_transferred: bytes,
                issued_at: ts,
                signature_hex: sig,
            }
        };

        // 1. Third-party sender & None sender rejected
        let valid_msg = make_signed_msg(hash, &seeder_id, &recipient_id, 5000, now, &net_domain, &recipient_key);
        handler.handle_message(valid_msg.clone(), None).await.unwrap();
        handler.handle_message(valid_msg.clone(), Some(&third_party_id)).await.unwrap();
        assert_eq!(
            crate::storage::blob_tracker::count_verified_receipts_for_seeder(&db, &seeder_id, 14).unwrap(),
            0
        );

        // 2. Invalid seeder_node_id rejected
        let bad_seeder = make_signed_msg(hash, "not-a-pubkey", &recipient_id, 5000, now, &net_domain, &recipient_key);
        handler.handle_message(bad_seeder, Some(&recipient_id)).await.unwrap();

        // 3. Self-dealing rejected
        let self_deal = make_signed_msg(hash, &recipient_id, &recipient_id, 5000, now, &net_domain, &recipient_key);
        handler.handle_message(self_deal, Some(&recipient_id)).await.unwrap();

        // 4. Unknown blob hash rejected
        let unknown_blob = make_signed_msg(unknown_hash, &seeder_id, &recipient_id, 5000, now, &net_domain, &recipient_key);
        handler.handle_message(unknown_blob, Some(&seeder_id)).await.unwrap();

        // 5. Zero bytes or bytes > blob_size rejected
        let zero_bytes = make_signed_msg(hash, &seeder_id, &recipient_id, 0, now, &net_domain, &recipient_key);
        handler.handle_message(zero_bytes, Some(&seeder_id)).await.unwrap();
        let over_bytes = make_signed_msg(hash, &seeder_id, &recipient_id, blob_size + 1, now, &net_domain, &recipient_key);
        handler.handle_message(over_bytes, Some(&seeder_id)).await.unwrap();

        // 6. Future (> now + 300) or stale (< now - 14d) timestamps rejected
        let future_ts = make_signed_msg(hash, &seeder_id, &recipient_id, 5000, now + 600, &net_domain, &recipient_key);
        handler.handle_message(future_ts, Some(&seeder_id)).await.unwrap();
        let stale_ts = make_signed_msg(hash, &seeder_id, &recipient_id, 5000, now - (15 * 86400), &net_domain, &recipient_key);
        handler.handle_message(stale_ts, Some(&seeder_id)).await.unwrap();

        // 7. Cross-network signature (signed for default open domain instead of active private domain) rejected
        let cross_net = make_signed_msg(hash, &seeder_id, &recipient_id, 5000, now, "/p2pstud/sync/1", &recipient_key);
        handler.handle_message(cross_net, Some(&seeder_id)).await.unwrap();

        assert_eq!(
            crate::storage::blob_tracker::count_verified_receipts_for_seeder(&db, &seeder_id, 14).unwrap(),
            0,
            "All invalid seeding receipts must be discarded"
        );

        // 8. Valid receipt sent by seeder is accepted and stored
        handler.handle_message(valid_msg, Some(&seeder_id)).await.unwrap();
        assert_eq!(
            crate::storage::blob_tracker::count_verified_receipts_for_seeder(&db, &seeder_id, 14).unwrap(),
            1
        );
    }

    #[test]
    fn track6_sybil_flood_cannot_evict_verified_active_peers() {
        let mut entries = Vec::new();
        let base = std::time::Instant::now();

        // Populate all 128 slots with established peers that completed catalog sync
        let mut established = Vec::new();
        for i in 0..128u64 {
            let p = SecretKey::generate().public();
            register_active_peer_in(&mut entries, p, true, base + std::time::Duration::from_millis(i));
            established.push(p);
        }
        assert_eq!(entries.len(), 128);

        // Flood 200 unsolicited Sybil peers (verified_sync = false)
        let mut sybils = Vec::new();
        for i in 0..200u64 {
            let s = SecretKey::generate().public();
            register_active_peer_in(
                &mut entries,
                s,
                false,
                base + std::time::Duration::from_secs(10) + std::time::Duration::from_millis(i),
            );
            sybils.push(s);
        }

        let active: Vec<iroh::EndpointId> = entries.iter().map(|e| e.peer_id).collect();
        assert_eq!(active.len(), 128);
        for p in &established {
            assert!(
                active.contains(p),
                "Established verified peer must survive unsolicited Sybil flood"
            );
        }
        for s in &sybils {
            assert!(
                !active.contains(s),
                "Unsolicited Sybil peer must not evict established verified peers"
            );
        }
    }

    #[tokio::test]
    async fn track6_phantom_hash_governance_messages_ignored() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let sender = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());
        let phantom_hash = "9999999999999999999999999999999999999999999999999999999999999999";

        handler
            .handle_message(
                SyncMessage::FileVoteDelete {
                    hash: phantom_hash.to_string(),
                    voter_node_id: sender.clone(),
                },
                Some(&sender),
            )
            .await
            .unwrap();
        handler
            .handle_message(
                SyncMessage::FileVoteKeep {
                    hash: phantom_hash.to_string(),
                    voter_node_id: sender.clone(),
                },
                Some(&sender),
            )
            .await
            .unwrap();
        handler
            .handle_message(
                SyncMessage::FileRated {
                    hash: phantom_hash.to_string(),
                    voter_node_id: sender.clone(),
                    rating: 1,
                },
                Some(&sender),
            )
            .await
            .unwrap();
        handler
            .handle_message(
                SyncMessage::FileQuarantineReport {
                    hash: phantom_hash.to_string(),
                    reporter_node_id: sender.clone(),
                    reason: Some("spam".to_string()),
                },
                Some(&sender),
            )
            .await
            .unwrap();

        assert!(crate::storage::blob_tracker::get_delete_votes(&db, phantom_hash).unwrap().is_empty());
        assert!(crate::storage::blob_tracker::get_keep_votes(&db, phantom_hash).unwrap().is_empty());
        assert_eq!(crate::storage::blob_tracker::get_file_ratings(&db, phantom_hash).unwrap(), (0, 0, 0));
        assert_eq!(crate::storage::blob_tracker::get_quarantine_report_count(&db, phantom_hash).unwrap(), 0);
    }
}
