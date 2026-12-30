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
use crate::storage::db::{Database, SwarmId};

/// Fallback `SwarmId` used by legacy single-swarm helper functions and unit tests.
const DEFAULT_SWARM_ID: SwarmId = [0u8; 32];

pub const DEFAULT_SYNC_ALPN: &[u8] = b"/p2pstud/sync/1";
/// Constant private-swarm sync ALPN (F-01): leaks zero passphrase-derived bits in cleartext TLS ClientHello.
/// Private swarm isolation is enforced cryptographically via Argon2id-keyed `SwarmAuthChallenge`.
pub const PRIVATE_SYNC_ALPN: &[u8] = b"/p2pstud/sync/2";
pub const SYNC_BATCH_LIMIT: usize = 500;
/// Maximum lifetime of an authenticated private-swarm peer session before re-authentication is required (F-08).
pub const SWARM_AUTH_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Compute the QUIC ALPN for catalog sync from a workspace/network secret string.
/// If blank, uses `DEFAULT_SYNC_ALPN` (`/p2pstud/sync/1`).
/// Otherwise returns the constant `PRIVATE_SYNC_ALPN` (`/p2pstud/sync/2`) so cleartext TLS
/// `ClientHello` never exposes a passphrase hash oracle or correlates private study groups (F-01).
pub fn derive_sync_alpn(secret: &str) -> Vec<u8> {
    if !secret.trim().is_empty() {
        return PRIVATE_SYNC_ALPN.to_vec();
    }
    DEFAULT_SYNC_ALPN.to_vec()
}

/// Compute the QUIC ALPN for catalog sync based on the workspace secret.
/// If no secret is configured, uses `DEFAULT_SYNC_ALPN`; otherwise `PRIVATE_SYNC_ALPN`.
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
    expected_gen: u64,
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
        db_clone.run_for_generation(expected_gen, || {
            ingest_remote_catalog_batch(&db_clone, normalized, sender.as_deref())
        })
    })
    .await;
}

async fn apply_remote_tombstones(
    db: &Arc<Database>,
    expected_gen: u64,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    mut remote_tombstones: Vec<DeletionTombstone>,
) -> usize {
    // SECURITY: Cap batch size to defend against memory exhaustion and SQLite write lockouts
    remote_tombstones.truncate(SYNC_BATCH_LIMIT);
    let db_clone = db.clone();
    let accepted_hashes = tokio::task::spawn_blocking(move || {
        db_clone
            .run_for_generation(expected_gen, || {
                ingest_remote_tombstones_batch(&db_clone, remote_tombstones)
            })
            .and_then(|res| res.ok())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    let applied = accepted_hashes.len();
    if let Some(s) = store {
        for hash in accepted_hashes {
            let db_ref = db.clone();
            let h_check = hash.clone();
            let referenced_elsewhere = tokio::task::spawn_blocking(move || {
                db_ref.is_hash_referenced_in_other_workspaces(&h_check)
            })
            .await
            .unwrap_or(true);
            if !referenced_elsewhere {
                let _ = s.tags().delete(hash.as_bytes()).await;
            }
        }
    }
    applied
}

/// Derive a dedicated 32-byte keyed-BLAKE3 authentication key from `network_secret`
/// backed by the 64 MiB Argon2id swarm master key (F-01 / R2.17).
pub fn derive_swarm_auth_key(secret: &str) -> zeroize::Zeroizing<[u8; 32]> {
    let master = crate::p2p::rendezvous::derive_swarm_master_key(secret.trim());
    zeroize::Zeroizing::new(blake3::derive_key("p2pstud-swarm-auth-v3", &*master))
}

/// Async-safe wrapper around `derive_swarm_auth_key` that offloads Argon2id to Tokio's
/// blocking thread pool so async worker threads are never starved (F-01 / R2.17).
/// Fails closed if the blocking KDF task fails rather than falling back to open-swarm keys.
pub async fn derive_swarm_auth_key_async(
    secret: String,
) -> Result<zeroize::Zeroizing<[u8; 32]>> {
    let master = crate::p2p::rendezvous::derive_swarm_master_key_async(secret).await?;
    Ok(zeroize::Zeroizing::new(blake3::derive_key(
        "p2pstud-swarm-auth-v3",
        &*master,
    )))
}

/// Compute a keyed-BLAKE3 MAC using a precomputed Argon2id-derived `auth_key` (zero KDF cost per stream).
pub fn compute_swarm_auth_mac_with_key(
    key: &[u8; 32],
    role: &str,
    client_id: &str,
    server_id: &str,
    nonce: &[u8],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(role.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(crate::storage::db::to_canonical_node_id(client_id).as_bytes());
    hasher.update(&[0u8]);
    hasher.update(crate::storage::db::to_canonical_node_id(server_id).as_bytes());
    hasher.update(&[0u8]);
    hasher.update(nonce);
    *hasher.finalize().as_bytes()
}

/// Constant-time verification of a private-swarm authentication MAC using a precomputed `auth_key`.
pub fn verify_swarm_auth_mac_with_key(
    key: &[u8; 32],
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
    let computed = blake3::Hash::from_bytes(compute_swarm_auth_mac_with_key(
        key, role, client_id, server_id, nonce,
    ));
    computed == expected
}

/// Compute a keyed-BLAKE3 MAC bound to `role` ("client" | "server"), canonical client/server IDs,
/// and the per-handshake nonce.
#[cfg(test)]
fn compute_swarm_auth_mac(
    secret: &str,
    role: &str,
    client_id: &str,
    server_id: &str,
    nonce: &[u8],
) -> [u8; 32] {
    let key = derive_swarm_auth_key(secret);
    compute_swarm_auth_mac_with_key(&key, role, client_id, server_id, nonce)
}

/// Constant-time verification of a private-swarm authentication MAC.
#[cfg(test)]
fn verify_swarm_auth_mac(
    secret: &str,
    role: &str,
    client_id: &str,
    server_id: &str,
    nonce: &[u8],
    mac_hex: &str,
) -> bool {
    let key = derive_swarm_auth_key(secret);
    verify_swarm_auth_mac_with_key(&key, role, client_id, server_id, nonce, mac_hex)
}

/// Helper function to generate a conflict-resolved virtual path preserving extension and length bounds (F-06).
/// Splits `.` strictly on the final filename component after the last `/`, ignores leading dotfiles
/// (`.hidden`), and truncates the stem on a valid UTF-8 char boundary so the result fits within
/// `MAX_VIRTUAL_PATH_CHARS` (256 chars).
pub fn resolve_path_conflict(original_path: &str, short_id: &str) -> String {
    const MAX_CHARS: usize = 256;
    let (dir_prefix, file_name) = match original_path.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, original_path),
    };

    let (stem, ext_with_dot) = match file_name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() && !ext.is_empty() => (base, Some(ext)),
        _ => (file_name, None),
    };

    let suffix = format!(" ({short_id})");
    let dir_chars = dir_prefix.map(|d| d.chars().count() + 1).unwrap_or(0);
    let ext_chars = ext_with_dot.map(|e| e.chars().count() + 1).unwrap_or(0);
    let suffix_chars = suffix.chars().count();
    let overhead = dir_chars + suffix_chars + ext_chars;

    let truncated_stem: String = if overhead < MAX_CHARS {
        let allowed_stem = (MAX_CHARS - overhead).max(1);
        stem.chars().take(allowed_stem).collect()
    } else {
        stem.chars().take(1).collect()
    };

    let new_file_name = match ext_with_dot {
        Some(ext) => format!("{truncated_stem}{suffix}.{ext}"),
        None => format!("{truncated_stem}{suffix}"),
    };

    match dir_prefix {
        Some(dir) => format!("{dir}/{new_file_name}"),
        None => new_file_name,
    }
}

/// Resolve an unoccupied virtual path for an incoming `SyncMessage::FileMoved` (AUDIT-05).
///
/// Allows moves to unoccupied paths and no-op self-renames (`existing_hash == hash`).
/// When another blob occupies `clean_path`, tries `resolve_path_conflict` with the sender's
/// short ID and bounded deterministic disambiguators so a peer cannot force a second collision.
fn resolve_available_move_path(
    db: &Database,
    hash: &str,
    clean_path: &str,
    sender_peer_id: Option<&str>,
) -> Option<String> {
    use rusqlite::OptionalExtension;

    let conn = db.lock();
    let is_occupied_by_other = |candidate: &str| -> std::result::Result<bool, rusqlite::Error> {
        conn.query_row(
            "SELECT hash FROM local_blobs WHERE name = ?1 AND hash != ?2 LIMIT 1",
            rusqlite::params![candidate, hash],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map(|opt| opt.is_some())
    };

    if !is_occupied_by_other(clean_path).unwrap_or(true) {
        return Some(clean_path.to_string());
    }

    let sender_short: String = sender_peer_id
        .map(|s| s.chars().take(8).collect())
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "peer".to_string());

    for attempt in 1u32..=16 {
        let suffix = if attempt == 1 {
            sender_short.clone()
        } else {
            format!("{sender_short}-{attempt}")
        };
        let raw_candidate = resolve_path_conflict(clean_path, &suffix);
        let Ok(candidate) = crate::storage::path_utils::sanitize_virtual_path(&raw_candidate) else {
            continue;
        };
        if !is_occupied_by_other(&candidate).unwrap_or(true) {
            return Some(candidate);
        }
    }

    None
}

/// Return the canonical network/swarm domain string for cryptographic domain separation
/// of deletion tombstones and seeding receipts (AUDIT-18, F-01).
/// Never transmitted in cleartext TLS ClientHello; derives a unique per-swarm domain from
/// the Argon2id master key when `network_secret` is configured.
pub fn get_network_domain(db: &Database) -> String {
    if let Ok(Some(secret)) = db.get_setting("network_secret") {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            let master = crate::p2p::rendezvous::derive_swarm_master_key(trimmed);
            let domain_bytes = blake3::derive_key("p2pstud-network-domain-v3", &*master);
            return format!("/p2pstud/domain/2/{}", &hex::encode(domain_bytes)[..32]);
        }
    }
    "/p2pstud/sync/1".to_string()
}

#[cfg(test)]
fn create_receipt_payload(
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
    swarm_id: SwarmId,
    expected_alpn: Vec<u8>,
    expected_gen: u64,
    is_private: bool,
    auth_key: Option<Arc<zeroize::Zeroizing<[u8; 32]>>>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
}

impl CatalogSyncHandler {
    pub fn new(db: Arc<Database>, store: Option<iroh_blobs::store::fs::FsStore>, our_node_id: String) -> Self {
        let expected_gen = db.network_generation();
        let secret = db
            .get_setting("network_secret")
            .unwrap_or_default()
            .unwrap_or_default();
        let trimmed = secret.trim();
        let is_private = !trimmed.is_empty();
        let expected_alpn = derive_sync_alpn(trimmed);
        let auth_key = if is_private {
            Some(Arc::new(derive_swarm_auth_key(trimmed)))
        } else {
            None
        };
        let swarm_id = crate::storage::db::swarm_id_for_secret(trimmed);
        Self {
            db,
            store,
            our_node_id,
            swarm_id,
            expected_alpn,
            expected_gen,
            is_private,
            auth_key,
            shutdown_rx: None,
        }
    }

    pub fn new_with_precomputed(
        db: Arc<Database>,
        store: Option<iroh_blobs::store::fs::FsStore>,
        our_node_id: String,
        expected_gen: u64,
        expected_alpn: Vec<u8>,
        auth_key: Option<Arc<zeroize::Zeroizing<[u8; 32]>>>,
    ) -> Self {
        let is_private = auth_key.is_some();
        let swarm_id = db.swarm_id();
        Self {
            db,
            store,
            our_node_id,
            swarm_id,
            expected_alpn,
            expected_gen,
            is_private,
            auth_key,
            shutdown_rx: None,
        }
    }

    pub fn swarm_id(&self) -> SwarmId {
        self.swarm_id
    }

    pub fn auth_key(&self) -> Option<&[u8; 32]> {
        self.auth_key.as_deref().map(|k| &**k)
    }

    pub fn with_shutdown_rx(mut self, shutdown_rx: tokio::sync::watch::Receiver<bool>) -> Self {
        self.shutdown_rx = Some(shutdown_rx);
        self
    }

    /// Process an incoming message and update local SQLite catalog.
    pub async fn handle_message(&self, msg: SyncMessage, sender_peer_id: Option<&str>) -> Result<Option<SyncMessage>> {
        // SECURITY (F-03): Immediately reject any message belonging to a stale network generation
        // so in-flight connections opened before a network switch can never mutate the new DB.
        if self.db.network_generation() != self.expected_gen {
            if matches!(msg, SyncMessage::SwarmAuthChallenge { .. }) {
                anyhow::bail!("Network switched before SwarmAuthChallenge could complete");
            }
            return Ok(None);
        }

        match msg {
            SyncMessage::CatalogDump(mut remote_records) => {
                // SECURITY: Cap batch size to defend against memory exhaustion and SQLite write lockouts
                remote_records.truncate(SYNC_BATCH_LIMIT);
                let db = self.db.clone();
                let expected_gen = self.expected_gen;
                let sender = sender_peer_id.map(str::to_string);
                let applied = tokio::task::spawn_blocking(move || {
                    let normalized = normalize_remote_catalog_records(remote_records, sender.as_deref());
                    db.run_for_generation(expected_gen, || {
                        let _ = ingest_remote_catalog_batch(&db, normalized, sender.as_deref());
                    })
                    .is_some()
                })
                .await
                .unwrap_or(false);
                if !applied || self.db.network_generation() != self.expected_gen {
                    return Ok(None);
                }
                // Respond with our own catalog dump built from the lean SQL-limited query (capped to 500, AUDIT-07)
                let my_entries = load_sync_catalog_entries(&self.db, self.store.as_ref(), &self.our_node_id)
                    .await
                    .unwrap_or_default();
                if self.db.network_generation() != self.expected_gen {
                    return Ok(None);
                }
                let my_records: Vec<BlobRecord> = my_entries
                    .into_iter()
                    .map(|e| e.into_legacy_blob_record(&self.our_node_id))
                    .collect();
                if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                    record_peer_synced_for_gen(peer_id, self.expected_gen, &self.db);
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
                let Some(my_tombstones) = self.db.run_for_generation(self.expected_gen, || {
                    list_tombstones_limited(&self.db, SYNC_BATCH_LIMIT).unwrap_or_default()
                }) else {
                    return Ok(None);
                };
                let my_catalog_digest = compute_catalog_digest(&my_entries);
                let my_tombstone_digest = compute_tombstone_digest(&my_tombstones);
                let catalog_matches = my_catalog_digest == catalog_digest;
                let tombstone_matches = my_tombstone_digest == tombstone_digest;
                if catalog_matches && tombstone_matches {
                    if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                        record_peer_synced_for_gen(peer_id, self.expected_gen, &self.db);
                    }
                }
                Ok(Some(SyncMessage::CatalogDigestReply {
                    catalog_matches,
                    tombstone_matches,
                }))
            }
            SyncMessage::CatalogDigestReply { .. } => Ok(None),
            SyncMessage::CompactCatalogDump(remote_entries) => {
                apply_compact_catalog_entries(&self.db, self.expected_gen, remote_entries, sender_peer_id).await;
                if self.db.network_generation() != self.expected_gen {
                    return Ok(None);
                }
                let my_entries = load_sync_catalog_entries(&self.db, self.store.as_ref(), &self.our_node_id)
                    .await
                    .unwrap_or_default();
                if self.db.network_generation() != self.expected_gen {
                    return Ok(None);
                }
                if let Some(peer_id) = sender_peer_id.and_then(|s| s.parse::<iroh::EndpointId>().ok()) {
                    record_peer_synced_for_gen(peer_id, self.expected_gen, &self.db);
                }
                Ok(Some(SyncMessage::CompactCatalogDump(my_entries)))
            }
            SyncMessage::FileAdded(r) => {
                if !is_valid_blob_hash(&r.hash) {
                    return Ok(None);
                }
                // SECURITY: Remote catalog upserts never purge signed deletion tombstones.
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
                let Some(target_name) = sanitize_incoming_name(r.name.as_deref()) else {
                    return Ok(None);
                };

                self.db.run_for_generation(self.expected_gen, || {
                    // SECURITY (F-06): Resolve path collisions with bounded, sanitized candidates
                    // so paths never exceed MAX_VIRTUAL_PATH_CHARS and never clobber existing entries.
                    let Some(resolved_name) =
                        resolve_available_move_path(&self.db, &r.hash, &target_name, sender_peer_id)
                    else {
                        tracing::warn!(
                            hash = %r.hash,
                            target_name = %target_name,
                            sender = ?sender_peer_id,
                            "Rejected FileAdded: destination path and conflict-resolved candidates are unavailable or invalid"
                        );
                        return;
                    };

                    if let Err(err) = upsert_remote_catalog_blob(
                        &self.db,
                        &r.hash,
                        Some(&resolved_name),
                        capped_size,
                        effective_owner,
                        sender_peer_id,
                    ) {
                        tracing::warn!(
                            hash = %r.hash,
                            resolved_name = %resolved_name,
                            error = %err,
                            "Rejected FileAdded upsert; skipping vote/seed recording"
                        );
                        return;
                    }

                    // SECURITY (F-06): Only record votes and seeds when the blob actually exists
                    // in local_blobs (rejects tombstoned/blocked/quota-rejected blobs).
                    if get_blob(&self.db, &r.hash).ok().flatten().is_none() {
                        return;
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
                });
                Ok(None)
            }
            SyncMessage::FileDeleted { hash, deleter_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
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
                });
                Ok(None)
            }
            SyncMessage::FileDeletedTombstone(tombstone) => {
                if !is_valid_blob_hash(&tombstone.hash) {
                    return Ok(None);
                }
                let hash_clone = tombstone.hash.clone();
                let recorded = self
                    .db
                    .run_for_generation(self.expected_gen, || {
                        crate::storage::blob_tracker::record_deletion_tombstone(&self.db, &tombstone)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if recorded {
                    if let Some(ref s) = self.store {
                        let db_ref = self.db.clone();
                        let h_check = hash_clone.clone();
                        let referenced_elsewhere = tokio::task::spawn_blocking(move || {
                            db_ref.is_hash_referenced_in_other_workspaces(&h_check)
                        })
                        .await
                        .unwrap_or(true);
                        if !referenced_elsewhere {
                            let _ = s.tags().delete(hash_clone.as_bytes()).await;
                        }
                    }
                }
                Ok(None)
            }
            SyncMessage::TombstoneDump(remote_tombstones) => {
                let _ = apply_remote_tombstones(&self.db, self.expected_gen, self.store.as_ref(), remote_tombstones).await;
                let Some(my_tombstones) = self.db.run_for_generation(self.expected_gen, || {
                    list_tombstones_limited(&self.db, SYNC_BATCH_LIMIT).unwrap_or_default()
                }) else {
                    return Ok(None);
                };
                Ok(Some(SyncMessage::TombstoneDump(my_tombstones)))
            }
            SyncMessage::FileVoteDelete {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if get_blob(&self.db, &hash).ok().flatten().is_none() {
                        return;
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
                });
                Ok(None)
            }
            SyncMessage::FileUnvoteDelete {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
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
                });
                Ok(None)
            }
            SyncMessage::FileVoteKeep {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if get_blob(&self.db, &hash).ok().flatten().is_none() {
                        return;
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
                });
                Ok(None)
            }
            SyncMessage::FileUnvoteKeep {
                hash,
                voter_node_id,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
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
                });
                Ok(None)
            }
            SyncMessage::FileMoved { hash, new_name } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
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
                                if let Some(target_path) =
                                    resolve_available_move_path(&self.db, &hash, &clean_path, sender_peer_id)
                                {
                                    if target_path != clean_path {
                                        tracing::warn!(
                                            hash = %hash,
                                            requested_path = %clean_path,
                                            resolved_path = %target_path,
                                            sender = ?sender_peer_id,
                                            "Resolved path collision for incoming FileMoved"
                                        );
                                    }
                                    if let Err(err) = rename_blob(&self.db, &hash, &target_path) {
                                        tracing::warn!(
                                            hash = %hash,
                                            target_path = %target_path,
                                            sender = ?sender_peer_id,
                                            error = %err,
                                            "Rejected colliding FileMoved"
                                        );
                                    }
                                } else {
                                    tracing::warn!(
                                        hash = %hash,
                                        requested_path = %clean_path,
                                        sender = ?sender_peer_id,
                                        "Rejected FileMoved: destination path and conflict-resolved candidates are all occupied"
                                    );
                                }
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
                });
                Ok(None)
            }
            SyncMessage::FileSeeded { hash, seeder_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if get_blob(&self.db, &hash).ok().flatten().is_none() {
                        return;
                    }
                    // SECURITY (AUDIT-06): Bind seeder identity strictly to authenticated QUIC peer
                    if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &seeder_node_id)) {
                        let _ = record_peer_seed(&self.db, &hash, peer_id);
                    }
                });
                Ok(None)
            }
            SyncMessage::FileUnseeded { hash, seeder_node_id } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &seeder_node_id)) {
                        let _ = remove_peer_seed(&self.db, &hash, peer_id);
                    }
                });
                Ok(None)
            }
            SyncMessage::FileRated {
                hash,
                voter_node_id,
                rating,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if get_blob(&self.db, &hash).ok().flatten().is_none() {
                        return;
                    }
                    if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &voter_node_id)) {
                        let _ = crate::storage::blob_tracker::rate_file(&self.db, &hash, peer_id, rating);
                    }
                });
                Ok(None)
            }
            SyncMessage::FileQuarantineReport {
                hash,
                reporter_node_id,
                reason,
            } => {
                if !is_valid_blob_hash(&hash) {
                    return Ok(None);
                }
                self.db.run_for_generation(self.expected_gen, || {
                    if get_blob(&self.db, &hash).ok().flatten().is_none() {
                        return;
                    }
                    if let Some(peer_id) = sender_peer_id.filter(|s| crate::storage::db::is_matching_node_id(s, &reporter_node_id)) {
                        let _ = crate::storage::blob_tracker::report_dangerous(
                            &self.db,
                            &hash,
                            peer_id,
                            reason.as_deref(),
                        );
                    }
                });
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

                // 3. Validate issued_at skew (no >5m future timestamps, no >14d stale receipts — AUDIT-18)
                let now = crate::storage::blob_tracker::now_unix();
                if issued_at > now.saturating_add(300) || issued_at < now.saturating_sub(14 * 86400) {
                    tracing::warn!(issued_at, now, "Discarded seeding receipt outside valid timestamp window");
                    return Ok(None);
                }

                self.db.run_for_generation(self.expected_gen, || {
                    // 2. Must exist in workspace catalog and bytes_transferred must not exceed actual blob size (AUDIT-18)
                    let Some(blob) = get_blob(&self.db, &hash).unwrap_or(None) else {
                        return;
                    };
                    if bytes_transferred == 0 || bytes_transferred > blob.size_bytes {
                        tracing::warn!(
                            bytes_transferred,
                            blob_size = blob.size_bytes,
                            "Discarded seeding receipt with invalid bytes_transferred"
                        );
                        return;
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
                });

                Ok(None)
            }
            SyncMessage::FolderCreated { path } => {
                // SECURITY (AUDIT-06, AUDIT-46): Require authenticated sender, sanitize folder path,
                // and atomically enforce per-peer and global virtual folder quotas.
                const MAX_VIRTUAL_FOLDERS: usize = 500;
                const MAX_VIRTUAL_FOLDERS_PER_PEER: usize = 50;
                let Some(peer_id) = sender_peer_id else {
                    tracing::warn!(path = %path, "Rejected FolderCreated without authenticated sender_peer_id");
                    return Ok(None);
                };
                self.db.run_for_generation(self.expected_gen, || {
                    if let Ok(clean) = crate::storage::path_utils::sanitize_virtual_path(&path) {
                        if let Err(e) = crate::storage::blob_tracker::create_remote_virtual_folder_with_limits(
                            &self.db,
                            &clean,
                            peer_id,
                            Some(&self.our_node_id),
                            MAX_VIRTUAL_FOLDERS,
                            MAX_VIRTUAL_FOLDERS_PER_PEER,
                        ) {
                            tracing::warn!(
                                path = %clean,
                                sender = %peer_id,
                                error = %e,
                                "Rejected FolderCreated due to quota or validation failure"
                            );
                        }
                    } else {
                        tracing::warn!(path = %path, sender = %peer_id, "Rejected FolderCreated with invalid path");
                    }
                });
                Ok(None)
            }
            SyncMessage::FolderDeleted { path } => {
                // SECURITY (AUDIT-06): Require authenticated sender, sanitize path, and enforce
                // folder emptiness and owner authorization across the folder and all subfolders.
                let Some(peer_id) = sender_peer_id else {
                    tracing::warn!(path = %path, "Rejected FolderDeleted without authenticated sender_peer_id");
                    return Ok(None);
                };
                self.db.run_for_generation(self.expected_gen, || {
                    if let Ok(clean) = crate::storage::path_utils::sanitize_virtual_path(&path) {
                        if let Err(e) = crate::storage::blob_tracker::delete_virtual_folder_for_owner(
                            &self.db,
                            &clean,
                            peer_id,
                        ) {
                            tracing::warn!(
                                path = %clean,
                                sender = %peer_id,
                                error = %e,
                                "Rejected unauthorized or non-empty FolderDeleted"
                            );
                        }
                    } else {
                        tracing::warn!(path = %path, sender = %peer_id, "Rejected FolderDeleted with invalid path");
                    }
                });
                Ok(None)
            }
            SyncMessage::NodeAnnounce { node_id: _, app_version } => {
                // SECURITY (AUDIT-06): Always bind version announcements to authenticated sender_peer_id
                if let Some(peer_id) = sender_peer_id {
                    if is_valid_app_version(&app_version) {
                        self.db.run_for_generation(self.expected_gen, || {
                            let _ = crate::storage::blob_tracker::record_peer_version(&self.db, peer_id, &app_version);
                        });
                    }
                }
                if self.db.network_generation() != self.expected_gen {
                    return Ok(None);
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
                let Some(auth_key) = self.auth_key.as_deref() else {
                    anyhow::bail!("SwarmAuthChallenge rejected on open swarm");
                };
                if self.db.network_generation() != self.expected_gen {
                    anyhow::bail!("Network generation switched during SwarmAuthChallenge");
                }
                let nonce = hex::decode(&nonce_hex)
                    .map_err(|_| anyhow::anyhow!("Invalid SwarmAuthChallenge nonce hex"))?;
                if nonce.len() != 32 {
                    anyhow::bail!("Invalid SwarmAuthChallenge nonce length");
                }
                if !verify_swarm_auth_mac_with_key(
                    auth_key,
                    "client",
                    peer_id,
                    &self.our_node_id,
                    &nonce,
                    &client_mac_hex,
                ) {
                    anyhow::bail!("Invalid SwarmAuthChallenge client MAC");
                }
                let server_mac = compute_swarm_auth_mac_with_key(
                    auth_key,
                    "server",
                    peer_id,
                    &self.our_node_id,
                    &nonce,
                );
                Ok(Some(SyncMessage::SwarmAuthResponse {
                    server_mac_hex: hex::encode(server_mac),
                }))
            }
            SyncMessage::SwarmAuthResponse { .. } => Ok(None),
        }
    }
}

/// Serialize a `SyncMessage` reply, write it to `send` within `io_timeout`,
/// and record uploaded bytes on success. Returns `Some(len)` when written and
/// accounted, or `None` if serialization, write, or timeout failed.
async fn write_sync_reply<W>(
    send: &mut W,
    reply: &SyncMessage,
    io_timeout: std::time::Duration,
) -> Option<u64>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let reply_bytes = serde_json::to_vec(reply).ok()?;
    let len = reply_bytes.len() as u64;
    if matches!(
        tokio::time::timeout(io_timeout, send.write_all(&reply_bytes)).await,
        Ok(Ok(()))
    ) {
        crate::p2p::bandwidth::record_global_upload(len);
        Some(len)
    } else {
        None
    }
}

/// Maximum concurrent in-flight sync streams allowed per remote peer.
pub const MAX_CONCURRENT_STREAMS_PER_PEER: usize = 4;

/// Idle timeout waiting for the next bi-directional stream on an incoming sync connection.
pub const SYNC_CONN_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Tight stream I/O timeout for unauthenticated or initial sync reads (auth handshakes, open swarm).
pub const UNAUTH_STREAM_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Standard stream I/O timeout for already-authenticated private-swarm catalog syncs.
pub const AUTH_STREAM_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Lightweight per-peer concurrent resource tracker backed by a bounded `Mutex<HashMap<EndpointId, usize>>`.
/// Guarantees counter decrements on drop, cancellation, timeout, or panic via `PeerConcurrencyGuard`.
#[derive(Debug)]
pub struct PeerConcurrencyTracker {
    counts: Arc<std::sync::Mutex<std::collections::HashMap<iroh::EndpointId, usize>>>,
    max_per_peer: usize,
    max_tracked_peers: usize,
}

/// RAII guard decrementing the peer's active count when dropped.
#[derive(Debug)]
pub struct PeerConcurrencyGuard {
    counts: Arc<std::sync::Mutex<std::collections::HashMap<iroh::EndpointId, usize>>>,
    peer_id: iroh::EndpointId,
}

impl Drop for PeerConcurrencyGuard {
    fn drop(&mut self) {
        let mut lock = self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = lock.get_mut(&self.peer_id) {
            if *count <= 1 {
                lock.remove(&self.peer_id);
            } else {
                *count -= 1;
            }
        }
    }
}

impl PeerConcurrencyTracker {
    pub const DEFAULT_MAX_TRACKED_PEERS: usize = 4096;

    pub fn new(max_per_peer: usize) -> Self {
        Self::with_capacity_cap(max_per_peer, Self::DEFAULT_MAX_TRACKED_PEERS)
    }

    pub fn with_capacity_cap(max_per_peer: usize, max_tracked_peers: usize) -> Self {
        Self {
            counts: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            max_per_peer: max_per_peer.max(1),
            max_tracked_peers: max_tracked_peers.max(1),
        }
    }

    /// Attempt to reserve one concurrent slot for `peer_id`.
    /// Returns `None` if the peer has reached `max_per_peer`, the tracker is at its peer cap,
    /// or the internal mutex is poisoned (fail closed).
    pub fn try_acquire(&self, peer_id: iroh::EndpointId) -> Option<PeerConcurrencyGuard> {
        let mut lock = self.counts.lock().ok()?;
        let current = lock.get(&peer_id).copied().unwrap_or(0);
        if current >= self.max_per_peer {
            return None;
        }
        if current == 0 && lock.len() >= self.max_tracked_peers {
            return None;
        }
        lock.insert(peer_id, current + 1);
        Some(PeerConcurrencyGuard {
            counts: Arc::clone(&self.counts),
            peer_id,
        })
    }

    /// Current active count for `peer_id`.
    pub fn active_count(&self, peer_id: iroh::EndpointId) -> usize {
        self.counts
            .lock()
            .ok()
            .and_then(|lock| lock.get(&peer_id).copied())
            .unwrap_or(0)
    }
}

struct SyncAcceptContext {
    db: Arc<Database>,
    expected_gen: u64,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    conn_semaphore: Arc<tokio::sync::Semaphore>,
    stream_semaphore: Arc<tokio::sync::Semaphore>,
    peer_conns: Arc<PeerConcurrencyTracker>,
    peer_streams: Arc<PeerConcurrencyTracker>,
}

/// Shared QUIC connection accept loop for catalog sync protocol handlers.
///
/// Enforces staleness checks, bounded incoming connection permits, per-connection idle timeouts,
/// races `accept_bi` against `shutdown_rx`, applies per-peer rate limiting, per-peer concurrent
/// stream caps, and pool-isolated stream semaphores (held until `send.finish()` completes),
/// performs timed `recv.read_to_end`, re-verifies `db.network_generation() == expected_gen`
/// before download accounting, and dispatches valid `SyncMessage` frames to `on_message`.
async fn accept_sync_connection<FStale, FTimeout, FMsg, Fut>(
    connection: iroh::endpoint::Connection,
    ctx: SyncAcceptContext,
    is_stale: FStale,
    stream_io_timeout: FTimeout,
    on_message: FMsg,
) -> std::result::Result<(), iroh::protocol::AcceptError>
where
    FStale: Fn() -> bool + Send,
    FTimeout: Fn(iroh::EndpointId) -> std::time::Duration + Send,
    FMsg: Fn(
            SyncMessage,
            iroh::endpoint::SendStream,
            iroh::EndpointId,
            Option<String>,
            std::time::Duration,
        ) -> Fut
        + Send
        + Sync
        + 'static,
    Fut: Future<Output = iroh::endpoint::SendStream> + Send + 'static,
{
    let SyncAcceptContext {
        db,
        expected_gen,
        mut shutdown_rx,
        conn_semaphore,
        stream_semaphore,
        peer_conns,
        peer_streams,
    } = ctx;

    // SECURITY (AUDIT-27, F-03): Reject connections on stale routers or switched generations.
    if is_stale() {
        connection.close(4u32.into(), b"network_switched");
        return Ok(());
    }

    let remote_id = connection.remote_id();
    // Enforce per-peer rate limit and per-peer concurrent connection cap BEFORE consuming
    // a global `conn_semaphore` permit so a single peer opening silent idle connections
    // cannot exhaust all 64 global permits.
    if !check_peer_sync_rate_limit(remote_id) {
        tracing::warn!(remote = %remote_id, "Incoming sync connection rate limit exceeded; closing connection");
        connection.close(4u32.into(), b"rate_limited");
        return Ok(());
    }
    let Some(_peer_conn_guard) = peer_conns.try_acquire(remote_id) else {
        tracing::warn!(remote = %remote_id, "Per-peer concurrent sync connection cap exceeded; closing connection");
        connection.close(4u32.into(), b"rate_limited");
        return Ok(());
    };
    let Ok(_conn_permit) = conn_semaphore.try_acquire_owned() else {
        tracing::warn!(remote = %remote_id, "Incoming sync connection limit reached; rejecting connection");
        connection.close(5u32.into(), b"server_busy");
        return Ok(());
    };

    let sender_peer = Some(remote_id.to_string());
    let on_message = Arc::new(on_message);

    enum NextStream {
        Stream(
            std::result::Result<
                (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
                iroh::endpoint::ConnectionError,
            >,
        ),
        Shutdown,
        IdleTimeout,
    }

    // Loop to accept all incoming bi-directional streams on this connection,
    // racing against router shutdown and per-connection idle timeout so network switches
    // and idle Slowloris connections are terminated promptly.
    loop {
        if let Some(ref rx) = shutdown_rx {
            if *rx.borrow() {
                connection.close(4u32.into(), b"network_switched");
                break;
            }
        }
        let next_stream = match shutdown_rx.as_mut() {
            Some(rx) => {
                tokio::select! {
                    res = connection.accept_bi() => NextStream::Stream(res),
                    _ = async {
                        loop {
                            if rx.changed().await.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                    } => NextStream::Shutdown,
                    _ = tokio::time::sleep(SYNC_CONN_IDLE_TIMEOUT) => NextStream::IdleTimeout,
                }
            }
            None => {
                tokio::select! {
                    res = connection.accept_bi() => NextStream::Stream(res),
                    _ = tokio::time::sleep(SYNC_CONN_IDLE_TIMEOUT) => NextStream::IdleTimeout,
                }
            }
        };

        let (mut send, mut recv) = match next_stream {
            NextStream::Stream(Ok(pair)) => pair,
            NextStream::Stream(Err(_)) => break,
            NextStream::Shutdown => {
                connection.close(4u32.into(), b"network_switched");
                break;
            }
            NextStream::IdleTimeout => {
                tracing::debug!(remote = %remote_id, "Closing idle sync connection after timeout");
                connection.close(4u32.into(), b"idle_timeout");
                break;
            }
        };

        if is_stale() {
            connection.close(4u32.into(), b"network_switched");
            break;
        }
        if !check_peer_sync_rate_limit(remote_id) {
            tracing::warn!(remote = %remote_id, "Catalog sync rate limit exceeded; closing connection");
            let _ = send.finish();
            connection.close(4u32.into(), b"rate_limited");
            return Ok(());
        }
        let Some(peer_stream_guard) = peer_streams.try_acquire(remote_id) else {
            tracing::warn!(remote = %remote_id, "Per-peer concurrent sync stream cap exceeded; closing connection");
            let _ = send.finish();
            connection.close(4u32.into(), b"rate_limited");
            return Ok(());
        };
        let Ok(permit) = stream_semaphore.clone().try_acquire_owned() else {
            tracing::warn!(remote = %remote_id, "Global sync concurrency limit reached; rejecting stream");
            drop(peer_stream_guard);
            let _ = send.finish();
            continue;
        };

        let io_timeout = stream_io_timeout(remote_id);
        let db = db.clone();
        let sender_peer = sender_peer.clone();
        let on_message = Arc::clone(&on_message);
        tokio::spawn(async move {
            let _permit = permit;
            let _peer_stream_guard = peer_stream_guard;
            if let Ok(Ok(bytes)) =
                tokio::time::timeout(io_timeout, recv.read_to_end(2 * 1024 * 1024)).await
            {
                // Re-verify generation after async read completes (F-03).
                if db.network_generation() != expected_gen {
                    let _ = send.finish();
                    return;
                }
                crate::p2p::bandwidth::record_global_download(bytes.len() as u64);
                if let Ok(msg) = serde_json::from_slice::<SyncMessage>(&bytes) {
                    send = on_message(msg, send, remote_id, sender_peer, io_timeout).await;
                }
            }
            let _ = send.finish();
        });
    }
    Ok(())
}

impl ProtocolHandler for CatalogSyncHandler {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            let (conn_semaphore, stream_semaphore, peer_conns, peer_streams) = if this.is_private {
                (
                    private_sync_conn_semaphore().clone(),
                    private_sync_stream_semaphore().clone(),
                    private_sync_peer_conns().clone(),
                    private_sync_peer_streams().clone(),
                )
            } else {
                (
                    open_sync_conn_semaphore().clone(),
                    open_sync_stream_semaphore().clone(),
                    open_sync_peer_conns().clone(),
                    open_sync_peer_streams().clone(),
                )
            };
            let ctx = SyncAcceptContext {
                db: this.db.clone(),
                expected_gen: this.expected_gen,
                shutdown_rx: this.shutdown_rx.clone(),
                conn_semaphore,
                stream_semaphore,
                peer_conns,
                peer_streams,
            };
            let stale_check_handler = this.clone();
            let is_private_timeout = this.is_private;
            let swarm_id_timeout = this.swarm_id;
            let expected_gen_timeout = this.expected_gen;

            accept_sync_connection(
                connection,
                ctx,
                move || {
                    stale_check_handler.db.network_generation() != stale_check_handler.expected_gen
                        || stale_check_handler.expected_alpn
                            != get_sync_alpn(&stale_check_handler.db)
                },
                move |remote_id| {
                    if is_private_timeout
                        && is_authenticated_swarm_peer_for_swarm(
                            remote_id,
                            swarm_id_timeout,
                            expected_gen_timeout,
                        )
                    {
                        AUTH_STREAM_IO_TIMEOUT
                    } else {
                        UNAUTH_STREAM_IO_TIMEOUT
                    }
                },
                move |msg, mut send, remote_id, sender_peer, io_timeout| {
                    let this = this.clone();
                    async move {
                        if this.is_private {
                            if matches!(msg, SyncMessage::SwarmAuthChallenge { .. }) {
                                if !check_swarm_auth_failure_backoff(remote_id) {
                                    tracing::warn!(
                                        remote = %remote_id,
                                        "Rate-limited private-swarm auth challenge after repeated failures"
                                    );
                                    return send;
                                }
                                match this.handle_message(msg, sender_peer.as_deref()).await {
                                    Ok(Some(reply)) => {
                                        // Peer proved knowledge of `network_secret` bound to both EndpointIds
                                        // and this exact network generation (F-03).
                                        if this.db.network_generation() == this.expected_gen {
                                            register_active_peer_for_swarm(
                                                remote_id,
                                                this.swarm_id,
                                                this.expected_gen,
                                                &this.db,
                                            );
                                            record_authenticated_swarm_peer_for_swarm(
                                                remote_id,
                                                this.swarm_id,
                                                this.expected_gen,
                                                &this.db,
                                            );
                                            let _ =
                                                write_sync_reply(&mut send, &reply, io_timeout)
                                                    .await;
                                        }
                                    }
                                    _ => {
                                        record_swarm_auth_failure(remote_id);
                                        tracing::warn!(
                                            remote = %remote_id,
                                            "Rejected unauthenticated private-swarm auth challenge"
                                        );
                                    }
                                }
                            } else if is_authenticated_swarm_peer_for_swarm(
                                remote_id,
                                this.swarm_id,
                                this.expected_gen,
                            ) {
                                if let Ok(Some(reply)) =
                                    this.handle_message(msg, sender_peer.as_deref()).await
                                {
                                    let _ = write_sync_reply(&mut send, &reply, io_timeout).await;
                                }
                            } else {
                                tracing::warn!(
                                    remote = %remote_id,
                                    "Rejected unauthenticated sync message on private swarm"
                                );
                            }
                        } else {
                            // SECURITY (AUDIT-43, F-03): On open swarms, register only in
                            // generation-bound ACTIVE_SWARM_PEERS and NEVER insert into
                            // authenticated_swarm_peers (private-swarm auth requires cryptographic proof).
                            register_active_peer_for_swarm(
                                remote_id,
                                this.swarm_id,
                                this.expected_gen,
                                &this.db,
                            );
                            if let Ok(Some(reply)) =
                                this.handle_message(msg, sender_peer.as_deref()).await
                            {
                                let _ = write_sync_reply(&mut send, &reply, io_timeout).await;
                            }
                        }
                        send
                    }
                },
            )
            .await
        }
    }
}

/// Multi-workspace protocol handler mounted on `PRIVATE_SYNC_ALPN` (`/p2pstud/sync/2`).
///
/// Preserves zero cleartext metadata leakage (F-01): all enabled private workspaces share
/// `/p2pstud/sync/2`, and incoming QUIC connections are cryptographically bound to the
/// matching workspace via keyed-BLAKE3 `SwarmAuthChallenge` verification against precomputed
/// Argon2id-derived workspace auth keys.
#[derive(Debug, Clone)]
pub struct MultiPrivateCatalogSyncHandler {
    primary_db: Arc<Database>,
    workspaces: Vec<Arc<CatalogSyncHandler>>,
    expected_gen: u64,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
}

impl MultiPrivateCatalogSyncHandler {
    pub fn new(
        primary_db: Arc<Database>,
        workspaces: Vec<Arc<CatalogSyncHandler>>,
        expected_gen: u64,
    ) -> Self {
        Self {
            primary_db,
            workspaces,
            expected_gen,
            shutdown_rx: None,
        }
    }

    pub fn with_shutdown_rx(mut self, shutdown_rx: tokio::sync::watch::Receiver<bool>) -> Self {
        self.shutdown_rx = Some(shutdown_rx);
        self
    }
}

impl ProtocolHandler for MultiPrivateCatalogSyncHandler {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            let ctx = SyncAcceptContext {
                db: this.primary_db.clone(),
                expected_gen: this.expected_gen,
                shutdown_rx: this.shutdown_rx.clone(),
                conn_semaphore: private_sync_conn_semaphore().clone(),
                stream_semaphore: private_sync_stream_semaphore().clone(),
                peer_conns: private_sync_peer_conns().clone(),
                peer_streams: private_sync_peer_streams().clone(),
            };
            let stale_check_handler = this.clone();
            let bound_handler: Arc<tokio::sync::RwLock<Option<Arc<CatalogSyncHandler>>>> =
                Arc::new(tokio::sync::RwLock::new(None));
            let conn_authenticated = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let conn_authenticated_timeout = Arc::clone(&conn_authenticated);
            let conn_for_rebind = connection.clone();

            accept_sync_connection(
                connection,
                ctx,
                move || {
                    stale_check_handler.primary_db.network_generation()
                        != stale_check_handler.expected_gen
                        || stale_check_handler.workspaces.is_empty()
                },
                move |_remote_id| {
                    if conn_authenticated_timeout.load(std::sync::atomic::Ordering::Acquire) {
                        AUTH_STREAM_IO_TIMEOUT
                    } else {
                        UNAUTH_STREAM_IO_TIMEOUT
                    }
                },
                move |msg, mut send, remote_id, sender_peer, io_timeout| {
                    let this = this.clone();
                    let bound_handler = bound_handler.clone();
                    let conn_authenticated = Arc::clone(&conn_authenticated);
                    let conn_for_stream = conn_for_rebind.clone();
                    async move {
                        match msg {
                            SyncMessage::SwarmAuthChallenge {
                                nonce_hex,
                                client_mac_hex,
                            } => {
                                if !check_swarm_auth_failure_backoff(remote_id) {
                                    tracing::warn!(
                                        remote = %remote_id,
                                        "Rate-limited private-swarm auth challenge after repeated failures"
                                    );
                                    return send;
                                }
                                let peer_id_str = sender_peer.as_deref().unwrap_or("");
                                // Full scan over all workspaces (constant iteration count; avoids
                                // short-circuit index timing leaks, HIGH-3).
                                let matched = hex::decode(&nonce_hex)
                                    .ok()
                                    .filter(|n| n.len() == 32)
                                    .and_then(|nonce| {
                                        this.workspaces.iter().fold(None, |acc, ws| {
                                            let Some(key) = ws.auth_key.as_deref() else {
                                                return acc;
                                            };
                                            let ok = verify_swarm_auth_mac_with_key(
                                                key,
                                                "client",
                                                peer_id_str,
                                                &ws.our_node_id,
                                                &nonce,
                                                &client_mac_hex,
                                            );
                                            if ok && acc.is_none() {
                                                let server_mac = compute_swarm_auth_mac_with_key(
                                                    key,
                                                    "server",
                                                    peer_id_str,
                                                    &ws.our_node_id,
                                                    &nonce,
                                                );
                                                Some((
                                                    Arc::clone(ws),
                                                    SyncMessage::SwarmAuthResponse {
                                                        server_mac_hex: hex::encode(server_mac),
                                                    },
                                                ))
                                            } else {
                                                acc
                                            }
                                        })
                                    });

                                match matched {
                                    Some((ws, reply)) => {
                                        if this.primary_db.network_generation() == this.expected_gen
                                        {
                                            // SECURITY (HIGH-3): Bind each /p2pstud/sync/2 QUIC
                                            // connection to at most ONE SwarmId for its lifetime
                                            // so interleaved streams can never race across workspaces.
                                            let rebind_violation = {
                                                let mut guard = bound_handler.write().await;
                                                match guard.as_ref() {
                                                    Some(existing)
                                                        if existing.swarm_id != ws.swarm_id =>
                                                    {
                                                        true
                                                    }
                                                    Some(_) => false,
                                                    None => {
                                                        *guard = Some(Arc::clone(&ws));
                                                        false
                                                    }
                                                }
                                            };
                                            if rebind_violation {
                                                tracing::warn!(
                                                    remote = %remote_id,
                                                    "Rejected cross-workspace rebind attempt on /p2pstud/sync/2 connection"
                                                );
                                                conn_for_stream
                                                    .close(2u32.into(), b"cross_swarm_rebind");
                                                return send;
                                            }
                                            conn_authenticated
                                                .store(true, std::sync::atomic::Ordering::Release);
                                            register_active_peer_for_swarm(
                                                remote_id,
                                                ws.swarm_id,
                                                this.expected_gen,
                                                &this.primary_db,
                                            );
                                            record_authenticated_swarm_peer_for_swarm(
                                                remote_id,
                                                ws.swarm_id,
                                                this.expected_gen,
                                                &this.primary_db,
                                            );
                                            let _ =
                                                write_sync_reply(&mut send, &reply, io_timeout)
                                                    .await;
                                        }
                                    }
                                    None => {
                                        record_swarm_auth_failure(remote_id);
                                        tracing::warn!(
                                            remote = %remote_id,
                                            "Rejected unauthenticated private-swarm auth challenge (matched no enabled workspace)"
                                        );
                                    }
                                }
                            }
                            other_msg => {
                                // SECURITY (CRITICAL-1, HIGH-3): Require per-connection SwarmAuthChallenge
                                // unconditionally on `/p2pstud/sync/2` (no single-workspace fallback).
                                let target = {
                                    let guard = bound_handler.read().await;
                                    guard.as_ref().map(Arc::clone)
                                };
                                if let Some(ws) = target {
                                    if is_authenticated_swarm_peer_for_swarm(
                                        remote_id,
                                        ws.swarm_id,
                                        this.expected_gen,
                                    ) {
                                        if let Ok(Some(reply)) =
                                            ws.handle_message(other_msg, sender_peer.as_deref()).await
                                        {
                                            let _ =
                                                write_sync_reply(&mut send, &reply, io_timeout)
                                                    .await;
                                        }
                                    } else {
                                        tracing::warn!(
                                            remote = %remote_id,
                                            "Rejected unauthenticated sync message on private swarm"
                                        );
                                    }
                                } else {
                                    tracing::warn!(
                                        remote = %remote_id,
                                        "Rejected unbound sync message on private swarm (SwarmAuthChallenge required)"
                                    );
                                }
                            }
                        }
                        send
                    }
                },
            )
            .await
        }
    }
}

/// Dedicated concurrency cap on in-flight open-swarm catalog sync streams (isolated from private swarms).
fn open_sync_stream_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

/// Dedicated concurrency cap on in-flight private-swarm catalog sync/auth streams.
fn private_sync_stream_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

/// Dedicated concurrency cap on simultaneous incoming open-swarm sync connections.
fn open_sync_conn_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

/// Dedicated concurrency cap on simultaneous incoming private-swarm sync connections.
fn private_sync_conn_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

/// Per-peer concurrent connection cap for open-swarm sync connections (prevents idle-conn DoS).
fn open_sync_peer_conns() -> &'static Arc<PeerConcurrencyTracker> {
    static TRACKER: std::sync::OnceLock<Arc<PeerConcurrencyTracker>> = std::sync::OnceLock::new();
    TRACKER.get_or_init(|| Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)))
}

/// Per-peer concurrent connection cap for private-swarm sync/auth connections.
fn private_sync_peer_conns() -> &'static Arc<PeerConcurrencyTracker> {
    static TRACKER: std::sync::OnceLock<Arc<PeerConcurrencyTracker>> = std::sync::OnceLock::new();
    TRACKER.get_or_init(|| Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)))
}

/// Per-peer concurrent stream cap for open-swarm sync connections.
fn open_sync_peer_streams() -> &'static Arc<PeerConcurrencyTracker> {
    static TRACKER: std::sync::OnceLock<Arc<PeerConcurrencyTracker>> = std::sync::OnceLock::new();
    TRACKER.get_or_init(|| Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)))
}

/// Per-peer concurrent stream cap for private-swarm sync/auth connections.
fn private_sync_peer_streams() -> &'static Arc<PeerConcurrencyTracker> {
    static TRACKER: std::sync::OnceLock<Arc<PeerConcurrencyTracker>> = std::sync::OnceLock::new();
    TRACKER.get_or_init(|| Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)))
}

#[derive(Debug, Clone, Copy)]
struct ActivePeerEntry {
    peer_id: iroh::EndpointId,
    /// Opaque workspace swarm identifier so peers can be tracked independently per workspace.
    swarm_id: SwarmId,
    /// Network generation in which this peer was observed (F-03).
    generation: u64,
    /// True once this peer completed a catalog sync or outbound verified handshake.
    /// Unsolicited incoming peers (`verified_sync == false`) cannot evict established peers.
    verified_sync: bool,
    last_seen: std::time::Instant,
}

const MAX_ACTIVE_SWARM_PEERS: usize = 128;
const MAX_TRACKED_SWARMS: usize = 16;

type ActiveSwarmPeerMap = std::collections::HashMap<SwarmId, Vec<ActivePeerEntry>>;

fn active_swarm_peers() -> &'static std::sync::RwLock<ActiveSwarmPeerMap> {
    static PEERS: std::sync::OnceLock<std::sync::RwLock<ActiveSwarmPeerMap>> =
        std::sync::OnceLock::new();
    PEERS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

/// Dedicated bounded LRU map of peers cryptographically authenticated on a private swarm,
/// keyed by `(EndpointId, SwarmId)` and tagged with `(network_generation, authenticated_at)` (F-03, F-08).
type AuthPeerMap = std::collections::HashMap<(iroh::EndpointId, SwarmId), (u64, std::time::Instant)>;

fn authenticated_swarm_peers() -> &'static std::sync::RwLock<AuthPeerMap> {
    static AUTH_PEERS: std::sync::OnceLock<std::sync::RwLock<AuthPeerMap>> =
        std::sync::OnceLock::new();
    AUTH_PEERS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

fn swarm_auth_failure_limiter() -> &'static std::sync::Mutex<PeerRateLimiterMap> {
    static FAIL_LIMITER: std::sync::OnceLock<std::sync::Mutex<PeerRateLimiterMap>> =
        std::sync::OnceLock::new();
    FAIL_LIMITER.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Check whether `peer_id` is currently allowed to attempt `SwarmAuthChallenge` (max 5 failures / 60s, F-01).
pub fn check_swarm_auth_failure_backoff(peer_id: iroh::EndpointId) -> bool {
    const MAX_AUTH_FAILURES_PER_WINDOW: u32 = 5;
    const AUTH_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    let Ok(lock) = swarm_auth_failure_limiter().lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    match lock.get(&peer_id) {
        Some((count, started)) if now.saturating_duration_since(*started) <= AUTH_FAILURE_WINDOW => {
            *count < MAX_AUTH_FAILURES_PER_WINDOW
        }
        _ => true,
    }
}

/// Record a failed private-swarm authentication attempt for `peer_id` (F-01).
pub fn record_swarm_auth_failure(peer_id: iroh::EndpointId) {
    const AUTH_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    const MAX_TRACKED_FAILURES: usize = 4096;
    let Ok(mut lock) = swarm_auth_failure_limiter().lock() else {
        return;
    };
    let now = std::time::Instant::now();
    if lock.len() >= 1024 {
        lock.retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= AUTH_FAILURE_WINDOW * 2);
    }
    if !lock.contains_key(&peer_id) && lock.len() >= MAX_TRACKED_FAILURES {
        if let Some(oldest_key) = lock
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| *k)
        {
            lock.remove(&oldest_key);
        }
    }
    let entry = lock.entry(peer_id).or_insert((0, now));
    if now.saturating_duration_since(entry.1) > AUTH_FAILURE_WINDOW {
        *entry = (1, now);
    } else {
        entry.0 = entry.0.saturating_add(1);
    }
}

fn insert_authenticated_swarm_peer_for_swarm_at(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    generation: u64,
    now: std::time::Instant,
) {
    const MAX_AUTHENTICATED_PEERS: usize = 2048;
    let key = (peer_id, swarm_id);
    if let Ok(mut lock) = authenticated_swarm_peers().write() {
        if !lock.contains_key(&key) && lock.len() >= MAX_AUTHENTICATED_PEERS {
            if let Some(oldest) = lock.iter().min_by_key(|(_, (_, ts))| *ts).map(|(k, _)| *k) {
                lock.remove(&oldest);
            }
        }
        lock.insert(key, (generation, now));
    }
}

/// Record a cryptographically authenticated private-swarm peer for a specific `swarm_id`
/// ONLY if `db.network_generation()` still matches `expected_gen` (F-03).
pub fn record_authenticated_swarm_peer_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    expected_gen: u64,
    db: &Database,
) {
    db.run_for_generation(expected_gen, || {
        insert_authenticated_swarm_peer_for_swarm_at(
            peer_id,
            swarm_id,
            expected_gen,
            std::time::Instant::now(),
        );
    });
}

/// Record a cryptographically authenticated private-swarm peer ONLY if `db.network_generation()`
/// still matches `expected_gen` (eliminating cross-swarm auth bypass races, F-03).
pub fn record_authenticated_swarm_peer_for_gen(
    peer_id: iroh::EndpointId,
    expected_gen: u64,
    db: &Database,
) {
    record_authenticated_swarm_peer_for_swarm(peer_id, db.swarm_id(), expected_gen, db);
}

#[cfg(test)]
fn record_authenticated_swarm_peer(peer_id: iroh::EndpointId) {
    insert_authenticated_swarm_peer_for_swarm_at(
        peer_id,
        DEFAULT_SWARM_ID,
        0,
        std::time::Instant::now(),
    );
}

#[cfg(test)]
pub(crate) fn record_authenticated_swarm_peer_at(
    peer_id: iroh::EndpointId,
    generation: u64,
    authenticated_at: std::time::Instant,
) {
    insert_authenticated_swarm_peer_for_swarm_at(
        peer_id,
        DEFAULT_SWARM_ID,
        generation,
        authenticated_at,
    );
}

type PeerRateLimiterMap = std::collections::HashMap<iroh::EndpointId, (u32, std::time::Instant)>;

pub(crate) use crate::p2p::rate_limit::PeerRateLimiter;

fn peer_sync_rate_limiter() -> &'static PeerRateLimiter {
    static LIMITER: std::sync::OnceLock<PeerRateLimiter> = std::sync::OnceLock::new();
    LIMITER.get_or_init(PeerRateLimiter::default_limits)
}

fn check_peer_sync_rate_limit(peer_id: iroh::EndpointId) -> bool {
    peer_sync_rate_limiter().check(peer_id)
}

/// Dedicated per-peer rate limiter for multiplexed incoming `iroh_blobs` streams
/// (`GetRequest`, `GetManyRequest`, `ObserveRequest`). Sized to allow normal multi-file
/// download bursts during catalog sync while throttling abusive stream floods on a single
/// long-lived QUIC connection.
pub(crate) fn peer_blob_stream_rate_limiter() -> &'static Arc<PeerRateLimiter> {
    static LIMITER: std::sync::OnceLock<Arc<PeerRateLimiter>> = std::sync::OnceLock::new();
    LIMITER.get_or_init(|| Arc::new(PeerRateLimiter::default_stream_limits()))
}

fn register_active_peer_in_swarm_gen(
    entries: &mut Vec<ActivePeerEntry>,
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    generation: u64,
    verified_sync: bool,
    now: std::time::Instant,
) {
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.peer_id == peer_id && e.swarm_id == swarm_id)
    {
        existing.generation = generation;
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
        swarm_id,
        generation,
        verified_sync,
        last_seen: now,
    });
}

fn register_active_peer_in_map(
    map: &mut ActiveSwarmPeerMap,
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    generation: u64,
    verified_sync: bool,
    now: std::time::Instant,
) {
    if !map.contains_key(&swarm_id) && map.len() >= MAX_TRACKED_SWARMS {
        // Drop empty swarm buckets first before evicting any active bucket.
        map.retain(|_, entries| !entries.is_empty());
        if map.len() >= MAX_TRACKED_SWARMS {
            let is_incoming_open = swarm_id == DEFAULT_SWARM_ID;
            // Evict the oldest-activity swarm bucket, while NEVER letting open-swarm traffic
            // evict an active private swarm's peers.
            let victim = map
                .iter()
                .filter(|(sid, entries)| {
                    entries.is_empty() || !is_incoming_open || **sid == DEFAULT_SWARM_ID
                })
                .min_by_key(|(_, entries)| {
                    entries.iter().map(|e| e.last_seen).max().unwrap_or(now)
                })
                .map(|(sid, _)| *sid);
            if let Some(evict_sid) = victim {
                map.remove(&evict_sid);
            } else {
                // All tracked swarm slots are held by active private swarms and incoming
                // traffic is open-swarm: refuse to evict private swarms.
                return;
            }
        }
    }

    let bucket = map.entry(swarm_id).or_default();
    register_active_peer_in_swarm_gen(bucket, peer_id, swarm_id, generation, verified_sync, now);
}

#[cfg(test)]
fn register_active_peer_in(
    entries: &mut Vec<ActivePeerEntry>,
    peer_id: iroh::EndpointId,
    verified_sync: bool,
    now: std::time::Instant,
) {
    register_active_peer_in_swarm_gen(entries, peer_id, DEFAULT_SWARM_ID, 0, verified_sync, now);
}

fn register_active_peer_with_tier_swarm_gen(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    generation: u64,
    verified_sync: bool,
) {
    let now = std::time::Instant::now();
    if let Ok(mut lock) = active_swarm_peers().write() {
        register_active_peer_in_map(&mut lock, peer_id, swarm_id, generation, verified_sync, now);
    }
}

pub fn register_active_peer_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    expected_gen: u64,
    db: &Database,
) {
    db.run_for_generation(expected_gen, || {
        register_active_peer_with_tier_swarm_gen(peer_id, swarm_id, expected_gen, false);
    });
}

pub fn register_active_peer_for_gen(peer_id: iroh::EndpointId, expected_gen: u64, db: &Database) {
    register_active_peer_for_swarm(peer_id, db.swarm_id(), expected_gen, db);
}

#[cfg(test)]
fn register_active_peer(peer_id: iroh::EndpointId) {
    register_active_peer_with_tier_swarm_gen(peer_id, DEFAULT_SWARM_ID, 0, false);
}

#[cfg(test)]
fn register_verified_active_peer(peer_id: iroh::EndpointId) {
    register_active_peer_with_tier_swarm_gen(peer_id, DEFAULT_SWARM_ID, 0, true);
}

pub fn unregister_active_peer(peer_id: iroh::EndpointId) {
    if let Ok(mut lock) = active_swarm_peers().write() {
        for entries in lock.values_mut() {
            entries.retain(|entry| entry.peer_id != peer_id);
        }
        lock.retain(|_, entries| !entries.is_empty());
    }
}

pub fn unregister_active_peer_for_swarm(peer_id: iroh::EndpointId, swarm_id: SwarmId) {
    if let Ok(mut lock) = active_swarm_peers().write() {
        if let Some(entries) = lock.get_mut(&swarm_id) {
            entries.retain(|entry| entry.peer_id != peer_id);
            if entries.is_empty() {
                lock.remove(&swarm_id);
            }
        }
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
    entries: std::collections::HashMap<(iroh::EndpointId, SwarmId), PeerSyncState>,
    next_token: u64,
}

impl PeerSyncRegistry {
    fn evict_oldest_if_needed(&mut self, key: &(iroh::EndpointId, SwarmId)) {
        if self.entries.contains_key(key) || self.entries.len() < MAX_PEER_SYNC_STATES {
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
        if let Some(old_key) = oldest {
            self.entries.remove(&old_key);
        }
    }

    fn is_due_for_swarm_at(
        &self,
        key: &(iroh::EndpointId, SwarmId),
        cooldown: std::time::Duration,
        now: std::time::Instant,
    ) -> bool {
        match self.entries.get(key) {
            Some(st) if st.in_flight => false,
            Some(st) => match st.last_synced_at {
                Some(last) => now.saturating_duration_since(last) >= cooldown,
                None => true,
            },
            None => true,
        }
    }

    fn try_acquire_for_swarm_at(
        &mut self,
        peer_id: iroh::EndpointId,
        swarm_id: SwarmId,
        cooldown: std::time::Duration,
        now: std::time::Instant,
    ) -> std::result::Result<u64, PeerSyncOutcome> {
        let key = (peer_id, swarm_id);
        if let Some(st) = self.entries.get(&key) {
            if st.in_flight {
                return Err(PeerSyncOutcome::SkippedInFlight);
            }
            if let Some(last) = st.last_synced_at {
                if now.saturating_duration_since(last) < cooldown {
                    return Err(PeerSyncOutcome::SkippedCooldown);
                }
            }
        }

        self.evict_oldest_if_needed(&key);
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;

        let entry = self.entries.entry(key).or_insert(PeerSyncState {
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

    #[cfg(test)]
    fn try_acquire_at(
        &mut self,
        peer_id: iroh::EndpointId,
        cooldown: std::time::Duration,
        now: std::time::Instant,
    ) -> std::result::Result<u64, PeerSyncOutcome> {
        self.try_acquire_for_swarm_at(peer_id, DEFAULT_SWARM_ID, cooldown, now)
    }

    fn record_synced_for_swarm_at(
        &mut self,
        peer_id: iroh::EndpointId,
        swarm_id: SwarmId,
        now: std::time::Instant,
    ) {
        let key = (peer_id, swarm_id);
        self.evict_oldest_if_needed(&key);
        let entry = self.entries.entry(key).or_insert(PeerSyncState {
            last_synced_at: None,
            in_flight: false,
            in_flight_token: None,
            updated_at: now,
        });
        entry.last_synced_at = Some(now);
        entry.updated_at = now;
    }

    #[cfg(test)]
    fn record_synced_at(&mut self, peer_id: iroh::EndpointId, now: std::time::Instant) {
        self.record_synced_for_swarm_at(peer_id, DEFAULT_SWARM_ID, now);
    }

    fn release_for_swarm(&mut self, key: &(iroh::EndpointId, SwarmId), token: u64) {
        let should_remove = if let Some(st) = self.entries.get_mut(key) {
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
            self.entries.remove(key);
        }
    }

    #[cfg(test)]
    fn release(&mut self, peer_id: &iroh::EndpointId, token: u64) {
        self.release_for_swarm(&(*peer_id, DEFAULT_SWARM_ID), token);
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
    swarm_id: SwarmId,
    token: u64,
}

impl Drop for PeerSyncGuard {
    fn drop(&mut self) {
        let mut lock = peer_sync_states()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lock.release_for_swarm(&(self.peer_id, self.swarm_id), self.token);
    }
}

fn try_acquire_peer_sync_guard_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    cooldown: std::time::Duration,
) -> std::result::Result<PeerSyncGuard, PeerSyncOutcome> {
    let now = std::time::Instant::now();
    let mut lock = match peer_sync_states().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let token = lock.try_acquire_for_swarm_at(peer_id, swarm_id, cooldown, now)?;
    Ok(PeerSyncGuard {
        peer_id,
        swarm_id,
        token,
    })
}

#[cfg(test)]
fn try_acquire_peer_sync_guard(
    peer_id: iroh::EndpointId,
    cooldown: std::time::Duration,
) -> std::result::Result<PeerSyncGuard, PeerSyncOutcome> {
    try_acquire_peer_sync_guard_for_swarm(peer_id, DEFAULT_SWARM_ID, cooldown)
}

/// Record that a catalog sync with `peer_id` completed successfully right now for `expected_gen`.
pub fn record_peer_synced_for_gen(peer_id: iroh::EndpointId, expected_gen: u64, db: &Database) {
    let swarm_id = db.swarm_id();
    db.run_for_generation(expected_gen, || {
        let now = std::time::Instant::now();
        let mut lock = peer_sync_states()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lock.record_synced_for_swarm_at(peer_id, swarm_id, now);
        drop(lock);
        register_active_peer_with_tier_swarm_gen(peer_id, swarm_id, expected_gen, true);
    });
}

/// Record that a catalog sync with `peer_id` completed successfully right now.
#[cfg(test)]
fn record_peer_synced(peer_id: iroh::EndpointId) {
    let now = std::time::Instant::now();
    let mut lock = peer_sync_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    lock.record_synced_for_swarm_at(peer_id, DEFAULT_SWARM_ID, now);
    drop(lock);
    register_verified_active_peer(peer_id);
}

/// Fast non-mutating check whether a peer is currently eligible for a background sync on `swarm_id`.
pub fn is_peer_sync_due_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    cooldown: std::time::Duration,
) -> bool {
    let now = std::time::Instant::now();
    match peer_sync_states().lock() {
        Ok(lock) => lock.is_due_for_swarm_at(&(peer_id, swarm_id), cooldown, now),
        Err(poisoned) => poisoned
            .into_inner()
            .is_due_for_swarm_at(&(peer_id, swarm_id), cooldown, now),
    }
}

/// Fast non-mutating check whether a peer is currently eligible for a background sync.
#[cfg(test)]
fn is_peer_sync_due(peer_id: iroh::EndpointId, cooldown: std::time::Duration) -> bool {
    is_peer_sync_due_for_swarm(peer_id, DEFAULT_SWARM_ID, cooldown)
}

/// Clear all registered active & authenticated swarm peers (called on network switch, AUDIT-27).
pub fn clear_active_peers() {
    if let Ok(mut lock) = active_swarm_peers().write() {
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

/// Process-wide test mutex serializing unit tests that mutate or clear global sync peer/auth state
/// (`clear_active_peers`, `update_network_alpn`, `authenticated_swarm_peers`) so parallel tests cannot
/// wipe each other's in-flight private-swarm authentication mid-handshake.
#[cfg(test)]
pub(crate) fn global_sync_state_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Return the remaining authentication TTL if `peer_id` cryptographically authenticated
/// for `swarm_id` in `active_gen` within `SWARM_AUTH_TTL`, or `None` otherwise (F-03, F-08).
pub fn authenticated_swarm_peer_remaining_ttl_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    active_gen: u64,
) -> Option<std::time::Duration> {
    let lock = authenticated_swarm_peers().read().ok()?;
    let &(gen, auth_ts) = lock.get(&(peer_id, swarm_id))?;
    if gen != active_gen {
        return None;
    }
    let elapsed = std::time::Instant::now().saturating_duration_since(auth_ts);
    SWARM_AUTH_TTL.checked_sub(elapsed).filter(|d| !d.is_zero())
}

/// Check whether `peer_id` has cryptographically authenticated for `swarm_id` in `active_gen`
/// within `SWARM_AUTH_TTL` (F-03, F-08).
pub fn is_authenticated_swarm_peer_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    active_gen: u64,
) -> bool {
    authenticated_swarm_peer_remaining_ttl_for_swarm(peer_id, swarm_id, active_gen).is_some()
}

/// Return all `(SwarmId, remaining_ttl)` pairs for which `peer_id` has a valid, non-expired
/// cryptographic authentication in `active_gen`.
pub fn authenticated_swarms_for_peer(
    peer_id: iroh::EndpointId,
    active_gen: u64,
) -> Vec<(SwarmId, std::time::Duration)> {
    let Ok(lock) = authenticated_swarm_peers().read() else {
        return Vec::new();
    };
    let now = std::time::Instant::now();
    lock.iter()
        .filter_map(|(&(pid, swarm_id), &(gen, auth_ts))| {
            if pid != peer_id || gen != active_gen {
                return None;
            }
            let elapsed = now.saturating_duration_since(auth_ts);
            let rem = SWARM_AUTH_TTL.checked_sub(elapsed).filter(|d| !d.is_zero())?;
            Some((swarm_id, rem))
        })
        .collect()
}

/// Return the remaining authentication TTL if `peer_id` cryptographically authenticated
/// in `active_gen` within `SWARM_AUTH_TTL`, or `None` if unauthenticated, wrong generation,
/// or expired (F-03, F-08). Never falls back to `ACTIVE_SWARM_PEERS`.
#[cfg(test)]
fn authenticated_swarm_peer_remaining_ttl(
    peer_id: iroh::EndpointId,
    active_gen: u64,
) -> Option<std::time::Duration> {
    let lock = authenticated_swarm_peers().read().ok()?;
    let now = std::time::Instant::now();
    lock.iter()
        .filter_map(|(&(pid, _), &(gen, auth_ts))| {
            if pid != peer_id || gen != active_gen {
                return None;
            }
            let elapsed = now.saturating_duration_since(auth_ts);
            SWARM_AUTH_TTL.checked_sub(elapsed).filter(|d| !d.is_zero())
        })
        .max()
}

/// Check whether `peer_id` has cryptographically authenticated for `active_gen` within `SWARM_AUTH_TTL` (F-03, F-08).
#[cfg(test)]
fn is_authenticated_swarm_peer_for_gen(peer_id: iroh::EndpointId, active_gen: u64) -> bool {
    authenticated_swarm_peer_remaining_ttl(peer_id, active_gen).is_some()
}

/// Check whether `peer_id` is present in `authenticated_swarm_peers` within `SWARM_AUTH_TTL`.
/// SECURITY (F-03, F-08): Never falls back to `ACTIVE_SWARM_PEERS`.
#[cfg(test)]
fn is_authenticated_swarm_peer(peer_id: iroh::EndpointId) -> bool {
    let Ok(lock) = authenticated_swarm_peers().read() else {
        return false;
    };
    let now = std::time::Instant::now();
    lock.iter().any(|(&(pid, _), &(_gen, auth_ts))| {
        pid == peer_id && now.saturating_duration_since(auth_ts) < SWARM_AUTH_TTL
    })
}

/// Perform mutual Argon2id-derived keyed-BLAKE3 challenge-response using a precomputed `auth_key`.
async fn perform_private_swarm_auth_with_key(
    connection: &iroh::endpoint::Connection,
    auth_key: &[u8; 32],
    our_node_id: iroh::EndpointId,
    peer_id: iroh::EndpointId,
    io_timeout: std::time::Duration,
) -> Result<()> {
    let my_id_str = our_node_id.to_string();
    let peer_id_str = peer_id.to_string();
    let nonce: [u8; 32] = rand::RngExt::random(&mut rand::rng());
    let client_mac =
        compute_swarm_auth_mac_with_key(auth_key, "client", &my_id_str, &peer_id_str, &nonce);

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

    if !verify_swarm_auth_mac_with_key(
        auth_key,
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
    let auth_key = derive_swarm_auth_key_async(secret).await?;
    perform_private_swarm_auth_with_key(connection, &auth_key, our_node_id, peer_id, io_timeout)
        .await
}

/// Safety margin subtracted from `SWARM_AUTH_TTL` when deciding whether to skip a
/// redundant outbound `ensure_private_swarm_auth` handshake via the local TTL cache.
const OUTBOUND_AUTH_CACHE_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// Returns true if `peer_id` has a fresh cached authentication entry for `(swarm_id, active_gen)`
/// with at least `OUTBOUND_AUTH_CACHE_MARGIN` remaining before expiry.
pub fn is_peer_authenticated_for_swarm(
    peer_id: iroh::EndpointId,
    swarm_id: SwarmId,
    active_gen: u64,
) -> bool {
    let Ok(lock) = authenticated_swarm_peers().read() else {
        return false;
    };
    let Some(&(gen, auth_ts)) = lock.get(&(peer_id, swarm_id)) else {
        return false;
    };
    if gen != active_gen {
        return false;
    }
    let effective_ttl = SWARM_AUTH_TTL.saturating_sub(OUTBOUND_AUTH_CACHE_MARGIN);
    std::time::Instant::now().saturating_duration_since(auth_ts) < effective_ttl
}

/// Remove a cached authentication entry for `(peer_id, swarm_id)` so the next outbound
/// download attempt performs a fresh `SwarmAuthChallenge` handshake (e.g. after remote restart).
pub fn invalidate_authenticated_swarm_peer(peer_id: iroh::EndpointId, swarm_id: SwarmId) {
    if let Ok(mut lock) = authenticated_swarm_peers().write() {
        lock.remove(&(peer_id, swarm_id));
    }
}

/// Typed outcome of a private-swarm authentication pre-check / handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateAuthOutcome {
    /// Active workspace is the open public swarm (no private-swarm auth required).
    OpenSwarm,
    /// Skipped the network handshake because a fresh cached auth entry existed for `(peer, swarm, gen)`.
    Cached,
    /// Completed a fresh mutual `SwarmAuthChallenge` handshake with the peer just now.
    Authenticated,
    /// Private-swarm authentication failed (key derivation error, network switch, connect/handshake failure, or timeout).
    Failed,
}

/// On private swarms (`network_secret` set), perform a mutual `SwarmAuthChallenge` handshake
/// over the active private `sync_alpn` before dialing `iroh_blobs::ALPN`, so both peers verify
/// knowledge of `network_secret` even for transitive seeders or after a peer restart.
///
/// Consults the `authenticated_swarm_peers` TTL cache first to avoid redundant handshakes on
/// repeated downloads from the same peer within the active swarm generation.
pub async fn ensure_private_swarm_auth(
    endpoint: &Endpoint,
    db: &Database,
    peer_id: iroh::EndpointId,
) -> PrivateAuthOutcome {
    ensure_private_swarm_auth_with_mode(endpoint, db, peer_id, false).await
}

/// Perform `ensure_private_swarm_auth`, optionally bypassing the local TTL cache (`force_refresh`)
/// when a remote peer may have restarted and forgotten our previous session.
async fn ensure_private_swarm_auth_with_mode(
    endpoint: &Endpoint,
    db: &Database,
    peer_id: iroh::EndpointId,
    force_refresh: bool,
) -> PrivateAuthOutcome {
    let start_gen = db.network_generation();
    let swarm_id = db.swarm_id();
    let secret = db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    if secret.trim().is_empty() {
        return PrivateAuthOutcome::OpenSwarm;
    }
    if !force_refresh && is_peer_authenticated_for_swarm(peer_id, swarm_id, start_gen) {
        return PrivateAuthOutcome::Cached;
    }
    let alpn = derive_sync_alpn(&secret);
    let Ok(auth_key) = derive_swarm_auth_key_async(secret).await else {
        tracing::warn!("Failed to derive private swarm auth key; aborting auth handshake");
        return PrivateAuthOutcome::Failed;
    };
    if db.network_generation() != start_gen {
        return PrivateAuthOutcome::Failed;
    }
    let ssid = crate::p2p::network_profile::get_cached_or_detect_ssid_async().await;
    let peer_addr = crate::p2p::network_profile::sanitize_endpoint_addr_with_ssid(
        db,
        ssid.as_deref(),
        EndpointAddr::from(peer_id),
        endpoint.addr().relay_urls().cloned(),
    );
    let handshake_timeout = std::time::Duration::from_secs(5);
    let our_id = endpoint.id();
    let authenticated = matches!(
        tokio::time::timeout(handshake_timeout, async move {
            let Ok(conn) = endpoint.connect(peer_addr, &alpn).await else {
                return false;
            };
            if db.network_generation() != start_gen {
                conn.close(4u32.into(), b"network_switched");
                return false;
            }
            if perform_private_swarm_auth_with_key(
                &conn,
                &auth_key,
                our_id,
                peer_id,
                handshake_timeout,
            )
            .await
            .is_ok()
            {
                record_authenticated_swarm_peer_for_gen(peer_id, start_gen, db);
                true
            } else {
                conn.close(2u32.into(), b"unauthorized_swarm_peer");
                false
            }
        })
        .await,
        Ok(true)
    );
    if authenticated {
        PrivateAuthOutcome::Authenticated
    } else {
        PrivateAuthOutcome::Failed
    }
}

/// Default batch size when querying candidate seeders concurrently for a blob download.
pub const DEFAULT_BLOB_DOWNLOAD_PEER_BATCH: usize = 3;

/// Authenticate (using the TTL cache with automatic re-auth on cached failure) and race bounded
/// batches of candidate peers to download `parsed_hash` into `store`.
/// Returns the first winning `EndpointId` whose download completed, or `None`.
pub async fn download_blob_from_peers_batched(
    endpoint: &Endpoint,
    store: &iroh_blobs::store::fs::FsStore,
    db: &Arc<Database>,
    parsed_hash: iroh_blobs::Hash,
    candidates: &[iroh::EndpointId],
    expected_gen: Option<u64>,
    per_attempt_timeout: std::time::Duration,
) -> Option<iroh::EndpointId> {
    if candidates.is_empty() {
        return None;
    }

    let swarm_id = db.swarm_id();
    let is_private = !db.is_open_swarm();

    for batch in candidates.chunks(DEFAULT_BLOB_DOWNLOAD_PEER_BATCH) {
        if let Some(gen) = expected_gen {
            if db.network_generation() != gen {
                return None;
            }
        }

        let mut join_set: tokio::task::JoinSet<Option<iroh::EndpointId>> =
            tokio::task::JoinSet::new();

        for &peer_id in batch {
            let ep = endpoint.clone();
            let st = store.clone();
            let db_clone = db.clone();
            join_set.spawn(async move {
                if let Some(gen) = expected_gen {
                    if db_clone.network_generation() != gen {
                        return None;
                    }
                }
                let auth_outcome =
                    ensure_private_swarm_auth_with_mode(&ep, &db_clone, peer_id, false).await;
                if auth_outcome == PrivateAuthOutcome::Failed {
                    return None;
                }
                if let Some(gen) = expected_gen {
                    if db_clone.network_generation() != gen {
                        return None;
                    }
                }

                let downloader = st.downloader(&ep);
                if matches!(
                    tokio::time::timeout(
                        per_attempt_timeout,
                        downloader.download(parsed_hash, vec![peer_id]),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    return Some(peer_id);
                }

                // If we skipped the auth handshake via the local TTL cache and the remote peer
                // restarted (forgetting our auth), invalidate the cache entry and retry once
                // ONLY if the forced re-auth handshake succeeds.
                if is_private && auth_outcome == PrivateAuthOutcome::Cached {
                    if let Some(gen) = expected_gen {
                        if db_clone.network_generation() != gen {
                            return None;
                        }
                    }
                    invalidate_authenticated_swarm_peer(peer_id, swarm_id);
                    let reauth_outcome =
                        ensure_private_swarm_auth_with_mode(&ep, &db_clone, peer_id, true).await;
                    if reauth_outcome != PrivateAuthOutcome::Authenticated {
                        return None;
                    }
                    if let Some(gen) = expected_gen {
                        if db_clone.network_generation() != gen {
                            return None;
                        }
                    }
                    let retry_downloader = st.downloader(&ep);
                    if matches!(
                        tokio::time::timeout(
                            per_attempt_timeout,
                            retry_downloader.download(parsed_hash, vec![peer_id]),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        return Some(peer_id);
                    }
                }

                None
            });
        }

        while let Some(res) = join_set.join_next().await {
            if let Ok(Some(winner)) = res {
                join_set.abort_all();
                return Some(winner);
            }
        }
    }

    None
}

/// Rate limit incoming blob connections per peer (AUDIT-27).
pub fn check_peer_blob_rate_limit(peer_id: iroh::EndpointId) -> bool {
    check_peer_sync_rate_limit(peer_id)
}

/// Retrieve all currently registered active peer endpoint IDs for a specific workspace swarm and generation.
pub fn get_active_peer_ids_for_swarm(swarm_id: SwarmId, active_gen: u64) -> Vec<iroh::EndpointId> {
    if let Ok(lock) = active_swarm_peers().read() {
        lock.get(&swarm_id)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry.generation == active_gen)
                    .map(|entry| entry.peer_id)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// Retrieve all currently registered active peer endpoint IDs for a specific generation (F-03).
pub fn get_active_peer_ids_for_gen(active_gen: u64) -> Vec<iroh::EndpointId> {
    if let Ok(lock) = active_swarm_peers().read() {
        let mut seen = std::collections::HashSet::new();
        lock.values()
            .flat_map(|entries| entries.iter())
            .filter(|entry| entry.generation == active_gen)
            .filter_map(|entry| seen.insert(entry.peer_id).then_some(entry.peer_id))
            .collect()
    } else {
        Vec::new()
    }
}

/// Retrieve all currently registered active peer endpoint IDs (deduplicated across swarms).
pub fn get_active_peer_ids() -> Vec<iroh::EndpointId> {
    if let Ok(lock) = active_swarm_peers().read() {
        let mut seen = std::collections::HashSet::new();
        lock.values()
            .flat_map(|entries| entries.iter())
            .filter_map(|entry| seen.insert(entry.peer_id).then_some(entry.peer_id))
            .collect()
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

/// Precomputed local catalog & tombstone snapshot shared via `Arc` across all peer tasks
/// within a single `fan_out_peer_sync` round so SQLite and BLAKE3 digests are computed once.
struct SyncCatalogSnapshot {
    generation: u64,
    tombstones: Vec<DeletionTombstone>,
    entries: Vec<CompactCatalogEntry>,
    catalog_digest: String,
    tombstone_digest: String,
}

async fn build_sync_catalog_snapshot(
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    my_node_id: &str,
    start_gen: u64,
) -> Result<SyncCatalogSnapshot> {
    let db_tomb = db.clone();
    let tombstones = tokio::task::spawn_blocking(move || {
        db_tomb
            .run_for_generation(start_gen, || {
                list_tombstones_limited(&db_tomb, SYNC_BATCH_LIMIT).unwrap_or_default()
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    let entries = load_sync_catalog_entries(db, store, my_node_id).await?;
    let catalog_digest = compute_catalog_digest(&entries);
    let tombstone_digest = compute_tombstone_digest(&tombstones);
    Ok(SyncCatalogSnapshot {
        generation: start_gen,
        tombstones,
        entries,
        catalog_digest,
        tombstone_digest,
    })
}

async fn fan_out_peer_sync(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addrs: Vec<EndpointAddr>,
    max_concurrency: usize,
    per_peer_timeout: std::time::Duration,
    respect_cooldown: bool,
) {
    if peer_addrs.is_empty() {
        return;
    }

    let swarm_id = db.swarm_id();
    let has_eligible_peer = !respect_cooldown
        || peer_addrs.iter().any(|addr| {
            is_peer_sync_due_for_swarm(addr.id, swarm_id, DEFAULT_PEER_SYNC_COOLDOWN)
        });
    if !has_eligible_peer {
        return;
    }

    let start_gen = db.network_generation();
    let my_node_id = endpoint.id().to_string();
    let shared_snapshot = build_sync_catalog_snapshot(db, store, &my_node_id, start_gen)
        .await
        .ok()
        .map(Arc::new);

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
            let snapshot = shared_snapshot.clone();
            async move {
                if respect_cooldown {
                    let _ = sync_catalog_with_peer_if_due_with_snapshot(
                        &endpoint,
                        &db,
                        store.as_ref(),
                        addr,
                        DEFAULT_PEER_SYNC_COOLDOWN,
                        snapshot,
                    )
                    .await;
                } else {
                    let _ = sync_catalog_with_peer_with_snapshot(
                        &endpoint,
                        &db,
                        store.as_ref(),
                        addr,
                        snapshot,
                    )
                    .await;
                }
            }
        },
    )
    .await;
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
    fan_out_peer_sync(
        endpoint,
        db,
        store,
        peer_addrs,
        max_concurrency,
        per_peer_timeout,
        false,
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
    fan_out_peer_sync(
        endpoint,
        db,
        store,
        peer_addrs,
        max_concurrency,
        per_peer_timeout,
        true,
    )
    .await;
}

/// Populate `is_cached` on each catalog record using bounded-parallel `store.blobs().status()` calls.
#[cfg(test)]
async fn populate_records_is_cached(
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
    sync_catalog_with_peer_with_snapshot(endpoint, db, store, peer_addr, None).await
}

async fn sync_catalog_with_peer_with_snapshot(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addr: EndpointAddr,
    precomputed_snapshot: Option<Arc<SyncCatalogSnapshot>>,
) -> Result<()> {
    // SECURITY (F-03): Capture generation and secret BEFORE dialing so a network switch
    // mid-flight can never write open-swarm data or auth entries into the new private swarm.
    let start_gen = db.network_generation();
    let swarm_id = db.swarm_id();
    let secret = db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    let is_private = !secret.trim().is_empty();
    let alpn = derive_sync_alpn(&secret);
    let auth_key = if is_private {
        Some(derive_swarm_auth_key_async(secret).await?)
    } else {
        None
    };
    if db.network_generation() != start_gen {
        return Ok(());
    }

    let peer_addr = crate::p2p::network_profile::sanitize_endpoint_addr_async(
        db.clone(),
        peer_addr,
        endpoint.addr().relay_urls().cloned().collect(),
    )
    .await;
    let peer_id_str = peer_addr.id.to_string();
    let connect_timeout = std::time::Duration::from_secs(10);
    let io_timeout = std::time::Duration::from_secs(15);

    // SECURITY (AUDIT-32): Bound connect and all stream I/O with explicit timeouts so a
    // stalling peer cannot permanently freeze background discovery/anti-entropy loops.
    let connection = match tokio::time::timeout(connect_timeout, endpoint.connect(peer_addr.clone(), &alpn)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            unregister_active_peer_for_swarm(peer_addr.id, swarm_id);
            return Err(e.into());
        }
        Err(_) => {
            unregister_active_peer_for_swarm(peer_addr.id, swarm_id);
            anyhow::bail!("Timed out connecting to peer {peer_id_str}");
        }
    };

    if db.network_generation() != start_gen {
        connection.close(4u32.into(), b"network_switched");
        return Ok(());
    }

    // SECURITY: On private swarms, verify mutual knowledge of `network_secret` bound to both
    // endpoint IDs BEFORE marking the peer authenticated or transmitting TombstoneDump/CatalogDump.
    if let Some(ref key) = auth_key {
        if let Err(e) =
            perform_private_swarm_auth_with_key(&connection, key, endpoint.id(), peer_addr.id, io_timeout).await
        {
            tracing::warn!(peer = %peer_id_str, error = %e, "Rejected unauthenticated private-swarm peer during sync");
            unregister_active_peer_for_swarm(peer_addr.id, swarm_id);
            connection.close(2u32.into(), b"unauthorized_swarm_peer");
            return Err(e);
        }
        if db.network_generation() != start_gen {
            connection.close(4u32.into(), b"network_switched");
            return Ok(());
        }
        record_authenticated_swarm_peer_for_gen(peer_addr.id, start_gen, db);
    }

    register_active_peer_for_gen(peer_addr.id, start_gen, db);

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
                            db.run_for_generation(start_gen, || {
                                let _ = crate::storage::blob_tracker::record_peer_version(
                                    db,
                                    &peer_id_str,
                                    &app_version,
                                );
                            });
                        }
                    } else {
                        db.run_for_generation(start_gen, || {
                            let _ = crate::storage::blob_tracker::record_peer_version(
                                db,
                                &peer_id_str,
                                "0.1.0",
                            );
                        });
                    }
                } else {
                    db.run_for_generation(start_gen, || {
                        let _ =
                            crate::storage::blob_tracker::record_peer_version(db, &peer_id_str, "0.1.0");
                    });
                }
            }
        } else {
            db.run_for_generation(start_gen, || {
                let _ = crate::storage::blob_tracker::record_peer_version(db, &peer_id_str, "0.1.0");
            });
        }
    };

    let digest_fut = async {
        // Reuse shared round snapshot when available and generation-matched; otherwise compute once.
        let snapshot = match precomputed_snapshot {
            Some(snap) if snap.generation == start_gen => snap,
            _ => Arc::new(build_sync_catalog_snapshot(db, store, &my_node_id, start_gen).await?),
        };

        // 1. Attempt 1-RTT digest negotiation with updated peers.
        // Older peers fail JSON deserialization of CatalogDigestCheck and close the stream with 0 bytes,
        // which triggers automatic fallback to legacy TombstoneDump + CatalogDump streams.
        let mut digest_reply: Option<(bool, bool)> = None;
        if let Ok(Ok((mut d_send, mut d_recv))) =
            tokio::time::timeout(io_timeout, connection.open_bi()).await
        {
            let d_msg = SyncMessage::CatalogDigestCheck {
                catalog_digest: snapshot.catalog_digest.clone(),
                tombstone_digest: snapshot.tombstone_digest.clone(),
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

        Ok::<_, anyhow::Error>((snapshot, digest_reply))
    };

    let ((), digest_res) = tokio::join!(announce_fut, digest_fut);
    if db.network_generation() != start_gen {
        connection.close(4u32.into(), b"network_switched");
        return Ok(());
    }
    let (snapshot, digest_reply) = digest_res?;

    let (use_legacy_fallback, need_tombstones, need_catalog) = match digest_reply {
        Some((catalog_matches, tombstone_matches)) => (false, !tombstone_matches, !catalog_matches),
        None => (true, true, true),
    };

    if !need_tombstones && !need_catalog {
        record_peer_synced_for_gen(peer_addr.id, start_gen, db);
        return Ok(());
    }

    let mut refreshed_entries: Option<Vec<CompactCatalogEntry>> = None;

    // 2. Synchronize cryptographically signed deletion tombstones first when needed
    // so any files deleted by their legitimate owners are purged locally and remotely before catalog exchange
    if need_tombstones {
        if let Ok(Ok((mut t_send, mut t_recv))) = tokio::time::timeout(io_timeout, connection.open_bi()).await {
            let t_msg = SyncMessage::TombstoneDump(snapshot.tombstones.clone());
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
                        let applied = apply_remote_tombstones(db, start_gen, store, remote_tombstones).await;
                        if db.network_generation() != start_gen {
                            connection.close(4u32.into(), b"network_switched");
                            return Ok(());
                        }
                        if applied > 0 && need_catalog {
                            refreshed_entries =
                                Some(load_sync_catalog_entries(db, store, &my_node_id).await?);
                        }
                    }
                }
            }
        }
    }

    if db.network_generation() != start_gen {
        connection.close(4u32.into(), b"network_switched");
        return Ok(());
    }

    if !need_catalog {
        record_peer_synced_for_gen(peer_addr.id, start_gen, db);
        return Ok(());
    }

    let my_entries = refreshed_entries.unwrap_or_else(|| snapshot.entries.clone());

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
                    db_clone.run_for_generation(start_gen, || {
                        let _ = ingest_remote_catalog_batch(&db_clone, normalized, Some(&peer_id_clone));
                    });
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
                apply_compact_catalog_entries(db, start_gen, remote_entries, Some(&peer_id_str)).await;
            }
        }
    }

    record_peer_synced_for_gen(peer_addr.id, start_gen, db);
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
    sync_catalog_with_peer_if_due_with_snapshot(endpoint, db, store, peer_addr, cooldown, None)
        .await
}

async fn sync_catalog_with_peer_if_due_with_snapshot(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: Option<&iroh_blobs::store::fs::FsStore>,
    peer_addr: EndpointAddr,
    cooldown: std::time::Duration,
    precomputed_snapshot: Option<Arc<SyncCatalogSnapshot>>,
) -> Result<PeerSyncOutcome> {
    let swarm_id = db.swarm_id();
    let _guard = match try_acquire_peer_sync_guard_for_swarm(peer_addr.id, swarm_id, cooldown) {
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
    sync_catalog_with_peer_with_snapshot(endpoint, db, store, peer_addr, precomputed_snapshot)
        .await?;
    Ok(PeerSyncOutcome::Synced)
}

/// Build the `EndpointAddr` used when broadcasting to an active peer.
/// Under Campus Stealth (`relay_only`), always attach relay URLs (preferring local relays,
/// falling back to `EU_RELAY_URL`) so direct IP dialing is suppressed.
fn build_broadcast_peer_addr(
    peer_id: iroh::EndpointId,
    relay_only: bool,
    local_relays: &[iroh::RelayUrl],
) -> EndpointAddr {
    let mut peer_addr = EndpointAddr::new(peer_id);
    if relay_only {
        if local_relays.is_empty() {
            if let Ok(eu) = crate::p2p::relay::EU_RELAY_URL.parse::<iroh::RelayUrl>() {
                peer_addr = peer_addr.with_relay_url(eu);
            }
        } else {
            for r in local_relays {
                peer_addr = peer_addr.with_relay_url(r.clone());
            }
        }
    }
    peer_addr
}

/// Broadcast a catalog mutation event to peers of the workspace represented by `db`, deriving
/// the authoritative sync ALPN directly from `db` and performing mutual private-swarm
/// authentication whenever `network_secret` is configured (CRITICAL-1).
pub async fn broadcast_catalog_event_with_db(
    endpoint: &Endpoint,
    db: &Database,
    alpn_hint: &[u8],
    msg: SyncMessage,
) {
    let _ = broadcast_catalog_event_with_db_handles(endpoint, db, alpn_hint, msg).await;
}

async fn broadcast_catalog_event_with_db_handles(
    endpoint: &Endpoint,
    db: &Database,
    _alpn_hint: &[u8],
    msg: SyncMessage,
) -> Vec<tokio::task::JoinHandle<bool>> {
    let start_gen = db.network_generation();
    let swarm_id = db.swarm_id();
    let secret = db.active_network_secret();
    let alpn = derive_sync_alpn(&secret);
    let auth_key = if secret.trim().is_empty() {
        None
    } else {
        match derive_swarm_auth_key_async(secret).await {
            Ok(key) => Some(Arc::new(key)),
            Err(e) => {
                tracing::warn!(error = %e, "Failed to derive private swarm auth key; skipping broadcast");
                return Vec::new();
            }
        }
    };
    if db.network_generation() != start_gen {
        return Vec::new();
    }
    broadcast_catalog_event_inner(endpoint, auth_key, Some(start_gen), Some(swarm_id), &alpn, msg)
        .await
}

#[cfg(test)]
async fn broadcast_catalog_event_and_wait(
    endpoint: &Endpoint,
    alpn: &[u8],
    msg: SyncMessage,
) -> usize {
    let handles = broadcast_catalog_event_inner(endpoint, None, None, None, alpn, msg).await;
    let mut delivered = 0usize;
    for handle in handles {
        if matches!(handle.await, Ok(true)) {
            delivered += 1;
        }
    }
    delivered
}

#[cfg(test)]
async fn broadcast_catalog_event_with_db_and_wait(
    endpoint: &Endpoint,
    db: &Database,
    alpn_hint: &[u8],
    msg: SyncMessage,
) -> usize {
    let handles = broadcast_catalog_event_with_db_handles(endpoint, db, alpn_hint, msg).await;
    let mut delivered = 0usize;
    for handle in handles {
        if matches!(handle.await, Ok(true)) {
            delivered += 1;
        }
    }
    delivered
}

async fn broadcast_catalog_event_inner(
    endpoint: &Endpoint,
    auth_key: Option<Arc<zeroize::Zeroizing<[u8; 32]>>>,
    expected_gen: Option<u64>,
    swarm_id: Option<SwarmId>,
    alpn: &[u8],
    msg: SyncMessage,
) -> Vec<tokio::task::JoinHandle<bool>> {
    let bytes = match serde_json::to_vec(&msg) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };

    let alpn_vec = alpn.to_vec();
    let peers: Vec<iroh::EndpointId> = match (swarm_id, expected_gen) {
        (Some(sid), Some(gen)) => get_active_peer_ids_for_swarm(sid, gen),
        (None, Some(gen)) => get_active_peer_ids_for_gen(gen),
        _ => get_active_peer_ids(),
    };

    // SECURITY (AUDIT-11, AUDIT-30): Use the atomic Campus Stealth flag rather than checking
    // local_addr.ip_addrs(), which still contains local bound socket IPs under AddrFilter::relay_only().
    let local_addr = endpoint.addr();
    let relay_only = crate::p2p::network_profile::is_campus_stealth_active();
    let local_relays: Vec<iroh::RelayUrl> = local_addr.relay_urls().cloned().collect();
    let our_id = endpoint.id();

    // Bound concurrent outbound QUIC broadcast dials so large swarms cannot spawn
    // unbounded simultaneous QUIC handshakes.
    const MAX_CONCURRENT_CATALOG_BROADCASTS: usize = 16;
    let broadcast_sem = Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_CATALOG_BROADCASTS,
    ));

    let mut handles = Vec::with_capacity(peers.len());
    for peer_id in peers {
        let peer_addr = build_broadcast_peer_addr(peer_id, relay_only, &local_relays);
        let ep = endpoint.clone();
        let payload = bytes.clone();
        let proto = alpn_vec.clone();
        let key_opt = auth_key.clone();
        let sem = broadcast_sem.clone();
        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return false;
            };
            let task_timeout = std::time::Duration::from_secs(10);
            let res = tokio::time::timeout(task_timeout, async move {
                if let Ok(conn) = ep.connect(peer_addr, &proto).await {
                    if let Some(ref key) = key_opt {
                        let my_id_str = our_id.to_string();
                        let peer_id_str = peer_id.to_string();
                        let nonce: [u8; 32] = rand::RngExt::random(&mut rand::rng());
                        let client_mac = compute_swarm_auth_mac_with_key(
                            key,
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
                            if verify_swarm_auth_mac_with_key(
                                key,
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
                        if let Some(gen) = expected_gen {
                            insert_authenticated_swarm_peer_for_swarm_at(
                                peer_id,
                                swarm_id.unwrap_or(DEFAULT_SWARM_ID),
                                gen,
                                std::time::Instant::now(),
                            );
                        }
                    }
                    if let Ok((mut send, _)) = conn.open_bi().await {
                        let len = payload.len() as u64;
                        let _ = send.write_all(&payload).await;
                        crate::p2p::bandwidth::record_global_upload(len);
                        let _ = send.finish();
                        let _ = send.stopped().await;
                    }
                    true
                } else {
                    false
                }
            })
            .await;
            let delivered = matches!(res, Ok(true));
            if !delivered {
                if let Some(sid) = swarm_id {
                    unregister_active_peer_for_swarm(peer_id, sid);
                } else {
                    unregister_active_peer(peer_id);
                }
            }
            delivered
        }));
    }
    handles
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

        // F-01: Private swarms use constant PRIVATE_SYNC_ALPN (/p2pstud/sync/2) so cleartext
        // TLS ClientHello leaks zero passphrase-derived bits, while network domains and Argon2id
        // auth keys remain distinct per secret.
        db.set_setting("network_secret", "course-math-2026").unwrap();
        let math_alpn = get_sync_alpn(&db);
        let math_domain = get_network_domain(&db);
        assert_eq!(math_alpn, PRIVATE_SYNC_ALPN);
        assert_ne!(math_alpn, default_alpn);

        // Different secret shares constant PRIVATE_SYNC_ALPN but produces distinct domain & auth key
        db.set_setting("network_secret", "course-cs-2026").unwrap();
        let cs_alpn = get_sync_alpn(&db);
        let cs_domain = get_network_domain(&db);
        assert_eq!(cs_alpn, PRIVATE_SYNC_ALPN);
        assert_ne!(math_domain, cs_domain);
        assert_ne!(
            derive_swarm_auth_key("course-math-2026"),
            derive_swarm_auth_key("course-cs-2026")
        );

        // Whitespace is trimmed
        db.set_setting("network_secret", "  course-math-2026  ").unwrap();
        assert_eq!(get_sync_alpn(&db), math_alpn);
        assert_eq!(get_network_domain(&db), math_domain);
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

    #[test]
    fn test_peer_sync_rate_limiter_prunes_expired_entries_before_eviction_at_cap() {
        let limiter = PeerRateLimiter::new(40, std::time::Duration::from_secs(10));
        let base = std::time::Instant::now();
        // `now` is 15s after `base`: older than window (10s) so the at-cap prune drops `expired`,
        // yet newer than 2 * window (20s) so the periodic >= 1024 sweep does not remove it first.
        let now = base + std::time::Duration::from_secs(15);

        let expired = SecretKey::generate().public();
        let active_under_limit = SecretKey::generate().public();
        let active_throttled = SecretKey::generate().public();

        limiter.with_entries_mut(|map| {
            map.insert(expired, (1, base));
            map.insert(active_under_limit, (1, now));
            map.insert(active_throttled, (40, now));
            for _ in 3..PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS {
                map.insert(SecretKey::generate().public(), (1, now));
            }
            assert_eq!(map.len(), PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS);
        });

        let overflow = SecretKey::generate().public();
        assert!(limiter.check_at(overflow, now));

        limiter.with_entries_mut(|map| {
            assert_eq!(map.len(), PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS);
            assert!(
                !map.contains_key(&expired),
                "expired entry should be pruned at capacity before evicting active peers"
            );
            assert!(
                map.contains_key(&active_under_limit),
                "active under-limit peer should be preserved when expired entries can be pruned"
            );
            assert!(
                map.contains_key(&active_throttled),
                "active throttled peer should be preserved when expired entries can be pruned"
            );
        });
    }

    #[test]
    fn test_peer_sync_rate_limiter_retains_throttled_peers_under_ephemeral_flood() {
        let limiter = PeerRateLimiter::new(40, std::time::Duration::from_secs(10));
        let t0 = std::time::Instant::now();
        let throttled = SecretKey::generate().public();

        for i in 0..40 {
            assert!(
                limiter.check_at(throttled, t0),
                "Stream {i} should be allowed within burst limit"
            );
        }
        assert!(
            !limiter.check_at(throttled, t0),
            "peer exceeding max streams per window must be throttled"
        );

        let flood_time = t0 + std::time::Duration::from_millis(1);
        for i in 0..(PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS + 128) {
            let ephemeral = SecretKey::generate().public();
            assert!(
                limiter.check_at(ephemeral, flood_time),
                "unseen peer {i} must be admitted without global lockout"
            );
        }

        assert_eq!(
            limiter.tracked_len(),
            PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS
        );
        assert!(
            !limiter.check_at(throttled, flood_time),
            "throttled peer must remain rate-limited when under-limit ephemeral entries can be evicted"
        );
    }

    #[test]
    fn test_peer_sync_rate_limiter_evicts_oldest_when_all_entries_throttled() {
        let limiter = PeerRateLimiter::new(40, std::time::Duration::from_secs(10));
        let t0 = std::time::Instant::now();
        let first = SecretKey::generate().public();
        limiter.with_entries_mut(|map| {
            map.insert(first, (40, t0));
        });
        assert!(!limiter.check_at(first, t0));

        let t1 = t0 + std::time::Duration::from_millis(1);
        limiter.with_entries_mut(|map| {
            for _ in 1..PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS {
                map.insert(SecretKey::generate().public(), (40, t1));
            }
        });

        let t2 = t0 + std::time::Duration::from_millis(2);
        let overflow = SecretKey::generate().public();
        assert!(limiter.check_at(overflow, t2));
        limiter.with_entries_mut(|map| {
            assert_eq!(map.len(), PeerRateLimiter::DEFAULT_MAX_TRACKED_PEERS);
            assert!(
                !map.contains_key(&first),
                "oldest throttled entry should be evicted when all tracked entries are throttled"
            );
        });
        assert!(limiter.check_at(first, t2));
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

        let _sync_guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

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

        let _sync_guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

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

        let _sync_guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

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
        assert!(!reg.entries.contains_key(&(oldest_peer, DEFAULT_SWARM_ID)));
        assert!(reg.entries.contains_key(&(in_flight_peer, DEFAULT_SWARM_ID)));
        assert!(reg.entries.contains_key(&(extra_peer, DEFAULT_SWARM_ID)));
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

        let _sync_guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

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
        assert!(crate::storage::blob_tracker::record_deletion_tombstone_local(&db_b, &tombstone).unwrap());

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

        let nonce: [u8; 32] = rand::RngExt::random(&mut rand::rng());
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

        // F-03: Registering in ACTIVE_SWARM_PEERS must NOT authorize peer_active for private swarms
        register_active_peer(peer_active);
        assert!(!is_authenticated_swarm_peer(peer_active));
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
            if let Some((_, ts)) = lock.get_mut(&(oldest_peer, DEFAULT_SWARM_ID)) {
                *ts = now - std::time::Duration::from_secs(120);
            }
            if let Some((_, ts)) = lock.get_mut(&(refreshed_peer, DEFAULT_SWARM_ID)) {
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

    #[tokio::test]
    async fn file_moved_collision_preserves_victim_and_resolves_attacker_path() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let peer_a = SecretKey::generate().public().to_string();
        let peer_b = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let h_victim = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h_attacker = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_victim,
            Some("CS101/Lecture1.pdf"),
            1024,
            false,
            Some(&peer_a),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_attacker,
            Some("temp.pdf"),
            512,
            false,
            Some(&peer_b),
        )
        .unwrap();

        // Peer B tries to move H_attacker onto Peer A's occupied path CS101/Lecture1.pdf
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: h_attacker.to_string(),
                    new_name: "CS101/Lecture1.pdf".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();

        let victim_name = get_blob(&db, h_victim).unwrap().unwrap().name;
        let attacker_name = get_blob(&db, h_attacker).unwrap().unwrap().name;

        assert_eq!(victim_name.as_deref(), Some("CS101/Lecture1.pdf"));
        assert_ne!(attacker_name.as_deref(), Some("CS101/Lecture1.pdf"));
        let peer_b_short: String = peer_b.chars().take(8).collect();
        assert_eq!(
            attacker_name.as_deref(),
            Some(resolve_path_conflict("CS101/Lecture1.pdf", &peer_b_short).as_str())
        );

        // Self-rename of H_victim to its own current path must succeed without adding a suffix
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: h_victim.to_string(),
                    new_name: "CS101/Lecture1.pdf".to_string(),
                },
                Some(&peer_a),
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, h_victim).unwrap().unwrap().name.as_deref(),
            Some("CS101/Lecture1.pdf")
        );
    }

    #[tokio::test]
    async fn file_moved_secondary_collision_disambiguates_and_never_duplicates() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let peer_a = SecretKey::generate().public().to_string();
        let peer_b = SecretKey::generate().public().to_string();
        let peer_c = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let h_victim = "1111111111111111111111111111111111111111111111111111111111111111";
        let h_third = "2222222222222222222222222222222222222222222222222222222222222222";
        let h_attacker = "3333333333333333333333333333333333333333333333333333333333333333";

        let peer_b_short: String = peer_b.chars().take(8).collect();
        let first_conflict = resolve_path_conflict("CS101/Lecture1.pdf", &peer_b_short);

        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_victim,
            Some("CS101/Lecture1.pdf"),
            1024,
            false,
            Some(&peer_a),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_third,
            Some(&first_conflict),
            768,
            false,
            Some(&peer_c),
        )
        .unwrap();
        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_attacker,
            Some("temp.pdf"),
            512,
            false,
            Some(&peer_b),
        )
        .unwrap();

        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: h_attacker.to_string(),
                    new_name: "CS101/Lecture1.pdf".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();

        assert_eq!(
            get_blob(&db, h_victim).unwrap().unwrap().name.as_deref(),
            Some("CS101/Lecture1.pdf")
        );
        assert_eq!(
            get_blob(&db, h_third).unwrap().unwrap().name.as_deref(),
            Some(first_conflict.as_str())
        );
        let expected_second = resolve_path_conflict("CS101/Lecture1.pdf", &format!("{peer_b_short}-2"));
        assert_eq!(
            get_blob(&db, h_attacker).unwrap().unwrap().name.as_deref(),
            Some(expected_second.as_str())
        );

        // Occupy all remaining disambiguated slots (3..=16) and verify another attacker move is rejected
        for attempt in 3u32..=16 {
            let blocker_hash = format!("{attempt:064x}");
            let blocker_path = resolve_path_conflict("CS101/Lecture1.pdf", &format!("{peer_b_short}-{attempt}"));
            crate::storage::blob_tracker::upsert_blob(
                &db,
                &blocker_hash,
                Some(&blocker_path),
                128,
                false,
                Some(&peer_c),
            )
            .unwrap();
        }
        let h_exhausted = "4444444444444444444444444444444444444444444444444444444444444444";
        crate::storage::blob_tracker::upsert_blob(
            &db,
            h_exhausted,
            Some("original.pdf"),
            128,
            false,
            Some(&peer_b),
        )
        .unwrap();
        handler
            .handle_message(
                SyncMessage::FileMoved {
                    hash: h_exhausted.to_string(),
                    new_name: "CS101/Lecture1.pdf".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();
        assert_eq!(
            get_blob(&db, h_exhausted).unwrap().unwrap().name.as_deref(),
            Some("original.pdf"),
            "Move must be rejected without creating duplicates when all conflict-resolved candidates are occupied"
        );
    }

    #[tokio::test]
    async fn remote_folder_sync_enforces_ownership_quotas_and_depth_limits() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let peer_a = SecretKey::generate().public().to_string();
        let peer_b = SecretKey::generate().public().to_string();

        // 1. FolderCreated without authenticated sender_peer_id is rejected
        handler
            .handle_message(
                SyncMessage::FolderCreated {
                    path: "Unauthenticated".to_string(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(!crate::storage::blob_tracker::list_virtual_folders(&db)
            .unwrap()
            .contains(&"Unauthenticated".to_string()));

        // 2. Peer A creates a folder -> Peer B cannot delete it, unauthenticated cannot delete it,
        //    but Peer A (owner) can delete it.
        handler
            .handle_message(
                SyncMessage::FolderCreated {
                    path: "Math/Notes".to_string(),
                },
                Some(&peer_a),
            )
            .await
            .unwrap();
        assert!(crate::storage::blob_tracker::list_virtual_folders(&db)
            .unwrap()
            .contains(&"Math/Notes".to_string()));

        handler
            .handle_message(
                SyncMessage::FolderDeleted {
                    path: "Math/Notes".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();
        assert!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .contains(&"Math/Notes".to_string()),
            "non-owner FolderDeleted must be rejected"
        );

        handler
            .handle_message(
                SyncMessage::FolderDeleted {
                    path: "Math/Notes".to_string(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .contains(&"Math/Notes".to_string()),
            "unauthenticated FolderDeleted must be rejected"
        );

        // Legacy folder with owner_node_id IS NULL cannot be deleted remotely
        crate::storage::blob_tracker::create_virtual_folder(&db, "LegacyDir").unwrap();
        handler
            .handle_message(
                SyncMessage::FolderDeleted {
                    path: "LegacyDir".to_string(),
                },
                Some(&peer_a),
            )
            .await
            .unwrap();
        assert!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .contains(&"LegacyDir".to_string()),
            "remote FolderDeleted must reject legacy NULL-owner folder"
        );

        // Owner FolderDeleted succeeds
        handler
            .handle_message(
                SyncMessage::FolderDeleted {
                    path: "Math".to_string(),
                },
                Some(&peer_a),
            )
            .await
            .unwrap();
        let after_owner_del = crate::storage::blob_tracker::list_virtual_folders(&db).unwrap();
        assert!(!after_owner_del.contains(&"Math".to_string()));
        assert!(!after_owner_del.contains(&"Math/Notes".to_string()));

        // Clean up LegacyDir locally so we have a clean slate for quota tests
        crate::storage::blob_tracker::delete_virtual_folder(&db, "LegacyDir").unwrap();

        // 3. Deeply nested FolderCreated (>16 segments) is rejected
        let too_deep = (0..17).map(|i| format!("lvl{i}")).collect::<Vec<_>>().join("/");
        handler
            .handle_message(SyncMessage::FolderCreated { path: too_deep }, Some(&peer_a))
            .await
            .unwrap();
        assert!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .is_empty(),
            "deeply nested FolderCreated must be rejected"
        );

        // 4. Per-peer quota (50 folders per peer): Peer A fills 50 folders and 51st is rejected
        for i in 0..50 {
            handler
                .handle_message(
                    SyncMessage::FolderCreated {
                        path: format!("PeerA_{i:02}"),
                    },
                    Some(&peer_a),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .len(),
            50
        );
        handler
            .handle_message(
                SyncMessage::FolderCreated {
                    path: "PeerA_50".to_string(),
                },
                Some(&peer_a),
            )
            .await
            .unwrap();
        assert_eq!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .len(),
            50,
            "single peer must not exceed 50-folder per-peer quota"
        );

        // 5. Global 500-folder cap is enforced atomically even for multi-segment FolderCreated:
        //    Fill to 498 rows using distinct peers (9 more peers * 50 = 450 -> wait, 8 peers * 50 + 48 = 448 -> total 498)
        for p in 0..8 {
            let peer = SecretKey::generate().public().to_string();
            for i in 0..50 {
                handler
                    .handle_message(
                        SyncMessage::FolderCreated {
                            path: format!("P{p}_F{i:02}"),
                        },
                        Some(&peer),
                    )
                    .await
                    .unwrap();
            }
        }
        let filler_peer = SecretKey::generate().public().to_string();
        for i in 0..48 {
            handler
                .handle_message(
                    SyncMessage::FolderCreated {
                        path: format!("Filler_{i:02}"),
                    },
                    Some(&filler_peer),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            crate::storage::blob_tracker::list_virtual_folders(&db)
                .unwrap()
                .len(),
            498
        );

        // 5a. Fair-share Sybil eviction: 498 empty remote folders from Sybil peers must NOT
        //     block a fresh legitimate peer from creating a 5-segment path — 3 empty Sybil
        //     folders are evicted atomically while total stays capped at 500.
        handler
            .handle_message(
                SyncMessage::FolderCreated {
                    path: "LegitCourse/L2/L3/L4/L5".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();
        let after_evict = crate::storage::blob_tracker::list_virtual_folders(&db).unwrap();
        assert_eq!(
            after_evict.len(),
            500,
            "global 500-folder cap must be preserved via fair-share empty remote eviction"
        );
        assert!(
            after_evict.contains(&"LegitCourse/L2/L3/L4/L5".to_string()),
            "legitimate peer folder sync must succeed despite Sybil empty-folder flooding"
        );

        // 5b. Atomic rejection when slots are occupied by non-evictable local folders:
        let dir2 = TempDir::new().unwrap();
        let db2 = Arc::new(Database::open(&dir2.path().join("test2.db")).unwrap());
        let handler2 = CatalogSyncHandler::new(db2.clone(), None, "local_node".to_string());
        for i in 0..498 {
            crate::storage::blob_tracker::create_virtual_folder(&db2, &format!("Local_{i:03}"))
                .unwrap();
        }
        handler2
            .handle_message(
                SyncMessage::FolderCreated {
                    path: "Overflow/L2/L3/L4/L5".to_string(),
                },
                Some(&peer_b),
            )
            .await
            .unwrap();
        let final_folders = crate::storage::blob_tracker::list_virtual_folders(&db2).unwrap();
        assert_eq!(
            final_folders.len(),
            498,
            "multi-segment FolderCreated exceeding 500 non-evictable local folders must fail atomically"
        );
        assert!(!final_folders.contains(&"Overflow".to_string()));
    }

    #[tokio::test]
    async fn sync_rejects_uppercase_blob_hashes_across_all_ingestion_messages() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let peer_sk = SecretKey::generate();
        let peer_id = peer_sk.public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let lower = iroh_blobs::Hash::new(b"uppercase sync bypass test").to_hex().to_string();
        let upper = lower.to_ascii_uppercase();
        let mixed = format!("{}{}", &lower[..63], lower[63..].to_ascii_uppercase());

        assert!(is_valid_blob_hash(&lower));
        assert!(!is_valid_blob_hash(&upper));
        if mixed != lower {
            assert!(!is_valid_blob_hash(&mixed));
        }

        // Pre-block the canonical lowercase hash; uppercase announcements must still be rejected.
        crate::storage::blob_tracker::block_blob(&db, &lower, Some("harmful")).unwrap();

        // 1. FileAdded with uppercase hash
        let upper_record = BlobRecord {
            hash: upper.clone(),
            name: Some("Course/bypass.pdf".to_string()),
            size_bytes: 512,
            owner_node_id: Some(peer_id.clone()),
            ..Default::default()
        };
        handler
            .handle_message(SyncMessage::FileAdded(upper_record.clone()), Some(&peer_id))
            .await
            .unwrap();
        assert!(get_blob(&db, &lower).unwrap().is_none());

        // 2. CatalogDump with uppercase hash
        let dump_lower = iroh_blobs::Hash::new(b"dump uppercase test").to_hex().to_string();
        let dump_upper = dump_lower.to_ascii_uppercase();
        handler
            .handle_message(
                SyncMessage::CatalogDump(vec![BlobRecord {
                    hash: dump_upper.clone(),
                    name: Some("Course/dump.pdf".to_string()),
                    size_bytes: 256,
                    owner_node_id: Some(peer_id.clone()),
                    ..Default::default()
                }]),
                Some(&peer_id),
            )
            .await
            .unwrap();
        assert!(get_blob(&db, &dump_lower).unwrap().is_none());

        // 3. CompactCatalogDump with uppercase hash
        let compact_lower = iroh_blobs::Hash::new(b"compact uppercase test").to_hex().to_string();
        let compact_upper = compact_lower.to_ascii_uppercase();
        handler
            .handle_message(
                SyncMessage::CompactCatalogDump(vec![CompactCatalogEntry {
                    hash: compact_upper.clone(),
                    name: Some("Course/compact.pdf".to_string()),
                    size_bytes: 256,
                    owner_node_id: Some(peer_id.clone()),
                    is_cached: true,
                    voted_delete: false,
                    voted_keep: false,
                }]),
                Some(&peer_id),
            )
            .await
            .unwrap();
        assert!(get_blob(&db, &compact_lower).unwrap().is_none());

        // 4. FileDeletedTombstone with uppercase hash
        let tomb_lower = iroh_blobs::Hash::new(b"tombstone uppercase test").to_hex().to_string();
        let tomb_upper = tomb_lower.to_ascii_uppercase();
        let now = crate::storage::blob_tracker::now_unix();
        let upper_tombstone =
            DeletionTombstone::create_signed(tomb_upper.clone(), peer_id.clone(), now, &peer_sk);
        handler
            .handle_message(SyncMessage::FileDeletedTombstone(upper_tombstone), Some(&peer_id))
            .await
            .unwrap();
        assert!(!crate::storage::blob_tracker::is_blob_tombstoned(&db, &tomb_lower).unwrap());
    }

    #[test]
    fn f01_private_alpn_constant_argon2id_auth_key_and_backoff() {
        let secret = "campus-group-2026";
        assert_eq!(derive_sync_alpn(secret), PRIVATE_SYNC_ALPN);
        assert_eq!(derive_sync_alpn("other-secret-999"), PRIVATE_SYNC_ALPN);
        assert_eq!(derive_sync_alpn("   "), DEFAULT_SYNC_ALPN);

        let legacy_fast_key = blake3::derive_key("p2pstud-swarm-auth-v1", secret.as_bytes());
        assert_ne!(&*derive_swarm_auth_key(secret), &legacy_fast_key);
        assert_ne!(
            &*derive_swarm_auth_key(secret),
            &*derive_swarm_auth_key("other-secret-999")
        );

        let attacker = SecretKey::generate().public();
        for _ in 0..5 {
            assert!(check_swarm_auth_failure_backoff(attacker));
            record_swarm_auth_failure(attacker);
        }
        assert!(
            !check_swarm_auth_failure_backoff(attacker),
            "6th auth attempt after 5 failures must be rate-limited"
        );
    }

    #[tokio::test]
    async fn f03_stale_generation_cannot_auth_or_poison_private_db() {
        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let old_gen = db.network_generation();
        let local_id = SecretKey::generate().public().to_string();
        let attacker_sk = SecretKey::generate();
        let attacker_id = attacker_sk.public();
        let attacker_str = attacker_id.to_string();

        // Handler created on open swarm BEFORE network switch
        let stale_open_handler = CatalogSyncHandler::new(db.clone(), None, local_id);

        // User switches to a private swarm
        db.switch_network("top-secret-research-2026").unwrap();
        let new_gen = db.network_generation();
        assert_ne!(old_gen, new_gen);
        clear_active_peers();

        // 1. Stale generation peer auth/active registration must be rejected
        record_authenticated_swarm_peer_for_gen(attacker_id, old_gen, &db);
        register_active_peer_for_gen(attacker_id, old_gen, &db);
        assert!(!is_authenticated_swarm_peer_for_gen(attacker_id, new_gen));
        assert!(!get_active_peer_ids_for_gen(new_gen).contains(&attacker_id));

        // 2. Stale open-swarm handler must NOT poison the new private DB
        let poison_hash = iroh_blobs::Hash::new(b"poison-payload").to_hex().to_string();
        stale_open_handler
            .handle_message(
                SyncMessage::FileAdded(BlobRecord {
                    hash: poison_hash.clone(),
                    name: Some("attacker-open-swarm-poison.md".to_string()),
                    size_bytes: 128,
                    owner_node_id: Some(attacker_str.clone()),
                    ..Default::default()
                }),
                Some(&attacker_str),
            )
            .await
            .unwrap();
        assert!(
            get_blob(&db, &poison_hash).unwrap().is_none(),
            "stale open-swarm handler must never write into newly switched private DB"
        );
        clear_active_peers();
    }

    #[tokio::test]
    async fn f06_conflict_path_folder_dot_length_cap_and_no_orphan_votes() {
        // 1. Folder dots and leading dotfiles must not be corrupted
        assert_eq!(
            resolve_path_conflict("course.v1/README", "12345678"),
            "course.v1/README (12345678)"
        );
        assert_eq!(
            resolve_path_conflict("folder/.hidden", "12345678"),
            "folder/.hidden (12345678)"
        );
        assert_eq!(
            resolve_path_conflict("course.v1/notes.md", "12345678"),
            "course.v1/notes (12345678).md"
        );

        // 2. 255-char filename collision stays <= 256 chars and passes sanitize_virtual_path
        let long_name = format!("{}.pdf", "a".repeat(251));
        assert_eq!(long_name.chars().count(), 255);
        let resolved = resolve_path_conflict(&long_name, "12345678");
        assert!(resolved.chars().count() <= 256);
        assert!(crate::storage::path_utils::sanitize_virtual_path(&resolved).is_ok());

        // 3. Tombstoned/rejected FileAdded must not insert orphaned file_seeds or file_delete_votes
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
        let local_id = SecretKey::generate().public().to_string();
        let peer_sk = SecretKey::generate();
        let peer_id = peer_sk.public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, local_id);

        let rejected_hash = iroh_blobs::Hash::new(b"tombstoned-blob").to_hex().to_string();
        let now = crate::storage::blob_tracker::now_unix();
        let tomb = DeletionTombstone::create_signed(
            rejected_hash.clone(),
            peer_id.clone(),
            now,
            &peer_sk,
        );
        crate::storage::blob_tracker::record_deletion_tombstone_local(&db, &tomb).unwrap();

        handler
            .handle_message(
                SyncMessage::FileAdded(BlobRecord {
                    hash: rejected_hash.clone(),
                    name: Some("notes/ghost.pdf".to_string()),
                    size_bytes: 512,
                    owner_node_id: Some(peer_id.clone()),
                    delete_votes: vec![peer_id.clone()],
                    ..Default::default()
                }),
                Some(&peer_id),
            )
            .await
            .unwrap();

        assert!(get_blob(&db, &rejected_hash).unwrap().is_none());
        let conn = db.lock();
        let orphan_seeds: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_seeds WHERE hash = ?1",
                rusqlite::params![&rejected_hash],
                |r| r.get(0),
            )
            .unwrap();
        let orphan_votes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_delete_votes WHERE hash = ?1",
                rusqlite::params![&rejected_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_seeds, 0, "rejected FileAdded must not insert orphan seeds");
        assert_eq!(orphan_votes, 0, "rejected FileAdded must not insert orphan delete votes");
    }

    #[test]
    fn f08_expired_swarm_auth_peer_rejected_by_ttl() {
        let _guard = global_sync_state_test_lock().blocking_lock();
        clear_active_peers();

        let peer = SecretKey::generate().public();
        let expired_ts = std::time::Instant::now()
            .checked_sub(SWARM_AUTH_TTL + std::time::Duration::from_secs(5))
            .unwrap_or_else(std::time::Instant::now);
        record_authenticated_swarm_peer_at(peer, 7, expired_ts);

        if std::time::Instant::now().saturating_duration_since(expired_ts) >= SWARM_AUTH_TTL {
            assert!(authenticated_swarm_peer_remaining_ttl(peer, 7).is_none());
            assert!(!is_authenticated_swarm_peer_for_gen(peer, 7));
            assert!(!is_authenticated_swarm_peer(peer));
        }

        // Fresh entry matches only its exact generation
        record_authenticated_swarm_peer_at(peer, 7, std::time::Instant::now());
        assert!(is_authenticated_swarm_peer_for_gen(peer, 7));
        assert!(!is_authenticated_swarm_peer_for_gen(peer, 8));
        clear_active_peers();
    }

    #[tokio::test]
    async fn broadcast_catalog_event_delivers_open_swarm_file_added_over_loopback() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;

        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();
        crate::p2p::network_profile::set_campus_stealth_flag(false);

        let dir_sender = TempDir::new().unwrap();
        let db_sender = Arc::new(Database::open(&dir_sender.path().join("sender.db")).unwrap());
        db_sender
            .set_setting("network_profile_override", "trusted")
            .unwrap();

        let dir_recv = TempDir::new().unwrap();
        let db_recv = Arc::new(Database::open(&dir_recv.path().join("recv.db")).unwrap());
        db_recv
            .set_setting("network_profile_override", "trusted")
            .unwrap();

        let ep_sender = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let ep_recv = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let alpn = get_sync_alpn(&db_recv);
        let handler = CatalogSyncHandler::new(db_recv.clone(), None, ep_recv.id().to_string());
        let router_recv = Router::builder(ep_recv.clone())
            .accept(alpn.clone(), handler)
            .spawn();

        // Initial sync populates ep_sender's address knowledge and registers ep_recv as an active peer.
        sync_catalog_with_peer(&ep_sender, &db_sender, None, ep_recv.addr())
            .await
            .unwrap();
        assert!(get_active_peer_ids().contains(&ep_recv.id()));

        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let record = BlobRecord {
            hash: hash.to_string(),
            name: Some("Lectures/Week1.pdf".to_string()),
            size_bytes: 2048,
            owner_node_id: Some(ep_sender.id().to_string()),
            ..Default::default()
        };

        let delivered = broadcast_catalog_event_and_wait(
            &ep_sender,
            &alpn,
            SyncMessage::FileAdded(record),
        )
        .await;
        assert_eq!(delivered, 1);

        // Wait briefly for the receiver's handler task to commit the FileAdded record.
        let mut received = None;
        for _ in 0..40 {
            if let Ok(Some(blob)) = get_blob(&db_recv, hash) {
                received = Some(blob);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let received = received.expect("receiver DB should contain broadcasted open-swarm file");
        assert_eq!(received.name.as_deref(), Some("Lectures/Week1.pdf"));
        assert_eq!(received.size_bytes, 2048);

        let _ = router_recv.shutdown().await;
        clear_active_peers();
    }

    #[tokio::test]
    async fn broadcast_catalog_event_with_db_private_swarm_auth_succeeds_and_rejects_mismatch() {
        use iroh::endpoint::presets;
        use iroh::protocol::Router;

        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();
        crate::p2p::network_profile::set_campus_stealth_flag(false);

        let dir_sender = TempDir::new().unwrap();
        let db_sender = Arc::new(Database::open(&dir_sender.path().join("sender.db")).unwrap());
        db_sender
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        db_sender
            .set_setting("network_secret", "private-course-alpha-2026")
            .unwrap();

        let dir_ok = TempDir::new().unwrap();
        let db_ok = Arc::new(Database::open(&dir_ok.path().join("ok.db")).unwrap());
        db_ok
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        db_ok
            .set_setting("network_secret", "private-course-alpha-2026")
            .unwrap();

        let dir_wrong = TempDir::new().unwrap();
        let db_wrong = Arc::new(Database::open(&dir_wrong.path().join("wrong.db")).unwrap());
        db_wrong
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        db_wrong
            .set_setting("network_secret", "private-course-beta-2026")
            .unwrap();

        let ep_sender = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let ep_ok = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let ep_wrong = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let router_ok = Router::builder(ep_ok.clone())
            .accept(
                PRIVATE_SYNC_ALPN,
                CatalogSyncHandler::new(db_ok.clone(), None, ep_ok.id().to_string()),
            )
            .spawn();
        let router_wrong = Router::builder(ep_wrong.clone())
            .accept(
                PRIVATE_SYNC_ALPN,
                CatalogSyncHandler::new(db_wrong.clone(), None, ep_wrong.id().to_string()),
            )
            .spawn();

        // Populate sender's address knowledge for both peers.
        sync_catalog_with_peer(&ep_sender, &db_sender, None, ep_ok.addr())
            .await
            .unwrap();
        // Establish transport-level address knowledge to ep_wrong (auth will fail on sync, which is expected).
        let _ = sync_catalog_with_peer(&ep_sender, &db_sender, None, ep_wrong.addr()).await;

        // Register both peers under sender's swarm & generation.
        let sender_gen = db_sender.network_generation();
        let sender_swarm = db_sender.swarm_id();
        clear_active_peers();
        register_active_peer_for_gen(ep_ok.id(), sender_gen, &db_sender);
        register_active_peer_for_gen(ep_wrong.id(), sender_gen, &db_sender);

        let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let record = BlobRecord {
            hash: hash.to_string(),
            name: Some("Private/ExamPrep.pdf".to_string()),
            size_bytes: 4096,
            owner_node_id: Some(ep_sender.id().to_string()),
            ..Default::default()
        };

        let delivered = broadcast_catalog_event_with_db_and_wait(
            &ep_sender,
            &db_sender,
            PRIVATE_SYNC_ALPN,
            SyncMessage::FileAdded(record),
        )
        .await;
        // Only the matching-passphrase peer succeeds; mismatched peer fails mutual auth.
        assert_eq!(delivered, 1);

        let mut ok_received = None;
        for _ in 0..40 {
            if let Ok(Some(blob)) = get_blob(&db_ok, hash) {
                ok_received = Some(blob);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            ok_received.is_some(),
            "matching private-swarm peer should receive broadcasted file"
        );
        assert!(
            get_blob(&db_wrong, hash).unwrap().is_none(),
            "mismatched private-swarm peer must NOT receive broadcasted file"
        );
        assert!(
            authenticated_swarm_peer_remaining_ttl_for_swarm(ep_ok.id(), sender_swarm, sender_gen)
                .is_some(),
            "matching peer should be recorded as authenticated for sender's swarm/gen"
        );
        let remaining_active = get_active_peer_ids_for_swarm(sender_swarm, sender_gen);
        assert!(remaining_active.contains(&ep_ok.id()));
        assert!(
            !remaining_active.contains(&ep_wrong.id()),
            "mismatched peer must be evicted from active peers on auth failure"
        );

        let _ = router_ok.shutdown().await;
        let _ = router_wrong.shutdown().await;
        clear_active_peers();
    }

    #[tokio::test]
    async fn broadcast_catalog_event_evicts_unreachable_peers() {
        use iroh::endpoint::presets;

        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();
        crate::p2p::network_profile::set_campus_stealth_flag(false);

        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("sender.db")).unwrap());
        db.set_setting("network_profile_override", "trusted")
            .unwrap();

        let ep_sender = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        // 1. Open broadcast evicts unreachable peer via unregister_active_peer
        let ghost_open = SecretKey::generate().public();
        register_active_peer(ghost_open);
        assert!(get_active_peer_ids().contains(&ghost_open));

        let delivered_open = broadcast_catalog_event_and_wait(
            &ep_sender,
            DEFAULT_SYNC_ALPN,
            SyncMessage::NodeAnnounce {
                node_id: ep_sender.id().to_string(),
                app_version: "0.0.0-test".to_string(),
            },
        )
        .await;
        assert_eq!(delivered_open, 0);
        assert!(
            !get_active_peer_ids().contains(&ghost_open),
            "unreachable peer must be evicted after open broadcast failure"
        );

        // 2. DB-scoped broadcast evicts unreachable peer via unregister_active_peer_for_swarm
        let ghost_scoped = SecretKey::generate().public();
        let gen = db.network_generation();
        let swarm = db.swarm_id();
        register_active_peer_for_gen(ghost_scoped, gen, &db);
        assert!(get_active_peer_ids_for_swarm(swarm, gen).contains(&ghost_scoped));

        let delivered_scoped = broadcast_catalog_event_with_db_and_wait(
            &ep_sender,
            &db,
            DEFAULT_SYNC_ALPN,
            SyncMessage::NodeAnnounce {
                node_id: ep_sender.id().to_string(),
                app_version: "0.0.0-test".to_string(),
            },
        )
        .await;
        assert_eq!(delivered_scoped, 0);
        assert!(
            !get_active_peer_ids_for_swarm(swarm, gen).contains(&ghost_scoped),
            "unreachable peer must be evicted after swarm-scoped broadcast failure"
        );

        clear_active_peers();
    }

    #[test]
    fn broadcast_peer_addr_respects_campus_stealth_relay_only_mode() {
        let peer_id = SecretKey::generate().public();
        let custom_relay: iroh::RelayUrl = "https://relay.example.org/".parse().unwrap();
        let eu_relay: iroh::RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        // Non-stealth mode: bare EndpointAddr with no forced relay URLs.
        let normal_addr =
            build_broadcast_peer_addr(peer_id, false, std::slice::from_ref(&custom_relay));
        assert_eq!(normal_addr.id, peer_id);
        assert_eq!(normal_addr.relay_urls().count(), 0);
        assert_eq!(normal_addr.ip_addrs().count(), 0);

        // Campus Stealth with no local relays: falls back to EU_RELAY_URL, zero direct IPs.
        let stealth_fallback = build_broadcast_peer_addr(peer_id, true, &[]);
        assert_eq!(stealth_fallback.id, peer_id);
        assert_eq!(stealth_fallback.ip_addrs().count(), 0);
        let fallback_relays: Vec<_> = stealth_fallback.relay_urls().cloned().collect();
        assert_eq!(fallback_relays, vec![eu_relay]);

        // Campus Stealth with local relays: attaches local relays, zero direct IPs.
        let stealth_local =
            build_broadcast_peer_addr(peer_id, true, std::slice::from_ref(&custom_relay));
        assert_eq!(stealth_local.id, peer_id);
        assert_eq!(stealth_local.ip_addrs().count(), 0);
        let local_relays: Vec<_> = stealth_local.relay_urls().cloned().collect();
        assert_eq!(local_relays, vec![custom_relay]);
    }

    #[tokio::test]
    async fn write_sync_reply_serializes_accounts_upload_and_handles_timeout() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::AsyncReadExt;

        struct StalledWriter;
        impl tokio::io::AsyncWrite for StalledWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Pending
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }

        let reply = SyncMessage::SwarmAuthResponse {
            server_mac_hex: "ab".repeat(32),
        };
        let expected_bytes = serde_json::to_vec(&reply).unwrap();

        // 1. Successful write serializes the reply and returns accounted byte count.
        let (mut client, mut server) = tokio::io::duplex(1024);
        let written = write_sync_reply(&mut server, &reply, std::time::Duration::from_secs(1)).await;
        assert_eq!(written, Some(expected_bytes.len() as u64));
        drop(server);

        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, expected_bytes);

        // 2. Stalled writer times out and does not record upload bytes.
        let mut stalled = StalledWriter;
        let timed_out =
            write_sync_reply(&mut stalled, &reply, std::time::Duration::from_millis(20)).await;
        assert_eq!(timed_out, None);

        // 3. Broken/closed stream returns None without recording upload bytes.
        let (closed_client, mut broken_server) = tokio::io::duplex(1024);
        drop(closed_client);
        let failed =
            write_sync_reply(&mut broken_server, &reply, std::time::Duration::from_secs(1)).await;
        assert_eq!(failed, None);
    }

    #[test]
    fn cross_swarm_open_sybil_flood_cannot_evict_private_swarm_peers() {
        let mut map = ActiveSwarmPeerMap::new();
        let base = std::time::Instant::now();
        let private_swarm = crate::storage::db::swarm_id_for_secret("private-course-isolation");
        let private_peer = SecretKey::generate().public();

        // Register an unverified private-swarm peer (even unverified classmates must survive).
        register_active_peer_in_map(&mut map, private_peer, private_swarm, 1, false, base);
        assert_eq!(map.get(&private_swarm).map(Vec::len), Some(1));

        // Flood 200 open-swarm peers (both unverified and verified) after the private peer.
        for i in 0..200u64 {
            let sybil = SecretKey::generate().public();
            register_active_peer_in_map(
                &mut map,
                sybil,
                DEFAULT_SWARM_ID,
                1,
                i % 2 == 0,
                base + std::time::Duration::from_millis(10 + i),
            );
        }

        // Open-swarm bucket is capped at MAX_ACTIVE_SWARM_PEERS (128), while private peer is untouched.
        assert_eq!(
            map.get(&DEFAULT_SWARM_ID).map(Vec::len),
            Some(MAX_ACTIVE_SWARM_PEERS)
        );
        let private_entries = map
            .get(&private_swarm)
            .expect("private swarm bucket must remain present");
        assert_eq!(private_entries.len(), 1);
        assert_eq!(private_entries[0].peer_id, private_peer);

        // Even when MAX_TRACKED_SWARMS (16) distinct private swarms are active, open-swarm
        // traffic must NEVER evict any active private swarm bucket.
        let mut full_private_map = ActiveSwarmPeerMap::new();
        let mut private_swarms = Vec::new();
        for idx in 0..MAX_TRACKED_SWARMS {
            let sid = crate::storage::db::swarm_id_for_secret(&format!("private-group-{idx}"));
            let peer = SecretKey::generate().public();
            register_active_peer_in_map(
                &mut full_private_map,
                peer,
                sid,
                1,
                false,
                base + std::time::Duration::from_millis(idx as u64),
            );
            private_swarms.push((sid, peer));
        }
        assert_eq!(full_private_map.len(), MAX_TRACKED_SWARMS);

        let open_sybil = SecretKey::generate().public();
        register_active_peer_in_map(
            &mut full_private_map,
            open_sybil,
            DEFAULT_SWARM_ID,
            1,
            false,
            base + std::time::Duration::from_secs(60),
        );
        assert_eq!(full_private_map.len(), MAX_TRACKED_SWARMS);
        assert!(!full_private_map.contains_key(&DEFAULT_SWARM_ID));
        for (sid, peer) in private_swarms {
            assert_eq!(
                full_private_map.get(&sid).and_then(|v| v.first()).map(|e| e.peer_id),
                Some(peer),
                "open-swarm traffic must never evict an active private swarm bucket"
            );
        }
    }

    #[test]
    fn peer_concurrency_tracker_enforces_cap_and_releases_on_drop() {
        let tracker = PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER);
        let peer_a = SecretKey::generate().public();
        let peer_b = SecretKey::generate().public();

        let mut guards = Vec::new();
        for i in 0..MAX_CONCURRENT_STREAMS_PER_PEER {
            let g = tracker
                .try_acquire(peer_a)
                .unwrap_or_else(|| panic!("slot {i} should be acquired"));
            guards.push(g);
        }
        assert_eq!(tracker.active_count(peer_a), MAX_CONCURRENT_STREAMS_PER_PEER);
        assert!(
            tracker.try_acquire(peer_a).is_none(),
            "peer exceeding MAX_CONCURRENT_STREAMS_PER_PEER must be rejected"
        );

        // Independent peer_b is unaffected by peer_a hitting its cap.
        let guard_b = tracker
            .try_acquire(peer_b)
            .expect("independent peer must acquire slot");
        assert_eq!(tracker.active_count(peer_b), 1);

        // Dropping one guard releases a slot immediately via RAII.
        guards.pop();
        assert_eq!(
            tracker.active_count(peer_a),
            MAX_CONCURRENT_STREAMS_PER_PEER - 1
        );
        let reacquired = tracker
            .try_acquire(peer_a)
            .expect("slot must be re-acquirable immediately after guard drop");
        assert_eq!(tracker.active_count(peer_a), MAX_CONCURRENT_STREAMS_PER_PEER);

        // Dropping all guards removes the peer entry cleanly back to 0.
        drop(reacquired);
        drop(guards);
        drop(guard_b);
        assert_eq!(tracker.active_count(peer_a), 0);
        assert_eq!(tracker.active_count(peer_b), 0);
    }

    #[tokio::test]
    async fn file_seeded_for_unknown_hash_does_not_insert_orphan_seed() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        let sender = SecretKey::generate().public().to_string();
        let handler = CatalogSyncHandler::new(db.clone(), None, "local_node".to_string());

        let unknown_hash = "9898989898989898989898989898989898989898989898989898989898989898";
        let known_hash = "7676767676767676767676767676767676767676767676767676767676767676";

        // 1. Unknown hash must NOT insert into file_seeds.
        handler
            .handle_message(
                SyncMessage::FileSeeded {
                    hash: unknown_hash.to_string(),
                    seeder_node_id: sender.clone(),
                },
                Some(&sender),
            )
            .await
            .unwrap();
        let orphan_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM file_seeds WHERE hash = ?1",
                rusqlite::params![unknown_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            orphan_count, 0,
            "FileSeeded for unknown hash must not insert orphan row into file_seeds"
        );

        // 2. Known blob in local_blobs DOES record the peer seed.
        crate::storage::blob_tracker::upsert_blob(
            &db,
            known_hash,
            Some("Course/known.pdf"),
            1024,
            false,
            Some(&sender),
        )
        .unwrap();
        handler
            .handle_message(
                SyncMessage::FileSeeded {
                    hash: known_hash.to_string(),
                    seeder_node_id: sender.clone(),
                },
                Some(&sender),
            )
            .await
            .unwrap();
        let known_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM file_seeds WHERE hash = ?1",
                rusqlite::params![known_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            known_count, 1,
            "FileSeeded for known blob must record seeder in file_seeds"
        );
    }

    #[tokio::test]
    async fn wave2_outbound_auth_cache_hits_valid_entries_and_honors_invalidation() {
        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("auth_cache.db")).unwrap();
        db.set_setting("network_secret", "wave2-private-room").unwrap();
        let swarm_id = db.swarm_id();
        let gen = db.network_generation();
        let peer_id = SecretKey::generate().public();

        assert!(!is_peer_authenticated_for_swarm(peer_id, swarm_id, gen));

        // Freshly authenticated entry is a cache hit for matching (swarm_id, gen).
        record_authenticated_swarm_peer_for_gen(peer_id, gen, &db);
        assert!(is_peer_authenticated_for_swarm(peer_id, swarm_id, gen));
        // Wrong generation or wrong swarm must miss.
        assert!(!is_peer_authenticated_for_swarm(peer_id, swarm_id, gen + 1));
        assert!(!is_peer_authenticated_for_swarm(peer_id, DEFAULT_SWARM_ID, gen));

        // Near-expiry entry (within OUTBOUND_AUTH_CACHE_MARGIN) must miss so it refreshes proactively.
        let near_expiry = std::time::Instant::now()
            .checked_sub(SWARM_AUTH_TTL - std::time::Duration::from_secs(30))
            .unwrap();
        insert_authenticated_swarm_peer_for_swarm_at(peer_id, swarm_id, gen, near_expiry);
        assert!(
            !is_peer_authenticated_for_swarm(peer_id, swarm_id, gen),
            "entry within safety margin of expiry must not skip re-auth"
        );

        // Fresh entry + explicit invalidation forces re-auth.
        record_authenticated_swarm_peer_for_gen(peer_id, gen, &db);
        assert!(is_peer_authenticated_for_swarm(peer_id, swarm_id, gen));
        invalidate_authenticated_swarm_peer(peer_id, swarm_id);
        assert!(!is_peer_authenticated_for_swarm(peer_id, swarm_id, gen));
    }

    #[tokio::test]
    async fn private_auth_outcome_transitions_open_cached_authenticated_and_failed() {
        let _guard = global_sync_state_test_lock().lock().await;
        clear_active_peers();

        let dir_open = TempDir::new().unwrap();
        let dir_priv = TempDir::new().unwrap();
        let dir_server = TempDir::new().unwrap();
        let dir_wrong = TempDir::new().unwrap();

        let db_open = Arc::new(Database::open(&dir_open.path().join("p2pstud.db")).unwrap());
        let db_priv = Arc::new(Database::open(&dir_priv.path().join("p2pstud.db")).unwrap());
        db_priv.set_setting("network_profile_override", "trusted").unwrap();
        db_priv.set_setting("network_secret", "outcome-test-secret").unwrap();

        let db_server = Arc::new(Database::open(&dir_server.path().join("p2pstud.db")).unwrap());
        db_server.set_setting("network_profile_override", "trusted").unwrap();
        db_server.set_setting("network_secret", "outcome-test-secret").unwrap();

        let server_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind()
            .await
            .unwrap();
        let server_addr = server_ep.addr();
        let server_id = server_ep.id();
        let server_handler = Arc::new(CatalogSyncHandler::new(
            db_server.clone(),
            None,
            server_id.to_string(),
        ));
        let server_router = iroh::protocol::Router::builder(server_ep.clone())
            .accept(PRIVATE_SYNC_ALPN, server_handler)
            .spawn();

        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(server_addr);
        let client_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .address_lookup(lookup)
            .bind()
            .await
            .unwrap();

        // 1. Open swarm returns OpenSwarm immediately without dialing.
        assert_eq!(
            ensure_private_swarm_auth(&client_ep, &db_open, server_id).await,
            PrivateAuthOutcome::OpenSwarm
        );

        // 2. First private-swarm auth performs handshake -> Authenticated and caches peer.
        assert_eq!(
            ensure_private_swarm_auth(&client_ep, &db_priv, server_id).await,
            PrivateAuthOutcome::Authenticated
        );
        assert!(is_peer_authenticated_for_swarm(
            server_id,
            db_priv.swarm_id(),
            db_priv.network_generation()
        ));

        // 3. Subsequent call hits local TTL cache -> Cached.
        assert_eq!(
            ensure_private_swarm_auth(&client_ep, &db_priv, server_id).await,
            PrivateAuthOutcome::Cached
        );

        // 4. Invalidation + forced re-auth re-runs handshake -> Authenticated.
        invalidate_authenticated_swarm_peer(server_id, db_priv.swarm_id());
        assert!(!is_peer_authenticated_for_swarm(
            server_id,
            db_priv.swarm_id(),
            db_priv.network_generation()
        ));
        assert_eq!(
            ensure_private_swarm_auth_with_mode(&client_ep, &db_priv, server_id, true).await,
            PrivateAuthOutcome::Authenticated
        );

        // 5. Wrong secret fails handshake -> Failed (and does not cache).
        let db_wrong = Arc::new(Database::open(&dir_wrong.path().join("p2pstud.db")).unwrap());
        db_wrong.set_setting("network_profile_override", "trusted").unwrap();
        db_wrong.set_setting("network_secret", "wrong-secret-xyz").unwrap();
        assert_eq!(
            ensure_private_swarm_auth(&client_ep, &db_wrong, server_id).await,
            PrivateAuthOutcome::Failed
        );
        assert!(!is_peer_authenticated_for_swarm(
            server_id,
            db_wrong.swarm_id(),
            db_wrong.network_generation()
        ));

        let _ = server_router.shutdown().await;
        client_ep.close().await;
    }
}
