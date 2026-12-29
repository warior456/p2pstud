// src-tauri/src/bin/anchor.rs
// Headless VPS anchor node binary.
//
// Provides:
//   - Full-mirror blob storage (eviction disabled)
//   - Private-workspace peer authentication & per-peer connection rate limiting on iroh-blobs
//   - Optional embedded iroh-net relay server on port 443 (TLS) with per-client rate limiting
//
// Run as:   anchor --data-dir /var/lib/p2pstud --workspace-id <ID>
// No-relay: anchor --data-dir /var/lib/p2pstud --workspace-id <ID> --no-relay

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use iroh::endpoint::presets;
use iroh::protocol::{ProtocolHandler, Router};
use iroh::{Endpoint, EndpointId, RelayMode, SecretKey};
use iroh_blobs::provider::events::{
    AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode,
    ThrottleMode,
};
use iroh_blobs::store::fs::FsStore as BlobStore;
use iroh_blobs::BlobsProtocol;
use tokio::signal;
use tokio::sync::Semaphore;
use tracing_subscriber::EnvFilter;

// Reuse shared identity and private-swarm auth logic from the library crate.
use p2pstud_lib::p2p::identity::load_or_create_secret_key;
use p2pstud_lib::p2p::sync::{
    check_swarm_auth_failure_backoff, compute_swarm_auth_mac_with_key, derive_swarm_auth_key,
    derive_sync_alpn, record_swarm_auth_failure, verify_swarm_auth_mac_with_key,
    PeerConcurrencyTracker, SyncMessage, AUTH_STREAM_IO_TIMEOUT, DEFAULT_SYNC_ALPN,
    MAX_CONCURRENT_STREAMS_PER_PEER, SWARM_AUTH_TTL, SYNC_CONN_IDLE_TIMEOUT,
    UNAUTH_STREAM_IO_TIMEOUT,
};

/// P2P Campus Workspace — headless anchor node
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Directory for blob storage and the secret key file.
    #[arg(long, default_value = "/var/lib/p2pstud")]
    data_dir: PathBuf,

    /// Port for the embedded iroh-net relay server (TLS).
    #[arg(long, default_value_t = 443)]
    relay_port: u16,

    /// Bind IP address for the embedded relay when `--allow-insecure-http-relay` is used.
    /// Defaults to `127.0.0.1` (reverse proxy on same host); set `0.0.0.0` in Docker bridge setups.
    #[arg(long, default_value = "127.0.0.1")]
    relay_bind_addr: String,

    /// Directory containing TLS cert (fullchain.pem) and key (privkey.pem).
    #[allow(dead_code)]
    #[arg(long, default_value = "/etc/letsencrypt/live/relay.yourcampus.org")]
    cert_dir: PathBuf,

    /// Optional private workspace namespace ID/secret to mirror.
    /// When set, peers must authenticate on the derived private sync ALPN before fetching blobs.
    /// Defaults to the public shared campus swarm if omitted.
    #[arg(long)]
    workspace_id: Option<String>,

    /// Maximum receive bytes/sec per client on the embedded relay server (`relay_cfg.limits.client_rx`).
    /// Applies only to the embedded relay; unused when `--no-relay` is set and does not throttle
    /// `iroh-blobs` egress (use Linux `tc` / `wondershaper` for hard VPS blob egress limits).
    #[arg(long, default_value_t = 153_600)]
    max_session_bps: u32,

    /// [DEPRECATED / no-op] Previously reserved for aggregate blob egress throttling.
    /// `iroh-blobs` does not expose aggregate byte throttling; enforce hard VPS egress caps
    /// with Linux `tc` / `wondershaper`.
    #[arg(long)]
    max_aggregate_bps: Option<u32>,

    /// Disable the embedded relay server; run as a storage-only node.
    /// Use this when the relay is hosted separately, or inside Docker with
    /// the relay already running.
    #[arg(long, default_value_t = false)]
    no_relay: bool,

    /// Explicitly opt in to running the embedded relay over cleartext HTTP (local dev only).
    /// SECURITY (AUDIT-37): Refuses plain HTTP relay in production unless explicitly requested.
    #[arg(long, default_value_t = false)]
    allow_insecure_http_relay: bool,

    /// Health check mode: prints "OK" and exits 0 if the binary can be exec'd.
    /// Used by Docker HEALTHCHECK.
    #[arg(long, default_value_t = false)]
    health_check: bool,
}

/// Wire docker/.env.example environment variables as fallbacks (AUDIT-61).
fn apply_env_fallbacks<F>(args: &mut Args, mut get_env: F)
where
    F: FnMut(&str) -> Option<String>,
{
    if args.data_dir == std::path::Path::new("/var/lib/p2pstud") {
        if let Some(env_dir) = get_env("P2PSTUD_DATA_DIR") {
            if !env_dir.trim().is_empty() {
                args.data_dir = PathBuf::from(env_dir.trim());
            }
        }
    }
    if args.workspace_id.is_none() {
        if let Some(ws) = get_env("P2PSTUD_WORKSPACE_ID") {
            if !ws.trim().is_empty() {
                args.workspace_id = Some(ws.trim().to_string());
            }
        }
    }
    if !args.no_relay {
        if let Some(v) = get_env("P2PSTUD_NO_RELAY") {
            if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
                args.no_relay = true;
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args::parse();
    apply_env_fallbacks(&mut args, |key| std::env::var(key).ok());

    if args.health_check {
        println!("OK");
        return Ok(());
    }

    // Initialise logging.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "anchor=info,iroh=warn".into()),
        )
        .init();

    std::fs::create_dir_all(&args.data_dir)
        .with_context(|| format!("creating data dir {}", args.data_dir.display()))?;

    tracing::info!(data_dir = %args.data_dir.display(), "Starting anchor node");

    // Load or generate persistent node identity.
    let secret_key: SecretKey = load_or_create_secret_key(&args.data_dir)?;
    let node_id = secret_key.public();
    tracing::info!(%node_id, "Node identity loaded");

    // Open blob store.
    let blob_dir = args.data_dir.join("blobs");
    std::fs::create_dir_all(&blob_dir)?;
    let store = BlobStore::load(&blob_dir).await?;

    // Build QUIC endpoint (PortmapperConfig::Disabled prevents UPnP SSDP / NAT-PMP multicast leaks, AUDIT-10).
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(secret_key)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .relay_mode(if args.no_relay {
            RelayMode::Default
        } else {
            // When this node IS the relay, disable relay fallback for itself.
            RelayMode::Disabled
        })
        .bind()
        .await?;

    tracing::info!(addr = ?endpoint.addr(), "Endpoint bound");

    if args.cert_dir != std::path::Path::new("/etc/letsencrypt/live/relay.yourcampus.org") {
        tracing::warn!(
            cert_dir = %args.cert_dir.display(),
            "`--cert-dir` is not loaded directly by the embedded relay; terminate TLS via reverse proxy (Caddy/nginx) or use `--no-relay`"
        );
    }

    // Attach hardened & guarded blobs protocol (Push disabled, HashSeq rejected, GetMany capped,
    // connection/rate bounds, and private-workspace auth handshake handler when configured).
    let rate_limiter = Arc::new(AnchorRateLimiter::default_limits());
    let (running_router, workspace_auth_enabled) =
        spawn_anchor_router(endpoint, &store, args.workspace_id.as_deref(), rate_limiter);

    if let Some(deprecated_bps) = args.max_aggregate_bps {
        tracing::warn!(
            max_aggregate_bps = deprecated_bps,
            "--max-aggregate-bps is deprecated and has no effect; enforce hard VPS blob egress limits via Linux tc/wondershaper"
        );
    }

    // Relay server (optional).
    let _relay_server = if !args.no_relay {
        start_relay_server(&args).await?
    } else {
        None
    };

    tracing::info!(
        no_relay = args.no_relay,
        workspace_auth_enabled,
        embedded_relay_max_session_bps = if args.no_relay {
            None
        } else {
            Some(args.max_session_bps)
        },
        "Anchor node running — press Ctrl+C to stop (enforce hard VPS blob egress limits via Linux tc/wondershaper)"
    );

    // Wait for shutdown signal.
    signal::ctrl_c().await.context("waiting for Ctrl+C")?;
    tracing::info!("Shutting down anchor node");

    let _ = running_router.shutdown().await;
    if let Some(relay) = _relay_server {
        let _ = relay.shutdown().await;
    }
    Ok(())
}

/// Maximum number of hashes accepted in a single `GetManyRequest` on the anchor node.
const MAX_ANCHOR_GET_MANY_HASHES: usize = 256;

/// Maximum concurrent incoming `iroh_blobs` connections accepted by the anchor node.
const MAX_ANCHOR_CONCURRENT_CONNS: usize = 256;

/// Maximum concurrent incoming `iroh_blobs` connections allowed per remote peer.
const MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER: usize = 4;

/// Maximum lifetime of a public-anchor `iroh_blobs` connection before recycling so a small
/// group of peers cannot permanently hold all concurrency permits.
const PUBLIC_ANCHOR_MAX_CONN_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// Maximum number of tracked `connection_id -> EndpointId` entries in `build_hardened_anchor_blobs_protocol`.
const MAX_ANCHOR_TRACKED_BLOB_CONNECTIONS: usize = 1024;

/// Build a `BlobsProtocol` for the anchor node with `Push` disabled, non-blob `HashSeq`
/// traversal rejected, `GetMany` batch size capped, and per-peer stream rate limiting
/// across multiplexed `GetRequest`/`GetManyRequest`/`ObserveRequest` streams (TRACK-6).
fn build_hardened_anchor_blobs_protocol(store: &BlobStore) -> BlobsProtocol {
    build_hardened_anchor_blobs_protocol_with_limiter(
        store,
        Arc::new(AnchorRateLimiter::default_stream_limits()),
    )
}

fn build_hardened_anchor_blobs_protocol_with_limiter(
    store: &BlobStore,
    stream_rate_limiter: Arc<AnchorRateLimiter>,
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
    let conn_peers: Arc<RwLock<HashMap<u64, (EndpointId, Instant)>>> =
        Arc::new(RwLock::new(HashMap::new()));
    tokio::spawn(async move {
        let max_conn_entry_age = SWARM_AUTH_TTL.max(PUBLIC_ANCHOR_MAX_CONN_LIFETIME);
        while let Some(msg) = rx.recv().await {
            match msg {
                ProviderMessage::ClientConnected(msg) => {
                    let decision = if let Some(ep_id) = msg.inner.endpoint_id {
                        match conn_peers.write() {
                            Ok(mut map) => {
                                let now = Instant::now();
                                if !map.contains_key(&msg.inner.connection_id)
                                    && map.len() >= MAX_ANCHOR_TRACKED_BLOB_CONNECTIONS
                                {
                                    map.retain(|_, (_, ts)| {
                                        now.saturating_duration_since(*ts) < max_conn_entry_age
                                    });
                                }
                                if !map.contains_key(&msg.inner.connection_id)
                                    && map.len() >= MAX_ANCHOR_TRACKED_BLOB_CONNECTIONS
                                {
                                    if let Some(oldest_conn_id) = map
                                        .iter()
                                        .min_by_key(|(_, (_, ts))| *ts)
                                        .map(|(cid, _)| *cid)
                                    {
                                        map.remove(&oldest_conn_id);
                                    }
                                    tracing::warn!(
                                        remote = %ep_id,
                                        "Anchor blob connection peer map cap reached; evicted oldest entry"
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
                            "Anchor rejected GetRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Anchor per-peer blob stream rate limit exceeded; rejecting GetRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let decision = if msg.inner.request.ranges.is_blob() {
                        Ok(())
                    } else {
                        tracing::warn!(
                            hash = %msg.inner.request.hash,
                            remote = %remote_id,
                            "Anchor rejected non-blob (HashSeq) GetRequest"
                        );
                        Err(AbortReason::Permission)
                    };
                    let _ = msg.tx.send(decision).await;
                }
                ProviderMessage::GetManyRequestReceived(msg) => {
                    let Some(remote_id) = conn_peers
                        .read()
                        .ok()
                        .and_then(|map| map.get(&msg.inner.connection_id).map(|(id, _)| *id))
                    else {
                        tracing::warn!(
                            connection_id = msg.inner.connection_id,
                            "Anchor rejected GetManyRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Anchor per-peer blob stream rate limit exceeded; rejecting GetManyRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let count = msg.inner.request.hashes.len();
                    let decision = if count > 0 && count <= MAX_ANCHOR_GET_MANY_HASHES {
                        Ok(())
                    } else {
                        tracing::warn!(
                            count,
                            remote = %remote_id,
                            "Anchor rejected GetManyRequest outside allowed hash bounds"
                        );
                        Err(AbortReason::Permission)
                    };
                    let _ = msg.tx.send(decision).await;
                }
                ProviderMessage::ObserveRequestReceived(msg) => {
                    let Some(remote_id) = conn_peers
                        .read()
                        .ok()
                        .and_then(|map| map.get(&msg.inner.connection_id).map(|(id, _)| *id))
                    else {
                        tracing::warn!(
                            connection_id = msg.inner.connection_id,
                            "Anchor rejected ObserveRequest for unknown connection_id"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    };
                    if !stream_rate_limiter.check(remote_id) {
                        tracing::warn!(
                            remote = %remote_id,
                            "Anchor per-peer blob stream rate limit exceeded; rejecting ObserveRequest"
                        );
                        let _ = msg.tx.send(Err(AbortReason::Permission)).await;
                        continue;
                    }
                    let _ = msg.tx.send(Ok(())).await;
                }
                ProviderMessage::PushRequestReceived(msg) => {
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

/// Start the embedded iroh-net relay server.
/// SECURITY (AUDIT-37): Refuses to silently fall back to cleartext HTTP on port 443 when TLS is
/// expected (use `--no-relay` with the public EU relay or terminate TLS via reverse proxy +
/// `--allow-insecure-http-relay` on a localhost bind). Applies per-client rate limits via `Limits`.
async fn start_relay_server(args: &Args) -> Result<Option<iroh_relay::server::Server>> {
    if !args.allow_insecure_http_relay {
        anyhow::bail!(
            "Embedded relay TLS termination requires a reverse proxy (Caddy/nginx) or `--no-relay` \
             (zero-domain mode using public EU relay). Refusing to start cleartext HTTP relay on \
             port {} without explicit `--allow-insecure-http-relay`.",
            args.relay_port
        );
    }

    let addr: SocketAddr = format!("{}:{}", args.relay_bind_addr.trim(), args.relay_port).parse()?;
    tracing::warn!(
        relay_addr = %addr,
        "Starting embedded HTTP relay (put TLS reverse proxy in front)"
    );

    let mut relay_cfg = iroh_relay::server::RelayConfig::new(addr);
    if let Some(bps) = std::num::NonZeroU32::new(args.max_session_bps) {
        let mut rl = iroh_relay::server::ClientRateLimit::new(bps);
        rl.max_burst_bytes = std::num::NonZeroU32::new(args.max_session_bps.saturating_mul(2));
        relay_cfg.limits.client_rx = Some(rl);
    }

    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(relay_cfg);

    let server = iroh_relay::server::Server::spawn(config).await?;
    tracing::info!("Embedded relay server running successfully with per-client rate limits");
    Ok(Some(server))
}

/// Bounded LRU + TTL registry of peers that have completed private-workspace authentication
/// on the anchor's sync ALPN (F-08).
#[derive(Debug)]
struct AnchorAuthState {
    peers: RwLock<HashMap<EndpointId, Instant>>,
    ttl: Duration,
}

impl Default for AnchorAuthState {
    fn default() -> Self {
        Self::with_ttl(SWARM_AUTH_TTL)
    }
}

impl AnchorAuthState {
    const MAX_AUTHENTICATED_PEERS: usize = 2048;

    fn with_ttl(ttl: Duration) -> Self {
        Self {
            peers: RwLock::new(HashMap::new()),
            ttl,
        }
    }

    fn record_authenticated(&self, peer_id: EndpointId) {
        self.record_authenticated_at(peer_id, Instant::now());
    }

    fn record_authenticated_at(&self, peer_id: EndpointId, ts: Instant) {
        if let Ok(mut lock) = self.peers.write() {
            let now = Instant::now();
            lock.retain(|_, recorded| now.saturating_duration_since(*recorded) < self.ttl);
            if !lock.contains_key(&peer_id) && lock.len() >= Self::MAX_AUTHENTICATED_PEERS {
                if let Some(oldest) = lock.iter().min_by_key(|(_, recorded)| **recorded).map(|(k, _)| *k) {
                    lock.remove(&oldest);
                }
            }
            lock.insert(peer_id, ts);
        }
    }

    fn remaining_ttl(&self, peer_id: EndpointId) -> Option<Duration> {
        let lock = self.peers.read().ok()?;
        let &ts = lock.get(&peer_id)?;
        let elapsed = Instant::now().saturating_duration_since(ts);
        self.ttl.checked_sub(elapsed).filter(|d| !d.is_zero())
    }

    fn is_authenticated(&self, peer_id: EndpointId) -> bool {
        self.remaining_ttl(peer_id).is_some()
    }
}

/// Per-peer incoming connection/stream rate limiter for the headless anchor node.
#[derive(Debug)]
struct AnchorRateLimiter {
    entries: Mutex<HashMap<EndpointId, (u32, Instant)>>,
    max_per_window: u32,
    window: Duration,
}

impl AnchorRateLimiter {
    const DEFAULT_MAX_PER_WINDOW: u32 = 40;
    const DEFAULT_MAX_STREAMS_PER_WINDOW: u32 = 120;
    const DEFAULT_WINDOW: Duration = Duration::from_secs(10);
    const MAX_TRACKED_PEERS: usize = 4096;

    fn new(max_per_window: u32, window: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_per_window,
            window,
        }
    }

    fn default_limits() -> Self {
        Self::new(Self::DEFAULT_MAX_PER_WINDOW, Self::DEFAULT_WINDOW)
    }

    fn default_stream_limits() -> Self {
        Self::new(Self::DEFAULT_MAX_STREAMS_PER_WINDOW, Self::DEFAULT_WINDOW)
    }

    fn check(&self, peer_id: EndpointId) -> bool {
        // Fail closed on poisoned mutex rather than bypassing rate limit.
        let mut lock = match self.entries.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };

        let now = Instant::now();
        if lock.len() >= 1024 {
            lock.retain(|_, (_, ts)| now.duration_since(*ts) <= self.window * 2);
        }
        if !lock.contains_key(&peer_id) && lock.len() >= Self::MAX_TRACKED_PEERS {
            // Prune entries whose rate-limit window has already expired before evicting active peers.
            lock.retain(|_, (_, ts)| now.duration_since(*ts) <= self.window);
            if lock.len() >= Self::MAX_TRACKED_PEERS {
                // Prefer evicting the oldest under-limit peer so single-request ephemeral floods
                // cannot reset active rate-limit bans; fall back to the oldest entry overall when
                // all tracked peers are throttled.
                let evict_key = lock
                    .iter()
                    .filter(|(_, (count, _))| *count < self.max_per_window)
                    .min_by_key(|(_, (_, ts))| *ts)
                    .or_else(|| lock.iter().min_by_key(|(_, (_, ts))| *ts))
                    .map(|(k, _)| *k);
                if let Some(key) = evict_key {
                    lock.remove(&key);
                }
            }
        }

        let entry = lock.entry(peer_id).or_insert((0, now));
        if now.duration_since(entry.1) > self.window {
            *entry = (1, now);
            true
        } else if entry.0 < self.max_per_window {
            entry.0 += 1;
            true
        } else {
            false
        }
    }
}

/// Guarded `BlobsProtocol` wrapper for the headless anchor node.
/// - Enforces private-workspace peer authentication when `--workspace-id` is configured.
/// - Enforces per-peer incoming connection rate limiting, per-peer concurrent connection caps,
///   global concurrent connection bounds, and public-anchor connection lifetime limits.
#[derive(Debug, Clone)]
struct AnchorBlobsProtocol {
    inner: BlobsProtocol,
    auth_state: Option<Arc<AnchorAuthState>>,
    rate_limiter: Arc<AnchorRateLimiter>,
    conn_semaphore: Arc<Semaphore>,
    peer_conns: Arc<PeerConcurrencyTracker>,
    public_max_conn_lifetime: Duration,
}

impl AnchorBlobsProtocol {
    fn new(
        inner: BlobsProtocol,
        auth_state: Option<Arc<AnchorAuthState>>,
        rate_limiter: Arc<AnchorRateLimiter>,
    ) -> Self {
        Self {
            inner,
            auth_state,
            rate_limiter,
            conn_semaphore: Arc::new(Semaphore::new(MAX_ANCHOR_CONCURRENT_CONNS)),
            peer_conns: Arc::new(PeerConcurrencyTracker::new(
                MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER,
            )),
            public_max_conn_lifetime: PUBLIC_ANCHOR_MAX_CONN_LIFETIME,
        }
    }

    #[cfg(test)]
    fn with_public_max_conn_lifetime(mut self, max_lifetime: Duration) -> Self {
        self.public_max_conn_lifetime = max_lifetime;
        self
    }
}

impl ProtocolHandler for AnchorBlobsProtocol {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            let remote_id = connection.remote_id();
            let remaining_auth_ttl = if let Some(auth_state) = &this.auth_state {
                match auth_state.remaining_ttl(remote_id) {
                    Some(ttl) => Some(ttl),
                    None => {
                        tracing::warn!(
                            remote = %remote_id,
                            "Rejected unauthenticated or expired blob request on private workspace anchor"
                        );
                        connection.close(2u32.into(), b"unauthorized_workspace_peer");
                        return Ok(());
                    }
                }
            } else {
                None
            };
            if !this.rate_limiter.check(remote_id) {
                tracing::warn!(
                    remote = %remote_id,
                    "Rate-limited incoming anchor blob connection"
                );
                connection.close(3u32.into(), b"rate_limited");
                return Ok(());
            }
            let Some(_peer_conn_guard) = this.peer_conns.try_acquire(remote_id) else {
                tracing::warn!(
                    remote = %remote_id,
                    "Per-peer anchor blob concurrent connection limit reached"
                );
                connection.close(3u32.into(), b"rate_limited");
                return Ok(());
            };
            let Ok(_permit) = this.conn_semaphore.clone().try_acquire_owned() else {
                tracing::warn!(
                    remote = %remote_id,
                    "Anchor concurrent connection limit reached"
                );
                connection.close(5u32.into(), b"server_busy");
                return Ok(());
            };
            // SECURITY (F-08): Evict long-lived multiplexed QUIC connections when credential TTL
            // expires (private anchor) or max public connection lifetime elapses (public anchor).
            let conn_for_close = connection.clone();
            let mut inner_fut = std::pin::pin!(this.inner.accept(connection));
            if let Some(ttl) = remaining_auth_ttl {
                match tokio::time::timeout(ttl, &mut inner_fut).await {
                    Ok(res) => res,
                    Err(_) => {
                        tracing::info!(
                            remote = %remote_id,
                            "Closing anchor blob connection after workspace auth TTL expiry"
                        );
                        conn_for_close.close(6u32.into(), b"auth_expired");
                        let _ = tokio::time::timeout(Duration::from_millis(250), &mut inner_fut)
                            .await;
                        Ok(())
                    }
                }
            } else {
                match tokio::time::timeout(this.public_max_conn_lifetime, &mut inner_fut).await {
                    Ok(res) => res,
                    Err(_) => {
                        tracing::info!(
                            remote = %remote_id,
                            "Closing public anchor blob connection after max lifetime"
                        );
                        conn_for_close.close(5u32.into(), b"conn_lifetime_expired");
                        let _ = tokio::time::timeout(Duration::from_millis(250), &mut inner_fut)
                            .await;
                        Ok(())
                    }
                }
            }
        }
    }
}

/// Lightweight private-workspace authentication handler mounted on the private sync ALPN
/// (`/p2pstud/sync/2`). Precomputes the Argon2id-derived auth key once at startup (F-01)
/// so incoming streams never block Tokio worker threads.
#[derive(Debug, Clone)]
struct AnchorWorkspaceAuthHandler {
    auth_key: [u8; 32],
    our_node_id: Arc<String>,
    auth_state: Arc<AnchorAuthState>,
    rate_limiter: Arc<AnchorRateLimiter>,
    conn_semaphore: Arc<Semaphore>,
    stream_semaphore: Arc<Semaphore>,
    peer_conns: Arc<PeerConcurrencyTracker>,
    peer_streams: Arc<PeerConcurrencyTracker>,
}

impl AnchorWorkspaceAuthHandler {
    const MAX_CONCURRENT_CONNS: usize = 64;
    const MAX_CONCURRENT_STREAMS: usize = 64;
    const MAX_AUTH_MSG_BYTES: usize = 64 * 1024;

    fn new(
        workspace_secret: String,
        our_node_id: String,
        auth_state: Arc<AnchorAuthState>,
        rate_limiter: Arc<AnchorRateLimiter>,
    ) -> Self {
        let auth_key = derive_swarm_auth_key(&workspace_secret);
        Self {
            auth_key,
            our_node_id: Arc::new(our_node_id),
            auth_state,
            rate_limiter,
            conn_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_CONNS)),
            stream_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_STREAMS)),
            peer_conns: Arc::new(PeerConcurrencyTracker::new(MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER)),
            peer_streams: Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)),
        }
    }
}

impl ProtocolHandler for AnchorWorkspaceAuthHandler {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            let remote_id = connection.remote_id();
            if !this.rate_limiter.check(remote_id) {
                tracing::warn!(
                    remote = %remote_id,
                    "Rate-limited incoming anchor workspace auth connection"
                );
                connection.close(4u32.into(), b"rate_limited");
                return Ok(());
            }
            let Some(_peer_conn_guard) = this.peer_conns.try_acquire(remote_id) else {
                tracing::warn!(
                    remote = %remote_id,
                    "Per-peer anchor workspace auth concurrent connection cap exceeded"
                );
                connection.close(4u32.into(), b"rate_limited");
                return Ok(());
            };
            let Ok(_conn_permit) = this.conn_semaphore.clone().try_acquire_owned() else {
                tracing::warn!(
                    remote = %remote_id,
                    "Anchor workspace auth incoming connection limit reached"
                );
                connection.close(5u32.into(), b"server_busy");
                return Ok(());
            };
            let remote_id_str = remote_id.to_string();

            loop {
                let (mut send, mut recv) = match tokio::time::timeout(
                    SYNC_CONN_IDLE_TIMEOUT,
                    connection.accept_bi(),
                )
                .await
                {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(_)) => break,
                    Err(_) => {
                        tracing::debug!(
                            remote = %remote_id,
                            "Closing idle anchor workspace auth connection after timeout"
                        );
                        connection.close(4u32.into(), b"idle_timeout");
                        break;
                    }
                };

                if !this.rate_limiter.check(remote_id) {
                    tracing::warn!(
                        remote = %remote_id,
                        "Rate-limited incoming anchor workspace auth stream; closing connection"
                    );
                    let _ = send.finish();
                    connection.close(4u32.into(), b"rate_limited");
                    return Ok(());
                }
                let Some(peer_stream_guard) = this.peer_streams.try_acquire(remote_id) else {
                    tracing::warn!(
                        remote = %remote_id,
                        "Per-peer anchor workspace auth concurrent stream cap exceeded; closing connection"
                    );
                    let _ = send.finish();
                    connection.close(4u32.into(), b"rate_limited");
                    return Ok(());
                };
                let Ok(permit) = this.stream_semaphore.clone().try_acquire_owned() else {
                    tracing::warn!(
                        remote = %remote_id,
                        "Anchor workspace auth concurrency limit reached; rejecting stream"
                    );
                    drop(peer_stream_guard);
                    let _ = send.finish();
                    continue;
                };

                let io_timeout = if this.auth_state.is_authenticated(remote_id) {
                    AUTH_STREAM_IO_TIMEOUT
                } else {
                    UNAUTH_STREAM_IO_TIMEOUT
                };
                let handler = this.clone();
                let peer_str = remote_id_str.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _peer_stream_guard = peer_stream_guard;
                    if let Ok(Ok(bytes)) = tokio::time::timeout(
                        io_timeout,
                        recv.read_to_end(Self::MAX_AUTH_MSG_BYTES),
                    )
                    .await
                    {
                        if let Ok(msg) = serde_json::from_slice::<SyncMessage>(&bytes) {
                            let reply = match msg {
                                SyncMessage::SwarmAuthChallenge {
                                    nonce_hex,
                                    client_mac_hex,
                                } => {
                                    if !check_swarm_auth_failure_backoff(remote_id) {
                                        tracing::warn!(
                                            remote = %remote_id,
                                            "Rate-limited anchor workspace auth challenge after repeated failures"
                                        );
                                        None
                                    } else {
                                        match hex::decode(&nonce_hex) {
                                            Ok(nonce) if nonce.len() == 32 => {
                                                if verify_swarm_auth_mac_with_key(
                                                    &handler.auth_key,
                                                    "client",
                                                    &peer_str,
                                                    &handler.our_node_id,
                                                    &nonce,
                                                    &client_mac_hex,
                                                ) {
                                                    handler.auth_state.record_authenticated(remote_id);
                                                    let server_mac = compute_swarm_auth_mac_with_key(
                                                        &handler.auth_key,
                                                        "server",
                                                        &peer_str,
                                                        &handler.our_node_id,
                                                        &nonce,
                                                    );
                                                    Some(SyncMessage::SwarmAuthResponse {
                                                        server_mac_hex: hex::encode(server_mac),
                                                    })
                                                } else {
                                                    record_swarm_auth_failure(remote_id);
                                                    tracing::warn!(
                                                        remote = %remote_id,
                                                        "Rejected private-workspace auth challenge with invalid client MAC"
                                                    );
                                                    None
                                                }
                                            }
                                            _ => {
                                                record_swarm_auth_failure(remote_id);
                                                tracing::warn!(
                                                    remote = %remote_id,
                                                    "Rejected private-workspace auth challenge with invalid nonce"
                                                );
                                                None
                                            }
                                        }
                                    }
                                }
                                SyncMessage::NodeAnnounce { .. } => {
                                    if handler.auth_state.is_authenticated(remote_id) {
                                        Some(SyncMessage::NodeAnnounce {
                                            node_id: (*handler.our_node_id).clone(),
                                            app_version: env!("CARGO_PKG_VERSION").to_string(),
                                        })
                                    } else {
                                        tracing::warn!(
                                            remote = %remote_id,
                                            "Rejected unauthenticated NodeAnnounce on private workspace anchor"
                                        );
                                        None
                                    }
                                }
                                _ => None,
                            };

                            if let Some(reply_msg) = reply {
                                if let Ok(reply_bytes) = serde_json::to_vec(&reply_msg) {
                                    let _ = tokio::time::timeout(
                                        io_timeout,
                                        send.write_all(&reply_bytes),
                                    )
                                    .await;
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

/// Lightweight public-swarm sync handler mounted on `DEFAULT_SYNC_ALPN` (`/p2pstud/sync/1`)
/// when the anchor runs without `--workspace-id`, so `connect_peer` and peer liveness probes
/// succeed instead of failing ALPN negotiation.
#[derive(Debug, Clone)]
struct AnchorPublicSyncHandler {
    our_node_id: Arc<String>,
    rate_limiter: Arc<AnchorRateLimiter>,
    conn_semaphore: Arc<Semaphore>,
    stream_semaphore: Arc<Semaphore>,
    peer_conns: Arc<PeerConcurrencyTracker>,
    peer_streams: Arc<PeerConcurrencyTracker>,
}

impl AnchorPublicSyncHandler {
    const MAX_CONCURRENT_CONNS: usize = 64;
    const MAX_CONCURRENT_STREAMS: usize = 64;
    const MAX_MSG_BYTES: usize = 64 * 1024;

    fn new(our_node_id: String, rate_limiter: Arc<AnchorRateLimiter>) -> Self {
        Self {
            our_node_id: Arc::new(our_node_id),
            rate_limiter,
            conn_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_CONNS)),
            stream_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_STREAMS)),
            peer_conns: Arc::new(PeerConcurrencyTracker::new(MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER)),
            peer_streams: Arc::new(PeerConcurrencyTracker::new(MAX_CONCURRENT_STREAMS_PER_PEER)),
        }
    }
}

impl ProtocolHandler for AnchorPublicSyncHandler {
    fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> impl Future<Output = std::result::Result<(), iroh::protocol::AcceptError>> + Send {
        let this = self.clone();
        async move {
            let remote_id = connection.remote_id();
            if !this.rate_limiter.check(remote_id) {
                tracing::warn!(
                    remote = %remote_id,
                    "Rate-limited incoming public anchor sync connection"
                );
                connection.close(4u32.into(), b"rate_limited");
                return Ok(());
            }
            let Some(_peer_conn_guard) = this.peer_conns.try_acquire(remote_id) else {
                tracing::warn!(
                    remote = %remote_id,
                    "Per-peer public anchor sync concurrent connection cap exceeded"
                );
                connection.close(4u32.into(), b"rate_limited");
                return Ok(());
            };
            let Ok(_conn_permit) = this.conn_semaphore.clone().try_acquire_owned() else {
                tracing::warn!(
                    remote = %remote_id,
                    "Public anchor sync incoming connection limit reached"
                );
                connection.close(5u32.into(), b"server_busy");
                return Ok(());
            };

            loop {
                let (mut send, mut recv) = match tokio::time::timeout(
                    SYNC_CONN_IDLE_TIMEOUT,
                    connection.accept_bi(),
                )
                .await
                {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(_)) => break,
                    Err(_) => {
                        tracing::debug!(
                            remote = %remote_id,
                            "Closing idle public anchor sync connection after timeout"
                        );
                        connection.close(4u32.into(), b"idle_timeout");
                        break;
                    }
                };

                if !this.rate_limiter.check(remote_id) {
                    tracing::warn!(
                        remote = %remote_id,
                        "Rate-limited incoming public anchor sync stream; closing connection"
                    );
                    let _ = send.finish();
                    connection.close(4u32.into(), b"rate_limited");
                    return Ok(());
                }
                let Some(peer_stream_guard) = this.peer_streams.try_acquire(remote_id) else {
                    tracing::warn!(
                        remote = %remote_id,
                        "Per-peer public anchor sync concurrent stream cap exceeded; closing connection"
                    );
                    let _ = send.finish();
                    connection.close(4u32.into(), b"rate_limited");
                    return Ok(());
                };
                let Ok(permit) = this.stream_semaphore.clone().try_acquire_owned() else {
                    tracing::warn!(
                        remote = %remote_id,
                        "Public anchor sync concurrency limit reached; rejecting stream"
                    );
                    drop(peer_stream_guard);
                    let _ = send.finish();
                    continue;
                };

                let handler = this.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _peer_stream_guard = peer_stream_guard;
                    if let Ok(Ok(bytes)) = tokio::time::timeout(
                        UNAUTH_STREAM_IO_TIMEOUT,
                        recv.read_to_end(Self::MAX_MSG_BYTES),
                    )
                    .await
                    {
                        if let Ok(SyncMessage::NodeAnnounce { .. }) =
                            serde_json::from_slice::<SyncMessage>(&bytes)
                        {
                            let reply = SyncMessage::NodeAnnounce {
                                node_id: (*handler.our_node_id).clone(),
                                app_version: env!("CARGO_PKG_VERSION").to_string(),
                            };
                            if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                                let _ = tokio::time::timeout(
                                    UNAUTH_STREAM_IO_TIMEOUT,
                                    send.write_all(&reply_bytes),
                                )
                                .await;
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

/// Build and spawn the anchor protocol router with guarded blobs and optional private-workspace auth.
/// Returns `(Router, workspace_auth_enabled)`.
fn spawn_anchor_router(
    endpoint: Endpoint,
    store: &BlobStore,
    workspace_id: Option<&str>,
    rate_limiter: Arc<AnchorRateLimiter>,
) -> (Router, bool) {
    let trimmed_secret = workspace_id.map(str::trim).filter(|s| !s.is_empty());
    let blobs = build_hardened_anchor_blobs_protocol(store);

    if let Some(secret) = trimmed_secret {
        let sync_alpn = derive_sync_alpn(secret);
        debug_assert_ne!(sync_alpn.as_slice(), DEFAULT_SYNC_ALPN);
        let auth_state = Arc::new(AnchorAuthState::default());
        let guarded_blobs =
            AnchorBlobsProtocol::new(blobs, Some(Arc::clone(&auth_state)), Arc::clone(&rate_limiter));
        let auth_handler = AnchorWorkspaceAuthHandler::new(
            secret.to_string(),
            endpoint.id().to_string(),
            auth_state,
            rate_limiter,
        );
        let router = Router::builder(endpoint)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .accept(sync_alpn, auth_handler)
            .spawn();
        (router, true)
    } else {
        let public_sync =
            AnchorPublicSyncHandler::new(endpoint.id().to_string(), Arc::clone(&rate_limiter));
        let guarded_blobs = AnchorBlobsProtocol::new(blobs, None, rate_limiter);
        let router = Router::builder(endpoint)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .accept(DEFAULT_SYNC_ALPN, public_sync)
            .spawn();
        (router, false)
    }
}

/// Token-bucket rate limiter state for egress throttling.
/// Each peer session gets its own `SessionLimiter`; the aggregate is shared with its own refill clock
/// to avoid N× aggregate over-refill (AUDIT-37).
#[allow(dead_code)]
struct SessionLimiter {
    /// Bytes remaining in the current token bucket for this session.
    session_tokens: f64,
    /// Maximum tokens (= max_session_bps).
    session_max: f64,
    /// Shared aggregate bucket (tokens, last_refill) across all sessions.
    aggregate_state: Arc<tokio::sync::Mutex<(f64, Instant)>>,
    aggregate_max: f64,
    last_refill: Instant,
}

#[allow(dead_code)]
impl SessionLimiter {
    fn new(
        max_session_bps: u32,
        max_aggregate_bps: u32,
        shared_aggregate: Arc<tokio::sync::Mutex<(f64, Instant)>>,
    ) -> Self {
        SessionLimiter {
            session_tokens: max_session_bps as f64,
            session_max: max_session_bps as f64,
            aggregate_state: shared_aggregate,
            aggregate_max: max_aggregate_bps as f64,
            last_refill: Instant::now(),
        }
    }

    /// Wait until `bytes` tokens are available in both the session and aggregate
    /// buckets, then consume them. Chunks requests larger than `session_max` so
    /// large writes never spin forever (AUDIT-37).
    async fn consume(&mut self, bytes: usize) {
        let mut remaining = bytes as f64;
        let max_chunk = self.session_max.min(self.aggregate_max).max(1.0);
        while remaining > 0.0 {
            let chunk = remaining.min(max_chunk);
            loop {
                let now = Instant::now();
                let elapsed = now.duration_since(self.last_refill).as_secs_f64();
                self.last_refill = now;

                // Refill session bucket.
                self.session_tokens =
                    (self.session_tokens + elapsed * self.session_max).min(self.session_max);

                // Refill aggregate bucket using its own shared clock (prevents N× over-refill).
                let mut agg = self.aggregate_state.lock().await;
                let agg_elapsed = now.duration_since(agg.1).as_secs_f64();
                agg.1 = now;
                agg.0 = (agg.0 + agg_elapsed * self.aggregate_max).min(self.aggregate_max);

                if self.session_tokens >= chunk && agg.0 >= chunk {
                    self.session_tokens -= chunk;
                    agg.0 -= chunk;
                    break;
                }

                drop(agg);
                let wait_secs = (chunk / self.session_max).clamp(0.01, 0.25);
                tokio::time::sleep(Duration::from_secs_f64(wait_secs)).await;
            }
            remaining -= chunk;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_session_limiter_throttles() {
        let agg = Arc::new(tokio::sync::Mutex::new((200_000.0, Instant::now())));
        let mut limiter = SessionLimiter::new(100_000, 200_000, agg);

        // First consume succeeds immediately from full bucket
        limiter.consume(50_000).await;
        assert!(limiter.session_tokens < 60_000.0);

        // Consuming another 50k empties the session bucket
        limiter.consume(50_000).await;
        assert!(limiter.session_tokens < 1_000.0);
    }

    #[tokio::test]
    async fn test_aggregate_limiter_shared_pool() {
        let shared_agg = Arc::new(tokio::sync::Mutex::new((100_000.0, Instant::now())));
        let mut s1 = SessionLimiter::new(100_000, 100_000, shared_agg.clone());
        let mut s2 = SessionLimiter::new(100_000, 100_000, shared_agg.clone());

        // s1 consumes 60k
        s1.consume(60_000).await;
        let agg_val = shared_agg.lock().await.0;
        assert!(agg_val <= 41_000.0);

        // s2 consumes 40k
        s2.consume(40_000).await;
        let agg_val2 = shared_agg.lock().await.0;
        assert!(agg_val2 <= 1_000.0);
    }

    #[test]
    fn args_parse_relay_bind_addr_default_and_override() {
        let default_args = Args::try_parse_from(["anchor"]).unwrap();
        assert_eq!(default_args.relay_bind_addr, "127.0.0.1");
        assert_eq!(default_args.relay_port, 443);
        assert_eq!(default_args.data_dir, PathBuf::from("/var/lib/p2pstud"));
        assert!(!default_args.no_relay);
        assert!(!default_args.allow_insecure_http_relay);

        // Regression test for commit cdc9eec: Docker bridge setups need `--relay-bind-addr 0.0.0.0`.
        let docker_args = Args::try_parse_from([
            "anchor",
            "--relay-bind-addr",
            "0.0.0.0",
            "--relay-port",
            "8443",
            "--allow-insecure-http-relay",
            "--workspace-id",
            "cs-101",
            "--data-dir",
            "/data/anchor",
        ])
        .unwrap();
        assert_eq!(docker_args.relay_bind_addr, "0.0.0.0");
        assert_eq!(docker_args.relay_port, 8443);
        assert!(docker_args.allow_insecure_http_relay);
        assert_eq!(docker_args.workspace_id.as_deref(), Some("cs-101"));
        assert_eq!(docker_args.data_dir, PathBuf::from("/data/anchor"));
    }

    #[test]
    fn env_fallbacks_populate_defaults_and_respect_cli_precedence() {
        // Env vars populate unset / default CLI fields (and trim whitespace).
        let mut args = Args::try_parse_from(["anchor"]).unwrap();
        apply_env_fallbacks(&mut args, |key| match key {
            "P2PSTUD_DATA_DIR" => Some("  /srv/p2pstud  ".to_string()),
            "P2PSTUD_WORKSPACE_ID" => Some("  math-202  ".to_string()),
            "P2PSTUD_NO_RELAY" => Some(" YES ".to_string()),
            _ => None,
        });
        assert_eq!(args.data_dir, PathBuf::from("/srv/p2pstud"));
        assert_eq!(args.workspace_id.as_deref(), Some("math-202"));
        assert!(args.no_relay);

        // Explicit CLI flags take precedence over environment fallbacks.
        let mut cli_args = Args::try_parse_from([
            "anchor",
            "--data-dir",
            "/cli/dir",
            "--workspace-id",
            "cli-ws",
        ])
        .unwrap();
        apply_env_fallbacks(&mut cli_args, |key| match key {
            "P2PSTUD_DATA_DIR" => Some("/env/dir".to_string()),
            "P2PSTUD_WORKSPACE_ID" => Some("env-ws".to_string()),
            "P2PSTUD_NO_RELAY" => Some("false".to_string()),
            _ => None,
        });
        assert_eq!(cli_args.data_dir, PathBuf::from("/cli/dir"));
        assert_eq!(cli_args.workspace_id.as_deref(), Some("cli-ws"));
        assert!(!cli_args.no_relay);

        // Blank values and non-truthy P2PSTUD_NO_RELAY leave defaults intact.
        let mut blank_args = Args::try_parse_from(["anchor"]).unwrap();
        apply_env_fallbacks(&mut blank_args, |key| match key {
            "P2PSTUD_DATA_DIR" => Some("   ".to_string()),
            "P2PSTUD_WORKSPACE_ID" => Some("".to_string()),
            "P2PSTUD_NO_RELAY" => Some("0".to_string()),
            _ => None,
        });
        assert_eq!(blank_args.data_dir, PathBuf::from("/var/lib/p2pstud"));
        assert_eq!(blank_args.workspace_id, None);
        assert!(!blank_args.no_relay);

        // Numeric "1" and "true" also enable no_relay.
        for truthy in ["1", "true", "TRUE"] {
            let mut truthy_args = Args::try_parse_from(["anchor"]).unwrap();
            apply_env_fallbacks(&mut truthy_args, |key| {
                (key == "P2PSTUD_NO_RELAY").then(|| truthy.to_string())
            });
            assert!(truthy_args.no_relay, "expected '{truthy}' to enable no_relay");
        }
    }

    #[tokio::test]
    async fn start_relay_server_rejects_missing_tls_opt_in_and_invalid_bind_addr() {
        // TLS guard rejects startup without `--allow-insecure-http-relay` before binding any port.
        let tls_guarded = Args::try_parse_from(["anchor", "--relay-port", "443"]).unwrap();
        let err = start_relay_server(&tls_guarded).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--allow-insecure-http-relay"), "unexpected error: {msg}");
        assert!(msg.contains("443"), "expected port in error: {msg}");

        // Invalid bind address fails SocketAddr parsing before binding any socket.
        let bad_bind = Args::try_parse_from([
            "anchor",
            "--allow-insecure-http-relay",
            "--relay-bind-addr",
            "not-a-valid-ip",
            "--relay-port",
            "0",
        ])
        .unwrap();
        assert!(start_relay_server(&bad_bind).await.is_err());
    }

    #[tokio::test]
    async fn concurrent_session_limiters_share_aggregate_refill_and_chunk_large_writes() {
        // 1. Concurrent aggregate refill fairness: 4 sessions share an empty 100 KB/s aggregate
        //    bucket and each consumes 10 KB (40 KB total). With a shared refill clock this must
        //    take ~400 ms rather than ~100 ms (which would indicate 4x over-refill).
        let start = Instant::now();
        let shared_agg = Arc::new(tokio::sync::Mutex::new((0.0, start)));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let agg = Arc::clone(&shared_agg);
            handles.push(tokio::spawn(async move {
                let mut limiter = SessionLimiter::new(50_000, 100_000, agg);
                limiter.consume(10_000).await;
            }));
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            for handle in handles {
                handle.await.unwrap();
            }
        })
        .await
        .expect("concurrent SessionLimiter tasks should complete without starvation");

        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "expected shared aggregate refill to throttle 40 KB at 100 KB/s (~400ms), got {elapsed:?}"
        );

        // 2. Large-write chunking: requesting more than `session_max` (125 KB > 100 KB) must
        //    chunk across refills instead of spinning forever.
        let chunk_start = Instant::now();
        let chunk_agg = Arc::new(tokio::sync::Mutex::new((200_000.0, chunk_start)));
        let mut limiter = SessionLimiter::new(100_000, 200_000, chunk_agg);

        tokio::time::timeout(Duration::from_secs(5), limiter.consume(125_000))
            .await
            .expect("large write exceeding session_max should chunk and complete");

        assert!(
            chunk_start.elapsed() >= Duration::from_millis(180),
            "expected chunked refill delay for excess 25 KB at 100 KB/s"
        );
    }

    #[test]
    fn track6_anchor_peer_rate_limiter_enforces_burst_and_isolates_peers() {
        let limiter = AnchorRateLimiter::new(40, Duration::from_secs(10));
        let peer_a = SecretKey::generate().public();
        let peer_b = SecretKey::generate().public();

        for i in 0..40 {
            assert!(limiter.check(peer_a), "connection {i} should be allowed");
        }
        assert!(!limiter.check(peer_a), "41st connection from peer_a must be rate-limited");
        assert!(limiter.check(peer_b), "independent peer_b must not be affected");
    }

    #[test]
    fn anchor_rate_limiter_evicts_oldest_when_all_entries_throttled() {
        let limiter = AnchorRateLimiter::new(1, Duration::from_secs(60));
        let first = SecretKey::generate().public();
        assert!(limiter.check(first));
        assert!(!limiter.check(first));

        // Ensure `first` has a strictly older timestamp than all subsequent entries.
        std::thread::sleep(Duration::from_millis(2));

        for _ in 1..AnchorRateLimiter::MAX_TRACKED_PEERS {
            let p = SecretKey::generate().public();
            assert!(limiter.check(p));
        }

        // All 4,096 entries are throttled (count == 1 == max_per_window).
        // A 4,097th unseen peer must be admitted via LRU fallback while keeping the map bounded.
        let overflow = SecretKey::generate().public();
        assert!(limiter.check(overflow));
        assert_eq!(
            limiter.entries.lock().unwrap().len(),
            AnchorRateLimiter::MAX_TRACKED_PEERS
        );
        assert!(
            !limiter.entries.lock().unwrap().contains_key(&first),
            "oldest throttled entry should be evicted when all tracked entries are throttled"
        );
        // Evicted peer can be re-admitted on a subsequent connection.
        assert!(limiter.check(first));
    }

    #[test]
    fn anchor_rate_limiter_retains_throttled_peers_under_ephemeral_flood() {
        let limiter = AnchorRateLimiter::new(2, Duration::from_secs(60));
        let throttled = SecretKey::generate().public();
        assert!(limiter.check(throttled));
        assert!(limiter.check(throttled));
        assert!(
            !limiter.check(throttled),
            "peer exceeding max_per_window must be throttled"
        );

        // Flood with more than MAX_TRACKED_PEERS unseen single-request ephemeral peers.
        for i in 0..(AnchorRateLimiter::MAX_TRACKED_PEERS + 128) {
            let ephemeral = SecretKey::generate().public();
            assert!(
                limiter.check(ephemeral),
                "unseen peer {i} must be admitted without global lockout"
            );
        }

        assert_eq!(
            limiter.entries.lock().unwrap().len(),
            AnchorRateLimiter::MAX_TRACKED_PEERS
        );
        assert!(
            !limiter.check(throttled),
            "throttled peer must remain rate-limited when under-limit ephemeral entries can be evicted"
        );
    }

    #[test]
    fn anchor_rate_limiter_prunes_expired_entries_before_eviction_at_cap() {
        let window = Duration::from_secs(10);
        let limiter = AnchorRateLimiter::new(2, window);
        let now = Instant::now();

        // Insert an entry that is older than `window` (10s) but newer than `2 * window` (20s),
        // so the periodic >= 1024 sweep retains it while the at-cap prune removes it.
        let expired = SecretKey::generate().public();
        let active_under_limit = SecretKey::generate().public();
        let active_throttled = SecretKey::generate().public();

        {
            let mut lock = limiter.entries.lock().unwrap();
            let expired_ts = now
                .checked_sub(Duration::from_secs(15))
                .expect("instant subtraction for expired entry");
            lock.insert(expired, (1, expired_ts));
            lock.insert(active_under_limit, (1, now));
            lock.insert(active_throttled, (2, now));
            for _ in 3..AnchorRateLimiter::MAX_TRACKED_PEERS {
                lock.insert(SecretKey::generate().public(), (1, now));
            }
            assert_eq!(lock.len(), AnchorRateLimiter::MAX_TRACKED_PEERS);
        }

        let overflow = SecretKey::generate().public();
        assert!(limiter.check(overflow));

        let lock = limiter.entries.lock().unwrap();
        assert_eq!(lock.len(), AnchorRateLimiter::MAX_TRACKED_PEERS);
        assert!(
            !lock.contains_key(&expired),
            "expired entry should be pruned at capacity before evicting active peers"
        );
        assert!(
            lock.contains_key(&active_under_limit),
            "active under-limit peer should be preserved when expired entries can be pruned"
        );
        assert!(
            lock.contains_key(&active_throttled),
            "active throttled peer should be preserved when expired entries can be pruned"
        );
    }

    #[test]
    fn args_parse_deprecated_max_aggregate_bps_optional() {
        let default_args = Args::try_parse_from(["anchor"]).unwrap();
        assert_eq!(default_args.max_aggregate_bps, None);
        assert_eq!(default_args.max_session_bps, 153_600);

        let compat_args =
            Args::try_parse_from(["anchor", "--max-aggregate-bps", "2097152"]).unwrap();
        assert_eq!(compat_args.max_aggregate_bps, Some(2_097_152));
    }

    async fn bind_loopback_endpoint(
        lookup: Option<iroh::address_lookup::MemoryLookup>,
    ) -> Result<Endpoint> {
        let mut builder = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
        if let Some(mem) = lookup {
            builder = builder.address_lookup(mem);
        }
        Ok(builder.bind().await?)
    }

    async fn assert_close_code(
        conn: iroh::endpoint::Connection,
        expected_code: u64,
        expected_reason: &[u8],
    ) {
        let err = tokio::time::timeout(Duration::from_secs(10), conn.closed())
            .await
            .expect("timed out waiting for anchor to close rejected connection");
        match err {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(
                    close.error_code.into_inner(),
                    expected_code,
                    "unexpected close code (reason: {:?})",
                    String::from_utf8_lossy(&close.reason)
                );
                assert_eq!(close.reason.as_ref(), expected_reason);
            }
            other => panic!("expected ApplicationClosed({expected_code}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn private_workspace_rejects_unauthenticated_and_allows_authenticated_blob_fetch() -> Result<()> {
        let secret = "private-anchor-test-secret";

        // Start headless anchor node with private workspace authentication enabled.
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let anchor_id = anchor_ep.id();

        let payload = b"Private Workspace Anchor Blob Payload 2026";
        let hash = anchor_store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(payload))
            .await?
            .hash;

        let rate_limiter = Arc::new(AnchorRateLimiter::default_limits());
        let (anchor_router, auth_enabled) =
            spawn_anchor_router(anchor_ep, &anchor_store, Some(secret), rate_limiter);
        assert!(auth_enabled);

        let workspace_alpn = derive_sync_alpn(secret);

        // Setup a desktop-like peer with MemoryLookup so downloader + ensure_private_swarm_auth can reach anchor.
        let peer_dir = tempfile::TempDir::new()?;
        let peer_db = Arc::new(p2pstud_lib::storage::db::Database::open(
            &peer_dir.path().join("peer.db"),
        )?);
        peer_db.set_setting("network_profile_override", "trusted")?;
        peer_db.set_setting("network_secret", secret)?;
        let peer_store = BlobStore::load(&peer_dir.path().join("blobs")).await?;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(anchor_addr.clone());
        let peer_ep = bind_loopback_endpoint(Some(lookup)).await?;

        // 1. Unauthenticated peer dialing iroh_blobs::ALPN must be rejected with unauthorized_workspace_peer.
        let unauth_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(unauth_conn, 2, b"unauthorized_workspace_peer").await;

        // 2. Sending NodeAnnounce without SwarmAuthChallenge must NOT authenticate the peer.
        let spoof_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), &workspace_alpn),
        )
        .await??;
        let (mut send, mut recv) = spoof_conn.open_bi().await?;
        let announce = serde_json::to_vec(&SyncMessage::NodeAnnounce {
            node_id: peer_ep.id().to_string(),
            app_version: "0.1.66".to_string(),
        })?;
        send.write_all(&announce).await?;
        send.finish()?;
        let spoof_reply = tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(16 * 1024))
            .await??;
        assert!(
            spoof_reply.is_empty(),
            "unauthenticated NodeAnnounce must not receive a reply"
        );
        spoof_conn.close(0u32.into(), b"done");

        let still_unauth = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(still_unauth, 2, b"unauthorized_workspace_peer").await;

        // 3. Wrong-secret SwarmAuthChallenge must NOT authenticate the peer.
        let wrong_dir = tempfile::TempDir::new()?;
        let wrong_db = Arc::new(p2pstud_lib::storage::db::Database::open(
            &wrong_dir.path().join("wrong.db"),
        )?);
        wrong_db.set_setting("network_profile_override", "trusted")?;
        wrong_db.set_setting("network_secret", "wrong-secret")?;
        let bad_auth_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), &workspace_alpn),
        )
        .await??;
        let bad_res = p2pstud_lib::p2p::sync::perform_private_swarm_auth(
            &bad_auth_conn,
            &wrong_db,
            peer_ep.id(),
            anchor_id,
            Duration::from_secs(5),
        )
        .await;
        assert!(bad_res.is_err(), "wrong secret must fail auth handshake");
        bad_auth_conn.close(0u32.into(), b"done");

        let still_unauth2 = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(still_unauth2, 2, b"unauthorized_workspace_peer").await;

        // 4. Desktop peer completing ensure_private_swarm_auth over workspace ALPN succeeds and fetches blob.
        p2pstud_lib::p2p::sync::clear_active_peers();
        tokio::time::timeout(
            Duration::from_secs(10),
            p2pstud_lib::p2p::sync::ensure_private_swarm_auth(&peer_ep, &peer_db, anchor_id),
        )
        .await?;
        assert!(
            p2pstud_lib::p2p::sync::is_authenticated_swarm_peer_for_swarm(
                anchor_id,
                peer_db.swarm_id(),
                peer_db.network_generation(),
            ),
            "ensure_private_swarm_auth must authenticate with anchor"
        );

        let downloader = peer_store.downloader(&peer_ep);
        tokio::time::timeout(Duration::from_secs(10), downloader.download(hash, vec![anchor_id]))
            .await??;

        let fetched = peer_store.blobs().get_bytes(hash).await?;
        assert_eq!(&fetched[..], payload);

        // 5. After authentication, NodeAnnounce on the workspace ALPN receives the anchor's NodeAnnounce.
        let ann_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, &workspace_alpn),
        )
        .await??;
        let (mut ann_send, mut ann_recv) = ann_conn.open_bi().await?;
        ann_send.write_all(&announce).await?;
        ann_send.finish()?;
        let ann_reply =
            tokio::time::timeout(Duration::from_secs(5), ann_recv.read_to_end(16 * 1024)).await??;
        let parsed: SyncMessage = serde_json::from_slice(&ann_reply)?;
        match parsed {
            SyncMessage::NodeAnnounce { node_id, .. } => {
                assert_eq!(node_id, anchor_id.to_string());
            }
            other => panic!("expected NodeAnnounce reply, got {other:?}"),
        }

        let _ = anchor_router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn public_anchor_serves_blobs_and_rate_limits_excess_connections() -> Result<()> {
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let anchor_id = anchor_ep.id();

        let payload = b"Public Swarm Anchor Blob Payload";
        let hash = anchor_store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(payload))
            .await?
            .hash;

        // Allow 2 connections per 10s window so the 3rd triggers rate limiting.
        let rate_limiter = Arc::new(AnchorRateLimiter::new(2, Duration::from_secs(10)));
        let (anchor_router, auth_enabled) =
            spawn_anchor_router(anchor_ep, &anchor_store, None, rate_limiter);
        assert!(!auth_enabled);

        let peer_dir = tempfile::TempDir::new()?;
        let peer_store = BlobStore::load(&peer_dir.path().join("blobs")).await?;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(anchor_addr.clone());
        let peer_ep = bind_loopback_endpoint(Some(lookup)).await?;

        // 1. Public-swarm peer can fetch blobs without workspace auth (uses slot 1).
        let downloader = peer_store.downloader(&peer_ep);
        tokio::time::timeout(Duration::from_secs(10), downloader.download(hash, vec![anchor_id]))
            .await??;
        let fetched = peer_store.blobs().get_bytes(hash).await?;
        assert_eq!(&fetched[..], payload);

        // 2. Second connection uses slot 2, third connection must be rejected with rate_limited (code 3).
        let conn2 = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        // Brief pause so anchor processes conn2 before conn3.
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn2.close(0u32.into(), b"done");

        let conn3 = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(conn3, 3, b"rate_limited").await;

        let _ = anchor_router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn private_workspace_rate_limits_excess_authenticated_connections() -> Result<()> {
        let secret = "rate-limit-private-ws";
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let anchor_id = anchor_ep.id();

        // Allow 2 total events per window (1 for auth stream, 1 for first blob connection -> 2nd blob rejected).
        let rate_limiter = Arc::new(AnchorRateLimiter::new(2, Duration::from_secs(10)));
        let (anchor_router, auth_enabled) =
            spawn_anchor_router(anchor_ep, &anchor_store, Some(secret), rate_limiter);
        assert!(auth_enabled);

        let peer_dir = tempfile::TempDir::new()?;
        let peer_db = Arc::new(p2pstud_lib::storage::db::Database::open(
            &peer_dir.path().join("peer.db"),
        )?);
        peer_db.set_setting("network_profile_override", "trusted")?;
        peer_db.set_setting("network_secret", secret)?;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(anchor_addr.clone());
        let peer_ep = bind_loopback_endpoint(Some(lookup)).await?;

        // Authenticate (consumes slot 1).
        tokio::time::timeout(
            Duration::from_secs(10),
            p2pstud_lib::p2p::sync::ensure_private_swarm_auth(&peer_ep, &peer_db, anchor_id),
        )
        .await?;

        // First blob connection (consumes slot 2).
        let conn1 = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn1.close(0u32.into(), b"done");

        // Second blob connection exceeds limit -> rejected with rate_limited (code 3).
        let conn2 = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(conn2, 3, b"rate_limited").await;

        let _ = anchor_router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn f08_anchor_auth_ttl_expires_and_evicts_active_blob_connection() -> Result<()> {
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();

        let peer_ep = bind_loopback_endpoint(None).await?;
        let peer_id = peer_ep.id();

        let auth_state = Arc::new(AnchorAuthState::with_ttl(Duration::from_millis(200)));
        auth_state.record_authenticated(peer_id);
        assert!(auth_state.is_authenticated(peer_id));

        let blobs = build_hardened_anchor_blobs_protocol(&anchor_store);
        let rate_limiter = Arc::new(AnchorRateLimiter::default_limits());
        let guarded_blobs = AnchorBlobsProtocol::new(blobs, Some(Arc::clone(&auth_state)), rate_limiter);
        let router = Router::builder(anchor_ep)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .spawn();

        // Active QUIC connection established while authenticated must be closed with code 6 ("auth_expired")
        // once the peer's credential TTL expires (F-08).
        let active_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(active_conn, 6, b"auth_expired").await;

        assert!(
            !auth_state.is_authenticated(peer_id),
            "AnchorAuthState must expire peer after TTL"
        );

        // Subsequent connection after TTL expiry must be rejected with code 2 (unauthorized_workspace_peer)
        let after_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(after_conn, 2, b"unauthorized_workspace_peer").await;

        let _ = router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn anchor_blobs_enforces_per_peer_concurrent_connection_cap_and_releases_on_close(
    ) -> Result<()> {
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let peer_ep = bind_loopback_endpoint(None).await?;

        let blobs = build_hardened_anchor_blobs_protocol(&anchor_store);
        let rate_limiter = Arc::new(AnchorRateLimiter::default_limits());
        let guarded_blobs = AnchorBlobsProtocol::new(blobs, None, rate_limiter);
        let router = Router::builder(anchor_ep)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .spawn();

        // Hold MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER (4) simultaneous blob connections open.
        let mut active_conns = Vec::new();
        for _ in 0..MAX_ANCHOR_CONCURRENT_CONNS_PER_PEER {
            let conn = tokio::time::timeout(
                Duration::from_secs(10),
                peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
            )
            .await??;
            active_conns.push(conn);
        }
        // Give anchor accept loop time to acquire all 4 per-peer guards.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 5th concurrent blob connection from the same peer must be rejected with code 3 ("rate_limited").
        let fifth_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(fifth_conn, 3, b"rate_limited").await;

        // Closing one active connection releases its RAII per-peer slot so a replacement stays open.
        if let Some(conn) = active_conns.pop() {
            conn.close(0u32.into(), b"done");
        }
        tokio::time::sleep(Duration::from_millis(120)).await;

        let replacement = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        assert!(
            tokio::time::timeout(Duration::from_millis(150), replacement.closed())
                .await
                .is_err(),
            "replacement blob connection should remain open after releasing a per-peer slot"
        );

        replacement.close(0u32.into(), b"done");
        for conn in active_conns {
            conn.close(0u32.into(), b"done");
        }
        let _ = router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn anchor_blobs_public_max_conn_lifetime_evicts_idle_connection() -> Result<()> {
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let peer_ep = bind_loopback_endpoint(None).await?;

        let blobs = build_hardened_anchor_blobs_protocol(&anchor_store);
        let rate_limiter = Arc::new(AnchorRateLimiter::default_limits());
        let guarded_blobs = AnchorBlobsProtocol::new(blobs, None, rate_limiter)
            .with_public_max_conn_lifetime(Duration::from_millis(200));
        let router = Router::builder(anchor_ep)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .spawn();

        let idle_conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        assert_close_code(idle_conn, 5, b"conn_lifetime_expired").await;

        let _ = router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn anchor_blobs_stream_rate_limiter_throttles_multiplexed_requests() -> Result<()> {
        let anchor_dir = tempfile::TempDir::new()?;
        let anchor_store = BlobStore::load(&anchor_dir.path().join("blobs")).await?;
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();

        let payload = b"Anchor multiplexed stream rate-limit payload";
        let hash = anchor_store
            .blobs()
            .add_bytes(bytes::Bytes::from_static(payload))
            .await?
            .hash;

        // Allow only 2 blob stream requests per 10s window per peer on a single QUIC connection.
        let stream_limiter = Arc::new(AnchorRateLimiter::new(2, Duration::from_secs(10)));
        let blobs = build_hardened_anchor_blobs_protocol_with_limiter(&anchor_store, stream_limiter);
        let conn_limiter = Arc::new(AnchorRateLimiter::default_limits());
        let guarded_blobs = AnchorBlobsProtocol::new(blobs, None, conn_limiter);
        let router = Router::builder(anchor_ep)
            .accept(iroh_blobs::ALPN, guarded_blobs)
            .spawn();

        let peer_a = bind_loopback_endpoint(None).await?;
        let peer_b = bind_loopback_endpoint(None).await?;

        // Open ONE QUIC connection for peer_a and multiplex 3 blob streams over it.
        let conn_a = tokio::time::timeout(
            Duration::from_secs(10),
            peer_a.connect(anchor_addr.clone(), iroh_blobs::ALPN),
        )
        .await??;
        for idx in 0..2 {
            let bytes = tokio::time::timeout(
                Duration::from_secs(10),
                iroh_blobs::get::request::get_blob(conn_a.clone(), hash).bytes(),
            )
            .await??;
            assert_eq!(&bytes[..], payload, "stream {idx} within budget must succeed");
        }

        // 3rd multiplexed stream on the same connection exceeds per-peer stream rate limit.
        let third_res = tokio::time::timeout(
            Duration::from_secs(10),
            iroh_blobs::get::request::get_blob(conn_a.clone(), hash).bytes(),
        )
        .await;
        assert!(
            matches!(third_res, Ok(Err(_))),
            "3rd multiplexed blob stream exceeding stream rate limit must be rejected"
        );

        // An independent peer_b must NOT be affected by peer_a's stream rate limit.
        let conn_b = tokio::time::timeout(
            Duration::from_secs(10),
            peer_b.connect(anchor_addr, iroh_blobs::ALPN),
        )
        .await??;
        let bytes_b = tokio::time::timeout(
            Duration::from_secs(10),
            iroh_blobs::get::request::get_blob(conn_b.clone(), hash).bytes(),
        )
        .await??;
        assert_eq!(&bytes_b[..], payload);

        conn_a.close(0u32.into(), b"done");
        conn_b.close(0u32.into(), b"done");
        let _ = router.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn anchor_public_sync_closes_connection_when_rate_limit_or_stream_cap_exceeded(
    ) -> Result<()> {
        let anchor_ep = bind_loopback_endpoint(None).await?;
        let anchor_addr = anchor_ep.addr();
        let peer_ep = bind_loopback_endpoint(None).await?;

        // Budget of 2 per 10s window: 1 token for the incoming connection accept + 1 token for the
        // first sync stream. The 2nd stream on the same connection must close the QUIC connection
        // with code 4 ("rate_limited").
        let rate_limiter = Arc::new(AnchorRateLimiter::new(2, Duration::from_secs(10)));
        let public_sync = AnchorPublicSyncHandler::new(anchor_ep.id().to_string(), rate_limiter);
        let router = Router::builder(anchor_ep)
            .accept(DEFAULT_SYNC_ALPN, public_sync)
            .spawn();

        let conn = tokio::time::timeout(
            Duration::from_secs(10),
            peer_ep.connect(anchor_addr, DEFAULT_SYNC_ALPN),
        )
        .await??;

        let announce = serde_json::to_vec(&SyncMessage::NodeAnnounce {
            node_id: peer_ep.id().to_string(),
            app_version: "0.1.66".to_string(),
        })?;

        // 1st stream succeeds.
        let (mut send1, mut recv1) = conn.open_bi().await?;
        send1.write_all(&announce).await?;
        send1.finish()?;
        let reply1 =
            tokio::time::timeout(Duration::from_secs(5), recv1.read_to_end(16 * 1024)).await??;
        assert!(!reply1.is_empty());

        // 2nd stream triggers rate limiter and closes the QUIC connection with code 4 ("rate_limited").
        let (mut send2, _recv2) = conn.open_bi().await?;
        let _ = send2.write_all(&announce).await;
        let _ = send2.finish();
        assert_close_code(conn, 4, b"rate_limited").await;

        let _ = router.shutdown().await;
        Ok(())
    }
}
