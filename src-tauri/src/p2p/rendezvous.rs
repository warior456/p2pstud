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

impl RendezvousAnnouncement {
    /// Create and cryptographically sign a rendezvous announcement with explicit domain/topic separation (AUDIT-60).
    pub fn sign_for_topic(
        node_id: String,
        ticket: String,
        timestamp: u64,
        topic: &str,
        secret_key: &SecretKey,
    ) -> Self {
        let payload = format!("p2pstud-rendezvous-v2:{topic}:{node_id}:{ticket}:{timestamp}");
        let sig = secret_key.sign(payload.as_bytes());
        let signature = hex::encode(sig.to_bytes());
        Self {
            node_id,
            ticket,
            timestamp,
            signature,
        }
    }

    /// Create and cryptographically sign a rendezvous announcement (default domain).
    pub fn sign(node_id: String, ticket: String, timestamp: u64, secret_key: &SecretKey) -> Self {
        Self::sign_for_topic(node_id, ticket, timestamp, "default", secret_key)
    }

    /// Verify the Ed25519 signature of the announcing node bound to `topic` (VULN-04, AUDIT-60).
    /// Also accepts legacy v1 signature format ONLY when `allow_legacy_open_v1` is true (public open swarm).
    pub fn verify_for_topic_compat(&self, topic: &str, allow_legacy_open_v1: bool) -> bool {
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
        let payload_v2 = format!(
            "p2pstud-rendezvous-v2:{}:{}:{}:{}",
            topic, self.node_id, self.ticket, self.timestamp
        );
        if pk.verify(payload_v2.as_bytes(), &sig).is_ok() {
            return true;
        }
        if allow_legacy_open_v1 {
            let payload_v1 = format!("{}:{}:{}", self.node_id, self.ticket, self.timestamp);
            return pk.verify(payload_v1.as_bytes(), &sig).is_ok();
        }
        false
    }

    /// Verify the Ed25519 signature of the announcing node bound to `topic` (strict v2).
    pub fn verify_for_topic(&self, topic: &str) -> bool {
        self.verify_for_topic_compat(topic, false)
    }

    /// Verify the Ed25519 signature of the announcing node (default domain).
    pub fn verify(&self) -> bool {
        self.verify_for_topic("default")
    }
}

/// Derive stretched encryption and MAC keys from the swarm secret using iterated BLAKE3 KDF (AUDIT-42).
fn derive_ticket_keys(secret: &str) -> ([u8; 32], [u8; 32]) {
    let clean = secret.trim();
    let mut state = blake3::derive_key("p2pstud-ticket-kdf-v2", clean.as_bytes());
    // Iterated key stretching raises offline dictionary brute-force cost on weak passphrases.
    for round in 0u32..4096 {
        let mut h = blake3::Hasher::new_keyed(&state);
        h.update(&round.to_le_bytes());
        h.update(clean.as_bytes());
        state = *h.finalize().as_bytes();
    }
    let enc_key = blake3::derive_key("p2pstud-ticket-enc-v2", &state);
    let mac_key = blake3::derive_key("p2pstud-ticket-mac-v2", &state);
    (enc_key, mac_key)
}

/// Authenticated encryption for ticket payloads using per-announcement 24-byte CSPRNG nonce,
/// BLAKE3-XOF stream cipher, and Encrypt-then-MAC keyed BLAKE3 tag (AUDIT-42).
pub fn obfuscate_ticket(ticket: &str, secret: &str) -> String {
    let (enc_key, mac_key) = derive_ticket_keys(secret);
    // 24-byte CSPRNG nonce from OS entropy via SecretKey::generate()
    let raw_rand = SecretKey::generate().to_bytes();
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&raw_rand[..24]);

    let plaintext = ticket.as_bytes();
    let mut keystream = vec![0u8; plaintext.len()];
    let mut xof = blake3::Hasher::new_keyed(&enc_key);
    xof.update(&nonce);
    xof.finalize_xof().fill(&mut keystream);

    let ciphertext: Vec<u8> = plaintext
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

/// Decrypt and authenticate a ticket payload (AUDIT-42).
/// Private swarms strictly require `v2:` authenticated encryption.
/// On the public open swarm (`secret.trim().is_empty()`), legacy v1 XOR tickets are accepted
/// during transition so <= v0.1.61 open-swarm peers remain discoverable.
pub fn deobfuscate_ticket(encoded: &str, secret: &str) -> Option<String> {
    if let Some(hex_part) = encoded.strip_prefix("v2:") {
        let raw = hex::decode(hex_part).ok()?;
        if raw.len() < 24 + 32 {
            return None;
        }
        let (nonce, rest) = raw.split_at(24);
        let (ciphertext, tag_slice) = rest.split_at(rest.len() - 32);
        let mut tag_arr = [0u8; 32];
        tag_arr.copy_from_slice(tag_slice);
        let expected_tag = blake3::Hash::from_bytes(tag_arr);

        let (enc_key, mac_key) = derive_ticket_keys(secret);
        let mut mac = blake3::Hasher::new_keyed(&mac_key);
        mac.update(nonce);
        mac.update(ciphertext);
        let computed_tag = mac.finalize();
        // blake3::Hash PartialEq is constant-time.
        if computed_tag != expected_tag {
            return None;
        }

        let mut keystream = vec![0u8; ciphertext.len()];
        let mut xof = blake3::Hasher::new_keyed(&enc_key);
        xof.update(nonce);
        xof.finalize_xof().fill(&mut keystream);

        let plaintext: Vec<u8> = ciphertext
            .iter()
            .zip(keystream.iter())
            .map(|(&c, &k)| c ^ k)
            .collect();
        return String::from_utf8(plaintext).ok();
    }

    // Legacy v1 compatibility ONLY for public open swarm (never for private swarms)
    if secret.trim().is_empty() {
        let masked = hex::decode(encoded).ok()?;
        let key = iroh_blobs::Hash::new(b"p2pstud-open-ticket-v1");
        let key_bytes = key.as_bytes();
        let bytes: Vec<u8> = masked
            .iter()
            .enumerate()
            .map(|(i, &b)| b ^ key_bytes[i % key_bytes.len()])
            .collect();
        return String::from_utf8(bytes).ok();
    }

    None
}

/// Derive a deterministic, opaque rendezvous topic string from the swarm passphrase.
///
/// If no secret is configured (default open network), derives a consistent open topic.
/// If a private passphrase is set, derives a unique BLAKE3-hashed topic known only
/// to students who possess that exact passphrase.
pub fn derive_rendezvous_topic(swarm_secret: &str) -> String {
    let clean = swarm_secret.trim();
    let input = if clean.is_empty() {
        "p2pstud-open-swarm-topic-v1".to_string()
    } else {
        format!("p2pstud-private-swarm-v1:{clean}")
    };

    let hash = iroh_blobs::Hash::new(input.as_bytes());
    let hex = hash.to_hex();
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
    let in_memory = crate::p2p::sync::get_active_peer_ids()
        .iter()
        .filter(|id| id.to_string() != our_node_id)
        .count();
    (count.max(0) as usize).max(in_memory)
}

/// Build a hardened HTTP client for rendezvous calls with redirects disabled.
pub fn build_rendezvous_http_client(
    timeout: Duration,
) -> std::result::Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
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

        loop {
            // Adaptive interval: 15s when searching (0 peers), 60s when peers are connected
            let peer_count = get_active_peer_count(&db, &our_node_id);
            let next_delay = if peer_count == 0 {
                Duration::from_secs(15)
            } else {
                Duration::from_secs(60)
            };

            if let Err(e) = run_rendezvous_cycle(&client, &endpoint, &secret_key, &db, &store).await {
                tracing::debug!("Swarm rendezvous cycle notice: {e}");
            }

            tokio::time::sleep(next_delay).await;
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

/// Read an HTTP response body up to `max_bytes` to prevent memory exhaustion (AUDIT-19).
async fn read_response_text_capped(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

pub const DEFAULT_RENDEZVOUS_SERVERS: &[&str] = &[
    "https://ntfy.tedomum.fr",
    "https://ntfy.adminforge.de",
    "https://ntfy.sh",
];

/// Execute a single rendezvous cycle: publish presence and dial discovered peers.
pub async fn run_rendezvous_cycle(
    client: &reqwest::Client,
    endpoint: &Endpoint,
    secret_key: &SecretKey,
    db: &Arc<Database>,
    store: &iroh_blobs::store::fs::FsStore,
) -> Result<()> {
    // 1. Determine candidate rendezvous server URLs (AUDIT-45: enforce https:// & non-private host)
    let custom_server = db.get_setting("rendezvous_url").unwrap_or_default();
    let servers: Vec<&str> = match custom_server.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => {
            if let Err(e) = crate::p2p::relay::validate_https_remote_url(s) {
                tracing::warn!("Ignoring unsafe custom rendezvous_url: {e}");
                DEFAULT_RENDEZVOUS_SERVERS.to_vec()
            } else {
                vec![s]
            }
        }
        _ => DEFAULT_RENDEZVOUS_SERVERS.to_vec(),
    };

    // 2. Derive topic name from current swarm secret
    let secret = db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    let topic = derive_rendezvous_topic(&secret);

    // 3. Prepare our signed & authenticated-encrypted announcement (VULN-04, AUDIT-42, AUDIT-60)
    let our_node_id = endpoint.id().to_string();
    let our_addr = crate::p2p::network_profile::get_sanitized_our_addr(endpoint, db);
    let our_ticket = iroh_tickets::endpoint::EndpointTicket::new(our_addr).to_string();
    let masked_ticket = obfuscate_ticket(&our_ticket, &secret);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let announcement = RendezvousAnnouncement::sign_for_topic(
        our_node_id.clone(),
        masked_ticket,
        now,
        &topic,
        secret_key,
    );
    let payload = serde_json::to_string(&announcement)?;

    let mut dials_attempted = 0usize;
    let mut seen_peers: HashSet<String> = HashSet::new();
    const MAX_DIALS_PER_CYCLE: usize = 6; // Rate limiter prevents dial storms (VULN-04)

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
                if let Ok(poll_resp) = client.get(&poll_url).send().await {
                    if poll_resp.status().is_success() {
                        let text = read_response_text_capped(poll_resp, MAX_RENDEZVOUS_POLL_BYTES).await;
                        let mut peers_to_dial: Vec<(String, String)> = Vec::new();
                        for line in text.lines() {
                            if dials_attempted + peers_to_dial.len() >= MAX_DIALS_PER_CYCLE {
                                break;
                            }
                            let line = line.trim();
                            if line.is_empty() {
                                continue;
                            }

                            // Each line from ntfy is a JSON object with { event, message, time, ... }
                            if let Ok(poll_line) = serde_json::from_str::<NtfyPollLine>(line) {
                                if poll_line.event.as_deref() != Some("message") {
                                    continue;
                                }
                                if let Some(msg_str) = poll_line.message.as_deref() {
                                    if let Ok(peer) = serde_json::from_str::<RendezvousAnnouncement>(msg_str) {
                                        if peer.node_id != our_node_id
                                            && is_valid_announcement_timestamp(peer.timestamp, now)
                                        {
                                            // SECURITY (AUDIT-31 & AUDIT-60): Verify cryptographic signature bound to
                                            // `topic` BEFORE inserting into `seen_peers` so forged announcements cannot
                                            // eclipse legitimate peers in the same poll cycle.
                                            let is_open_swarm = secret.trim().is_empty();
                                            if !peer.verify_for_topic_compat(&topic, is_open_swarm) {
                                                tracing::warn!(peer = %peer.node_id, "Rejected rendezvous announcement with invalid signature");
                                                continue;
                                            }

                                            // AUDIT-19: Deduplicate verified peer.node_id per cycle so one peer
                                            // cannot eclipse all MAX_DIALS_PER_CYCLE slots.
                                            let canonical_peer = crate::storage::db::to_canonical_node_id(&peer.node_id);
                                            if !seen_peers.insert(canonical_peer) {
                                                continue;
                                            }

                                            // SECURITY (AUDIT-42): Decrypt and authenticate ticket; reject unauthenticated
                                            // tickets rather than falling back to raw plaintext.
                                            let Some(ticket_str) = deobfuscate_ticket(&peer.ticket, &secret) else {
                                                tracing::warn!(peer = %peer.node_id, "Rejected rendezvous announcement with invalid/unauthenticated ticket");
                                                continue;
                                            };

                                            peers_to_dial.push((ticket_str, peer.node_id));
                                        }
                                    }
                                }
                            }
                        }

                        dials_attempted += peers_to_dial.len();
                        if !peers_to_dial.is_empty() {
                            let ep = endpoint.clone();
                            let db_clone = db.clone();
                            let store_clone = store.clone();
                            crate::p2p::sync::run_bounded_concurrent(
                                peers_to_dial,
                                MAX_DIALS_PER_CYCLE,
                                Some(crate::p2p::sync::DEFAULT_PEER_SYNC_TIMEOUT),
                                move |(ticket_str, node_id)| {
                                    let ep = ep.clone();
                                    let db_clone = db_clone.clone();
                                    let store_clone = store_clone.clone();
                                    async move {
                                        connect_and_sync_discovered_peer(
                                            &ep,
                                            &db_clone,
                                            &store_clone,
                                            &ticket_str,
                                            &node_id,
                                        )
                                        .await;
                                    }
                                },
                            )
                            .await;
                        }
                    }
                }

                // If we already found connected peers, one working server is sufficient for this cycle
                if get_active_peer_count(db, &our_node_id) > 0 {
                    break;
                }
            }
            Ok(resp) => {
                tracing::debug!("Rendezvous server {} returned HTTP status {}, trying fallback...", base_url, resp.status());
            }
            Err(e) => {
                tracing::debug!("Rendezvous server {} request failed ({}), trying fallback...", base_url, e);
            }
        }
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
    let expected_id = match node_id_str.parse::<EndpointId>() {
        Ok(id) => id,
        Err(_) => return,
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
            return;
        }
        addr
    } else {
        EndpointAddr::from(expected_id)
    };

    let addr = crate::p2p::network_profile::sanitize_endpoint_addr(
        db,
        raw_addr,
        endpoint.addr().relay_urls().cloned(),
    );

    // Connect using swarm sync ALPN with shared cooldown and in-flight deduplication
    if let Ok(PeerSyncOutcome::Synced) =
        sync_catalog_with_peer_if_due(endpoint, db, Some(store), addr.clone()).await
    {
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

    #[test]
    fn test_verify_for_topic_compat_v2_binding_and_cross_topic_replay_rejection() {
        let key = SecretKey::generate();
        let topic_a = derive_rendezvous_topic("course-alpha");
        let topic_b = derive_rendezvous_topic("course-beta");
        let ann = RendezvousAnnouncement::sign_for_topic(
            key.public().to_string(),
            "v2:deadbeef".to_string(),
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
        tampered_ticket.ticket = "v2:cafebabe".to_string();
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
    fn test_deobfuscate_ticket_v2_and_v1_open_vs_private_rules() {
        let original = "endpoint-ticket-test-payload-0123456789";

        // v2 works on both open swarm (empty / whitespace secret) and private swarm
        let v2_open = obfuscate_ticket(original, "");
        assert!(v2_open.starts_with("v2:"));
        assert_eq!(deobfuscate_ticket(&v2_open, ""), Some(original.to_string()));
        assert_eq!(deobfuscate_ticket(&v2_open, "   "), Some(original.to_string()));
        assert_eq!(deobfuscate_ticket(&v2_open, "wrong-secret"), None);

        let v2_priv = obfuscate_ticket(original, "my-private-secret");
        assert!(v2_priv.starts_with("v2:"));
        assert_eq!(
            deobfuscate_ticket(&v2_priv, "my-private-secret"),
            Some(original.to_string())
        );
        assert_eq!(deobfuscate_ticket(&v2_priv, "other-secret"), None);
        assert_eq!(deobfuscate_ticket(&v2_priv, ""), None);

        // Tampered v2 ciphertext / MAC must be rejected
        let mut raw = hex::decode(v2_priv.strip_prefix("v2:").unwrap()).unwrap();
        let last_idx = raw.len() - 1;
        raw[last_idx] ^= 0x01;
        let tampered_tag = format!("v2:{}", hex::encode(&raw));
        assert_eq!(deobfuscate_ticket(&tampered_tag, "my-private-secret"), None);

        // Truncated v2 payload (< 24-byte nonce + 32-byte tag) must be rejected
        assert_eq!(deobfuscate_ticket("v2:00112233", "my-private-secret"), None);
        assert_eq!(deobfuscate_ticket("v2:00112233", ""), None);

        // Legacy v1 XOR ticket: accepted ONLY on open swarm (empty/whitespace secret)
        let v1_ticket = make_legacy_v1_open_ticket(original);
        assert!(!v1_ticket.starts_with("v2:"));
        assert_eq!(deobfuscate_ticket(&v1_ticket, ""), Some(original.to_string()));
        assert_eq!(deobfuscate_ticket(&v1_ticket, "  \t "), Some(original.to_string()));

        // Private swarm must strictly reject legacy v1 XOR tickets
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
}
