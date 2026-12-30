// src-tauri/src/p2p/engine.rs
// Manages the lifecycle of the embedded Iroh node.
// The engine is started once at app launch and held for the app's lifetime.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use iroh::endpoint::presets;
use iroh::protocol::{ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use iroh_blobs::provider::events::{
    AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode,
    ThrottleMode,
};
use iroh_blobs::store::fs::FsStore as BlobStore;
use iroh_blobs::{BlobsProtocol, Hash as BlobHash};

use crate::p2p::identity::load_or_create_secret_key;
use crate::p2p::sync::{
    get_sync_alpn, sync_catalog_with_peer_if_due, CatalogSyncHandler,
    MultiPrivateCatalogSyncHandler, DEFAULT_SYNC_ALPN, PRIVATE_SYNC_ALPN,
};
use crate::storage::db::{Database, SwarmId};

pub type NodeId = EndpointId;

/// Maximum number of hashes accepted in a single `GetManyRequest` to bound SQLite work.
const MAX_GET_MANY_HASHES: usize = 256;

/// Maximum lifetime of an open-swarm `iroh_blobs` connection before recycling so idle or
/// long-lived connections cannot hold concurrency permits indefinitely.
const OPEN_SWARM_MAX_CONN_LIFETIME: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Maximum simultaneous incoming `iroh_blobs` connections permitted per remote peer so a single
/// peer cannot exhaust the global 256-permit `blobs_conn_semaphore`.
const MAX_BLOBS_CONCURRENT_CONNS_PER_PEER: usize = 4;

/// Maximum idle duration (no QUIC stream frames sent or received) on an incoming `iroh_blobs`
/// connection before closing it and releasing its concurrency permits.
const BLOB_CONN_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Maximum number of tracked `connection_id -> EndpointId` entries in `build_authorized_blobs_protocol`.
const MAX_TRACKED_BLOB_CONNECTIONS: usize = 1024;

/// Per-workspace authorization scope used by `build_authorized_blobs_protocol`.
#[derive(Clone)]
struct AuthorizedWorkspaceScope {
    db: Arc<Database>,
    swarm_id: SwarmId,
    is_open: bool,
}

/// Offload peer-scoped blob authorization checks to the blocking pool so SQLite lock
/// contention never stalls the Tokio async runtime under concurrent peer requests.
///
/// SECURITY (AUDIT-27, F-03, F-08):
/// - Verifies `expected_gen` under `primary_db.run_for_generation` so keep-alive connections
///   opened prior to a workspace switch/disable cannot fetch blobs from disabled swarms.
/// - For each requested hash, checks ONLY the workspaces that `remote_id` is authorized for:
///   - The open swarm (if enabled for sync), AND
///   - Each enabled private workspace to which `remote_id` has cryptographically authenticated
///     in `expected_gen` within `SWARM_AUTH_TTL`.
/// - Acquires `db.lock()` at most once per authorized workspace via batched SQLite lookup.
async fn authorize_hashes_for_peer(
    primary_db: Arc<Database>,
    scopes: Arc<Vec<AuthorizedWorkspaceScope>>,
    remote_id: EndpointId,
    hashes: Vec<BlobHash>,
    expected_gen: u64,
) -> Result<(), AbortReason> {
    if hashes.is_empty() || hashes.len() > MAX_GET_MANY_HASHES {
        return Err(AbortReason::Permission);
    }
    let unique_hashes: Vec<String> = hashes
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|h| h.to_hex().to_string().to_ascii_lowercase())
        .collect();
    let allowed = tokio::task::spawn_blocking(move || {
        primary_db
            .run_for_generation(expected_gen, || {
                let authorized_dbs: Vec<&Database> = scopes
                    .iter()
                    .filter(|ws| {
                        ws.is_open
                            || crate::p2p::sync::is_authenticated_swarm_peer_for_swarm(
                                remote_id,
                                ws.swarm_id,
                                expected_gen,
                            )
                    })
                    .map(|ws| ws.db.as_ref())
                    .collect();
                if authorized_dbs.is_empty() {
                    return false;
                }
                let mut remaining = unique_hashes;
                for ws_db in authorized_dbs {
                    if remaining.is_empty() {
                        break;
                    }
                    let Ok(authorized_in_ws) =
                        crate::storage::blob_tracker::filter_authorized_blobs_for_serving(
                            ws_db,
                            &remaining,
                        )
                    else {
                        continue;
                    };
                    remaining.retain(|h| !authorized_in_ws.contains(h));
                }
                remaining.is_empty()
            })
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(AbortReason::Permission)
    }
}

/// Global concurrency cap on in-flight `BlobsProtocol` authorization tasks (MEDIUM-2).
fn blobs_auth_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
}

/// Global concurrency cap on simultaneous incoming `GuardedBlobsProtocol` connections (MEDIUM-2).
fn blobs_conn_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(256)))
}

/// Shared per-peer concurrent connection tracker for incoming desktop `GuardedBlobsProtocol`
/// connections (prevents a single peer from exhausting `blobs_conn_semaphore`).
fn blobs_peer_conn_tracker() -> &'static Arc<crate::p2p::sync::PeerConcurrencyTracker> {
    static TRACKER: std::sync::OnceLock<Arc<crate::p2p::sync::PeerConcurrencyTracker>> =
        std::sync::OnceLock::new();
    TRACKER.get_or_init(|| {
        Arc::new(crate::p2p::sync::PeerConcurrencyTracker::new(
            MAX_BLOBS_CONCURRENT_CONNS_PER_PEER,
        ))
    })
}

/// Pre-warm Argon2id private-swarm auth keys off Tokio worker threads for all enabled workspaces (HIGH-4).
pub async fn prewarm_enabled_workspace_keys(
    db: &Database,
) -> HashMap<SwarmId, zeroize::Zeroizing<[u8; 32]>> {
    let mut keys = HashMap::new();
    for secret in db.enabled_sync_secrets() {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            let sid = crate::storage::db::swarm_id_for_secret(trimmed);
            match crate::p2p::sync::derive_swarm_auth_key_async(trimmed.to_string()).await {
                Ok(key) => {
                    keys.insert(sid, key);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to prewarm private swarm auth key");
                }
            }
        }
    }
    keys
}

/// Build a `BlobsProtocol` with an `EventSender` request interceptor bound to all currently
/// sync-enabled workspace scopes and `expected_gen`. Each incoming request is authorized
/// strictly against the workspaces that the requesting peer (`connection_id -> EndpointId`)
/// is permitted to access, preserving cross-swarm isolation on the shared `FsStore`.
fn build_authorized_blobs_protocol(
    store: &BlobStore,
    primary_db: Arc<Database>,
    scopes: Vec<AuthorizedWorkspaceScope>,
    expected_gen: u64,
) -> BlobsProtocol {
    build_authorized_blobs_protocol_with_limits(
        store,
        primary_db,
        scopes,
        expected_gen,
        blobs_auth_semaphore().clone(),
        crate::p2p::sync::peer_blob_stream_rate_limiter().clone(),
    )
}

fn build_authorized_blobs_protocol_with_limits(
    store: &BlobStore,
    primary_db: Arc<Database>,
    scopes: Vec<AuthorizedWorkspaceScope>,
    expected_gen: u64,
    auth_semaphore: Arc<tokio::sync::Semaphore>,
    stream_rate_limiter: Arc<crate::p2p::sync::PeerRateLimiter>,
) -> BlobsProtocol {
    let mask = EventMask {
        connected: ConnectMode::Intercept,
        get: RequestMode::Intercept,
        get_many: RequestMode::Intercept,
        push: RequestMode::Disabled,
        observe: ObserveMode::Intercept,
        throttle: ThrottleMode::None,
    };
    let (events, mut rx) = EventSender::channel(128, mask);
    let scopes = Arc::new(scopes);
    let conn_peers: Arc<std::sync::RwLock<HashMap<u64, (EndpointId, std::time::Instant)>>> =
        Arc::new(std::sync::RwLock::new(HashMap::new()));
    tokio::spawn(async move {
        let max_conn_entry_age = crate::p2p::sync::SWARM_AUTH_TTL.max(OPEN_SWARM_MAX_CONN_LIFETIME);
        while let Some(msg) = rx.recv().await {
            match msg {
                ProviderMessage::ClientConnected(msg) => {
                    let decision = if let Some(ep_id) = msg.inner.endpoint_id {
                        match conn_peers.write() {
                            Ok(mut map) => {
                                let now = std::time::Instant::now();
                                if !map.contains_key(&msg.inner.connection_id)
                                    && map.len() >= MAX_TRACKED_BLOB_CONNECTIONS
                                {
                                    map.retain(|_, (_, ts)| {
                                        now.saturating_duration_since(*ts) < max_conn_entry_age
                                    });
                                }
                                if !map.contains_key(&msg.inner.connection_id)
                                    && map.len() >= MAX_TRACKED_BLOB_CONNECTIONS
                                {
                                    // Evict the oldest tracked connection entry rather than
                                    // globally locking out legitimate peers if any stale entry
                                    // missed `ConnectionClosed`. Evicted IDs fail closed on
                                    // subsequent requests (`unknown connection_id`).
                                    if let Some(oldest_conn_id) = map
                                        .iter()
                                        .min_by_key(|(_, (_, ts))| *ts)
                                        .map(|(cid, _)| *cid)
                                    {
                                        map.remove(&oldest_conn_id);
                                    }
                                    tracing::warn!(
                                        remote = %ep_id,
                                        "Blob connection peer map cap reached; evicted oldest entry"
                                    );
                                }
                                map.insert(msg.inner.connection_id, (ep_id, now));
                                Ok(())
                            }
                            Err(_) => Err(AbortReason::Permission),
                        }
                    } else {
                        Err(AbortReason::Permission)
                    };
                    let _ = msg.tx.send(decision).await;
                }
                ProviderMessage::ConnectionClosed(msg) => {
                    if let Ok(mut map) = conn_peers.write() {
                        map.remove(&msg.connection_id);
                    }
                }
                ProviderMessage::GetRequestReceived(msg) => {
                    let Some(remote_id) = conn_peers
                        .read()
                        .ok()
                        .and_then(|map| map.get(&msg.inner.connection_id).map(|(id, _)| *id))
                    else {
                        tracing::warn!(
                            connection_id = msg.inner.connection_id,
                            "Rejected GetRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Per-peer blob stream rate limit exceeded; rejecting GetRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    if !msg.inner.request.ranges.is_blob() {
                        // Reject HashSeq child-traversal requests: p2pstud serves raw blobs
                        // only, and HashSeq traversal could otherwise reference child hashes
                        // belonging to an unauthorized swarm in the shared FsStore.
                        tracing::warn!(
                            hash = %msg.inner.request.hash,
                            remote = %remote_id,
                            "Rejected non-blob (HashSeq) GetRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let Ok(permit) = auth_semaphore.clone().try_acquire_owned() else {
                        tracing::warn!(
                            remote = %remote_id,
                            "Global blob auth concurrency limit reached; rejecting GetRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    let primary_db = primary_db.clone();
                    let scopes = scopes.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let res = authorize_hashes_for_peer(
                            primary_db,
                            scopes,
                            remote_id,
                            vec![msg.inner.request.hash],
                            expected_gen,
                        )
                        .await;
                        if res.is_err() {
                            tracing::warn!(
                                hash = %msg.inner.request.hash,
                                remote = %remote_id,
                                "Rejected unauthorized blob GetRequest (absent from peer's authorized workspace catalogs, quarantined, blocked, or network switched)"
                            );
                        }
                        let _ = msg.tx.send(res).await;
                    });
                }
                ProviderMessage::GetManyRequestReceived(msg) => {
                    let Some(remote_id) = conn_peers
                        .read()
                        .ok()
                        .and_then(|map| map.get(&msg.inner.connection_id).map(|(id, _)| *id))
                    else {
                        tracing::warn!(
                            connection_id = msg.inner.connection_id,
                            "Rejected GetManyRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Per-peer blob stream rate limit exceeded; rejecting GetManyRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let req_hash_count = msg.inner.request.hashes.len();
                    if req_hash_count == 0 || req_hash_count > MAX_GET_MANY_HASHES {
                        tracing::warn!(
                            count = req_hash_count,
                            remote = %remote_id,
                            "Rejected out-of-bounds GetManyRequest before auth permit acquisition"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let Ok(permit) = auth_semaphore.clone().try_acquire_owned() else {
                        tracing::warn!(
                            remote = %remote_id,
                            "Global blob auth concurrency limit reached; rejecting GetManyRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    let primary_db = primary_db.clone();
                    let scopes = scopes.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let hashes = msg.inner.request.hashes.clone();
                        let count = hashes.len();
                        let decision = authorize_hashes_for_peer(
                            primary_db,
                            scopes,
                            remote_id,
                            hashes,
                            expected_gen,
                        )
                        .await;
                        if decision.is_err() {
                            tracing::warn!(
                                count,
                                remote = %remote_id,
                                "Rejected unauthorized GetManyRequest (over cap, contains unauthorized/quarantined/blocked hash, or network switched)"
                            );
                        }
                        let _ = msg.tx.send(decision).await;
                    });
                }
                ProviderMessage::ObserveRequestReceived(msg) => {
                    let Some(remote_id) = conn_peers
                        .read()
                        .ok()
                        .and_then(|map| map.get(&msg.inner.connection_id).map(|(id, _)| *id))
                    else {
                        tracing::warn!(
                            connection_id = msg.inner.connection_id,
                            "Rejected ObserveRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Per-peer blob stream rate limit exceeded; rejecting ObserveRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let Ok(permit) = auth_semaphore.clone().try_acquire_owned() else {
                        tracing::warn!(
                            remote = %remote_id,
                            "Global blob auth concurrency limit reached; rejecting ObserveRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    let primary_db = primary_db.clone();
                    let scopes = scopes.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let decision = authorize_hashes_for_peer(
                            primary_db,
                            scopes,
                            remote_id,
                            vec![msg.inner.request.hash],
                            expected_gen,
                        )
                        .await;
                        if decision.is_err() {
                            tracing::warn!(
                                hash = %msg.inner.request.hash,
                                remote = %remote_id,
                                "Rejected unauthorized ObserveRequest (absent from peer's authorized workspace catalogs, quarantined, blocked, or network switched)"
                            );
                        }
                        let _ = msg.tx.send(decision).await;
                    });
                }
                ProviderMessage::PushRequestReceived(msg) => {
                    // Defense-in-depth: Push is already RequestMode::Disabled in EventMask.
                    let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                }
                ProviderMessage::Throttle(msg) => {
                    let _ = msg.tx.send(Ok(())).await;
                }
                ProviderMessage::ClientConnectedNotify(_)
                | ProviderMessage::GetRequestReceivedNotify(_)
                | ProviderMessage::GetManyRequestReceivedNotify(_)
                | ProviderMessage::PushRequestReceivedNotify(_)
                | ProviderMessage::ObserveRequestReceivedNotify(_) => {}
            }
        }
    });
    BlobsProtocol::new(store, Some(events))
}

/// Authorization & resource-guard wrapper around `BlobsProtocol` (AUDIT-27).
/// - Rejects connections on stale routers after a workspace switch or sync-set change.
/// - Enforces battery pause (`should_pause_on_battery`) and per-peer rate limiting.
/// - When only private swarms are enabled (open swarm disabled), requires the remote peer to be
///   cryptographically authenticated to at least one enabled private workspace before serving blobs.
#[derive(Debug, Clone)]
pub struct GuardedBlobsProtocol {
    inner: BlobsProtocol,
    db: Arc<Database>,
    expected_gen: u64,
    open_swarm_enabled: bool,
    private_swarm_ids: Vec<SwarmId>,
    battery_pause_override: Option<bool>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    conn_semaphore: Arc<tokio::sync::Semaphore>,
    peer_conns: Arc<crate::p2p::sync::PeerConcurrencyTracker>,
    open_swarm_max_conn_lifetime: std::time::Duration,
    idle_timeout: std::time::Duration,
}

impl GuardedBlobsProtocol {
    pub fn new(inner: BlobsProtocol, db: Arc<Database>, expected_alpn: Vec<u8>) -> Self {
        let expected_gen = db.network_generation();
        let open_swarm_enabled = expected_alpn == DEFAULT_SYNC_ALPN;
        let private_swarm_ids = if open_swarm_enabled {
            Vec::new()
        } else {
            vec![db.swarm_id()]
        };
        Self {
            inner,
            db,
            expected_gen,
            open_swarm_enabled,
            private_swarm_ids,
            battery_pause_override: None,
            shutdown_rx: None,
            conn_semaphore: blobs_conn_semaphore().clone(),
            peer_conns: blobs_peer_conn_tracker().clone(),
            open_swarm_max_conn_lifetime: OPEN_SWARM_MAX_CONN_LIFETIME,
            idle_timeout: BLOB_CONN_IDLE_TIMEOUT,
        }
    }

    pub fn new_multi(
        inner: BlobsProtocol,
        db: Arc<Database>,
        expected_gen: u64,
        open_swarm_enabled: bool,
        private_swarm_ids: Vec<SwarmId>,
    ) -> Self {
        Self {
            inner,
            db,
            expected_gen,
            open_swarm_enabled,
            private_swarm_ids,
            battery_pause_override: None,
            shutdown_rx: None,
            conn_semaphore: blobs_conn_semaphore().clone(),
            peer_conns: blobs_peer_conn_tracker().clone(),
            open_swarm_max_conn_lifetime: OPEN_SWARM_MAX_CONN_LIFETIME,
            idle_timeout: BLOB_CONN_IDLE_TIMEOUT,
        }
    }

    pub fn with_battery_pause_override(mut self, paused: bool) -> Self {
        self.battery_pause_override = Some(paused);
        self
    }

    pub fn with_shutdown_rx(mut self, shutdown_rx: tokio::sync::watch::Receiver<bool>) -> Self {
        self.shutdown_rx = Some(shutdown_rx);
        self
    }

    #[cfg(test)]
    fn with_conn_semaphore(mut self, conn_semaphore: Arc<tokio::sync::Semaphore>) -> Self {
        self.conn_semaphore = conn_semaphore;
        self
    }

    #[cfg(test)]
    fn with_peer_conns(
        mut self,
        peer_conns: Arc<crate::p2p::sync::PeerConcurrencyTracker>,
    ) -> Self {
        self.peer_conns = peer_conns;
        self
    }

    #[cfg(test)]
    fn with_open_swarm_max_conn_lifetime(
        mut self,
        max_lifetime: std::time::Duration,
    ) -> Self {
        self.open_swarm_max_conn_lifetime = max_lifetime;
        self
    }

    #[cfg(test)]
    fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }
}

impl ProtocolHandler for GuardedBlobsProtocol {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            if this.db.network_generation() != this.expected_gen {
                connection.close(4u32.into(), b"network_switched");
                return Ok(());
            }
            if let Some(ref shutdown_rx) = this.shutdown_rx {
                if *shutdown_rx.borrow() {
                    connection.close(4u32.into(), b"network_switched");
                    return Ok(());
                }
            }
            let paused_on_battery = match this.battery_pause_override {
                Some(p) => p,
                None => {
                    let db_bat = this.db.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::p2p::network_profile::should_pause_on_battery(&db_bat)
                    })
                    .await
                    .unwrap_or(false)
                }
            };
            if paused_on_battery {
                connection.close(1u32.into(), b"paused_on_battery");
                return Ok(());
            }
            let remote_id = connection.remote_id();
            let remaining_auth_ttl = if !this.private_swarm_ids.is_empty() {
                let peer_swarms = crate::p2p::sync::authenticated_swarms_for_peer(
                    remote_id,
                    this.expected_gen,
                );
                // Use `.min()` so expiring credentials on any private workspace sever long-lived
                // multiplexed QUIC connections (MEDIUM-2).
                let matched_ttl = peer_swarms
                    .into_iter()
                    .filter(|(sid, _)| this.private_swarm_ids.contains(sid))
                    .map(|(_, ttl)| ttl)
                    .min();
                if !this.open_swarm_enabled {
                    match matched_ttl {
                        Some(ttl) => Some(ttl),
                        None => {
                            tracing::warn!(remote = %remote_id, "Rejected unauthenticated or expired blob request on private swarm");
                            connection.close(2u32.into(), b"unauthorized_swarm_peer");
                            return Ok(());
                        }
                    }
                } else {
                    matched_ttl
                }
            } else {
                None
            };
            if !crate::p2p::sync::check_peer_blob_rate_limit(remote_id) {
                tracing::warn!(remote = %remote_id, "Rate-limited incoming blob connection");
                connection.close(3u32.into(), b"rate_limited");
                return Ok(());
            }
            // Enforce per-peer concurrent connection cap BEFORE acquiring the global semaphore
            // so a single peer opening idle connections cannot exhaust all 256 global permits.
            let Some(_peer_conn_guard) = this.peer_conns.try_acquire(remote_id) else {
                tracing::warn!(
                    remote = %remote_id,
                    "Per-peer incoming blob connection limit reached; rejecting connection"
                );
                connection.close(3u32.into(), b"rate_limited");
                return Ok(());
            };
            let Ok(_conn_permit) = this.conn_semaphore.clone().try_acquire_owned() else {
                tracing::warn!(remote = %remote_id, "Global incoming blob connection cap reached; rejecting connection");
                connection.close(3u32.into(), b"busy");
                return Ok(());
            };

            // SECURITY (AUDIT-27, F-08): Enforce network-switch shutdown, per-connection idle
            // timeout, AND credential TTL / max lifetime expiry on multiplexed QUIC connections
            // so idle or expired peers cannot hold concurrency permits indefinitely.
            let conn_for_close = connection.clone();
            let conn_for_idle = connection.clone();
            let shutdown_fut = async move {
                if let Some(mut rx) = this.shutdown_rx {
                    loop {
                        if rx.changed().await.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let (conn_ttl, is_auth_ttl) = match remaining_auth_ttl {
                Some(ttl) => (ttl, true),
                None => (this.open_swarm_max_conn_lifetime, false),
            };
            let ttl_fut = tokio::time::sleep(conn_ttl);
            let idle_timeout = this.idle_timeout;
            let idle_fut = async move {
                let check_interval = (idle_timeout / 4).clamp(
                    std::time::Duration::from_millis(25),
                    std::time::Duration::from_secs(10),
                );
                let mut last_stream_frames = {
                    let s = conn_for_idle.stats();
                    s.frame_rx.stream.saturating_add(s.frame_tx.stream)
                };
                let mut last_activity = tokio::time::Instant::now();
                loop {
                    tokio::time::sleep(check_interval).await;
                    let s = conn_for_idle.stats();
                    let cur_stream_frames = s.frame_rx.stream.saturating_add(s.frame_tx.stream);
                    if cur_stream_frames != last_stream_frames {
                        last_stream_frames = cur_stream_frames;
                        last_activity = tokio::time::Instant::now();
                    } else if last_activity.elapsed() >= idle_timeout {
                        break;
                    }
                }
            };

            let mut inner_fut = std::pin::pin!(this.inner.accept(connection));
            tokio::select! {
                res = &mut inner_fut => res,
                _ = shutdown_fut => {
                    conn_for_close.close(4u32.into(), b"network_switched");
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(250),
                        &mut inner_fut,
                    )
                    .await;
                    Ok(())
                }
                _ = idle_fut => {
                    tracing::info!(remote = %remote_id, "Closing idle blob connection after timeout");
                    conn_for_close.close(5u32.into(), b"idle_timeout");
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(250),
                        &mut inner_fut,
                    )
                    .await;
                    Ok(())
                }
                _ = ttl_fut => {
                    if is_auth_ttl {
                        tracing::info!(remote = %remote_id, "Closing private-swarm blob connection after auth TTL expiry");
                        conn_for_close.close(5u32.into(), b"auth_expired");
                    } else {
                        tracing::info!(remote = %remote_id, "Closing open-swarm blob connection after max lifetime");
                        conn_for_close.close(5u32.into(), b"conn_lifetime_expired");
                    }
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(250),
                        &mut inner_fut,
                    )
                    .await;
                    Ok(())
                }
            }
        }
    }
}

/// A running Iroh node with its blob store.
/// Clone is cheap (all fields are Arc-wrapped). The active `Router` lives behind a shared
/// `Mutex<Option<Router>>` so `update_network_alpn` can explicitly shut down the previous router
/// even while background tasks hold cloned `IrohEngine` handles (HIGH-6).
#[derive(Clone)]
pub struct IrohEngine {
    pub endpoint: Endpoint,
    pub blobs: Arc<BlobsProtocol>,
    pub store: BlobStore,
    pub sync_alpn: Vec<u8>,
    pub secret_key: SecretKey,
    router_shutdown: Arc<tokio::sync::watch::Sender<bool>>,
    router: Arc<tokio::sync::Mutex<Option<Router>>>,
}

/// Build and spawn a multi-workspace `Router` mounting `iroh_blobs::ALPN`,
/// `DEFAULT_SYNC_ALPN` (when open swarm is enabled), and `PRIVATE_SYNC_ALPN`
/// (when one or more private workspaces are enabled).
#[allow(clippy::too_many_arguments)]
fn mount_multi_workspace_router(
    endpoint: &Endpoint,
    store: &BlobStore,
    primary_db: Arc<Database>,
    node_id_str: String,
    expected_gen: u64,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    battery_pause_override: Option<bool>,
    precomputed_keys: &HashMap<SwarmId, zeroize::Zeroizing<[u8; 32]>>,
) -> (Arc<BlobsProtocol>, Router) {
    let enabled = primary_db.enabled_sync_workspaces();
    let mut scopes = Vec::with_capacity(enabled.len());
    let mut open_handler: Option<Arc<CatalogSyncHandler>> = None;
    let mut private_handlers: Vec<Arc<CatalogSyncHandler>> = Vec::new();
    let mut private_swarm_ids: Vec<SwarmId> = Vec::new();

    for (secret, ws_db) in enabled {
        let trimmed = secret.trim();
        let is_open = trimmed.is_empty();
        let swarm_id = crate::storage::db::swarm_id_for_secret(trimmed);
        scopes.push(AuthorizedWorkspaceScope {
            db: ws_db.clone(),
            swarm_id,
            is_open,
        });
        if is_open {
            open_handler = Some(Arc::new(
                CatalogSyncHandler::new_with_precomputed(
                    ws_db,
                    Some(store.clone()),
                    node_id_str.clone(),
                    expected_gen,
                    DEFAULT_SYNC_ALPN.to_vec(),
                    None,
                )
                .with_shutdown_rx(shutdown_rx.clone()),
            ));
        } else {
            let auth_key = precomputed_keys
                .get(&swarm_id)
                .cloned()
                .unwrap_or_else(|| crate::p2p::sync::derive_swarm_auth_key(trimmed));
            private_swarm_ids.push(swarm_id);
            private_handlers.push(Arc::new(
                CatalogSyncHandler::new_with_precomputed(
                    ws_db,
                    Some(store.clone()),
                    node_id_str.clone(),
                    expected_gen,
                    PRIVATE_SYNC_ALPN.to_vec(),
                    Some(Arc::new(auth_key)),
                )
                .with_shutdown_rx(shutdown_rx.clone()),
            ));
        }
    }

    let open_swarm_enabled = open_handler.is_some();
    let blobs = Arc::new(build_authorized_blobs_protocol(
        store,
        primary_db.clone(),
        scopes,
        expected_gen,
    ));
    let mut guarded_blobs = GuardedBlobsProtocol::new_multi(
        (*blobs).clone(),
        primary_db.clone(),
        expected_gen,
        open_swarm_enabled,
        private_swarm_ids,
    )
    .with_shutdown_rx(shutdown_rx.clone());
    if let Some(paused) = battery_pause_override {
        guarded_blobs = guarded_blobs.with_battery_pause_override(paused);
    }

    let mut builder = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, guarded_blobs);
    if let Some(open_sync) = open_handler {
        builder = builder.accept(DEFAULT_SYNC_ALPN, open_sync);
    }
    if !private_handlers.is_empty() {
        let multi_private = Arc::new(
            MultiPrivateCatalogSyncHandler::new(primary_db, private_handlers, expected_gen)
                .with_shutdown_rx(shutdown_rx),
        );
        builder = builder.accept(PRIVATE_SYNC_ALPN, multi_private);
    }
    (blobs, builder.spawn())
}

/// Bind a QUIC endpoint with `presets::N0` and portmapping disabled (UPnP / NAT-PMP off).
async fn bind_quic_endpoint(
    secret_key: SecretKey,
    relay_mode: iroh::RelayMode,
    addr_filter: iroh::endpoint_info::AddrFilter,
) -> std::result::Result<Endpoint, iroh::endpoint::BindError> {
    Endpoint::builder(presets::N0)
        .secret_key(secret_key)
        .relay_mode(relay_mode)
        .addr_filter(addr_filter)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind()
        .await
}

impl IrohEngine {
    /// Update the active sync ALPNs and re-spawn the protocol router when switching swarm
    /// networks or modifying the set of background-synced workspaces.
    ///
    /// Pre-warms Argon2id auth keys off async worker threads (HIGH-4) and shuts down the
    /// previous `Router` before spawning the replacement to eliminate dual-router `accept()`
    /// competition when background tasks still hold cloned `IrohEngine` handles (HIGH-6).
    #[cfg(test)]
    pub(crate) async fn update_network_alpn(&mut self, db: Arc<Database>) {
        let precomputed = prewarm_enabled_workspace_keys(&db).await;
        self.update_network_alpn_with_keys(db, &precomputed).await;
    }

    /// Update the active sync ALPNs using precomputed private-swarm auth keys.
    pub async fn update_network_alpn_with_keys(
        &mut self,
        db: Arc<Database>,
        precomputed_keys: &HashMap<SwarmId, zeroize::Zeroizing<[u8; 32]>>,
    ) {
        // SECURITY (AUDIT-27, F-03): Immediately signal all open pre-switch `iroh_blobs` AND
        // `CatalogSyncHandler` connections to close and clear the authenticated peer set.
        let _ = self.router_shutdown.send(true);
        crate::p2p::sync::clear_active_peers();

        // Drop the previous Router (sole owner inside the Mutex) BEFORE spawning the replacement
        // so its `AbortOnDropHandle` immediately aborts the old accept loop WITHOUT calling
        // `Router::shutdown()` (which would close the shared `Endpoint`), eliminating dual-router
        // `endpoint.accept()` competition even while workers hold cloned `IrohEngine` handles (HIGH-6).
        {
            let mut guard = self.router.lock().await;
            drop(guard.take());
        }

        let expected_gen = db.network_generation();
        let new_alpn = get_sync_alpn(&db);
        self.sync_alpn = new_alpn;
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        self.router_shutdown = Arc::new(shutdown_tx);
        let (blobs, running_router) = mount_multi_workspace_router(
            &self.endpoint,
            &self.store,
            db,
            self.node_id().to_string(),
            expected_gen,
            shutdown_rx,
            None,
            precomputed_keys,
        );
        self.blobs = blobs;
        let mut guard = self.router.lock().await;
        *guard = Some(running_router);
    }

    /// Gracefully shut down the active router and QUIC endpoint prior to application restart
    /// so sockets and background protocol tasks stop before releasing `FsStore` locks.
    pub async fn shutdown(&self) {
        let _ = self.router_shutdown.send(true);
        crate::p2p::sync::clear_active_peers();
        let router_opt = {
            let mut guard = self.router.lock().await;
            guard.take()
        };
        if let Some(router) = router_opt {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), router.shutdown()).await;
        } else {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), self.endpoint.close()).await;
        }
    }
    /// Returns true if an error message indicates an incompatible legacy redb v2 file format.
    fn is_legacy_redb_error(err_str: &str) -> bool {
        err_str.contains("redb v2")
            || err_str.contains("upgrade")
            || err_str.contains("file format version")
    }

    /// Load or rebuild the local redb BlobStore safely once.
    pub async fn load_store(blob_dir: &Path) -> Result<BlobStore> {
        tokio::fs::create_dir_all(blob_dir).await?;
        match BlobStore::load(blob_dir).await {
            Ok(s) => Ok(s),
            Err(e) => {
                let err_str = e.to_string();
                if Self::is_legacy_redb_error(&err_str) {
                    tracing::warn!("Incompatible legacy blob store index detected ({err_str}). Backing up legacy index and rebuilding redb store...");
                    let blob_dir_owned = blob_dir.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || {
                        let old_db = blob_dir_owned.join("blobs.db");
                        if old_db.exists() {
                            let ts = crate::storage::blob_tracker::now_unix();
                            let mut backup = blob_dir_owned.join(format!("blobs.db.v2.{ts}.bak"));
                            let mut suffix = 1u32;
                            while backup.exists() && suffix < 1000 {
                                backup =
                                    blob_dir_owned.join(format!("blobs.db.v2.{ts}.{suffix}.bak"));
                                suffix += 1;
                            }
                            if let Err(rename_err) = std::fs::rename(&old_db, &backup) {
                                tracing::warn!(
                                    error = %rename_err,
                                    old_db = %old_db.display(),
                                    backup = %backup.display(),
                                    "Failed to back up legacy blob store index before rebuild"
                                );
                            }
                        }
                    })
                    .await;
                    Ok(BlobStore::load(blob_dir).await?)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    /// Start an Iroh node using a preloaded BlobStore.
    /// Loads or creates a persistent identity and begins listening for incoming QUIC connections.
    pub async fn start(data_dir: &Path, db: Arc<Database>, store: BlobStore) -> Result<Self> {
        // 1. Load persistent Ed25519 identity and initial network/relay config off Tokio workers.
        let data_dir_owned = data_dir.to_path_buf();
        let db_init = db.clone();
        let (secret_key, relay_url, initial_profile) = tokio::task::spawn_blocking(move || -> Result<_> {
            let secret_key = load_or_create_secret_key(&data_dir_owned)?;
            let relay_url = db_init
                .get_setting("relay_url")
                .unwrap_or_default()
                .unwrap_or_default();
            let (initial_profile, _) = crate::p2p::network_profile::resolve_network_profile(
                &db_init,
                crate::p2p::network_profile::get_cached_or_detect_ssid().as_deref(),
            );
            Ok((secret_key, relay_url, initial_profile))
        })
        .await
        .map_err(|e| anyhow::anyhow!("IrohEngine startup initialization task panicked: {e}"))??;
        let node_id = secret_key.public();

        // 2. Resolve relay URL from settings (defaults to EU/US global relay pool).
        let (relay_mode, relay_display) = crate::p2p::relay::build_relay_mode(&relay_url);

        tracing::info!(%node_id, relay = %relay_display, "Starting Iroh node");

        // 3. Build QUIC endpoint with relay fallback and presets.
        // Disable portmapper (UPnP / NAT-PMP) by default to prevent triggering campus IDS/firewall
        // alerts (such as unauthorized UPnP port forwards classified as BitTorrent distribution).
        // Check current network profile: on Campus networks, use AddrFilter::relay_only() so all
        // peer traffic strictly tunnels through port 443 HTTPS relay, avoiding suspicious high-port UDP probes.
        let initial_addr_filter = match initial_profile {
            crate::p2p::network_profile::NetworkProfile::Campus => {
                crate::p2p::network_profile::set_campus_stealth_flag(true);
                tracing::info!("Campus network profile active at startup: using AddrFilter::relay_only() for stealth port 443 tunneling");
                iroh::endpoint_info::AddrFilter::relay_only()
            }
            crate::p2p::network_profile::NetworkProfile::Trusted => {
                crate::p2p::network_profile::set_campus_stealth_flag(false);
                iroh::endpoint_info::AddrFilter::unfiltered()
            }
        };

        let endpoint = match bind_quic_endpoint(
            secret_key.clone(),
            relay_mode,
            initial_addr_filter.clone(),
        )
        .await
        {
            Ok(ep) => ep,
            Err(e) => {
                tracing::warn!("Failed to bind endpoint with configured relay: {}. Trying fallback with RelayMode::Default...", e);
                match bind_quic_endpoint(
                    secret_key.clone(),
                    iroh::RelayMode::Default,
                    initial_addr_filter.clone(),
                )
                .await
                {
                    Ok(ep) => ep,
                    Err(e2) => {
                        if initial_profile == crate::p2p::network_profile::NetworkProfile::Campus {
                            // SECURITY (AUDIT-11): Never fall back to RelayMode::Disabled on Campus networks;
                            // return Err so the startup retry loop reconnects to the TLS 443 relay instead of
                            // leaking direct UDP traffic.
                            tracing::warn!(
                                "Failed to bind with default relay on Campus network ({}); refusing RelayMode::Disabled fallback so startup retries relay bind",
                                e2
                            );
                            return Err(e2.into());
                        }
                        tracing::warn!("Failed to bind with default relay: {}. Falling back to local-only RelayMode::Disabled...", e2);
                        bind_quic_endpoint(
                            secret_key.clone(),
                            iroh::RelayMode::Disabled,
                            initial_addr_filter,
                        )
                        .await?
                    }
                }
            }
        };

        // Pre-warm Argon2id master keys off Tokio worker threads for all enabled private workspaces.
        let precomputed_keys = prewarm_enabled_workspace_keys(&db).await;
        let expected_gen = db.network_generation();
        let sync_alpn = get_sync_alpn(&db);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (blobs, running_router) = mount_multi_workspace_router(
            &endpoint,
            &store,
            db.clone(),
            node_id.to_string(),
            expected_gen,
            shutdown_rx,
            None,
            &precomputed_keys,
        );

        // 4. Spawn background swarm maintenance loop
        // Periodically connects to discovered nodes and synchronizes workspace catalogs (anti-entropy)
        // across every sync-enabled workspace.
        let bg_endpoint = endpoint.clone();
        let bg_db = db.clone();
        let bg_store = store.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;

                let db_bat = bg_db.clone();
                let paused = tokio::task::spawn_blocking(move || {
                    crate::p2p::network_profile::should_pause_on_battery(&db_bat)
                })
                .await
                .unwrap_or(false);
                if paused {
                    continue;
                }

                let local_relays: Vec<iroh::RelayUrl> =
                    bg_endpoint.addr().relay_urls().cloned().collect();
                let current_gen = bg_db.network_generation();
                let enabled_workspaces = bg_db.enabled_sync_workspaces();

                for (_secret, ws_db) in enabled_workspaces {
                    // Sync with any configured bootstrap/anchor peer for this workspace
                    if let Ok(Some(bootstrap)) = ws_db.get_setting("bootstrap_peer") {
                        let trimmed = bootstrap.trim();
                        if !trimmed.is_empty() {
                            if let Ok(addr) = crate::commands::peer_cmds::parse_peer_address(trimmed, None) {
                                let sanitized = crate::p2p::network_profile::sanitize_endpoint_addr_async(
                                    bg_db.clone(),
                                    addr,
                                    local_relays.clone(),
                                )
                                .await;
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(30),
                                    sync_catalog_with_peer_if_due(&bg_endpoint, &ws_db, Some(&bg_store), sanitized),
                                )
                                .await;
                            }
                        }
                    }

                    // Maintain periodic catalog synchronization with active peers in this workspace swarm
                    let swarm_id = ws_db.swarm_id();
                    let active_peer_ids: Vec<EndpointId> =
                        crate::p2p::sync::get_active_peer_ids_for_swarm(swarm_id, current_gen)
                            .into_iter()
                            .filter(|peer_id| *peer_id != bg_endpoint.id())
                            .collect();
                    let mut active_addrs = Vec::with_capacity(active_peer_ids.len());
                    for peer_id in active_peer_ids {
                        let addr = EndpointAddr::from(peer_id);
                        active_addrs.push(
                            crate::p2p::network_profile::sanitize_endpoint_addr_async(
                                bg_db.clone(),
                                addr,
                                local_relays.clone(),
                            )
                            .await,
                        );
                    }
                    crate::p2p::sync::sync_catalog_with_peers_if_due(
                        &bg_endpoint,
                        &ws_db,
                        Some(&bg_store),
                        active_addrs,
                        crate::p2p::sync::DEFAULT_PEER_SYNC_CONCURRENCY,
                        crate::p2p::sync::DEFAULT_PEER_SYNC_TIMEOUT,
                    )
                    .await;
                }
            }
        });

        // 5. Start automated discovery (Local LAN UDP broadcast + HTTPS Swarm Rendezvous)
        crate::p2p::lan_discovery::start_lan_discovery(endpoint.clone(), secret_key.clone(), db.clone(), store.clone());
        crate::p2p::rendezvous::start_swarm_rendezvous(endpoint.clone(), secret_key.clone(), db.clone(), store.clone());

        Ok(IrohEngine {
            endpoint,
            blobs,
            store,
            sync_alpn,
            secret_key,
            router_shutdown: Arc::new(shutdown_tx),
            router: Arc::new(tokio::sync::Mutex::new(Some(running_router))),
        })
    }

    /// Construct a lightweight `IrohEngine` bound to a caller-provided endpoint (e.g. `RelayMode::Disabled`)
    /// without starting background LAN discovery or external HTTPS rendezvous tasks.
    pub fn new_for_loopback_test(
        endpoint: Endpoint,
        secret_key: SecretKey,
        db: Arc<Database>,
        store: BlobStore,
    ) -> Self {
        let node_id = endpoint.id();
        let expected_gen = db.network_generation();
        let sync_alpn = get_sync_alpn(&db);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let empty_keys = HashMap::new();
        let (blobs, running_router) = mount_multi_workspace_router(
            &endpoint,
            &store,
            db,
            node_id.to_string(),
            expected_gen,
            shutdown_rx,
            Some(false),
            &empty_keys,
        );

        IrohEngine {
            endpoint,
            blobs,
            store,
            sync_alpn,
            secret_key,
            router_shutdown: Arc::new(shutdown_tx),
            router: Arc::new(tokio::sync::Mutex::new(Some(running_router))),
        }
    }

    /// Returns the public NodeId (Ed25519 public key) of this node.
    pub fn node_id(&self) -> NodeId {
        self.endpoint.id()
    }

    /// Returns the number of currently connected peers in the active workspace swarm.
    pub async fn peer_count_for_db(&self, db: &Database) -> usize {
        crate::p2p::sync::get_active_peer_ids_for_swarm(db.swarm_id(), db.network_generation())
            .len()
    }

    /// Returns the number of currently connected peers.
    pub async fn peer_count(&self) -> usize {
        crate::p2p::sync::get_active_peer_ids().len()
    }

    /// Lightweight offline-safe constructor for unit/concurrency tests (no external relay or discovery tasks).
    #[cfg(test)]
    pub async fn start_for_test(data_dir: &Path, db: Arc<Database>, store: BlobStore) -> Result<Self> {
        let secret_key = load_or_create_secret_key(data_dir)?;
        let node_id = secret_key.public();
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(secret_key.clone())
            .relay_mode(iroh::RelayMode::Disabled)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind()
            .await?;
        let precomputed_keys = prewarm_enabled_workspace_keys(&db).await;
        let expected_gen = db.network_generation();
        let sync_alpn = get_sync_alpn(&db);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (blobs, running_router) = mount_multi_workspace_router(
            &endpoint,
            &store,
            db,
            node_id.to_string(),
            expected_gen,
            shutdown_rx,
            None,
            &precomputed_keys,
        );

        Ok(IrohEngine {
            endpoint,
            blobs,
            store,
            sync_alpn,
            secret_key,
            router_shutdown: Arc::new(shutdown_tx),
            router: Arc::new(tokio::sync::Mutex::new(Some(running_router))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use bytes::Bytes;
    use iroh::RelayMode;
    use iroh_blobs::protocol::{GetManyRequest, GetRequest};
    use iroh_blobs::store::mem::MemStore;
    use tempfile::TempDir;
    use tokio::time::timeout;

    use crate::storage::blob_tracker::upsert_blob;

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    async fn bind_minimal_loopback_endpoint(secret_key: SecretKey) -> Result<Endpoint> {
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(secret_key)
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind()
            .await?;
        Ok(ep)
    }

    async fn try_fetch_blob(
        client_ep: &Endpoint,
        server_addr: EndpointAddr,
        hash: BlobHash,
    ) -> Result<Bytes> {
        let conn = timeout(TEST_TIMEOUT, client_ep.connect(server_addr, iroh_blobs::ALPN))
            .await??;
        let bytes = timeout(
            TEST_TIMEOUT,
            iroh_blobs::get::request::get_blob(conn, hash).bytes(),
        )
        .await??;
        Ok(bytes)
    }

    async fn try_fetch_hash_seq(
        client_ep: &Endpoint,
        server_addr: EndpointAddr,
        hash: BlobHash,
    ) -> Result<()> {
        let conn = timeout(TEST_TIMEOUT, client_ep.connect(server_addr, iroh_blobs::ALPN))
            .await??;
        let mem = MemStore::new();
        timeout(
            TEST_TIMEOUT,
            mem.remote().execute_get(conn, GetRequest::all(hash)).complete(),
        )
        .await??;
        Ok(())
    }

    async fn try_fetch_many(
        client_ep: &Endpoint,
        server_addr: EndpointAddr,
        hashes: Vec<BlobHash>,
    ) -> Result<()> {
        let conn = timeout(TEST_TIMEOUT, client_ep.connect(server_addr, iroh_blobs::ALPN))
            .await??;
        let mem = MemStore::new();
        let req = GetManyRequest::from_iter(hashes);
        timeout(
            TEST_TIMEOUT,
            mem.remote().execute_get_many(conn, req).complete(),
        )
        .await??;
        Ok(())
    }

    async fn try_observe_blob(
        client_ep: &Endpoint,
        server_addr: EndpointAddr,
        hash: BlobHash,
    ) -> Result<()> {
        let conn = timeout(TEST_TIMEOUT, client_ep.connect(server_addr, iroh_blobs::ALPN))
            .await??;
        let (mut send, mut recv) = timeout(TEST_TIMEOUT, conn.open_bi()).await??;
        // Postcard wire format for Request::Observe(ObserveRequest::new(hash)):
        // variant index 1 + 32-byte BLAKE3 hash + RangeSpec::all() (len=1, start=0).
        let mut req_bytes = Vec::with_capacity(35);
        req_bytes.push(1u8);
        req_bytes.extend_from_slice(hash.as_bytes());
        req_bytes.extend_from_slice(&[1u8, 0u8]);
        send.write_all(&req_bytes).await?;
        send.finish()?;
        let mut buf = [0u8; 64];
        match timeout(TEST_TIMEOUT, recv.read(&mut buf)).await?? {
            Some(n) if n > 0 => Ok(()),
            _ => anyhow::bail!("observe stream rejected or closed without item"),
        }
    }

    #[tokio::test]
    async fn active_network_blob_authorization_blocks_inactive_swarm_and_blocked_blobs() -> Result<()> {
        let _sync_test_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        let dir = TempDir::new()?;
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db"))?);
        db.set_setting("pause_on_battery", "false")?;

        let store = BlobStore::load(&dir.path().join("blobs")).await?;
        let victim_secret = SecretKey::generate();
        let victim_ep = bind_minimal_loopback_endpoint(victim_secret.clone()).await?;

        // Store an inert sentinel blob in private swarm "swarm-a"
        db.switch_network("swarm-a")?;
        db.set_setting("pause_on_battery", "false")?;
        let private_payload = b"private-note-sentinel";
        let private_tag = store
            .blobs()
            .add_bytes(private_payload.to_vec())
            .await?;
        upsert_blob(
            &db,
            &private_tag.hash.to_hex().to_string(),
            Some("private-exam-notes.txt"),
            private_payload.len() as u64,
            true,
            None,
        )?;

        let mut victim = IrohEngine::new_for_loopback_test(
            victim_ep,
            victim_secret,
            db.clone(),
            store.clone(),
        );
        let attacker_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // 1. Control: unauthenticated peer fails while victim is on private swarm-a
        assert!(
            try_fetch_blob(&attacker_ep, victim.endpoint.addr(), private_tag.hash)
                .await
                .is_err(),
            "unauthenticated peer must be rejected on private swarm-a"
        );

        // 2. Switch to public swarm (same sequence as set_network_secret(""))
        db.switch_network("")?;
        db.set_setting("pause_on_battery", "false")?;
        victim.update_network_alpn(db.clone()).await;

        // 3. Private swarm-a blob MUST remain blocked after switching to public swarm
        assert!(
            try_fetch_blob(&attacker_ep, victim.endpoint.addr(), private_tag.hash)
                .await
                .is_err(),
            "private swarm-a blob must be rejected after switching to public swarm"
        );
        assert!(
            try_observe_blob(&attacker_ep, victim.endpoint.addr(), private_tag.hash)
                .await
                .is_err(),
            "ObserveRequest for private swarm-a blob must be rejected on public swarm"
        );

        // 4. A blob present in the public swarm catalog MUST succeed
        let public_payload = b"public-lecture-notes";
        let public_tag = store
            .blobs()
            .add_bytes(public_payload.to_vec())
            .await?;
        let public_hex = public_tag.hash.to_hex().to_string();
        upsert_blob(
            &db,
            &public_hex,
            Some("public-lecture-notes.txt"),
            public_payload.len() as u64,
            false,
            None,
        )?;

        let fetched = try_fetch_blob(&attacker_ep, victim.endpoint.addr(), public_tag.hash).await?;
        assert_eq!(&fetched[..], public_payload);
        try_observe_blob(&attacker_ep, victim.endpoint.addr(), public_tag.hash).await?;

        // 4b. Non-blob HashSeq traversal requests MUST be rejected even for a public hash
        assert!(
            try_fetch_hash_seq(&attacker_ep, victim.endpoint.addr(), public_tag.hash)
                .await
                .is_err(),
            "HashSeq GetRequest must be rejected to prevent cross-swarm child-hash smuggling"
        );

        // 5. GetManyRequest mixing an authorized public hash with an inactive private hash MUST fail
        assert!(
            try_fetch_many(
                &attacker_ep,
                victim.endpoint.addr(),
                vec![public_tag.hash, private_tag.hash],
            )
            .await
            .is_err(),
            "GetManyRequest containing any unauthorized hash must be rejected"
        );

        // 6. GetManyRequest containing only authorized public hashes MUST succeed
        try_fetch_many(
            &attacker_ep,
            victim.endpoint.addr(),
            vec![public_tag.hash],
        )
        .await?;

        // 7. A hash listed in blocked_blobs MUST be rejected even if it still exists in local_blobs/FsStore
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, 1, 'test-block')",
                rusqlite::params![&public_hex],
            )?;
        }
        assert!(
            try_fetch_blob(&attacker_ep, victim.endpoint.addr(), public_tag.hash)
                .await
                .is_err(),
            "blocked blob must be rejected even if present in local_blobs and FsStore"
        );

        crate::p2p::sync::clear_active_peers();
        Ok(())
    }

    #[test]
    fn vuln_08_legacy_redb_error_match_is_narrow() {
        assert!(IrohEngine::is_legacy_redb_error("incompatible redb v2 header"));
        assert!(IrohEngine::is_legacy_redb_error("please upgrade database"));
        assert!(IrohEngine::is_legacy_redb_error("unsupported file format version 1"));

        // Generic DB errors and unrelated migrations must NOT wipe blobs.db
        assert!(!IrohEngine::is_legacy_redb_error("Database error: disk full"));
        assert!(!IrohEngine::is_legacy_redb_error("schema migration failed"));
        assert!(!IrohEngine::is_legacy_redb_error("permission denied"));
    }

    #[tokio::test]
    async fn multi_workspace_simultaneous_sync_and_peer_scoped_blob_isolation() -> Result<()> {
        let _sync_test_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        // 1. Hub node simultaneously syncing Public (""), Private Alpha, and Private Beta.
        let hub_dir = TempDir::new()?;
        let hub_db = Arc::new(Database::open(&hub_dir.path().join("p2pstud.db"))?);
        hub_db.set_setting("pause_on_battery", "false")?;
        let hub_store = BlobStore::load(&hub_dir.path().join("blobs")).await?;
        let hub_secret = SecretKey::generate();
        let hub_ep = bind_minimal_loopback_endpoint(hub_secret.clone()).await?;

        let public_payload = b"hub-public-syllabus";
        let public_tag = hub_store.blobs().add_bytes(public_payload.to_vec()).await?;
        let public_hex = public_tag.hash.to_hex().to_string();
        upsert_blob(&hub_db, &public_hex, Some("public.txt"), public_payload.len() as u64, true, None)?;

        let alpha_secret = "multi-sync-alpha-2026";
        hub_db.switch_network(alpha_secret)?;
        hub_db.set_setting("pause_on_battery", "false")?;
        let alpha_payload = b"hub-alpha-exam-notes";
        let alpha_tag = hub_store.blobs().add_bytes(alpha_payload.to_vec()).await?;
        let alpha_hex = alpha_tag.hash.to_hex().to_string();
        upsert_blob(&hub_db, &alpha_hex, Some("alpha.txt"), alpha_payload.len() as u64, true, None)?;

        let beta_secret = "multi-sync-beta-2026";
        hub_db.switch_network(beta_secret)?;
        hub_db.set_setting("pause_on_battery", "false")?;
        let beta_payload = b"hub-beta-lab-report";
        let beta_tag = hub_store.blobs().add_bytes(beta_payload.to_vec()).await?;
        let beta_hex = beta_tag.hash.to_hex().to_string();
        upsert_blob(&hub_db, &beta_hex, Some("beta.txt"), beta_payload.len() as u64, true, None)?;

        // View Public while keeping both Private Alpha and Private Beta background-synced.
        hub_db.switch_network("")?;
        hub_db.set_workspace_sync_enabled(alpha_secret, true)?;
        hub_db.set_workspace_sync_enabled(beta_secret, true)?;

        // Pre-warm Argon2id keys before mounting the multi-workspace router.
        let _ = crate::p2p::sync::derive_swarm_auth_key_async(alpha_secret.to_string()).await;
        let _ = crate::p2p::sync::derive_swarm_auth_key_async(beta_secret.to_string()).await;

        let mut hub = IrohEngine::new_for_loopback_test(
            hub_ep,
            hub_secret,
            hub_db.clone(),
            hub_store.clone(),
        );

        // 2. Spin up three independent peer endpoints: Public, Alpha, Beta.
        let peer_pub_dir = TempDir::new()?;
        let peer_pub_db = Arc::new(Database::open(&peer_pub_dir.path().join("p2pstud.db"))?);
        peer_pub_db.set_setting("network_profile_override", "trusted")?;
        let peer_pub_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        let peer_alpha_dir = TempDir::new()?;
        let peer_alpha_db = Arc::new(Database::open(&peer_alpha_dir.path().join("p2pstud.db"))?);
        peer_alpha_db.switch_network(alpha_secret)?;
        peer_alpha_db.set_setting("network_profile_override", "trusted")?;
        let peer_alpha_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        let peer_beta_dir = TempDir::new()?;
        let peer_beta_db = Arc::new(Database::open(&peer_beta_dir.path().join("p2pstud.db"))?);
        peer_beta_db.switch_network(beta_secret)?;
        peer_beta_db.set_setting("network_profile_override", "trusted")?;
        let peer_beta_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // 3. All three peers simultaneously sync their own isolated catalog with the single hub!
        let hub_addr = hub.endpoint.addr();
        crate::p2p::sync::sync_catalog_with_peer_if_due(&peer_pub_ep, &peer_pub_db, None, hub_addr.clone()).await?;
        crate::p2p::sync::sync_catalog_with_peer_if_due(&peer_alpha_ep, &peer_alpha_db, None, hub_addr.clone()).await?;
        crate::p2p::sync::sync_catalog_with_peer_if_due(&peer_beta_ep, &peer_beta_db, None, hub_addr.clone()).await?;

        let has_hash = |db: &Database, hash: &str| -> bool {
            let conn = db.lock();
            conn.query_row(
                "SELECT 1 FROM local_blobs WHERE hash = ?1 LIMIT 1",
                rusqlite::params![hash],
                |_| Ok(()),
            )
            .is_ok()
        };

        assert!(has_hash(&peer_pub_db, &public_hex), "Public peer must receive public catalog");
        assert!(!has_hash(&peer_pub_db, &alpha_hex), "Public peer must NOT see Alpha catalog");
        assert!(!has_hash(&peer_pub_db, &beta_hex), "Public peer must NOT see Beta catalog");

        assert!(has_hash(&peer_alpha_db, &alpha_hex), "Alpha peer must receive Alpha catalog");
        assert!(!has_hash(&peer_alpha_db, &beta_hex), "Alpha peer must NOT see Beta catalog");
        assert!(!has_hash(&peer_alpha_db, &public_hex), "Alpha peer must NOT see Public catalog");

        assert!(has_hash(&peer_beta_db, &beta_hex), "Beta peer must receive Beta catalog");
        assert!(!has_hash(&peer_beta_db, &alpha_hex), "Beta peer must NOT see Alpha catalog");
        assert!(!has_hash(&peer_beta_db, &public_hex), "Beta peer must NOT see Public catalog");

        // 4. Peer-scoped blob isolation: each peer can fetch ONLY blobs from swarms it authenticated to!
        assert_eq!(
            &try_fetch_blob(&peer_alpha_ep, hub_addr.clone(), alpha_tag.hash).await?[..],
            alpha_payload
        );
        assert!(
            try_fetch_blob(&peer_alpha_ep, hub_addr.clone(), beta_tag.hash)
                .await
                .is_err(),
            "Peer authenticated to Alpha MUST NOT be able to fetch Beta's blob even while Beta is syncing"
        );

        assert_eq!(
            &try_fetch_blob(&peer_beta_ep, hub_addr.clone(), beta_tag.hash).await?[..],
            beta_payload
        );
        assert!(
            try_fetch_blob(&peer_beta_ep, hub_addr.clone(), alpha_tag.hash)
                .await
                .is_err(),
            "Peer authenticated to Beta MUST NOT be able to fetch Alpha's blob"
        );

        assert_eq!(
            &try_fetch_blob(&peer_pub_ep, hub_addr.clone(), public_tag.hash).await?[..],
            public_payload
        );
        assert!(
            try_fetch_blob(&peer_pub_ep, hub_addr.clone(), alpha_tag.hash)
                .await
                .is_err(),
            "Unauthenticated public peer MUST NOT fetch Alpha's private blob"
        );
        assert!(
            try_fetch_blob(&peer_pub_ep, hub_addr.clone(), beta_tag.hash)
                .await
                .is_err(),
            "Unauthenticated public peer MUST NOT fetch Beta's private blob"
        );

        // 5. Disabling background sync on Alpha immediately revokes Alpha blob access.
        hub_db.set_workspace_sync_enabled(alpha_secret, false)?;
        hub.update_network_alpn(hub_db.clone()).await;

        assert!(
            try_fetch_blob(&peer_alpha_ep, hub_addr.clone(), alpha_tag.hash)
                .await
                .is_err(),
            "Disabling Alpha background sync must immediately revoke Alpha blob access"
        );

        // Beta re-authenticates on the new router generation and continues syncing uninterrupted.
        crate::p2p::sync::clear_active_peers();
        crate::p2p::sync::sync_catalog_with_peer_if_due(&peer_beta_ep, &peer_beta_db, None, hub_addr.clone()).await?;
        assert_eq!(
            &try_fetch_blob(&peer_beta_ep, hub_addr, beta_tag.hash).await?[..],
            beta_payload
        );

        crate::p2p::sync::clear_active_peers();
        Ok(())
    }

    async fn setup_open_blob_server_with_limits(
        conn_semaphore: Arc<tokio::sync::Semaphore>,
        open_swarm_max_conn_lifetime: Duration,
        auth_semaphore: Arc<tokio::sync::Semaphore>,
        stream_rate_limiter: Arc<crate::p2p::sync::PeerRateLimiter>,
    ) -> Result<(TempDir, Endpoint, Router, BlobHash, &'static [u8])> {
        let dir = TempDir::new()?;
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db"))?);
        db.set_setting("pause_on_battery", "false")?;
        let store = BlobStore::load(&dir.path().join("blobs")).await?;

        let payload: &'static [u8] = b"bounded-blob-test-payload";
        let tag = store.blobs().add_bytes(payload.to_vec()).await?;
        let hex = tag.hash.to_hex().to_string();
        upsert_blob(&db, &hex, Some("notes.txt"), payload.len() as u64, true, None)?;

        let expected_gen = db.network_generation();
        let scopes = vec![AuthorizedWorkspaceScope {
            db: db.clone(),
            swarm_id: db.swarm_id(),
            is_open: true,
        }];
        let blobs = build_authorized_blobs_protocol_with_limits(
            &store,
            db.clone(),
            scopes,
            expected_gen,
            auth_semaphore,
            stream_rate_limiter,
        );
        let guarded = GuardedBlobsProtocol::new_multi(blobs, db, expected_gen, true, Vec::new())
            .with_battery_pause_override(false)
            .with_conn_semaphore(conn_semaphore)
            .with_open_swarm_max_conn_lifetime(open_swarm_max_conn_lifetime);

        let server_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let router = Router::builder(server_ep.clone())
            .accept(iroh_blobs::ALPN, guarded)
            .spawn();
        Ok((dir, server_ep, router, tag.hash, payload))
    }

    #[tokio::test]
    async fn guarded_blobs_rejects_excess_concurrent_connections_and_recovers() -> Result<()> {
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(2));
        let (_dir, server_ep, _router, hash, payload) = setup_open_blob_server_with_limits(
            conn_sem.clone(),
            Duration::from_secs(60),
            Arc::new(tokio::sync::Semaphore::new(16)),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(
                64,
                Duration::from_secs(10),
            )),
        )
        .await?;
        let server_addr = server_ep.addr();

        let c1_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let c2_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let c3_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // Open 2 concurrent connections and keep them alive after verifying a fetch on each.
        let conn1 = timeout(TEST_TIMEOUT, c1_ep.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        let bytes1 = timeout(
            TEST_TIMEOUT,
            iroh_blobs::get::request::get_blob(conn1.clone(), hash).bytes(),
        )
        .await??;
        assert_eq!(&bytes1[..], payload);

        let conn2 = timeout(TEST_TIMEOUT, c2_ep.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        let bytes2 = timeout(
            TEST_TIMEOUT,
            iroh_blobs::get::request::get_blob(conn2.clone(), hash).bytes(),
        )
        .await??;
        assert_eq!(&bytes2[..], payload);

        // Both permits are now occupied; a 3rd concurrent connection MUST be rejected.
        assert_eq!(conn_sem.available_permits(), 0);
        assert!(
            try_fetch_blob(&c3_ep, server_addr.clone(), hash)
                .await
                .is_err(),
            "3rd concurrent blob connection must be rejected when connection semaphore is exhausted"
        );

        // Close conn1 and wait for its permit to be released, then verify new connections succeed.
        conn1.close(0u32.into(), b"done");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while conn_sem.available_permits() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            conn_sem.available_permits() >= 1,
            "closing a connection must release its semaphore permit"
        );

        let recovered = try_fetch_blob(&c3_ep, server_addr, hash).await?;
        assert_eq!(&recovered[..], payload);

        conn2.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn guarded_blobs_closes_open_swarm_connection_after_max_lifetime() -> Result<()> {
        let (_dir, server_ep, _router, hash, payload) = setup_open_blob_server_with_limits(
            Arc::new(tokio::sync::Semaphore::new(8)),
            Duration::from_millis(200),
            Arc::new(tokio::sync::Semaphore::new(16)),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(
                64,
                Duration::from_secs(10),
            )),
        )
        .await?;
        let server_addr = server_ep.addr();
        let client_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        let conn = timeout(TEST_TIMEOUT, client_ep.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        let bytes = timeout(
            TEST_TIMEOUT,
            iroh_blobs::get::request::get_blob(conn.clone(), hash).bytes(),
        )
        .await??;
        assert_eq!(&bytes[..], payload);

        // Keep the open-swarm connection idle and verify the server closes it once the lifetime cap elapses.
        let close_reason = timeout(Duration::from_secs(3), conn.closed())
            .await
            .expect("open-swarm connection must close after max lifetime");
        let close_str = format!("{close_reason:?}");
        assert!(
            close_str.contains("conn_lifetime_expired") || close_str.contains("ApplicationClosed"),
            "expected application close due to open-swarm lifetime expiry, got: {close_str}"
        );

        // A fresh connection afterwards should still succeed cleanly.
        let fresh = try_fetch_blob(&client_ep, server_addr, hash).await?;
        assert_eq!(&fresh[..], payload);
        Ok(())
    }

    #[tokio::test]
    async fn authorized_blobs_enforces_per_stream_rate_limit_on_multiplexed_connection() -> Result<()> {
        let (_dir, server_ep, _router, hash, payload) = setup_open_blob_server_with_limits(
            Arc::new(tokio::sync::Semaphore::new(8)),
            Duration::from_secs(60),
            Arc::new(tokio::sync::Semaphore::new(16)),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(
                3,
                Duration::from_secs(10),
            )),
        )
        .await?;
        let server_addr = server_ep.addr();

        let peer_a = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let peer_b = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // Open ONE QUIC connection for peer_a and multiplex 4 blob streams over it.
        let conn_a = timeout(TEST_TIMEOUT, peer_a.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        for idx in 0..3 {
            let bytes = timeout(
                TEST_TIMEOUT,
                iroh_blobs::get::request::get_blob(conn_a.clone(), hash).bytes(),
            )
            .await??;
            assert_eq!(&bytes[..], payload, "stream {idx} within budget must succeed");
        }

        // 4th multiplexed stream on the same connection MUST be rate-limited.
        let fourth = timeout(
            TEST_TIMEOUT,
            iroh_blobs::get::request::get_blob(conn_a.clone(), hash).bytes(),
        )
        .await;
        assert!(
            matches!(fourth, Ok(Err(_))),
            "4th multiplexed stream from same peer must be rejected by per-stream rate limiter"
        );

        // An independent peer MUST NOT be affected by peer_a's rate limit.
        let peer_b_bytes = try_fetch_blob(&peer_b, server_addr, hash).await?;
        assert_eq!(&peer_b_bytes[..], payload);

        conn_a.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn authorized_blobs_enforces_auth_semaphore_concurrency_cap() -> Result<()> {
        let auth_sem = Arc::new(tokio::sync::Semaphore::new(1));
        let (_dir, server_ep, _router, hash, payload) = setup_open_blob_server_with_limits(
            Arc::new(tokio::sync::Semaphore::new(8)),
            Duration::from_secs(60),
            auth_sem.clone(),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(
                64,
                Duration::from_secs(10),
            )),
        )
        .await?;
        let server_addr = server_ep.addr();
        let client_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // Exhaust the authorization semaphore before sending requests.
        let held_permit = auth_sem.clone().acquire_owned().await?;

        assert!(
            try_fetch_blob(&client_ep, server_addr.clone(), hash)
                .await
                .is_err(),
            "GetRequest must be rejected immediately when auth semaphore is exhausted"
        );
        assert!(
            try_fetch_many(&client_ep, server_addr.clone(), vec![hash])
                .await
                .is_err(),
            "GetManyRequest must be rejected immediately when auth semaphore is exhausted"
        );
        assert!(
            try_observe_blob(&client_ep, server_addr.clone(), hash)
                .await
                .is_err(),
            "ObserveRequest must be rejected immediately when auth semaphore is exhausted"
        );

        // Releasing the permit restores normal authorization.
        drop(held_permit);
        let bytes = try_fetch_blob(&client_ep, server_addr.clone(), hash).await?;
        assert_eq!(&bytes[..], payload);
        try_fetch_many(&client_ep, server_addr, vec![hash]).await?;
        Ok(())
    }

    #[test]
    fn batched_blob_authorization_filters_active_quarantined_blocked_and_deleted() -> Result<()> {
        let dir = TempDir::new()?;
        let db = Database::open(&dir.path().join("p2pstud.db"))?;
        let now = crate::storage::blob_tracker::now_unix();

        let h_ok_1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let h_ok_2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let h_missing = "3333333333333333333333333333333333333333333333333333333333333333";
        let h_quarantined_active = "4444444444444444444444444444444444444444444444444444444444444444";
        let h_quarantined_expired = "5555555555555555555555555555555555555555555555555555555555555555";
        let h_blocked = "6666666666666666666666666666666666666666666666666666666666666666";
        let h_deleted = "7777777777777777777777777777777777777777777777777777777777777777";

        for (idx, h) in [
            h_ok_1,
            h_ok_2,
            h_quarantined_active,
            h_quarantined_expired,
            h_blocked,
            h_deleted,
        ]
        .iter()
        .enumerate()
        {
            let name = format!("f_{idx}.txt");
            upsert_blob(&db, h, Some(&name), 10, true, None)?;
        }

        {
            let conn = db.lock();
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                rusqlite::params![now + 3600, h_quarantined_active],
            )?;
            conn.execute(
                "UPDATE local_blobs SET is_quarantined = 1, quarantine_expires_at = ?1 WHERE hash = ?2",
                rusqlite::params![now - 10, h_quarantined_expired],
            )?;
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES (?1, ?2, 'test')",
                rusqlite::params![h_blocked, now],
            )?;
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature) VALUES (?1, 'test-owner', ?2, '')",
                rusqlite::params![h_deleted, now],
            )?;
        }

        // Empty input returns empty set.
        assert!(
            crate::storage::blob_tracker::filter_authorized_blobs_for_serving(&db, &[])?.is_empty()
        );

        // Single-hash fast path normalizes uppercase input.
        let single = crate::storage::blob_tracker::filter_authorized_blobs_for_serving(
            &db,
            &[h_ok_1.to_ascii_uppercase()],
        )?;
        assert_eq!(single, HashSet::from([h_ok_1.to_string()]));

        // Multi-hash batched query returns only authorized hashes.
        let batch = crate::storage::blob_tracker::filter_authorized_blobs_for_serving(
            &db,
            &[
                h_ok_1.to_ascii_uppercase(),
                h_ok_2.to_string(),
                h_missing.to_string(),
                h_quarantined_active.to_string(),
                h_quarantined_expired.to_string(),
                h_blocked.to_string(),
                h_deleted.to_string(),
            ],
        )?;
        assert_eq!(
            batch,
            HashSet::from([
                h_ok_1.to_string(),
                h_ok_2.to_string(),
                h_quarantined_expired.to_string(),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn bind_quic_endpoint_binds_offline_endpoint_with_disabled_relay() -> Result<()> {
        let secret_key = SecretKey::generate();
        let expected_id = secret_key.public();

        let endpoint = bind_quic_endpoint(
            secret_key,
            RelayMode::Disabled,
            iroh::endpoint_info::AddrFilter::unfiltered(),
        )
        .await?;

        assert_eq!(endpoint.id(), expected_id);
        endpoint.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn guarded_blobs_per_peer_cap_prevents_single_peer_exhausting_global_permits() -> Result<()> {
        let dir = TempDir::new()?;
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db"))?);
        let store = BlobStore::load(dir.path().join("blobs")).await?;
        let payload: &[u8] = b"per-peer blob concurrency defense payload";
        let tag = store.blobs().add_bytes(payload.to_vec()).await?;
        let hash_hex = tag.hash.to_hex().to_string();
        upsert_blob(&db, &hash_hex, Some("course/per_peer.txt"), payload.len() as u64, false, None)?;

        let expected_gen = db.network_generation();
        let scopes = vec![AuthorizedWorkspaceScope {
            db: db.clone(),
            swarm_id: db.swarm_id(),
            is_open: true,
        }];
        let blobs = build_authorized_blobs_protocol_with_limits(
            &store,
            db.clone(),
            scopes,
            expected_gen,
            Arc::new(tokio::sync::Semaphore::new(16)),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(64, Duration::from_secs(10))),
        );
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(4));
        let peer_conns = Arc::new(crate::p2p::sync::PeerConcurrencyTracker::new(2));
        let guarded = GuardedBlobsProtocol::new_multi(blobs, db, expected_gen, true, Vec::new())
            .with_battery_pause_override(false)
            .with_conn_semaphore(conn_sem.clone())
            .with_peer_conns(peer_conns)
            .with_open_swarm_max_conn_lifetime(Duration::from_secs(60))
            .with_idle_timeout(Duration::from_secs(60));

        let server_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let _router = Router::builder(server_ep.clone())
            .accept(iroh_blobs::ALPN, guarded)
            .spawn();
        let server_addr = server_ep.addr();

        let peer_a = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let peer_b = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;

        // Peer A opens 2 concurrent connections (at its per-peer cap of 2).
        let c1 = timeout(TEST_TIMEOUT, peer_a.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        let b1 = timeout(TEST_TIMEOUT, iroh_blobs::get::request::get_blob(c1.clone(), tag.hash).bytes()).await??;
        assert_eq!(&b1[..], payload);

        let c2 = timeout(TEST_TIMEOUT, peer_a.connect(server_addr.clone(), iroh_blobs::ALPN)).await??;
        let b2 = timeout(TEST_TIMEOUT, iroh_blobs::get::request::get_blob(c2.clone(), tag.hash).bytes()).await??;
        assert_eq!(&b2[..], payload);

        // Peer A's 3rd concurrent connection MUST be rejected while 2 global permits remain free.
        assert_eq!(conn_sem.available_permits(), 2);
        assert!(
            try_fetch_blob(&peer_a, server_addr.clone(), tag.hash)
                .await
                .is_err(),
            "3rd simultaneous blob connection from same peer must be rejected by per-peer cap"
        );

        // Peer B MUST still succeed using the remaining global permits.
        let b_peer = try_fetch_blob(&peer_b, server_addr, tag.hash).await?;
        assert_eq!(&b_peer[..], payload);

        c1.close(0u32.into(), b"done");
        c2.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn guarded_blobs_closes_idle_connection_after_idle_timeout() -> Result<()> {
        let dir = TempDir::new()?;
        let db = Arc::new(Database::open(&dir.path().join("p2pstud.db"))?);
        let store = BlobStore::load(dir.path().join("blobs")).await?;
        let payload: &[u8] = b"idle blob timeout defense payload";
        let tag = store.blobs().add_bytes(payload.to_vec()).await?;
        let hash_hex = tag.hash.to_hex().to_string();
        upsert_blob(&db, &hash_hex, Some("course/idle.txt"), payload.len() as u64, false, None)?;

        let expected_gen = db.network_generation();
        let scopes = vec![AuthorizedWorkspaceScope {
            db: db.clone(),
            swarm_id: db.swarm_id(),
            is_open: true,
        }];
        let blobs = build_authorized_blobs_protocol_with_limits(
            &store,
            db.clone(),
            scopes,
            expected_gen,
            Arc::new(tokio::sync::Semaphore::new(16)),
            Arc::new(crate::p2p::sync::PeerRateLimiter::new(64, Duration::from_secs(10))),
        );
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(2));
        let peer_conns = Arc::new(crate::p2p::sync::PeerConcurrencyTracker::new(2));
        let guarded = GuardedBlobsProtocol::new_multi(blobs, db, expected_gen, true, Vec::new())
            .with_battery_pause_override(false)
            .with_conn_semaphore(conn_sem.clone())
            .with_peer_conns(peer_conns.clone())
            .with_open_swarm_max_conn_lifetime(Duration::from_secs(60))
            .with_idle_timeout(Duration::from_millis(200));

        let server_ep = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let _router = Router::builder(server_ep.clone())
            .accept(iroh_blobs::ALPN, guarded)
            .spawn();
        let server_addr = server_ep.addr();

        let idle_peer = bind_minimal_loopback_endpoint(SecretKey::generate()).await?;
        let idle_conn = timeout(
            TEST_TIMEOUT,
            idle_peer.connect(server_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;

        // Wait for the server to close the silent idle connection after 200ms idle timeout.
        let closed_reason = timeout(Duration::from_secs(3), idle_conn.closed()).await?;
        let reason_str = format!("{closed_reason:?}");
        assert!(
            reason_str.contains("idle_timeout") || reason_str.contains("ApplicationClosed"),
            "idle blob connection should be closed by idle_timeout, got: {reason_str}"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while (conn_sem.available_permits() < 2 || peer_conns.active_count(idle_peer.id()) > 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(conn_sem.available_permits(), 2);
        assert_eq!(peer_conns.active_count(idle_peer.id()), 0);
        Ok(())
    }
}
