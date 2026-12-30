// src-tauri/src/p2p/rendezvous.rs
// Automated P2P Swarm Discovery via HTTPS Rendezvous over port 443.
// Enables zero-configuration peer discovery across restrictive campus networks
// (Eduroam, university firewalls, coworking Wi-Fi with client isolation) where
// local mDNS broadcast and raw BitTorrent UDP/DHT are blocked.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

use crate::p2p::sync::{sync_catalog_with_peer_if_due, PeerSyncOutcome};
use crate::storage::db::Database;

/// Payload broadcasted by active peers on the shared swarm topic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RendezvousAnnouncement {
    pub node_id: String,
    pub ticket: String,
    pub timestamp: u64,
    #[serde(default)]
    pub signature: String,
}

/// Typed representation of a single JSON line returned by an ntfy poll endpoint.
/// Extra ntfy metadata fields (`id`, `time`, `topic`, `title`, etc.) are intentionally ignored.
#[derive(Debug, Deserialize)]
struct NtfyPollLine {
    event: Option<String>,
    message: Option<String>,
}

pub(crate) const CHANNEL_RENDEZVOUS_V3: &str = "p2pstud-rendezvous-v3";
pub(crate) const CHANNEL_LAN_V3: &str = "p2pstud-lan-v3";
/// Sunset gate for legacy v2/v1 open-swarm announcement signatures (`<= v0.1.65` compatibility).
/// Disabled as of `v0.1.66`: all open and private swarm announcements require v3 channel-separated
/// length-prefixed Ed25519 signatures.
pub(crate) const ALLOW_LEGACY_OPEN_SIGNATURES: bool = false;

const DIAL_FAIL_BACKOFF_TTL: Duration = Duration::from_secs(120);
const MAX_DIAL_FAIL_BACKOFF_ENTRIES: usize = 512;

fn dial_fail_backoff_map(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn backoff_key(topic: &str, canonical_peer: &str) -> String {
    format!("{topic}:{canonical_peer}")
}

fn is_peer_in_dial_backoff_at(
    map: &std::collections::HashMap<String, std::time::Instant>,
    key: &str,
    now: std::time::Instant,
) -> bool {
    map.get(key)
        .is_some_and(|failed_at| now.saturating_duration_since(*failed_at) < DIAL_FAIL_BACKOFF_TTL)
}

fn record_dial_failure_at(
    map: &mut std::collections::HashMap<String, std::time::Instant>,
    key: String,
    now: std::time::Instant,
) {
    map.retain(|_, failed_at| now.saturating_duration_since(*failed_at) < DIAL_FAIL_BACKOFF_TTL);
    if !map.contains_key(&key) && map.len() >= MAX_DIAL_FAIL_BACKOFF_ENTRIES {
        // Refuse to evict actively backed-off peers so a Sybil flood cannot reset existing penalties.
        return;
    }
    map.insert(key, now);
}

fn is_peer_in_dial_backoff(topic: &str, canonical_peer: &str) -> bool {
    let Ok(guard) = dial_fail_backoff_map().lock() else {
        return false;
    };
    let key = backoff_key(topic, canonical_peer);
    is_peer_in_dial_backoff_at(&guard, &key, std::time::Instant::now())
}

fn record_dial_failure(topic: &str, canonical_peer: &str) {
    if let Ok(mut guard) = dial_fail_backoff_map().lock() {
        record_dial_failure_at(
            &mut guard,
            backoff_key(topic, canonical_peer),
            std::time::Instant::now(),
        );
    }
}

fn clear_dial_failure(topic: &str, canonical_peer: &str) {
    if let Ok(mut guard) = dial_fail_backoff_map().lock() {
        guard.remove(&backoff_key(topic, canonical_peer));
    }
}

fn build_announcement_signing_bytes(
    channel: &str,
    topic: &str,
    node_id: &str,
    ticket: &str,
    timestamp: u64,
) -> Vec<u8> {
    let mut buf = Vec::new();
    for field in [channel, topic, node_id, ticket] {
        buf.extend_from_slice(&(field.len() as u32).to_be_bytes());
        buf.extend_from_slice(field.as_bytes());
    }
    buf.extend_from_slice(&timestamp.to_be_bytes());
    buf
}

impl RendezvousAnnouncement {
    /// Create and cryptographically sign an announcement with length-prefixed channel/topic separation (VULN-03).
    pub fn sign_for_channel(
        channel: &str,
        node_id: String,
        ticket: String,
        timestamp: u64,
        topic: &str,
        secret_key: &SecretKey,
    ) -> Self {
        let payload = build_announcement_signing_bytes(channel, topic, &node_id, &ticket, timestamp);
        let sig = secret_key.sign(&payload);
        Self {
            node_id,
            ticket,
            timestamp,
            signature: hex::encode(sig.to_bytes()),
        }
    }

    /// Create and cryptographically sign a rendezvous announcement with explicit domain/topic separation (AUDIT-60).
    pub fn sign_for_topic(
        node_id: String,
        ticket: String,
        timestamp: u64,
        topic: &str,
        secret_key: &SecretKey,
    ) -> Self {
        Self::sign_for_channel(CHANNEL_RENDEZVOUS_V3, node_id, ticket, timestamp, topic, secret_key)
    }

    /// Create and cryptographically sign a rendezvous announcement (default domain).
    pub fn sign(node_id: String, ticket: String, timestamp: u64, secret_key: &SecretKey) -> Self {
        Self::sign_for_topic(node_id, ticket, timestamp, "default", secret_key)
    }

    /// Verify the Ed25519 signature using length-prefixed channel/topic separation (VULN-03).
    /// Legacy v2/v1 formats are accepted ONLY when `allow_legacy_open` is true (public open swarm).
    pub fn verify_for_channel(
        &self,
        channel: &str,
        topic: &str,
        allow_legacy_open: bool,
    ) -> bool {
        let Ok(pk) = self.node_id.parse::<iroh::PublicKey>() else {
            return false;
        };
        let Ok(sig_bytes) = hex::decode(&self.signature) else {
            return false;
        };
        if sig_bytes.len() != 64 {
            return false;
        }
        let mut arr = [0u8; 64];
        arr.copy_from_slice(&sig_bytes);
        let sig = iroh::Signature::from_bytes(&arr);

        let payload_v3 = build_announcement_signing_bytes(
            channel,
            topic,
            &self.node_id,
            &self.ticket,
            self.timestamp,
        );
        if pk.verify(&payload_v3, &sig).is_ok() {
            return true;
        }

        if allow_legacy_open {
            let payload_v2 = format!(
                "p2pstud-rendezvous-v2:{}:{}:{}:{}",
                topic, self.node_id, self.ticket, self.timestamp
            );
            if pk.verify(payload_v2.as_bytes(), &sig).is_ok() {
                return true;
            }
            let payload_v1 = format!("{}:{}:{}", self.node_id, self.ticket, self.timestamp);
            return pk.verify(payload_v1.as_bytes(), &sig).is_ok();
        }
        false
    }

    /// Verify the Ed25519 signature of the announcing node bound to `topic` (VULN-04, AUDIT-60).
    /// Also accepts legacy v2/v1 signature format ONLY when `allow_legacy_open_v1` is true (public open swarm).
    pub fn verify_for_topic_compat(&self, topic: &str, allow_legacy_open_v1: bool) -> bool {
        self.verify_for_channel(CHANNEL_RENDEZVOUS_V3, topic, allow_legacy_open_v1)
    }

    /// Verify the Ed25519 signature of the announcing node bound to `topic` (strict v3).
    pub fn verify_for_topic(&self, topic: &str) -> bool {
        self.verify_for_topic_compat(topic, false)
    }

    /// Verify the Ed25519 signature of the announcing node (default domain).
    pub fn verify(&self) -> bool {
        self.verify_for_topic("default")
    }
}

/// Derive and cache memory-hard Argon2id master keys for private swarm passphrases.
///
/// Keyed by a domain-separated BLAKE3 digest so plaintext passphrases are never retained
/// in static memory, serialized with a single-flight mutex to avoid duplicate 64 MiB Argon2id
/// allocations on concurrent cache misses, bounded to 16 simultaneous workspaces, and
/// zeroizes evicted master keys.
pub fn derive_swarm_master_key(secret: &str) -> zeroize::Zeroizing<[u8; 32]> {
    use std::sync::Mutex;
    type CachedSwarmKeyEntry = ([u8; 32], zeroize::Zeroizing<[u8; 32]>);
    const MAX_CACHED_SWARM_KEYS: usize = 16;
    static CACHE: Mutex<Vec<CachedSwarmKeyEntry>> = Mutex::new(Vec::new());
    static DERIVE_GUARD: Mutex<()> = Mutex::new(());

    let clean = secret.trim();
    if clean.is_empty() {
        return zeroize::Zeroizing::new(blake3::derive_key("p2pstud-open-master-v3", b"open"));
    }
    let cache_id = blake3::derive_key("p2pstud-swarm-cache-id-v3", clean.as_bytes());
    if let Ok(mut guard) = CACHE.lock() {
        if let Some(pos) = guard.iter().position(|(id, _)| *id == cache_id) {
            let entry = guard.remove(pos);
            let key = entry.1.clone();
            guard.push(entry);
            return key;
        }
    }

    let _flight = DERIVE_GUARD.lock();
    if let Ok(mut guard) = CACHE.lock() {
        if let Some(pos) = guard.iter().position(|(id, _)| *id == cache_id) {
            let entry = guard.remove(pos);
            let key = entry.1.clone();
            guard.push(entry);
            return key;
        }
    }

    let params = argon2::Params::new(65_536, 3, 4, Some(32)).expect("valid argon2 params");
    let kdf = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut master = zeroize::Zeroizing::new([0u8; 32]);
    kdf.hash_password_into(clean.as_bytes(), b"p2pstud-swarm-kdf-salt-v3", &mut *master)
        .expect("argon2id derivation");
    if let Ok(mut guard) = CACHE.lock() {
        if let Some(pos) = guard.iter().position(|(id, _)| *id == cache_id) {
            let _ = guard.remove(pos);
        } else if guard.len() >= MAX_CACHED_SWARM_KEYS {
            let _ = guard.remove(0);
        }
        guard.push((cache_id, master.clone()));
    }
    master
}

/// Async-safe wrapper around `derive_swarm_master_key` that offloads private Argon2id
/// derivation to Tokio's blocking thread pool so async worker threads never stall.
/// Fails closed on `JoinError` instead of falling back to open-swarm `""`.
pub async fn derive_swarm_master_key_async(
    secret: String,
) -> anyhow::Result<zeroize::Zeroizing<[u8; 32]>> {
    if secret.trim().is_empty() {
        return Ok(derive_swarm_master_key(""));
    }
    tokio::task::spawn_blocking(move || derive_swarm_master_key(&secret))
        .await
        .map_err(|e| anyhow::anyhow!("Swarm master key derivation task failed: {e}"))
}

/// Async-safe wrapper around `derive_rendezvous_topic` that offloads private Argon2id derivation
/// to Tokio's blocking thread pool.
/// Fails closed on `JoinError` instead of falling back to open-swarm `""`.
pub async fn derive_rendezvous_topic_async(swarm_secret: String) -> anyhow::Result<String> {
    if swarm_secret.trim().is_empty() {
        return Ok(derive_rendezvous_topic(""));
    }
    tokio::task::spawn_blocking(move || derive_rendezvous_topic(&swarm_secret))
        .await
        .map_err(|e| anyhow::anyhow!("Rendezvous topic derivation task failed: {e}"))
}

/// Derive a 32-byte XChaCha20-Poly1305 AEAD key from the cached Argon2id swarm master key (Wave 4.1).
fn derive_ticket_aead_key(secret: &str) -> zeroize::Zeroizing<[u8; 32]> {
    let master = derive_swarm_master_key(secret);
    zeroize::Zeroizing::new(blake3::derive_key("p2pstud-ticket-aead-v3", &*master))
}

/// Authenticated encryption for ticket and private-envelope payloads using vetted
/// `XChaCha20Poly1305` with a per-message 24-byte CSPRNG nonce (`v3:` wire format).
pub fn obfuscate_ticket(ticket: &str, secret: &str) -> String {
    use chacha20poly1305::{aead::Aead, KeyInit, XChaCha20Poly1305, XNonce};
    use rand::RngExt;

    let key = derive_ticket_aead_key(secret);
    let cipher = XChaCha20Poly1305::new(key.as_slice().into());
    let nonce_bytes: [u8; 24] = rand::rng().random();
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce_bytes), ticket.as_bytes())
        .expect("XChaCha20Poly1305 encryption cannot fail on valid inputs");

    let mut out = Vec::with_capacity(nonce_bytes.len() + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    format!("v3:{}", hex::encode(out))
}

/// Decrypt and authenticate a `v3:` `XChaCha20Poly1305` ticket or envelope payload.
/// Clean `v0.4.0` protocol cutover: legacy `v2:` (custom BLAKE3-XOF) and `v1` (XOR) formats
/// are strictly rejected on both open and private swarms.
pub fn deobfuscate_ticket(encoded: &str, secret: &str) -> Option<String> {
    use chacha20poly1305::{aead::Aead, KeyInit, XChaCha20Poly1305, XNonce};

    let hex_part = encoded.strip_prefix("v3:")?;
    let raw = hex::decode(hex_part).ok()?;
    // 24-byte XNonce + 16-byte Poly1305 authentication tag minimum.
    if raw.len() < 24 + 16 {
        return None;
    }
    let (nonce_bytes, ciphertext) = raw.split_at(24);
    let key = derive_ticket_aead_key(secret);
    let cipher = XChaCha20Poly1305::new(key.as_slice().into());
    let plaintext = cipher
        .decrypt(XNonce::from_slice(nonce_bytes), ciphertext)
        .ok()?;
    String::from_utf8(plaintext).ok()
}

/// Derive a deterministic, opaque rendezvous topic string from the swarm passphrase.
///
/// If no secret is configured (default open network), derives a consistent open topic.
/// If a private passphrase is set, derives a unique BLAKE3-hashed topic known only
/// to students who possess that exact passphrase.
pub fn derive_rendezvous_topic(swarm_secret: &str) -> String {
    let clean = swarm_secret.trim();
    let bytes = if clean.is_empty() {
        *iroh_blobs::Hash::new(b"p2pstud-open-swarm-topic-v1").as_bytes()
    } else {
        let master = derive_swarm_master_key(clean);
        blake3::derive_key("p2pstud-private-topic-v3", &*master)
    };
    let hex = hex::encode(bytes);
    // Valid topic name for HTTPS rendezvous: alphanumeric with prefix
    format!("p2pstud-{}", &hex[..24])
}

/// Count active peers seen in the active network recently.
pub fn get_active_peer_count(db: &Database, our_node_id: &str) -> usize {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let cutoff = now - 900; // last 15 minutes
    let conn = db.lock();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT peer_id) FROM (
                SELECT peer_node_id AS peer_id, last_seen_at FROM file_seeds
                UNION
                SELECT node_id AS peer_id, last_seen_at FROM peer_versions
            ) WHERE peer_id != ?1 AND last_seen_at >= ?2",
            rusqlite::params![our_node_id, cutoff],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let in_memory = crate::p2p::sync::get_active_peer_ids_for_swarm(
        db.swarm_id(),
        db.network_generation(),
    )
        .iter()
        .filter(|id| id.to_string() != our_node_id)
        .count();
    (count.max(0) as usize).max(in_memory)
}

/// DNS resolver that rejects any hostname resolving to a restricted/private IP (VULN-04).
pub(crate) struct SafeDnsResolver;

impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 443))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DNS resolution returned no addresses for '{host}'"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if crate::p2p::relay::is_restricted_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "DNS resolution for '{host}' returned restricted IP {}",
                            addr.ip()
                        ),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Build a hardened HTTP client for rendezvous calls with redirects disabled and DNS-rebinding protection.
pub fn build_rendezvous_http_client(
    timeout: Duration,
) -> std::result::Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver))
        .timeout(timeout)
        .build()
}

/// Spawn the automated swarm rendezvous background task.
/// Periodically publishes our presence and fetches other active peers on the topic.
/// Automatically adapts polling speed: fast (every 15s) when searching for initial peers,
/// and relaxed (every 60s) once other swarm nodes are discovered.
pub fn start_swarm_rendezvous(
    endpoint: Endpoint,
    secret_key: SecretKey,
    db: Arc<Database>,
    store: iroh_blobs::store::fs::FsStore,
) {
    tokio::spawn(async move {
        // Wait briefly (up to 3s) for the endpoint to establish its home relay connection
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;

        let client = match build_rendezvous_http_client(Duration::from_secs(8)) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to initialize rendezvous HTTP client: {e}");
                return;
            }
        };

        let our_node_id = endpoint.id().to_string();
        let mut next_due_by_swarm: std::collections::HashMap<
            crate::storage::db::SwarmId,
            std::time::Instant,
        > = std::collections::HashMap::new();
        let mut errors_by_swarm: std::collections::HashMap<crate::storage::db::SwarmId, u32> =
            std::collections::HashMap::new();

        loop {
            // Per-workspace adaptive cadence (15s when a workspace has 0 peers, 60s when it has
            // peers, exponential backoff on per-workspace errors) so one solo workspace never forces
            // HTTP 429 storms on all other workspaces (HIGH-4, LOW-1).
            let workspaces = db.enabled_sync_workspaces();
            let active_ids: std::collections::HashSet<crate::storage::db::SwarmId> =
                workspaces.iter().map(|(_, w)| w.swarm_id()).collect();
            next_due_by_swarm.retain(|sid, _| active_ids.contains(sid));
            errors_by_swarm.retain(|sid, _| active_ids.contains(sid));

            let now_inst = std::time::Instant::now();
            let mut due_workspaces = Vec::new();
            let mut min_wait = Duration::from_secs(60);

            for (secret, ws_db) in workspaces {
                let sid = ws_db.swarm_id();
                let due_at = next_due_by_swarm.get(&sid).copied().unwrap_or(now_inst);
                if now_inst >= due_at {
                    due_workspaces.push((secret, ws_db));
                } else {
                    min_wait = min_wait.min(due_at.saturating_duration_since(now_inst));
                }
            }

            if !due_workspaces.is_empty() {
                let ep_addr = endpoint.clone();
                let db_addr = db.clone();
                let our_addr = tokio::task::spawn_blocking(move || {
                    crate::p2p::network_profile::get_sanitized_our_addr(&ep_addr, &db_addr)
                })
                .await
                .unwrap_or_else(|_| endpoint.addr());
                let our_ticket = iroh_tickets::endpoint::EndpointTicket::new(our_addr).to_string();
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                for (secret, ws_db) in due_workspaces {
                    let sid = ws_db.swarm_id();
                    let peer_count = get_active_peer_count(&ws_db, &our_node_id);
                    let base_delay = if peer_count == 0 {
                        Duration::from_secs(15)
                    } else {
                        Duration::from_secs(60)
                    };
                    let res = run_rendezvous_cycle_for_workspace(
                        &client,
                        &endpoint,
                        &secret_key,
                        &ws_db,
                        &secret,
                        &our_node_id,
                        &our_ticket,
                        now_unix,
                        &store,
                    )
                    .await;
                    let delay = match res {
                        Ok(()) => {
                            errors_by_swarm.insert(sid, 0);
                            base_delay
                        }
                        Err(e) => {
                            let errs = errors_by_swarm
                                .entry(sid)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
                            let backoff_secs =
                                (15u64.saturating_mul(1u64 << (*errs).min(4))).min(300);
                            tracing::debug!(
                                consecutive_errors = *errs,
                                backoff_secs,
                                "Swarm rendezvous cycle notice: {e}"
                            );
                            Duration::from_secs(backoff_secs)
                        }
                    };
                    next_due_by_swarm.insert(sid, std::time::Instant::now() + delay);
                    min_wait = min_wait.min(delay);
                }
            }

            tokio::time::sleep(min_wait.max(Duration::from_secs(1))).await;
        }
    });
}

/// Maximum bytes read from a single HTTP rendezvous poll response (AUDIT-19).
const MAX_RENDEZVOUS_POLL_BYTES: usize = 256 * 1024;
/// Maximum allowed past age (seconds) for a rendezvous announcement timestamp.
pub const MAX_ANNOUNCEMENT_AGE_SECS: u64 = 300;
/// Maximum allowed future clock skew (seconds) for a rendezvous announcement timestamp.
pub const MAX_ANNOUNCEMENT_FUTURE_SKEW_SECS: u64 = 60;

/// Validate announcement timestamp against past expiration and future skew without overflow (AUDIT-19).
pub fn is_valid_announcement_timestamp(ts: u64, now: u64) -> bool {
    ts.saturating_add(MAX_ANNOUNCEMENT_AGE_SECS) >= now
        && ts <= now.saturating_add(MAX_ANNOUNCEMENT_FUTURE_SKEW_SECS)
}

/// Keep the newest `max_bytes` tail of an HTTP response body (AUDIT-19, VULN-02).
///
/// ntfy's `/json?since=3m&poll=1` streams oldest-first, newest-last. Stopping at the first
/// `max_bytes` lets a large stale flood drop the newest legitimate announcements before `.rev()`.
/// Using a rolling tail buffer capped at `max_bytes` bounds RAM while retaining the newest lines.
fn append_rolling_tail(buf: &mut Vec<u8>, chunk: &[u8], max_bytes: usize, truncated: &mut bool) {
    if max_bytes == 0 || chunk.is_empty() {
        return;
    }
    if chunk.len() >= max_bytes {
        buf.clear();
        buf.extend_from_slice(&chunk[chunk.len() - max_bytes..]);
        *truncated = true;
        return;
    }
    let overflow = (buf.len() + chunk.len()).saturating_sub(max_bytes);
    if overflow > 0 {
        buf.drain(..overflow);
        *truncated = true;
    }
    buf.extend_from_slice(chunk);
}

fn finalize_rolling_tail(buf: Vec<u8>, truncated: bool) -> String {
    let slice = if truncated {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}

async fn read_response_text_capped(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    // Cap total bytes drained from a malicious infinite HTTP stream at 4x max_bytes.
    let hard_read_limit = max_bytes.saturating_mul(4);
    let mut total_read = 0usize;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = hard_read_limit.saturating_sub(total_read);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let slice = &chunk[..chunk.len().min(remaining)];
        total_read += slice.len();
        append_rolling_tail(&mut buf, slice, max_bytes, &mut truncated);
        if total_read >= hard_read_limit {
            break;
        }
    }
    finalize_rolling_tail(buf, truncated)
}

/// Build the wire payload for a rendezvous announcement.
/// On private swarms, keep `ticket` raw inside the JSON so the single outer `v3:` XChaCha20-Poly1305
/// envelope protects the entire announcement without double-hex-encoding past ntfy's 4096-byte limit.
fn build_rendezvous_wire_payload(
    our_node_id: String,
    our_ticket: &str,
    now: u64,
    topic: &str,
    secret: &str,
    secret_key: &SecretKey,
) -> Result<String> {
    let is_open_swarm = secret.trim().is_empty();
    let inner_ticket = if is_open_swarm {
        obfuscate_ticket(our_ticket, secret)
    } else {
        our_ticket.to_string()
    };
    let announcement =
        RendezvousAnnouncement::sign_for_topic(our_node_id, inner_ticket, now, topic, secret_key);
    let raw_payload = serde_json::to_string(&announcement)?;
    if is_open_swarm {
        Ok(raw_payload)
    } else {
        Ok(obfuscate_ticket(&raw_payload, secret))
    }
}

/// Decode and authenticate an incoming rendezvous poll message line.
/// On private swarms, the entire JSON payload is decrypted from its outer `v3:` XChaCha20-Poly1305
/// envelope and carries the raw inner ticket (clean `v0.4.0` cutover; legacy `v2:` rejected).
fn decode_rendezvous_announcement(
    msg_str: &str,
    secret: &str,
    topic: &str,
) -> Option<(RendezvousAnnouncement, String)> {
    let is_open_swarm = secret.trim().is_empty();
    let decrypted_msg;
    let json_str = if is_open_swarm {
        msg_str
    } else {
        let plain = deobfuscate_ticket(msg_str, secret)?;
        decrypted_msg = plain;
        decrypted_msg.as_str()
    };
    let peer: RendezvousAnnouncement = serde_json::from_str(json_str).ok()?;
    let allow_legacy = is_open_swarm && ALLOW_LEGACY_OPEN_SIGNATURES;
    if !peer.verify_for_channel(CHANNEL_RENDEZVOUS_V3, topic, allow_legacy) {
        return None;
    }
    let ticket_str = if is_open_swarm {
        deobfuscate_ticket(&peer.ticket, secret)?
    } else {
        peer.ticket.clone()
    };
    Some((peer, ticket_str))
}

/// Reservoir-sample up to `limit` unique peers from an ntfy poll response (newest-first) so
/// neither oldest-first stale floods nor 32-Sybil fresh floods can eclipse legitimate peers.
fn select_poll_peers_for_dial(
    text: &str,
    secret: &str,
    topic: &str,
    our_node_id: &str,
    now: u64,
    seen_peers: &mut HashSet<String>,
    max_candidates: usize,
) -> Vec<(String, String)> {
    use rand::RngExt;
    let mut reservoir: Vec<(String, String)> = Vec::new();
    let mut rng = rand::rng();
    let mut eligible_seen = 0usize;

    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(poll_line) = serde_json::from_str::<NtfyPollLine>(line) else {
            continue;
        };
        if poll_line.event.as_deref() != Some("message") {
            continue;
        }
        let Some(msg_str) = poll_line.message.as_deref() else {
            continue;
        };
        let Some((peer, ticket_str)) = decode_rendezvous_announcement(msg_str, secret, topic) else {
            continue;
        };
        if crate::storage::db::is_matching_node_id(&peer.node_id, our_node_id)
            || !is_valid_announcement_timestamp(peer.timestamp, now)
        {
            continue;
        }
        let canonical_peer = crate::storage::db::to_canonical_node_id(&peer.node_id);
        if is_peer_in_dial_backoff(topic, &canonical_peer) {
            continue;
        }
        // Ticket has already been decoded & signature verified before claiming a seen_peers slot.
        if !seen_peers.insert(canonical_peer) {
            continue;
        }

        eligible_seen += 1;
        if reservoir.len() < max_candidates {
            reservoir.push((ticket_str, peer.node_id));
        } else {
            let j = rng.random_range(0..eligible_seen);
            if j < max_candidates {
                reservoir[j] = (ticket_str, peer.node_id);
            }
        }
    }
    reservoir
}

pub const DEFAULT_RENDEZVOUS_SERVERS: &[&str] = &[
    "https://ntfy.tedomum.fr",
    "https://ntfy.adminforge.de",
    "https://ntfy.sh",
];

/// Resolve and validate candidate rendezvous server URLs for a specific workspace
/// (AUDIT-45: enforce https:// & non-private host), falling back to `DEFAULT_RENDEZVOUS_SERVERS`.
fn resolve_rendezvous_servers_for_workspace(ws_db: &Database) -> Vec<String> {
    let custom_url = match ws_db.get_setting("rendezvous_url") {
        Ok(val) => val,
        Err(e) => {
            tracing::warn!("Failed to read rendezvous_url setting for workspace: {e}");
            None
        }
    };

    match custom_url.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => {
            if let Err(e) = crate::p2p::relay::validate_https_remote_url(s) {
                tracing::warn!("Ignoring unsafe custom rendezvous_url: {e}");
                DEFAULT_RENDEZVOUS_SERVERS
                    .iter()
                    .map(|&server| server.to_string())
                    .collect()
            } else {
                vec![s.to_string()]
            }
        }
        _ => DEFAULT_RENDEZVOUS_SERVERS
            .iter()
            .map(|&server| server.to_string())
            .collect(),
    }
}

/// Execute a single rendezvous cycle: publish presence and dial discovered peers.
pub async fn run_rendezvous_cycle(
    client: &reqwest::Client,
    endpoint: &Endpoint,
    secret_key: &SecretKey,
    db: &Arc<Database>,
    store: &iroh_blobs::store::fs::FsStore,
) -> Result<()> {
    // 1. Snapshot endpoint identity off async worker thread and iterate every enabled sync workspace
    // isolating per-workspace errors so one failing workspace does not abort the rest (HIGH-4, LOW-1).
    let our_node_id = endpoint.id().to_string();
    let ep_addr = endpoint.clone();
    let db_addr = db.clone();
    let our_addr = tokio::task::spawn_blocking(move || {
        crate::p2p::network_profile::get_sanitized_our_addr(&ep_addr, &db_addr)
    })
    .await
    .unwrap_or_else(|_| endpoint.addr());
    let our_ticket = iroh_tickets::endpoint::EndpointTicket::new(our_addr).to_string();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let workspaces = db.enabled_sync_workspaces();
    let mut last_err: Option<anyhow::Error> = None;
    let mut any_ok = false;
    for (secret, ws_db) in workspaces {
        match run_rendezvous_cycle_for_workspace(
            client,
            endpoint,
            secret_key,
            &ws_db,
            &secret,
            &our_node_id,
            &our_ticket,
            now,
            store,
        )
        .await
        {
            Ok(()) => any_ok = true,
            Err(e) => {
                tracing::debug!(error = %e, "Rendezvous cycle failed for workspace");
                last_err = Some(e);
            }
        }
    }

    if !any_ok {
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_rendezvous_cycle_for_workspace(
    client: &reqwest::Client,
    endpoint: &Endpoint,
    secret_key: &SecretKey,
    ws_db: &Arc<Database>,
    secret: &str,
    our_node_id: &str,
    our_ticket: &str,
    now: u64,
    store: &iroh_blobs::store::fs::FsStore,
) -> Result<()> {
    let servers = resolve_rendezvous_servers_for_workspace(ws_db);
    run_rendezvous_cycle_against_servers(
        client,
        endpoint,
        secret_key,
        ws_db,
        secret,
        our_node_id,
        our_ticket,
        now,
        store,
        &servers,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_rendezvous_cycle_against_servers(
    client: &reqwest::Client,
    endpoint: &Endpoint,
    secret_key: &SecretKey,
    ws_db: &Arc<Database>,
    secret: &str,
    our_node_id: &str,
    our_ticket: &str,
    now: u64,
    store: &iroh_blobs::store::fs::FsStore,
    servers: &[String],
) -> Result<()> {
    let secret_prep = secret.to_string();
    let node_id_prep = our_node_id.to_string();
    let ticket_prep = our_ticket.to_string();
    let sk_prep = secret_key.clone();
    let (topic, payload) = tokio::task::spawn_blocking(move || -> Result<(String, String)> {
        let topic = derive_rendezvous_topic(&secret_prep);
        let payload = build_rendezvous_wire_payload(
            node_id_prep,
            &ticket_prep,
            now,
            &topic,
            &secret_prep,
            &sk_prep,
        )?;
        Ok((topic, payload))
    })
    .await??;

    let mut dials_attempted = 0usize;
    let mut seen_peers: HashSet<String> = HashSet::new();
    const MAX_DIALS_PER_CYCLE: usize = 6; // Rate limiter prevents dial storms (VULN-04)

    let mut any_server_ok = false;
    let mut last_err: Option<String> = None;

    for base in servers {
        let base_url = base.trim().trim_end_matches('/');
        if base_url.is_empty() {
            continue;
        }

        // 4. Publish our presence to the topic
        let publish_url = format!("{base_url}/{topic}");
        let pub_res = client
            .post(&publish_url)
            .header("Title", "p2pstud-peer")
            .body(payload.clone())
            .send()
            .await;

        match pub_res {
            Ok(resp) if resp.status().is_success() => {
                // 5. Poll for other active peers on the topic (within last 3 minutes)
                let poll_url = format!("{base_url}/{topic}/json?since=3m&poll=1");
                match client.get(&poll_url).send().await {
                    Ok(poll_resp) if poll_resp.status().is_success() => {
                        any_server_ok = true;
                        let text = read_response_text_capped(poll_resp, MAX_RENDEZVOUS_POLL_BYTES).await;
                        let secret_poll = secret.to_string();
                        let topic_poll = topic.clone();
                        let our_id_poll = our_node_id.to_string();
                        let (mut peers_to_dial, updated_seen) = tokio::task::spawn_blocking(move || {
                            let candidates = select_poll_peers_for_dial(
                                &text,
                                &secret_poll,
                                &topic_poll,
                                &our_id_poll,
                                now,
                                &mut seen_peers,
                                32,
                            );
                            (candidates, seen_peers)
                        })
                        .await?;
                        seen_peers = updated_seen;
                        let remaining_slots = MAX_DIALS_PER_CYCLE.saturating_sub(dials_attempted);
                        if peers_to_dial.len() > remaining_slots {
                            use rand::seq::SliceRandom;
                            peers_to_dial.shuffle(&mut rand::rng());
                            peers_to_dial.truncate(remaining_slots);
                        }

                        dials_attempted += peers_to_dial.len();
                        if !peers_to_dial.is_empty() {
                            let ep = endpoint.clone();
                            let db_clone = ws_db.clone();
                            let store_clone = store.clone();
                            let dial_topic = topic.clone();
                            crate::p2p::sync::run_bounded_concurrent(
                                peers_to_dial,
                                MAX_DIALS_PER_CYCLE,
                                Some(crate::p2p::sync::DEFAULT_PEER_SYNC_TIMEOUT),
                                move |(ticket_str, node_id)| {
                                    let ep = ep.clone();
                                    let db_clone = db_clone.clone();
                                    let store_clone = store_clone.clone();
                                    let dial_topic = dial_topic.clone();
                                    async move {
                                        connect_and_sync_discovered_peer_on_topic(
                                            &ep,
                                            &db_clone,
                                            &store_clone,
                                            &ticket_str,
                                            &node_id,
                                            Some(&dial_topic),
                                        )
                                        .await;
                                    }
                                },
                            )
                            .await;
                        }
                    }
                    Ok(poll_resp) => {
                        let status = poll_resp.status();
                        tracing::debug!(
                            "Rendezvous server {} poll returned HTTP status {}, trying fallback...",
                            base_url,
                            status
                        );
                        last_err = Some(format!(
                            "Rendezvous server {base_url} poll returned HTTP status {status}"
                        ));
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Rendezvous server {} poll request failed ({}), trying fallback...",
                            base_url,
                            e
                        );
                        last_err = Some(format!("Rendezvous server {base_url} poll failed: {e}"));
                    }
                }

                // If we already found connected peers for this workspace, one working server is sufficient
                if any_server_ok && get_active_peer_count(ws_db, our_node_id) > 0 {
                    break;
                }
            }
            Ok(resp) => {
                let status = resp.status();
                tracing::debug!("Rendezvous server {} returned HTTP status {}, trying fallback...", base_url, status);
                last_err = Some(format!(
                    "Rendezvous server {base_url} publish returned HTTP status {status}"
                ));
            }
            Err(e) => {
                tracing::debug!("Rendezvous server {} request failed ({}), trying fallback...", base_url, e);
                last_err = Some(format!("Rendezvous server {base_url} publish failed: {e}"));
            }
        }
    }

    if !any_server_ok {
        return Err(anyhow::anyhow!(
            "{}",
            last_err.unwrap_or_else(|| "No reachable rendezvous servers configured".to_string())
        ));
    }

    Ok(())
}

/// Connect to a discovered peer by Ticket or NodeId and synchronize workspace catalog.
pub(crate) async fn connect_and_sync_discovered_peer(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: &iroh_blobs::store::fs::FsStore,
    ticket_str: &str,
    node_id_str: &str,
) {
    connect_and_sync_discovered_peer_on_topic(endpoint, db, store, ticket_str, node_id_str, None)
        .await;
}

pub(crate) async fn connect_and_sync_discovered_peer_on_topic(
    endpoint: &Endpoint,
    db: &Arc<Database>,
    store: &iroh_blobs::store::fs::FsStore,
    ticket_str: &str,
    node_id_str: &str,
    topic_opt: Option<&str>,
) {
    let canonical_peer = crate::storage::db::to_canonical_node_id(node_id_str);
    let backoff_topic = topic_opt.unwrap_or("lan");
    let expected_id = match node_id_str.parse::<EndpointId>() {
        Ok(id) => id,
        Err(_) => {
            record_dial_failure(backoff_topic, &canonical_peer);
            return;
        }
    };

    let raw_addr = if let Ok(ticket) = ticket_str.parse::<iroh_tickets::endpoint::EndpointTicket>() {
        let addr = EndpointAddr::from(ticket);
        // AUDIT-19: Verify that the parsed EndpointTicket's EndpointId matches the signed peer.node_id
        if addr.id != expected_id {
            tracing::warn!(
                announced = %expected_id,
                ticket_id = %addr.id,
                "Rejected discovered peer ticket whose EndpointId does not match signed node_id"
            );
            record_dial_failure(backoff_topic, &canonical_peer);
            return;
        }
        addr
    } else {
        EndpointAddr::from(expected_id)
    };

    let addr = crate::p2p::network_profile::sanitize_endpoint_addr_async(
        db.clone(),
        raw_addr,
        endpoint.addr().relay_urls().cloned().collect(),
    )
    .await;

    // Connect using swarm sync ALPN with shared cooldown and in-flight deduplication
    match sync_catalog_with_peer_if_due(endpoint, db, Some(store), addr.clone()).await {
        Ok(PeerSyncOutcome::Synced) => {
            clear_dial_failure(backoff_topic, &canonical_peer);
            tracing::info!(peer = %node_id_str, "Successfully auto-connected to peer via swarm rendezvous!");
            // Warm up blobs connection in background for fast file transfers (bounded by timeout, AUDIT-32)
            let bg_ep = endpoint.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    bg_ep.connect(addr, iroh_blobs::ALPN),
                )
                .await;
            });
        }
        Ok(PeerSyncOutcome::SkippedCooldown | PeerSyncOutcome::SkippedInFlight) => {}
        Err(_) => {
            record_dial_failure(backoff_topic, &canonical_peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_derive_rendezvous_topic_open_swarm() {
        let topic1 = derive_rendezvous_topic("");
        let topic2 = derive_rendezvous_topic("   ");
        println!("Topic: {}", topic1);
        assert_eq!(topic1, topic2);
        assert!(topic1.starts_with("p2pstud-"));
        assert_eq!(topic1.len(), 32);
    }

    #[test]
    fn test_derive_rendezvous_topic_private_swarm() {
        let topic_a = derive_rendezvous_topic("course-group-2026");
        let topic_b = derive_rendezvous_topic("different-group-2026");
        let topic_a_repeat = derive_rendezvous_topic("course-group-2026");

        assert_ne!(topic_a, topic_b);
        assert_eq!(topic_a, topic_a_repeat);
        assert_ne!(topic_a, derive_rendezvous_topic(""));
    }

    #[test]
    fn audit_19_announcement_timestamp_bounds_and_overflow() {
        let now = 1_700_000_000u64;
        assert!(is_valid_announcement_timestamp(now, now));
        assert!(is_valid_announcement_timestamp(now - 300, now));
        assert!(!is_valid_announcement_timestamp(now - 301, now));
        assert!(is_valid_announcement_timestamp(now + 60, now));
        assert!(!is_valid_announcement_timestamp(now + 61, now));
        // Overflow check
        assert!(!is_valid_announcement_timestamp(u64::MAX, now));
    }

    #[test]
    fn test_announcement_serialization() {
        let key = SecretKey::generate();
        let ann = RendezvousAnnouncement::sign(
            key.public().to_string(),
            "nodeticketxyz".to_string(),
            1793929935,
            &key,
        );
        assert!(ann.verify());

        let json = serde_json::to_string(&ann).expect("must serialize");
        let parsed: RendezvousAnnouncement = serde_json::from_str(&json).expect("must deserialize");
        assert_eq!(ann, parsed);
        assert!(parsed.verify());
    }

    #[test]
    fn test_ticket_obfuscation_roundtrip() {
        let secret = "my-secret-passphrase";
        let original_ticket = "endpoint-ticket-content-12345";
        let masked = obfuscate_ticket(original_ticket, secret);
        assert_ne!(masked, original_ticket);

        let restored = deobfuscate_ticket(&masked, secret).expect("must restore");
        assert_eq!(restored, original_ticket);
    }

    #[test]
    fn test_get_active_peer_count_includes_peer_versions() {
        use tempfile::TempDir;
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        crate::p2p::sync::clear_active_peers();

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test_count.db")).unwrap();
        let our_id = "our-node-id-123";
        let peer_id = "peer-node-id-456";

        // Initially 0 peers
        assert_eq!(get_active_peer_count(&db, our_id), 0);

        // Record peer version (even when no files are seeded yet)
        crate::storage::blob_tracker::record_peer_version(&db, peer_id, "0.1.30").unwrap();

        // Now must count 1 active peer
        assert_eq!(get_active_peer_count(&db, our_id), 1);
    }

    #[tokio::test]
    async fn test_build_rendezvous_http_client_does_not_follow_redirects() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_clone = Arc::clone(&target_hit);

        let target_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = target_listener.accept().await {
                target_hit_clone.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let location = format!("http://{target_addr}/internal");
        let location_clone = location.clone();

        let redirect_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = redirect_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location_clone}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let client = build_rendezvous_http_client(Duration::from_secs(5))
            .expect("rendezvous HTTP client must build");
        let resp = client
            .get(format!("http://{redirect_addr}/topic"))
            .send()
            .await
            .expect("GET request to local redirect server must succeed");

        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            resp.headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some(location.as_str())
        );
        assert!(
            !target_hit.load(Ordering::SeqCst),
            "rendezvous HTTP client must not follow 302 redirects"
        );

        let _ = redirect_task.await;
        target_task.abort();
    }

    fn make_legacy_v1_announcement(
        key: &SecretKey,
        ticket: &str,
        timestamp: u64,
    ) -> RendezvousAnnouncement {
        let node_id = key.public().to_string();
        let payload_v1 = format!("{node_id}:{ticket}:{timestamp}");
        let sig = key.sign(payload_v1.as_bytes());
        RendezvousAnnouncement {
            node_id,
            ticket: ticket.to_string(),
            timestamp,
            signature: hex::encode(sig.to_bytes()),
        }
    }

    fn make_legacy_v1_open_ticket(ticket: &str) -> String {
        let key = iroh_blobs::Hash::new(b"p2pstud-open-ticket-v1");
        let key_bytes = key.as_bytes();
        let masked: Vec<u8> = ticket
            .as_bytes()
            .iter()
            .enumerate()
            .map(|(i, &b)| b ^ key_bytes[i % key_bytes.len()])
            .collect();
        hex::encode(masked)
    }

    fn make_legacy_v2_blake3_ticket(ticket: &str, secret: &str) -> String {
        let master = derive_swarm_master_key(secret);
        let enc_key = blake3::derive_key("p2pstud-ticket-enc-v3", &*master);
        let mac_key = blake3::derive_key("p2pstud-ticket-mac-v3", &*master);
        let nonce = [0x42u8; 24];
        let mut keystream = vec![0u8; ticket.len()];
        let mut xof = blake3::Hasher::new_keyed(&enc_key);
        xof.update(&nonce);
        xof.finalize_xof().fill(&mut keystream);
        let ciphertext: Vec<u8> = ticket
            .as_bytes()
            .iter()
            .zip(keystream.iter())
            .map(|(&p, &k)| p ^ k)
            .collect();
        let mut mac = blake3::Hasher::new_keyed(&mac_key);
        mac.update(&nonce);
        mac.update(&ciphertext);
        let tag = mac.finalize();
        let mut out = Vec::with_capacity(24 + ciphertext.len() + 32);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        out.extend_from_slice(tag.as_bytes());
        format!("v2:{}", hex::encode(out))
    }

    #[test]
    fn test_verify_for_topic_compat_v2_binding_and_cross_topic_replay_rejection() {
        let key = SecretKey::generate();
        let topic_a = derive_rendezvous_topic("course-alpha");
        let topic_b = derive_rendezvous_topic("course-beta");
        let ann = RendezvousAnnouncement::sign_for_topic(
            key.public().to_string(),
            "v3:deadbeef".to_string(),
            1_700_000_000,
            &topic_a,
            &key,
        );

        // Valid on the signed topic for both private and open compat flags
        assert!(ann.verify_for_topic_compat(&topic_a, false));
        assert!(ann.verify_for_topic_compat(&topic_a, true));

        // Cross-topic replay must be rejected even if legacy open v1 fallback is enabled
        assert!(!ann.verify_for_topic_compat(&topic_b, false));
        assert!(!ann.verify_for_topic_compat(&topic_b, true));

        // Tampered fields must fail
        let mut tampered_ticket = ann.clone();
        tampered_ticket.ticket = "v3:cafebabe".to_string();
        assert!(!tampered_ticket.verify_for_topic_compat(&topic_a, true));

        let mut tampered_ts = ann.clone();
        tampered_ts.timestamp += 1;
        assert!(!tampered_ts.verify_for_topic_compat(&topic_a, true));

        // Malformed node_id or signature must fail
        let mut bad_node = ann.clone();
        bad_node.node_id = "not-a-public-key".to_string();
        assert!(!bad_node.verify_for_topic_compat(&topic_a, true));

        let mut short_sig = ann.clone();
        short_sig.signature = "deadbeef".to_string();
        assert!(!short_sig.verify_for_topic_compat(&topic_a, true));

        let mut non_hex_sig = ann;
        non_hex_sig.signature = "zzzz".to_string();
        assert!(!non_hex_sig.verify_for_topic_compat(&topic_a, true));
    }

    #[test]
    fn test_verify_for_topic_compat_v1_open_fallback_and_private_rejection() {
        let key = SecretKey::generate();
        let open_topic = derive_rendezvous_topic("");
        let private_topic = derive_rendezvous_topic("private-study-group");
        let legacy_ann = make_legacy_v1_announcement(&key, "legacy-ticket-abc", 1_700_000_123);

        // Open swarm allows legacy v1 signatures for <= v0.1.61 peer compatibility
        assert!(legacy_ann.verify_for_topic_compat(&open_topic, true));

        // Private swarm strictly rejects legacy v1 signatures
        assert!(!legacy_ann.verify_for_topic_compat(&private_topic, false));
        assert!(!legacy_ann.verify_for_topic(&private_topic));
    }

    #[test]
    fn test_deobfuscate_ticket_v3_xchacha20poly1305_and_legacy_rejection() {
        let original = "endpoint-ticket-test-payload-0123456789";

        // v3 XChaCha20-Poly1305 works on both open swarm (empty / whitespace secret) and private swarm
        let v3_open = obfuscate_ticket(original, "");
        assert!(v3_open.starts_with("v3:"));
        assert_eq!(deobfuscate_ticket(&v3_open, ""), Some(original.to_string()));
        assert_eq!(deobfuscate_ticket(&v3_open, "   "), Some(original.to_string()));
        assert_eq!(deobfuscate_ticket(&v3_open, "wrong-secret"), None);

        let v3_priv = obfuscate_ticket(original, "my-private-secret");
        assert!(v3_priv.starts_with("v3:"));
        assert_eq!(
            deobfuscate_ticket(&v3_priv, "my-private-secret"),
            Some(original.to_string())
        );
        assert_eq!(deobfuscate_ticket(&v3_priv, "other-secret"), None);
        assert_eq!(deobfuscate_ticket(&v3_priv, ""), None);

        // Randomized 24-byte XNonce produces distinct ciphertexts for identical plaintext
        let v3_priv_second = obfuscate_ticket(original, "my-private-secret");
        assert_ne!(v3_priv, v3_priv_second);

        // Tampered v3 ciphertext / Poly1305 tag / nonce must be rejected
        let mut raw = hex::decode(v3_priv.strip_prefix("v3:").unwrap()).unwrap();
        let last_idx = raw.len() - 1;
        raw[last_idx] ^= 0x01;
        let tampered_tag = format!("v3:{}", hex::encode(&raw));
        assert_eq!(deobfuscate_ticket(&tampered_tag, "my-private-secret"), None);

        raw[last_idx] ^= 0x01;
        raw[0] ^= 0x80;
        let tampered_nonce = format!("v3:{}", hex::encode(&raw));
        assert_eq!(deobfuscate_ticket(&tampered_nonce, "my-private-secret"), None);

        // Truncated v3 payload (< 24-byte nonce + 16-byte Poly1305 tag) must be rejected
        assert_eq!(deobfuscate_ticket("v3:00112233", "my-private-secret"), None);
        assert_eq!(deobfuscate_ticket("v3:00112233", ""), None);

        // Clean v0.4.0 cutover: legacy v2 BLAKE3-XOF tickets must be rejected on both open and private swarms
        let v2_open = make_legacy_v2_blake3_ticket(original, "");
        let v2_priv = make_legacy_v2_blake3_ticket(original, "my-private-secret");
        assert!(v2_open.starts_with("v2:"));
        assert!(v2_priv.starts_with("v2:"));
        assert_eq!(deobfuscate_ticket(&v2_open, ""), None);
        assert_eq!(deobfuscate_ticket(&v2_priv, "my-private-secret"), None);

        // Clean v0.4.0 cutover: legacy v1 XOR tickets must also be rejected on both open and private swarms
        let v1_ticket = make_legacy_v1_open_ticket(original);
        assert!(!v1_ticket.starts_with("v3:"));
        assert_eq!(deobfuscate_ticket(&v1_ticket, ""), None);
        assert_eq!(deobfuscate_ticket(&v1_ticket, "  \t "), None);
        assert_eq!(deobfuscate_ticket(&v1_ticket, "my-private-secret"), None);
    }

    #[test]
    fn test_ntfy_poll_line_valid_message_with_extra_fields() {
        let key = SecretKey::generate();
        let topic = derive_rendezvous_topic("course-2026");
        let ann = RendezvousAnnouncement::sign_for_topic(
            key.public().to_string(),
            obfuscate_ticket("endpoint-ticket-xyz", "course-2026"),
            1_700_000_000,
            &topic,
            &key,
        );
        let ann_json = serde_json::to_string(&ann).expect("must serialize announcement");
        let ntfy_line = serde_json::json!({
            "id": "abc123def456",
            "time": 1_700_000_000u64,
            "expires": 1_700_043_200u64,
            "event": "message",
            "topic": topic,
            "title": "p2pstud-peer",
            "tags": ["peer"],
            "message": ann_json,
        })
        .to_string();

        let parsed: NtfyPollLine =
            serde_json::from_str(&ntfy_line).expect("valid ntfy message line must parse");
        assert_eq!(parsed.event.as_deref(), Some("message"));
        let msg = parsed.message.as_deref().expect("message field must be present");
        let parsed_ann: RendezvousAnnouncement =
            serde_json::from_str(msg).expect("nested announcement must deserialize");
        assert_eq!(parsed_ann, ann);
        assert!(parsed_ann.verify_for_topic(&topic));
    }

    #[test]
    fn test_ntfy_poll_line_non_message_and_missing_fields() {
        for line in [
            r#"{"id":"1","time":1700000000,"event":"open","topic":"p2pstud-test"}"#,
            r#"{"id":"2","time":1700000000,"event":"keepalive","topic":"p2pstud-test"}"#,
            r#"{"id":"3","time":1700000000,"topic":"p2pstud-test"}"#,
        ] {
            let parsed: NtfyPollLine =
                serde_json::from_str(line).expect("valid JSON line should parse into NtfyPollLine");
            assert_ne!(parsed.event.as_deref(), Some("message"));
        }

        // Message event with missing or null message field must deserialize cleanly with None
        for line in [
            r#"{"event":"message","time":1700000000}"#,
            r#"{"event":"message","message":null}"#,
        ] {
            let parsed: NtfyPollLine = serde_json::from_str(line)
                .expect("message event without string message should parse with None");
            assert_eq!(parsed.event.as_deref(), Some("message"));
            assert!(parsed.message.is_none());
        }
    }

    #[test]
    fn test_ntfy_poll_line_malformed_and_wrong_types() {
        for bad_line in [
            "not json at all",
            "{unclosed",
            "[]",
            r#"{"event":123,"message":"hello"}"#,
            r#"{"event":"message","message":{"nested":true}}"#,
            r#"{"event":"message","message":42}"#,
        ] {
            assert!(
                serde_json::from_str::<NtfyPollLine>(bad_line).is_err(),
                "expected parse error for input: {bad_line}"
            );
        }
    }

    #[test]
    fn test_ntfy_poll_line_handles_deeply_nested_raw_value_payloads_safely() {
        // Regression test for RUSTSEC-2026-0650: deeply nested $serde_json::private::RawValue
        // payloads must not overflow the stack.
        let depth = 4096;
        let open = r#"{"$serde_json::private::RawValue":"#.repeat(depth);
        let close = "}".repeat(depth);
        let top_level_payload = format!("{open}0{close}");

        // With serde_json 1.0.157+, Value enforces the recursion limit instead of overflowing the stack.
        assert!(
            serde_json::from_str::<serde_json::Value>(&top_level_payload).is_err(),
            "deeply nested RawValue payload must return an error for serde_json::Value on 1.0.157+"
        );

        // NtfyPollLine skips unknown fields iteratively (no recursion) and must either error or
        // produce a non-message line that run_rendezvous_cycle skips without panicking.
        if let Ok(parsed) = serde_json::from_str::<NtfyPollLine>(&top_level_payload) {
            assert_ne!(parsed.event.as_deref(), Some("message"));
            assert!(parsed.message.is_none());
        }

        // Deeply nested RawValue in the typed `message` field must be rejected as a type error.
        let nested_in_message_field =
            format!(r#"{{"event":"message","message":{top_level_payload}}}"#);
        assert!(
            serde_json::from_str::<NtfyPollLine>(&nested_in_message_field).is_err(),
            "deeply nested RawValue in typed message field must return a parse error"
        );

        // Deeply nested RawValue in an unknown metadata field must not panic or overflow the stack.
        let nested_in_unknown_field =
            format!(r#"{{"event":"message","message":"{{}}","extra":{top_level_payload}}}"#);
        if let Ok(parsed) = serde_json::from_str::<NtfyPollLine>(&nested_in_unknown_field) {
            assert_eq!(parsed.event.as_deref(), Some("message"));
            let msg = parsed.message.as_deref().unwrap_or_default();
            assert!(serde_json::from_str::<RendezvousAnnouncement>(msg).is_err());
        }
    }

    #[test]
    fn vuln_01_argon2id_master_key_open_bypass_and_private_topic_changes() {
        // Open swarm bypasses Argon2id and keeps v1 open topic hash.
        let expected_open_hex = iroh_blobs::Hash::new(b"p2pstud-open-swarm-topic-v1").to_hex();
        assert_eq!(
            derive_rendezvous_topic(""),
            format!("p2pstud-{}", &expected_open_hex[..24])
        );

        // Private swarm uses Argon2id-derived topic (differs from legacy v1 blake3 hash).
        let secret = "course-group-2026";
        let legacy_priv_hex =
            iroh_blobs::Hash::new(format!("p2pstud-private-swarm-v1:{secret}").as_bytes()).to_hex();
        let legacy_topic = format!("p2pstud-{}", &legacy_priv_hex[..24]);
        let v3_topic = derive_rendezvous_topic(secret);
        assert_ne!(v3_topic, legacy_topic);
        assert!(v3_topic.starts_with("p2pstud-"));
        assert_eq!(v3_topic.len(), 32);

        // Ticket encryption using cached Argon2id master key round-trips cleanly.
        let ct = obfuscate_ticket("ticket-v3-payload", secret);
        assert_eq!(
            deobfuscate_ticket(&ct, secret).as_deref(),
            Some("ticket-v3-payload")
        );
    }

    #[test]
    fn vuln_02_dial_failure_backoff_ttl_cap_and_eviction() {
        let t0 = std::time::Instant::now();
        let mut map = std::collections::HashMap::new();

        let key_bad = backoff_key("topic-a", "peer-bad");
        record_dial_failure_at(&mut map, key_bad.clone(), t0);
        assert!(is_peer_in_dial_backoff_at(&map, &key_bad, t0));
        assert!(is_peer_in_dial_backoff_at(
            &map,
            &key_bad,
            t0 + Duration::from_secs(119)
        ));
        assert!(!is_peer_in_dial_backoff_at(
            &map,
            &key_bad,
            t0 + Duration::from_secs(120)
        ));

        // Different topic has independent backoff key.
        assert!(!is_peer_in_dial_backoff_at(
            &map,
            &backoff_key("topic-b", "peer-bad"),
            t0
        ));

        // Fill up to MAX_DIAL_FAIL_BACKOFF_ENTRIES with active entries: existing active backoff
        // is NOT evicted by a flood of new failing peers.
        for i in 0..MAX_DIAL_FAIL_BACKOFF_ENTRIES + 20 {
            record_dial_failure_at(
                &mut map,
                backoff_key("topic-a", &format!("active-{i}")),
                t0 + Duration::from_secs(10),
            );
        }
        assert_eq!(map.len(), MAX_DIAL_FAIL_BACKOFF_ENTRIES);
        assert!(map.contains_key(&key_bad));

        // Inserting after expiry evicts expired entries cleanly.
        let key_fresh = backoff_key("topic-a", "fresh-peer");
        record_dial_failure_at(&mut map, key_fresh.clone(), t0 + Duration::from_secs(140));
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&key_fresh));
    }

    #[test]
    fn todo_rolling_tail_buffer_preserves_newest_lines_after_flood() {
        let mut buf = Vec::new();
        let mut truncated = false;
        let stale_chunk = format!("{}\n", "X".repeat(200));
        for _ in 0..10 {
            append_rolling_tail(&mut buf, stale_chunk.as_bytes(), 256, &mut truncated);
        }
        let fresh = "{\"event\":\"message\",\"message\":\"fresh\"}\n";
        append_rolling_tail(&mut buf, fresh.as_bytes(), 256, &mut truncated);
        let result = finalize_rolling_tail(buf, truncated);
        assert!(result.ends_with(fresh));
        assert!(result.lines().all(|l| l.starts_with("{\"event\"") || l.starts_with('X')));
        // Truncated leading partial line must be dropped so first line is complete.
        let first = result.lines().next().unwrap();
        assert!(first == "X".repeat(200) || first == fresh.trim_end());
    }

    #[test]
    fn todo_private_wire_payload_uses_single_v3_envelope_and_rejects_legacy_v2() {
        let key = SecretKey::generate();
        let node_id = key.public().to_string();
        let secret = "course-group-2026";
        let topic = derive_rendezvous_topic(secret);
        let now = 1_700_000_000u64;
        // Large ticket that would exceed ntfy's 4096-byte limit under double-hex encoding.
        let large_ticket = format!("endpoint{}", "a".repeat(900));

        let wire = build_rendezvous_wire_payload(
            node_id.clone(),
            &large_ticket,
            now,
            &topic,
            secret,
            &key,
        )
        .unwrap();
        assert!(wire.starts_with("v3:"));
        assert!(!wire.contains(&node_id));
        assert!(
            wire.len() < 4096,
            "single-layer private envelope must fit under ntfy 4096-byte limit (got {})",
            wire.len()
        );

        let (decoded, restored_ticket) =
            decode_rendezvous_announcement(&wire, secret, &topic).expect("must decode");
        assert_eq!(decoded.node_id, node_id);
        assert_eq!(restored_ticket, large_ticket);

        // Clean v0.4.0 cutover: legacy outer v2: private envelope must be rejected.
        let legacy_ann =
            RendezvousAnnouncement::sign_for_topic(node_id, large_ticket, now, &topic, &key);
        let legacy_wire =
            make_legacy_v2_blake3_ticket(&serde_json::to_string(&legacy_ann).unwrap(), secret);
        assert!(decode_rendezvous_announcement(&legacy_wire, secret, &topic).is_none());
    }

    #[test]
    fn open_swarm_rejects_legacy_v2_and_v1_signatures() {
        let key = SecretKey::generate();
        let node_id = key.public().to_string();
        let open_topic = derive_rendezvous_topic("");
        let now = 1_700_000_000u64;
        let masked_ticket = obfuscate_ticket("open-ticket", "");

        // Legacy v2 signature on open swarm must be rejected when ALLOW_LEGACY_OPEN_SIGNATURES is false.
        let v2_payload = format!("p2pstud-rendezvous-v2:{open_topic}:{node_id}:{masked_ticket}:{now}");
        let v2_ann = RendezvousAnnouncement {
            node_id: node_id.clone(),
            ticket: masked_ticket.clone(),
            timestamp: now,
            signature: hex::encode(key.sign(v2_payload.as_bytes()).to_bytes()),
        };
        let v2_json = serde_json::to_string(&v2_ann).unwrap();
        assert!(decode_rendezvous_announcement(&v2_json, "", &open_topic).is_none());

        // Legacy v1 signature on open swarm must also be rejected.
        let v1_ann = make_legacy_v1_announcement(&key, &masked_ticket, now);
        let v1_json = serde_json::to_string(&v1_ann).unwrap();
        assert!(decode_rendezvous_announcement(&v1_json, "", &open_topic).is_none());

        // Valid v3 channel-separated signature on open swarm succeeds.
        let v3_ann = RendezvousAnnouncement::sign_for_topic(
            node_id,
            masked_ticket,
            now,
            &open_topic,
            &key,
        );
        let v3_json = serde_json::to_string(&v3_ann).unwrap();
        let (_, restored) =
            decode_rendezvous_announcement(&v3_json, "", &open_topic).expect("v3 must succeed");
        assert_eq!(restored, "open-ticket");
    }

    #[test]
    fn todo_select_poll_peers_reservoir_caps_and_deduplicates_before_sampling() {
        let now = 1_700_000_000u64;
        let open_topic = derive_rendezvous_topic("");
        let our_sk = SecretKey::generate();
        let our_id = our_sk.public().to_string();

        let mut lines = Vec::new();
        for i in 0..60 {
            let sk = SecretKey::generate();
            let nid = sk.public().to_string();
            let ticket = obfuscate_ticket(&format!("t-{i}"), "");
            let ann = RendezvousAnnouncement::sign_for_topic(nid, ticket, now, &open_topic, &sk);
            let msg = serde_json::to_string(&ann).unwrap();
            lines.push(
                serde_json::json!({"event": "message", "message": msg}).to_string(),
            );
        }
        // Add self announcement (case-insensitive / canonical check) and an invalid signature.
        let self_ann = RendezvousAnnouncement::sign_for_topic(
            our_id.clone(),
            obfuscate_ticket("self", ""),
            now,
            &open_topic,
            &our_sk,
        );
        lines.push(
            serde_json::json!({"event": "message", "message": serde_json::to_string(&self_ann).unwrap()})
                .to_string(),
        );
        let mut forged = self_ann.clone();
        forged.node_id = SecretKey::generate().public().to_string();
        lines.push(
            serde_json::json!({"event": "message", "message": serde_json::to_string(&forged).unwrap()})
                .to_string(),
        );

        let text = lines.join("\n");
        let mut seen = HashSet::new();
        let picked = select_poll_peers_for_dial(&text, "", &open_topic, &our_id, now, &mut seen, 32);
        assert_eq!(picked.len(), 32);
        assert!(picked.iter().all(|(_, id)| id != &our_id));
        assert_eq!(seen.len(), 60);
    }

    #[test]
    fn vuln_03_channel_separated_length_prefixed_signing_and_envelope_roundtrip() {
        // Length-prefixing prevents concatenation/delimiter ambiguity.
        let b1 = build_announcement_signing_bytes("ch", "a:b", "c", "t", 1);
        let b2 = build_announcement_signing_bytes("ch", "a", "b:c", "t", 1);
        assert_ne!(b1, b2);

        let key = SecretKey::generate();
        let node_id = key.public().to_string();
        let secret = "my-secret-passphrase";
        let topic = derive_rendezvous_topic(secret);
        let masked_ticket = obfuscate_ticket("endpoint-ticket-123", secret);

        // Rendezvous announcement rejected on LAN channel and vice versa.
        let wan_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_RENDEZVOUS_V3,
            node_id.clone(),
            masked_ticket.clone(),
            1_700_000_000,
            &topic,
            &key,
        );
        assert!(wan_ann.verify_for_channel(CHANNEL_RENDEZVOUS_V3, &topic, false));
        assert!(!wan_ann.verify_for_channel(CHANNEL_LAN_V3, &topic, false));
        assert!(!wan_ann.verify_for_channel(CHANNEL_LAN_V3, &topic, true));

        let lan_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            node_id.clone(),
            masked_ticket,
            1_700_000_000,
            &topic,
            &key,
        );
        assert!(lan_ann.verify_for_channel(CHANNEL_LAN_V3, &topic, false));
        assert!(!lan_ann.verify_for_channel(CHANNEL_RENDEZVOUS_V3, &topic, false));
        assert!(!lan_ann.verify_for_channel(CHANNEL_RENDEZVOUS_V3, &topic, true));

        // Full private envelope hides node_id from cleartext and decrypts back cleanly.
        let raw_json = serde_json::to_string(&wan_ann).unwrap();
        let envelope = obfuscate_ticket(&raw_json, secret);
        assert!(envelope.starts_with("v3:"));
        assert!(!envelope.contains(&node_id));
        assert_eq!(deobfuscate_ticket(&envelope, "wrong-secret"), None);
        let decrypted = deobfuscate_ticket(&envelope, secret).unwrap();
        let parsed: RendezvousAnnouncement = serde_json::from_str(&decrypted).unwrap();
        assert_eq!(parsed, wan_ann);
    }

    #[tokio::test]
    async fn vuln_04_safe_dns_resolver_rejects_localhost_resolving_to_loopback() {
        use reqwest::dns::Resolve;
        let resolver = SafeDnsResolver;
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let res = resolver.resolve(name).await;
        assert!(res.is_err(), "SafeDnsResolver must reject localhost resolving to loopback");
    }

    #[test]
    fn test_resolve_rendezvous_servers_isolated_per_workspace() {
        use tempfile::TempDir;

        let dir_a = TempDir::new().unwrap();
        let dir_b = TempDir::new().unwrap();
        let dir_default = TempDir::new().unwrap();
        let dir_blank = TempDir::new().unwrap();

        let ws_custom_a = Database::open(dir_a.path()).unwrap();
        let ws_custom_b = Database::open(dir_b.path()).unwrap();
        let ws_default = Database::open(dir_default.path()).unwrap();
        let ws_blank = Database::open(dir_blank.path()).unwrap();

        ws_custom_a
            .set_setting("rendezvous_url", "  https://ntfy-a.example.org/  ")
            .unwrap();
        ws_custom_b
            .set_setting("rendezvous_url", "https://ntfy-b.example.org")
            .unwrap();
        ws_blank.set_setting("rendezvous_url", "   ").unwrap();

        let expected_defaults: Vec<String> = DEFAULT_RENDEZVOUS_SERVERS
            .iter()
            .map(|&s| s.to_string())
            .collect();

        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_custom_a),
            vec!["https://ntfy-a.example.org/".to_string()]
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_custom_b),
            vec!["https://ntfy-b.example.org".to_string()]
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_default),
            expected_defaults
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_blank),
            expected_defaults
        );
    }

    #[test]
    fn test_resolve_rendezvous_servers_rejects_unsafe_urls_per_workspace() {
        use tempfile::TempDir;

        let dir_valid = TempDir::new().unwrap();
        let dir_http = TempDir::new().unwrap();
        let dir_loopback = TempDir::new().unwrap();
        let dir_non_443 = TempDir::new().unwrap();

        let ws_valid = Database::open(dir_valid.path()).unwrap();
        let ws_http = Database::open(dir_http.path()).unwrap();
        let ws_loopback = Database::open(dir_loopback.path()).unwrap();
        let ws_non_443 = Database::open(dir_non_443.path()).unwrap();

        ws_valid
            .set_setting("rendezvous_url", "https://rendezvous.example.org")
            .unwrap();
        ws_http
            .set_setting("rendezvous_url", "http://rendezvous.example.org")
            .unwrap();
        ws_loopback
            .set_setting("rendezvous_url", "https://127.0.0.1/ntfy")
            .unwrap();
        ws_non_443
            .set_setting("rendezvous_url", "https://rendezvous.example.org:8443")
            .unwrap();

        let expected_defaults: Vec<String> = DEFAULT_RENDEZVOUS_SERVERS
            .iter()
            .map(|&s| s.to_string())
            .collect();

        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_valid),
            vec!["https://rendezvous.example.org".to_string()]
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_http),
            expected_defaults
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_loopback),
            expected_defaults
        );
        assert_eq!(
            resolve_rendezvous_servers_for_workspace(&ws_non_443),
            expected_defaults
        );
    }

    #[tokio::test]
    async fn rendezvous_cycle_propagates_error_when_all_servers_fail_and_succeeds_on_fallback() {
        use iroh::endpoint::presets;
        use tempfile::TempDir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn spawn_status_server(status_line: &'static str, max_requests: usize) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                for _ in 0..max_requests {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("rdv.db")).unwrap());
        let store = iroh_blobs::store::fs::FsStore::load(dir.path().join("blobs"))
            .await
            .unwrap();
        let sk = SecretKey::generate();
        let ep = Endpoint::builder(presets::N0)
            .secret_key(sk.clone())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let our_id = ep.id().to_string();
        let our_ticket = iroh_tickets::endpoint::EndpointTicket::new(ep.addr()).to_string();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let client = build_rendezvous_http_client(Duration::from_secs(5)).unwrap();

        // 1. All servers returning 429 / 503 must return Err so start_swarm_rendezvous backs off.
        let srv_429 = spawn_status_server("429 Too Many Requests", 1).await;
        let srv_503 = spawn_status_server("503 Service Unavailable", 1).await;
        let err = run_rendezvous_cycle_against_servers(
            &client,
            &ep,
            &sk,
            &db,
            "",
            &our_id,
            &our_ticket,
            now,
            &store,
            &[srv_429, srv_503],
        )
        .await
        .expect_err("all-failing rendezvous servers must return Err to trigger exponential backoff");
        assert!(
            err.to_string().contains("503"),
            "error should report last server failure status, got: {err}"
        );

        // 2. Empty server list must return Err instead of silently succeeding.
        assert!(
            run_rendezvous_cycle_against_servers(
                &client,
                &ep,
                &sk,
                &db,
                "",
                &our_id,
                &our_ticket,
                now,
                &store,
                &[],
            )
            .await
            .is_err()
        );

        // 3. Fallback server returning 200 OK for publish + poll succeeds despite earlier 503.
        let srv_503_first = spawn_status_server("503 Service Unavailable", 1).await;
        let srv_ok = spawn_status_server("200 OK", 2).await;
        run_rendezvous_cycle_against_servers(
            &client,
            &ep,
            &sk,
            &db,
            "",
            &our_id,
            &our_ticket,
            now,
            &store,
            &[srv_503_first, srv_ok],
        )
        .await
        .expect("fallback 200 OK server must complete rendezvous cycle");
    }
}
