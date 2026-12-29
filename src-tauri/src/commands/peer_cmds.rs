// src-tauri/src/commands/peer_cmds.rs
// Tauri IPC commands exposing peer connectivity and swarm management.

use std::str::FromStr;
use std::sync::Arc;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::commands::sanitize_ipc_error;
use crate::p2p::sync::sync_catalog_with_peer;
use crate::AppState;

/// Condensed information about a connected remote peer.
#[derive(Debug, Serialize, Deserialize)]
pub struct PeerInfo {
    pub node_id: String,
    pub relay_url: Option<String>,
    pub latency_ms: Option<u64>,
}

/// Return a list of currently connected peers.
#[tauri::command]
pub async fn list_peers(state: State<'_, AppState>) -> Result<Vec<PeerInfo>, String> {
    list_peers_impl(&state).await
}

pub(crate) async fn list_peers_impl(state: &AppState) -> Result<Vec<PeerInfo>, String> {
    let Some(engine) = state.snapshot_engine().await else {
        return Ok(vec![]);
    };

    let my_node_id = engine.node_id().to_string();
    let endpoint = engine.endpoint.clone();

    let mut peer_ids: Vec<String> = {
        let conn = state.db.lock();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT peer_id FROM (
                    SELECT peer_node_id AS peer_id, last_seen_at FROM file_seeds
                    UNION
                    SELECT node_id AS peer_id, last_seen_at FROM peer_versions
                ) WHERE peer_id != ?1 AND last_seen_at >= ?2",
            )
            .map_err(|e| sanitize_ipc_error("Query known peers", e))?;
        let thirty_mins_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64 - 1800;
        let rows = stmt
            .query_map(rusqlite::params![&my_node_id, thirty_mins_ago], |r| r.get(0))
            .map_err(|e| sanitize_ipc_error("Read known peers", e))?;
        rows.filter_map(|r| r.ok()).collect()
    };

    // Also include in-memory active swarm peers scoped strictly to the active workspace (MEDIUM-1)
    let active_swarm = state.db.swarm_id();
    let active_gen = state.db.network_generation();
    for p in crate::p2p::sync::get_active_peer_ids_for_swarm(active_swarm, active_gen) {
        let s = p.to_string();
        if s != my_node_id && !peer_ids.contains(&s) {
            peer_ids.push(s);
        }
    }

    let valid_peers: Vec<(String, iroh::EndpointId)> = peer_ids
        .into_iter()
        .filter_map(|peer_id_str| {
            peer_id_str
                .parse::<iroh::EndpointId>()
                .ok()
                .map(|endpoint_id| (peer_id_str, endpoint_id))
        })
        .collect();

    let peers = crate::p2p::sync::map_bounded_concurrent(
        valid_peers,
        crate::p2p::sync::DEFAULT_PEER_SYNC_CONCURRENCY,
        move |(peer_id_str, endpoint_id)| {
            let endpoint = endpoint.clone();
            async move {
                let remote_info = endpoint.remote_info(endpoint_id).await;
                let relay_url = remote_info.as_ref().and_then(|info| {
                    info.addrs().find_map(|a| match a.addr() {
                        iroh::TransportAddr::Relay(url) => Some(url.to_string()),
                        _ => None,
                    })
                });
                PeerInfo {
                    node_id: peer_id_str,
                    relay_url,
                    latency_ms: None,
                }
            }
        },
    )
    .await;

    Ok(peers)
}

/// Return this node's public NodeId (hex-encoded Ed25519 public key).
/// Always resolves immediately even if offline or before network engine starts.
#[tauri::command]
pub async fn get_node_id(state: State<'_, AppState>) -> Result<String, String> {
    get_node_id_impl(&state).await
}

pub(crate) async fn get_node_id_impl(state: &AppState) -> Result<String, String> {
    if let Some(engine) = state.snapshot_engine().await {
        return Ok(engine.node_id().to_string());
    }
    // Fallback: load deterministic Ed25519 secret key from local disk
    let secret_key = crate::p2p::identity::load_or_create_secret_key(&state.data_dir)
        .map_err(|e| sanitize_ipc_error("Load local node identity", e))?;
    Ok(secret_key.public().to_string())
}

/// Return this node's full NodeTicket (string starting with "node") for easy sharing.
/// Waits briefly if the engine is currently completing its startup sequence or connecting to home relay.
#[tauri::command]
pub async fn get_node_ticket(state: State<'_, AppState>) -> Result<String, String> {
    for _ in 0..15 {
        if let Some(engine) = state.snapshot_engine().await {
            // If home relay is not yet connected, give it up to 500ms to finish handshake
            if engine.endpoint.addr().relay_urls().next().is_none() {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), engine.endpoint.online()).await;
            }
            let addr = crate::p2p::network_profile::get_sanitized_our_addr(&engine.endpoint, &state.db);
            let ticket = iroh_tickets::endpoint::EndpointTicket::new(addr);
            return Ok(ticket.to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err("Iroh engine not yet started".to_string())
}

/// Return this node's complete NodeAddr (direct socket addresses + relay URL) as a JSON string.
/// Waits briefly if the engine is currently completing its startup sequence.
#[tauri::command]
pub async fn get_node_addr(state: State<'_, AppState>) -> Result<String, String> {
    for _ in 0..15 {
        if let Some(engine) = state.snapshot_engine().await {
            if engine.endpoint.addr().relay_urls().next().is_none() {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), engine.endpoint.online()).await;
            }
            let addr = crate::p2p::network_profile::get_sanitized_our_addr(&engine.endpoint, &state.db);
            return serde_json::to_string(&addr)
                .map_err(|e| sanitize_ipc_error("Serialize node address", e));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err("Iroh engine not yet started".to_string())
}

fn validate_peer_relay_url(url: &str) -> Result<(), String> {
    crate::p2p::relay::validate_https_remote_url(url)
        .map(|_| ())
        .map_err(|e| format!("Invalid peer relay URL: {e}"))
}

fn validate_endpoint_addr_relays(addr: &iroh::EndpointAddr) -> Result<(), String> {
    for relay in addr.relay_urls() {
        validate_peer_relay_url(relay.as_str())?;
    }
    Ok(())
}

/// Parse any user-provided peer address representation into an `iroh::EndpointAddr`.
/// Supports:
/// 1. NodeTicket / EndpointTicket
/// 2. JSON EndpointAddr
/// 3. node_id@ip:port or node_id@relay_url
/// 4. Bare NodeId + optional relay_url
pub fn parse_peer_address(input: &str, relay_url: Option<String>) -> Result<iroh::EndpointAddr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Peer address cannot be empty".to_string());
    }

    // 1. Try parsing as EndpointTicket
    if let Ok(ticket) = iroh_tickets::endpoint::EndpointTicket::from_str(trimmed) {
        let addr: iroh::EndpointAddr = ticket.into();
        validate_endpoint_addr_relays(&addr)?;
        return Ok(addr);
    }

    // 2. Try parsing as JSON EndpointAddr
    if trimmed.starts_with('{') {
        if let Ok(addr) = serde_json::from_str::<iroh::EndpointAddr>(trimmed) {
            validate_endpoint_addr_relays(&addr)?;
            return Ok(addr);
        }
    }

    // 3. Try parsing node_id@endpoint
    if let Some((node_str, endpoint_str)) = trimmed.split_once('@') {
        let node_id = node_str
            .trim()
            .parse::<iroh::EndpointId>()
            .map_err(|e| format!("Invalid Node ID in '@' format: {e}"))?;
        let mut addr = iroh::EndpointAddr::from(node_id);
        let ep = endpoint_str.trim();
        if let Ok(socket) = ep.parse::<std::net::SocketAddr>() {
            addr = addr.with_ip_addr(socket);
        } else {
            validate_peer_relay_url(ep)?;
            if let Ok(relay) = ep.parse::<iroh::RelayUrl>() {
                addr = addr.with_relay_url(relay);
            } else {
                return Err("Invalid peer relay URL".to_string());
            }
        }
        return Ok(addr);
    }

    // 4. Try parsing as bare NodeId
    let node_id = trimmed
        .parse::<iroh::EndpointId>()
        .map_err(|e| format!("Could not parse as Node Ticket, JSON address, or Node ID: {e}"))?;

    let mut addr = iroh::EndpointAddr::from(node_id);
    if let Some(r) = relay_url {
        let r_trimmed = r.trim();
        if !r_trimmed.is_empty() {
            validate_peer_relay_url(r_trimmed)?;
            if let Ok(relay) = r_trimmed.parse::<iroh::RelayUrl>() {
                addr = addr.with_relay_url(relay);
            } else {
                return Err("Invalid peer relay URL".to_string());
            }
        }
    }

    Ok(addr)
}

/// Connect to a remote peer or anchor node by Ticket, JSON address, or NodeId.
#[tauri::command]
pub async fn connect_peer(
    node_id: Option<String>,
    node_addr_or_ticket: Option<String>,
    relay_url: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    connect_peer_impl(&state, node_id, node_addr_or_ticket, relay_url).await
}

pub(crate) async fn connect_peer_impl(
    state: &AppState,
    node_id: Option<String>,
    node_addr_or_ticket: Option<String>,
    relay_url: Option<String>,
) -> Result<(), String> {
    let raw_input = node_addr_or_ticket
        .or(node_id)
        .ok_or_else(|| "Peer address or ticket cannot be empty".to_string())?;

    let raw_addr = parse_peer_address(&raw_input, relay_url)?;

    let engine = state
        .snapshot_engine()
        .await
        .ok_or("Iroh engine not yet started")?;

    let addr = crate::p2p::network_profile::sanitize_endpoint_addr(
        &state.db,
        raw_addr,
        engine.endpoint.addr().relay_urls().cloned(),
    );

    // Synchronize workspace catalog immediately using swarm sync ALPN
    sync_catalog_with_peer(&engine.endpoint, &state.db, Some(&engine.store), addr.clone())
        .await
        .map_err(|e| sanitize_ipc_error("Connect to peer", e))?;

    // Save as bootstrap peer in settings so connection is restored on restart
    let _ = state.db.set_setting("bootstrap_peer", raw_input.trim());

    // Warm up blobs connection in the background for fast blob transfers
    let bg_endpoint = engine.endpoint.clone();
    let bg_addr = addr.clone();
    tokio::spawn(async move {
        let _ = bg_endpoint.connect(bg_addr, iroh_blobs::ALPN).await;
    });

    tracing::info!(node_id = %raw_input, "Connected to peer and synchronized catalog successfully");
    Ok(())
}

/// Retrieve current network profile, detected SSID, and active bandwidth throttle state.
#[tauri::command]
pub async fn get_network_profile(
    state: State<'_, AppState>,
) -> Result<crate::p2p::network_profile::NetworkProfileInfo, String> {
    let ssid = crate::p2p::network_profile::get_cached_or_detect_ssid();
    let (profile, override_active) =
        crate::p2p::network_profile::resolve_network_profile(&state.db, ssid.as_deref());
    let is_lecture = crate::p2p::network_profile::is_current_lecture_hours();

    let cap = match profile {
        crate::p2p::network_profile::NetworkProfile::Campus => {
            if is_lecture {
                crate::p2p::network_profile::MAX_LECTURE_BACKGROUND_BPS
            } else {
                crate::p2p::network_profile::MAX_CAMPUS_BACKGROUND_BPS
            }
        }
        crate::p2p::network_profile::NetworkProfile::Trusted => u64::MAX,
    };

    let is_known = ssid
        .as_ref()
        .map(|s| crate::p2p::network_profile::is_ssid_classified(&state.db, s))
        .unwrap_or(true)
        || override_active.is_some();

    Ok(crate::p2p::network_profile::NetworkProfileInfo {
        profile: profile.as_str().to_string(),
        ssid,
        lecture_throttle_active: is_lecture
            && profile == crate::p2p::network_profile::NetworkProfile::Campus,
        override_active,
        background_cap_bps: cap,
        is_known_network: is_known,
    })
}

async fn refresh_endpoint_network_profile(state: &AppState) {
    crate::p2p::network_profile::invalidate_ssid_cache();

    if let Some(engine) = state.snapshot_engine().await {
        let (prof, _) = crate::p2p::network_profile::resolve_network_profile(
            &state.db,
            crate::p2p::network_profile::get_cached_or_detect_ssid().as_deref(),
        );
        crate::p2p::network_profile::apply_network_profile_to_endpoint(&engine.endpoint, prof);
    }
}

fn attach_fallback_relays(
    mut addr: iroh::EndpointAddr,
    local_relays: impl IntoIterator<Item = iroh::RelayUrl>,
) -> iroh::EndpointAddr {
    if addr.relay_urls().next().is_none() {
        for relay in local_relays {
            addr = addr.with_relay_url(relay);
        }
        if addr.relay_urls().next().is_none() {
            if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<iroh::RelayUrl>() {
                addr = addr.with_relay_url(relay);
            }
        }
    }
    addr
}

/// Manually force a profile override ('auto', 'campus', or 'trusted').
#[tauri::command]
pub async fn set_network_profile_override(
    profile: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let p = profile.trim().to_lowercase();
    if !["auto", "campus", "trusted"].contains(&p.as_str()) {
        return Err("Override must be 'auto', 'campus', or 'trusted'".to_string());
    }
    state
        .db
        .set_setting("network_profile_override", &p)
        .map_err(|e| sanitize_ipc_error("Save network profile override", e))?;
    refresh_endpoint_network_profile(&state).await;
    Ok(())
}

/// Add or update an SSID classification rule ('campus' or 'trusted').
#[tauri::command]
pub async fn add_ssid_rule(
    ssid: String,
    profile: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    add_ssid_rule_impl(&state, ssid, profile).await
}

pub(crate) async fn add_ssid_rule_impl(
    state: &AppState,
    ssid: String,
    profile: String,
) -> Result<(), String> {
    crate::p2p::network_profile::save_ssid_rule(&state.db, &ssid, &profile)
        .map_err(|e| sanitize_ipc_error("Save SSID rule", e))?;
    refresh_endpoint_network_profile(state).await;
    Ok(())
}

/// List all user-configured and default SSID classification rules.
#[tauri::command]
pub async fn list_ssid_rules(
    state: State<'_, AppState>,
) -> Result<Vec<crate::p2p::network_profile::SsidRule>, String> {
    list_ssid_rules_impl(&state).await
}

pub(crate) async fn list_ssid_rules_impl(
    state: &AppState,
) -> Result<Vec<crate::p2p::network_profile::SsidRule>, String> {
    crate::p2p::network_profile::list_all_ssid_rules(&state.db)
        .map_err(|e| sanitize_ipc_error("List SSID rules", e))
}

/// Delete an SSID classification rule.
#[tauri::command]
pub async fn delete_ssid_rule(ssid: String, state: State<'_, AppState>) -> Result<(), String> {
    delete_ssid_rule_impl(&state, ssid).await
}

pub(crate) async fn delete_ssid_rule_impl(
    state: &AppState,
    ssid: String,
) -> Result<(), String> {
    crate::p2p::network_profile::delete_ssid_rule_db(&state.db, &ssid)
        .map_err(|e| sanitize_ipc_error("Delete SSID rule", e))?;
    refresh_endpoint_network_profile(state).await;
    Ok(())
}

/// Verify whether a remote peer is currently reachable and responding over QUIC.
pub async fn verify_single_peer_online(
    endpoint: &iroh::Endpoint,
    db: &crate::storage::db::Database,
    peer_id_str: &str,
) -> bool {
    let Ok(peer_id) = peer_id_str.parse::<iroh::EndpointId>() else {
        return false;
    };

    let addr = attach_fallback_relays(
        iroh::EndpointAddr::from(peer_id),
        endpoint.addr().relay_urls().cloned(),
    );

    let start_gen = db.network_generation();
    let alpn = crate::p2p::sync::get_sync_alpn(db);
    let connect_res = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        endpoint.connect(addr, &alpn),
    )
    .await;

    match connect_res {
        Ok(Ok(connection)) => {
            if db.network_generation() != start_gen {
                connection.close(4u32.into(), b"network_switched");
                return false;
            }
            let is_private = alpn != crate::p2p::sync::DEFAULT_SYNC_ALPN;
            if is_private {
                if crate::p2p::sync::perform_private_swarm_auth(
                    &connection,
                    db,
                    endpoint.id(),
                    peer_id,
                    std::time::Duration::from_millis(800),
                )
                .await
                .is_err()
                {
                    connection.close(2u32.into(), b"unauthorized_swarm_peer");
                    db.with_conn_for_gen(start_gen, |conn| {
                        let _ = conn.execute(
                            "UPDATE file_seeds SET last_seen_at = 0 WHERE peer_node_id = ?1",
                            rusqlite::params![peer_id_str],
                        );
                    });
                    crate::p2p::sync::unregister_active_peer_for_swarm(peer_id, db.swarm_id());
                    return false;
                }
                if db.network_generation() != start_gen {
                    connection.close(4u32.into(), b"network_switched");
                    return false;
                }
                crate::p2p::sync::record_authenticated_swarm_peer_for_gen(peer_id, start_gen, db);
            }
            let my_node_id = endpoint.id().to_string();
            let my_version = env!("CARGO_PKG_VERSION").to_string();
            if let Ok(Ok((mut send, _recv))) = tokio::time::timeout(
                std::time::Duration::from_millis(800),
                connection.open_bi(),
            )
            .await
            {
                let msg = crate::p2p::sync::SyncMessage::NodeAnnounce {
                    node_id: my_node_id,
                    app_version: my_version,
                };
                if let Ok(b) = serde_json::to_vec(&msg) {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(800),
                        send.write_all(&b),
                    )
                    .await;
                    let _ = send.finish();
                }
            }

            if db.network_generation() != start_gen {
                connection.close(4u32.into(), b"network_switched");
                return false;
            }
            crate::p2p::sync::register_active_peer_for_gen(peer_id, start_gen, db);
            let now = crate::storage::blob_tracker::now_unix();
            db.with_conn_for_gen(start_gen, |conn| {
                let _ = conn.execute(
                    "UPDATE file_seeds SET last_seen_at = ?1 WHERE peer_node_id = ?2",
                    rusqlite::params![now, peer_id_str],
                );
            });
            true
        }
        _ => {
            db.with_conn_for_gen(start_gen, |conn| {
                let _ = conn.execute(
                    "UPDATE file_seeds SET last_seen_at = 0 WHERE peer_node_id = ?1",
                    rusqlite::params![peer_id_str],
                );
            });
            crate::p2p::sync::unregister_active_peer_for_swarm(peer_id, db.swarm_id());
            tracing::info!(peer = %peer_id_str, "Peer verified offline (unreachable)");
            false
        }
    }
}

/// Verify all remote candidate peers that are recorded as seeding our local files.
pub async fn verify_candidate_remote_seeds(
    endpoint: &iroh::Endpoint,
    db: &Arc<crate::storage::db::Database>,
    our_node_id: &str,
) {
    let now = crate::storage::blob_tracker::now_unix();
    let threshold = now - 600; // peers seen within last 10 minutes

    let candidate_peers: Vec<String> = {
        let conn = db.lock();
        // SECURITY (AUDIT-46): Cap candidate remote seeds to prevent unbounded QUIC dial storms.
        let mut stmt = match conn.prepare(
            "SELECT DISTINCT s.peer_node_id FROM file_seeds s
             WHERE s.last_seen_at > ?1 AND s.peer_node_id != ?2
             ORDER BY s.last_seen_at DESC
             LIMIT 64",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let rows = stmt.query_map(rusqlite::params![threshold, our_node_id], |r| {
            r.get::<_, String>(0)
        });
        match rows {
            Ok(mapped) => mapped.flatten().collect(),
            Err(_) => return,
        }
    };

    if candidate_peers.is_empty() {
        return;
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let mut set = tokio::task::JoinSet::new();
    for peer_id_str in candidate_peers {
        let ep = endpoint.clone();
        let db_clone = db.clone();
        let sem_clone = sem.clone();
        set.spawn(async move {
            let Ok(_permit) = sem_clone.acquire_owned().await else {
                return;
            };
            verify_single_peer_online(&ep, &db_clone, &peer_id_str).await;
        });
    }

    while set.join_next().await.is_some() {}
}

/// Return all files for which this node is the sole known seed across all enabled workspaces.
/// Performs live ping verification to verify if remote candidate seeds are actually online.
#[tauri::command]
pub async fn get_sole_seed_files(
    state: State<'_, AppState>,
) -> Result<Vec<crate::storage::blob_tracker::SoleSeedFile>, String> {
    let (our_node_id, endpoint_opt) = match state.snapshot_engine().await {
        Some(e) => (e.node_id().to_string(), Some(e.endpoint)),
        None => (String::new(), None),
    };

    let workspaces = state.db.enabled_sync_workspaces();
    let mut seen = std::collections::HashSet::new();
    let mut all_sole_seeds = Vec::new();
    for (_secret, ws_db) in workspaces {
        if let Some(ref endpoint) = endpoint_opt {
            verify_candidate_remote_seeds(endpoint, &ws_db, &our_node_id).await;
        }
        let files = crate::storage::blob_tracker::get_sole_seed_files(&ws_db, &our_node_id)
            .map_err(|e| sanitize_ipc_error("Query sole-seed files", e))?;
        for f in files {
            if seen.insert((f.hash.clone(), f.name.clone())) {
                all_sole_seeds.push(f);
            }
        }
    }

    Ok(all_sole_seeds)
}

/// Forcibly probe and sync the swarm catalog, verifying live peers and expiring offline peers.
#[tauri::command]
pub async fn refresh_swarm_catalog(state: State<'_, AppState>) -> Result<(), String> {
    refresh_swarm_catalog_impl(
        &state,
        Some(|ep1, sk1, db1, st1| async move {
            let client = match crate::p2p::rendezvous::build_rendezvous_http_client(
                std::time::Duration::from_secs(6),
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("Failed to initialize rendezvous HTTP client: {e}");
                    return;
                }
            };
            let _ =
                crate::p2p::rendezvous::run_rendezvous_cycle(&client, &ep1, &sk1, &db1, &st1).await;
        }),
    )
    .await
}

pub(crate) async fn refresh_swarm_catalog_impl<F, Fut>(
    state: &AppState,
    rendezvous_probe: Option<F>,
) -> Result<(), String>
where
    F: FnOnce(
            iroh::Endpoint,
            iroh::SecretKey,
            Arc<crate::storage::db::Database>,
            iroh_blobs::store::fs::FsStore,
        ) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    crate::p2p::network_profile::invalidate_ssid_cache();

    let Some(engine) = state.snapshot_engine().await else {
        return Err("Iroh engine not started".to_string());
    };
    let endpoint = engine.endpoint;
    let our_node_id = endpoint.id().to_string();
    let secret_key = engine.secret_key;
    let store = engine.store;
    let db = state.db.clone();

    // 1. Trigger local LAN broadcast and HTTPS swarm discovery cycle in parallel
    if let Some(probe) = rendezvous_probe {
        let ep1 = endpoint.clone();
        let sk1 = secret_key.clone();
        let db1 = db.clone();
        let st1 = store.clone();
        tokio::spawn(async move {
            probe(ep1, sk1, db1, st1).await;
        });
    }

    // 2. Perform live verification of all known candidate peers
    verify_candidate_remote_seeds(&endpoint, &db, &our_node_id).await;

    // 3. For all verified active peers in each enabled workspace, sync catalog concurrently
    // scoped strictly to that workspace's swarm (MEDIUM-1)
    let local_relays: Vec<iroh::RelayUrl> = endpoint.addr().relay_urls().cloned().collect();
    let current_gen = db.network_generation();
    for (_secret, ws_db) in db.enabled_sync_workspaces() {
        let active_addrs: Vec<iroh::EndpointAddr> =
            crate::p2p::sync::get_active_peer_ids_for_swarm(ws_db.swarm_id(), current_gen)
                .into_iter()
                .filter(|peer_id| peer_id.to_string() != our_node_id)
                .map(|peer_id| {
                    attach_fallback_relays(
                        iroh::EndpointAddr::from(peer_id),
                        local_relays.iter().cloned(),
                    )
                })
                .collect();
        crate::p2p::sync::sync_catalog_with_peers(
            &endpoint,
            &ws_db,
            Some(&store),
            active_addrs,
            crate::p2p::sync::DEFAULT_PEER_SYNC_CONCURRENCY,
            crate::p2p::sync::DEFAULT_PEER_SYNC_TIMEOUT,
        )
        .await;
    }

    Ok(())
}

/// Forcibly trigger an immediate swarm reconnection cycle.
#[tauri::command]
pub async fn reconnect_swarm(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    reconnect_swarm_impl(
        &state,
        Some(|payload: serde_json::Value| {
            let _ = app.emit("connection-status-changed", payload);
        }),
    )
    .await
}

pub(crate) async fn reconnect_swarm_impl<F>(
    state: &AppState,
    on_status: Option<F>,
) -> Result<(), String>
where
    F: FnOnce(serde_json::Value),
{
    crate::p2p::network_profile::invalidate_ssid_cache();

    let Some(engine) = state.snapshot_engine().await else {
        return Err("Iroh engine not started".to_string());
    };

    if let Ok(Some(bootstrap)) = state.db.get_setting("bootstrap_peer") {
        let trimmed = bootstrap.trim();
        if !trimmed.is_empty() {
            if let Ok(addr) = parse_peer_address(trimmed, None) {
                let addr = attach_fallback_relays(addr, engine.endpoint.addr().relay_urls().cloned());
                // SECURITY (AUDIT-11): Strip direct IP:port addresses on Campus/Privacy Shield
                // before syncing OR dialing the blob protocol.
                let addr = crate::p2p::network_profile::sanitize_endpoint_addr(
                    &state.db,
                    addr,
                    engine.endpoint.addr().relay_urls().cloned(),
                );
                let _ = sync_catalog_with_peer(
                    &engine.endpoint,
                    &state.db,
                    Some(&engine.store),
                    addr.clone(),
                )
                .await;
                let bg_ep = engine.endpoint.clone();
                tokio::spawn(async move {
                    let _ = bg_ep.connect(addr, iroh_blobs::ALPN).await;
                });
            }
        }
    }

    let peer_count = engine.peer_count_for_db(&state.db).await;
    if let Some(emit_status) = on_status {
        emit_status(serde_json::json!({
            "online": true,
            "peer_count": peer_count,
        }));
    }

    Ok(())
}

/// Retrieve the current local version and calculated median application version across the active swarm.
#[tauri::command]
pub async fn get_swarm_version_info(
    state: State<'_, AppState>,
) -> Result<crate::storage::blob_tracker::SwarmVersionInfo, String> {
    let current_version = env!("CARGO_PKG_VERSION");
    Ok(crate::storage::blob_tracker::calculate_swarm_median_version(&state.db, current_version))
}

/// Trigger an immediate rendezvous announcement and peer discovery sweep.
#[tauri::command]
pub async fn trigger_swarm_discovery(state: State<'_, AppState>) -> Result<String, String> {
    // Wait briefly (up to 5 seconds) if the engine is currently starting up
    let engine = {
        let mut acquired = None;
        for _ in 0..10 {
            if let Some(e) = state.snapshot_engine().await {
                acquired = Some(e);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        acquired.ok_or_else(|| "P2P network engine is still starting up. Please wait a few seconds and try again.".to_string())?
    };
    let db = state.db.clone();
    let store = engine.store.clone();
    let endpoint = engine.endpoint.clone();
    let secret_key = engine.secret_key.clone();

    tokio::spawn(async move {
        let client = match crate::p2p::rendezvous::build_rendezvous_http_client(
            std::time::Duration::from_secs(8),
        ) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to initialize rendezvous HTTP client: {e}");
                return;
            }
        };
        let _ = crate::p2p::rendezvous::run_rendezvous_cycle(&client, &endpoint, &secret_key, &db, &store).await;
    });

    Ok("Swarm rendezvous discovery initiated".to_string())
}

/// Get the active rendezvous topic name for the current network.
#[tauri::command]
pub async fn get_rendezvous_topic(state: State<'_, AppState>) -> Result<String, String> {
    let secret = state
        .db
        .get_setting("network_secret")
        .unwrap_or_default()
        .unwrap_or_default();
    crate::p2p::rendezvous::derive_rendezvous_topic_async(secret)
        .await
        .map_err(|e| sanitize_ipc_error("Derive rendezvous topic", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_node_id_offline_is_deterministic_and_valid() {
        let (state, _dir) = AppState::new_for_test().await;

        let id1 = get_node_id_impl(&state).await.unwrap();
        let id2 = get_node_id_impl(&state).await.unwrap();
        assert!(!id1.is_empty());
        assert_eq!(id1, id2);
        assert!(
            id1.parse::<iroh::EndpointId>().is_ok(),
            "offline node_id should parse as a valid iroh::EndpointId: {id1}"
        );
    }

    #[tokio::test]
    async fn list_peers_with_empty_engine_returns_empty_vec() {
        let (state, _dir) = AppState::new_for_test().await;

        let peers = list_peers_impl(&state).await.unwrap();
        assert!(peers.is_empty());
    }

    #[tokio::test]
    async fn ssid_rule_crud_commands_add_list_update_and_delete() {
        let (state, _dir) = AppState::new_for_test().await;

        // Add a custom trusted SSID rule.
        add_ssid_rule_impl(&state, "HomeFiber5G".to_string(), "trusted".to_string())
            .await
            .unwrap();
        let rules = list_ssid_rules_impl(&state).await.unwrap();
        let found = rules.iter().find(|r| r.ssid == "HomeFiber5G");
        assert!(found.is_some(), "expected HomeFiber5G rule to be listed");
        assert_eq!(found.unwrap().profile, "trusted");

        // Update the existing rule to campus.
        add_ssid_rule_impl(&state, "HomeFiber5G".to_string(), "campus".to_string())
            .await
            .unwrap();
        let updated = list_ssid_rules_impl(&state).await.unwrap();
        assert_eq!(
            updated
                .iter()
                .find(|r| r.ssid == "HomeFiber5G")
                .unwrap()
                .profile,
            "campus"
        );

        // Delete the custom rule.
        delete_ssid_rule_impl(&state, "HomeFiber5G".to_string())
            .await
            .unwrap();
        let after_delete = list_ssid_rules_impl(&state).await.unwrap();
        assert!(
            after_delete.iter().all(|r| r.ssid != "HomeFiber5G"),
            "deleted SSID rule should no longer be listed"
        );

        // Invalid profile must fail cleanly.
        assert!(
            add_ssid_rule_impl(&state, "SomeWifi".to_string(), "invalid_profile".to_string())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn parse_peer_address_rejects_insecure_and_private_relay_urls() {
        let (state, _dir) = AppState::new_for_test().await;
        let node_id = get_node_id_impl(&state).await.unwrap();
        let endpoint_id: iroh::EndpointId = node_id.parse().unwrap();
        let valid_relay: iroh::RelayUrl = "https://euc1-1.relay.n0.iroh.link/".parse().unwrap();

        // Public HTTPS relay URL succeeds across all 4 formats
        assert!(parse_peer_address(&node_id, Some(valid_relay.to_string())).is_ok());
        assert!(parse_peer_address(&format!("{node_id}@{valid_relay}"), None).is_ok());

        let valid_addr = iroh::EndpointAddr::from(endpoint_id).with_relay_url(valid_relay);
        let valid_ticket = iroh_tickets::endpoint::EndpointTicket::new(valid_addr.clone()).to_string();
        let valid_json = serde_json::to_string(&valid_addr).unwrap();
        assert!(parse_peer_address(&valid_ticket, None).is_ok());
        assert!(parse_peer_address(&valid_json, None).is_ok());

        // Plaintext HTTP, loopback, RFC1918, link-local, CGNAT, local domains, and non-443 ports must be rejected
        for bad_relay in [
            "http://euc1-1.relay.n0.iroh.link/",
            "https://127.0.0.1/",
            "https://127.0.0.1:8080/",
            "https://[::1]/",
            "https://10.0.0.1/",
            "https://172.16.0.5/",
            "https://192.168.1.10/",
            "http://169.254.169.254/",
            "https://169.254.169.254/",
            "https://[fe80::1]/",
            "https://100.64.0.1/",
            "https://localhost/",
            "https://relay.local/",
            "https://relay.internal/",
            "https://euc1-1.relay.n0.iroh.link:8443/",
        ] {
            // Bare NodeId + relay_url
            assert!(
                parse_peer_address(&node_id, Some(bad_relay.to_string())).is_err(),
                "should reject relay_url={bad_relay}"
            );
            // node_id@relay_url
            assert!(
                parse_peer_address(&format!("{node_id}@{bad_relay}"), None).is_err(),
                "should reject @relay={bad_relay}"
            );

            // EndpointTicket and JSON EndpointAddr with embedded unsafe relay URL
            let bad_relay_url: iroh::RelayUrl = bad_relay.parse().unwrap();
            let bad_addr = iroh::EndpointAddr::from(endpoint_id).with_relay_url(bad_relay_url);
            let bad_ticket =
                iroh_tickets::endpoint::EndpointTicket::new(bad_addr.clone()).to_string();
            let bad_json = serde_json::to_string(&bad_addr).unwrap();

            assert!(
                parse_peer_address(&bad_ticket, None).is_err(),
                "should reject EndpointTicket with relay={bad_relay}"
            );
            assert!(
                parse_peer_address(&bad_json, None).is_err(),
                "should reject JSON EndpointAddr with relay={bad_relay}"
            );
        }
    }

    async fn start_loopback_state() -> (AppState, tempfile::TempDir) {
        let (state, dir) = AppState::new_for_test().await;
        state
            .db
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        let store = state.snapshot_store().await.unwrap();
        let engine = crate::p2p::engine::IrohEngine::start_for_test(
            &state.data_dir,
            state.db.clone(),
            store,
        )
        .await
        .unwrap();
        *state.engine.write().await = Some(engine);
        (state, dir)
    }

    #[tokio::test]
    async fn connect_peer_impl_validates_state_and_syncs_loopback_catalog() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        // 1. Empty address fails immediately.
        let (stopped_state, _dir0) = AppState::new_for_test().await;
        assert!(connect_peer_impl(&stopped_state, None, None, None)
            .await
            .is_err());

        // 2. Valid peer address with unstarted engine returns clean error.
        let dummy_id = iroh::SecretKey::generate().public().to_string();
        let err = connect_peer_impl(&stopped_state, Some(dummy_id), None, None)
            .await
            .unwrap_err();
        assert!(err.contains("not yet started"));

        // 3. Loopback connect syncs remote catalog and saves bootstrap_peer.
        let (state_a, _dir_a) = start_loopback_state().await;
        let (state_b, _dir_b) = start_loopback_state().await;

        let engine_b = state_b.snapshot_engine().await.unwrap();
        let hash_b = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        crate::storage::blob_tracker::upsert_blob(
            &state_b.db,
            hash_b,
            Some("Shared/Syllabus.pdf"),
            1024,
            false,
            Some(&engine_b.node_id().to_string()),
        )
        .unwrap();

        let b_addr_json = serde_json::to_string(&engine_b.endpoint.addr()).unwrap();
        connect_peer_impl(&state_a, None, Some(b_addr_json.clone()), None)
            .await
            .unwrap();

        let synced = crate::storage::blob_tracker::get_blob(&state_a.db, hash_b)
            .unwrap()
            .expect("connect_peer_impl must sync remote peer's catalog");
        assert_eq!(synced.name.as_deref(), Some("Shared/Syllabus.pdf"));
        assert_eq!(
            state_a
                .db
                .get_setting("bootstrap_peer")
                .unwrap()
                .as_deref(),
            Some(b_addr_json.as_str())
        );

        crate::p2p::sync::clear_active_peers();
    }

    #[tokio::test]
    async fn verify_single_peer_online_handles_reachable_unreachable_and_invalid_peers() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        let (state_a, _dir_a) = start_loopback_state().await;
        let (state_b, _dir_b) = start_loopback_state().await;
        let engine_a = state_a.snapshot_engine().await.unwrap();
        let engine_b = state_b.snapshot_engine().await.unwrap();
        let peer_b_str = engine_b.node_id().to_string();

        // Invalid EndpointId returns false immediately.
        assert!(!verify_single_peer_online(&engine_a.endpoint, &state_a.db, "not-a-node-id").await);

        // Connect once so engine_a knows engine_b's loopback address.
        sync_catalog_with_peer(
            &engine_a.endpoint,
            &state_a.db,
            Some(&engine_a.store),
            engine_b.endpoint.addr(),
        )
        .await
        .unwrap();

        let hash = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        {
            let conn = state_a.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, 10)",
                rusqlite::params![hash, &peer_b_str],
            )
            .unwrap();
        }

        // Reachable peer returns true, refreshes last_seen_at, and stays registered.
        assert!(verify_single_peer_online(&engine_a.endpoint, &state_a.db, &peer_b_str).await);
        let refreshed_seen: i64 = state_a
            .db
            .lock()
            .query_row(
                "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                rusqlite::params![hash, &peer_b_str],
                |r| r.get(0),
            )
            .unwrap();
        assert!(refreshed_seen > 10);
        assert!(crate::p2p::sync::get_active_peer_ids_for_swarm(
            state_a.db.swarm_id(),
            state_a.db.network_generation()
        )
        .contains(&engine_b.node_id()));

        // Unreachable peer returns false, zeroes last_seen_at, and unregisters active peer.
        let offline_id = iroh::SecretKey::generate().public();
        let offline_str = offline_id.to_string();
        crate::p2p::sync::register_active_peer_for_gen(
            offline_id,
            state_a.db.network_generation(),
            &state_a.db,
        );
        {
            let conn = state_a.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![hash, &offline_str, crate::storage::blob_tracker::now_unix()],
            )
            .unwrap();
        }

        assert!(!verify_single_peer_online(&engine_a.endpoint, &state_a.db, &offline_str).await);
        let offline_seen: i64 = state_a
            .db
            .lock()
            .query_row(
                "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                rusqlite::params![hash, &offline_str],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(offline_seen, 0);
        assert!(!crate::p2p::sync::get_active_peer_ids_for_swarm(
            state_a.db.swarm_id(),
            state_a.db.network_generation()
        )
        .contains(&offline_id));

        crate::p2p::sync::clear_active_peers();
    }

    #[tokio::test]
    async fn verify_candidate_remote_seeds_enforces_64_peer_cap_and_updates_offline_seeds() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        let (state_a, _dir_a) = start_loopback_state().await;
        let (state_b, _dir_b) = start_loopback_state().await;
        let engine_a = state_a.snapshot_engine().await.unwrap();
        let engine_b = state_b.snapshot_engine().await.unwrap();
        let our_id = engine_a.node_id().to_string();
        let live_peer_id = engine_b.node_id().to_string();

        // Populate address knowledge for the 1 live peer.
        sync_catalog_with_peer(
            &engine_a.endpoint,
            &state_a.db,
            Some(&engine_a.store),
            engine_b.endpoint.addr(),
        )
        .await
        .unwrap();

        let now = crate::storage::blob_tracker::now_unix();
        let hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

        // Insert:
        // - our own node_id (must never be zeroed)
        // - 1 live peer with highest last_seen_at (inside top 64 -> stays > 0)
        // - 63 unreachable peers with recent timestamps (inside top 64 -> zeroed to 0)
        // - 6 older unreachable peers beyond the 64-peer cap (still within 10m window -> untouched > 0)
        let mut top_offline = Vec::new();
        let mut beyond_cap_offline = Vec::new();
        {
            let conn = state_a.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![hash, &our_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![hash, &live_peer_id, now - 1],
            )
            .unwrap();
            for i in 0..63usize {
                let pid = iroh::SecretKey::generate().public().to_string();
                conn.execute(
                    "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![hash, &pid, now - 2 - i as i64],
                )
                .unwrap();
                top_offline.push(pid);
            }
            for i in 0..6usize {
                let pid = iroh::SecretKey::generate().public().to_string();
                conn.execute(
                    "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![hash, &pid, now - 200 - i as i64],
                )
                .unwrap();
                beyond_cap_offline.push(pid);
            }
        }

        verify_candidate_remote_seeds(&engine_a.endpoint, &state_a.db, &our_id).await;

        let conn = state_a.db.lock();
        let get_seen = |pid: &str| -> i64 {
            conn.query_row(
                "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                rusqlite::params![hash, pid],
                |r| r.get(0),
            )
            .unwrap()
        };

        assert_eq!(get_seen(&our_id), now, "own node seed must not be modified");
        assert!(
            get_seen(&live_peer_id) > 0,
            "reachable peer within top 64 must remain online"
        );
        for pid in &top_offline {
            assert_eq!(
                get_seen(pid),
                0,
                "unreachable peer inside 64-peer cap must be marked last_seen_at = 0"
            );
        }
        for pid in &beyond_cap_offline {
            assert!(
                get_seen(pid) > 0,
                "peer beyond 64-peer cap must not be probed or zeroed"
            );
        }
        drop(conn);

        crate::p2p::sync::clear_active_peers();
    }

    #[tokio::test]
    async fn refresh_swarm_catalog_impl_expires_offline_seeds_and_syncs_active_peers() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        // 1. Engine not started returns error.
        let (stopped, _dir0) = AppState::new_for_test().await;
        let err = refresh_swarm_catalog_impl::<fn(_, _, _, _) -> std::future::Ready<()>, _>(
            &stopped,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("not started"));

        // 2. Loopback refresh invokes injected rendezvous probe, expires offline seed, and syncs new files.
        let (state_a, _dir_a) = start_loopback_state().await;
        let (state_b, _dir_b) = start_loopback_state().await;
        let engine_a = state_a.snapshot_engine().await.unwrap();
        let engine_b = state_b.snapshot_engine().await.unwrap();

        // Initial connect establishes address knowledge and registers B as active peer.
        sync_catalog_with_peer(
            &engine_a.endpoint,
            &state_a.db,
            Some(&engine_a.store),
            engine_b.endpoint.addr(),
        )
        .await
        .unwrap();

        // Add a new file on B after initial sync, plus a dead candidate seed on A.
        let new_hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        crate::storage::blob_tracker::upsert_blob(
            &state_b.db,
            new_hash,
            Some("Updated/Notes.pdf"),
            777,
            false,
            Some(&engine_b.node_id().to_string()),
        )
        .unwrap();

        let dead_peer = iroh::SecretKey::generate().public().to_string();
        {
            let conn = state_a.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![new_hash, &dead_peer, crate::storage::blob_tracker::now_unix()],
            )
            .unwrap();
        }

        let probe_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_flag = probe_called.clone();
        refresh_swarm_catalog_impl(
            &state_a,
            Some(move |_ep, _sk, _db, _st| async move {
                probe_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        )
        .await
        .unwrap();

        // Allow spawned probe task to finish.
        for _ in 0..20 {
            if probe_called.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(probe_called.load(std::sync::atomic::Ordering::SeqCst));

        // Dead peer expired to last_seen_at = 0.
        let dead_seen: i64 = state_a
            .db
            .lock()
            .query_row(
                "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                rusqlite::params![new_hash, &dead_peer],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dead_seen, 0);

        // New file from active peer B synced into A's DB.
        let synced = crate::storage::blob_tracker::get_blob(&state_a.db, new_hash)
            .unwrap()
            .expect("refresh_swarm_catalog_impl should sync new files from active peers");
        assert_eq!(synced.name.as_deref(), Some("Updated/Notes.pdf"));

        crate::p2p::sync::clear_active_peers();
    }

    #[tokio::test]
    async fn reconnect_swarm_impl_syncs_bootstrap_peer_and_emits_connection_status() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        // 1. Engine not started returns error.
        let (stopped, _dir0) = AppState::new_for_test().await;
        let err = reconnect_swarm_impl::<fn(serde_json::Value)>(&stopped, None)
            .await
            .unwrap_err();
        assert!(err.contains("not started"));

        // 2. Reconnect without bootstrap_peer emits online=true, peer_count=0.
        let (state_a, _dir_a) = start_loopback_state().await;
        let mut status_no_bootstrap = None;
        reconnect_swarm_impl(&state_a, Some(|payload| status_no_bootstrap = Some(payload)))
            .await
            .unwrap();
        let payload0 = status_no_bootstrap.expect("status callback must fire");
        assert_eq!(payload0["online"], serde_json::json!(true));
        assert_eq!(payload0["peer_count"], serde_json::json!(0));

        // 3. Reconnect with bootstrap_peer syncs catalog and reports peer_count >= 1.
        let (state_b, _dir_b) = start_loopback_state().await;
        let engine_b = state_b.snapshot_engine().await.unwrap();
        let hash_b = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        crate::storage::blob_tracker::upsert_blob(
            &state_b.db,
            hash_b,
            Some("Bootstrap/Handout.pdf"),
            512,
            false,
            Some(&engine_b.node_id().to_string()),
        )
        .unwrap();

        let b_addr_json = serde_json::to_string(&engine_b.endpoint.addr()).unwrap();
        state_a
            .db
            .set_setting("bootstrap_peer", &b_addr_json)
            .unwrap();

        let mut status_with_bootstrap = None;
        reconnect_swarm_impl(
            &state_a,
            Some(|payload| status_with_bootstrap = Some(payload)),
        )
        .await
        .unwrap();

        let synced = crate::storage::blob_tracker::get_blob(&state_a.db, hash_b)
            .unwrap()
            .expect("reconnect_swarm_impl should sync catalog from bootstrap_peer");
        assert_eq!(synced.name.as_deref(), Some("Bootstrap/Handout.pdf"));

        let payload1 = status_with_bootstrap.expect("status callback must fire");
        assert_eq!(payload1["online"], serde_json::json!(true));
        assert!(
            payload1["peer_count"].as_u64().unwrap_or(0) >= 1,
            "expected peer_count >= 1 after bootstrap reconnect, got {payload1}"
        );

        crate::p2p::sync::clear_active_peers();
    }

    #[test]
    fn attach_fallback_relays_preserves_existing_relay_urls() {
        let peer_id = iroh::SecretKey::generate().public();
        let existing_relay: iroh::RelayUrl = "https://usw1-1.relay.n0.iroh.link/".parse().unwrap();
        let local_relay: iroh::RelayUrl = "https://aps1-1.relay.n0.iroh.link/".parse().unwrap();

        let addr = iroh::EndpointAddr::from(peer_id).with_relay_url(existing_relay.clone());
        let result = attach_fallback_relays(addr, [local_relay]);
        let relays: Vec<iroh::RelayUrl> = result.relay_urls().cloned().collect();

        assert_eq!(relays, vec![existing_relay]);
    }

    #[test]
    fn attach_fallback_relays_attaches_local_relays_when_missing() {
        let peer_id = iroh::SecretKey::generate().public();
        let local_relay_1: iroh::RelayUrl = "https://usw1-1.relay.n0.iroh.link/".parse().unwrap();
        let local_relay_2: iroh::RelayUrl = "https://aps1-1.relay.n0.iroh.link/".parse().unwrap();

        let addr = iroh::EndpointAddr::from(peer_id);
        let result = attach_fallback_relays(addr, [local_relay_1.clone(), local_relay_2.clone()]);
        let relays: Vec<iroh::RelayUrl> = result.relay_urls().cloned().collect();

        assert!(relays.contains(&local_relay_1));
        assert!(relays.contains(&local_relay_2));
        assert_eq!(relays.len(), 2);
    }

    #[test]
    fn attach_fallback_relays_falls_back_to_eu_relay_when_none_available() {
        let peer_id = iroh::SecretKey::generate().public();
        let eu_relay: iroh::RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        let addr = iroh::EndpointAddr::from(peer_id);
        let result = attach_fallback_relays(addr, std::iter::empty());
        let relays: Vec<iroh::RelayUrl> = result.relay_urls().cloned().collect();

        assert_eq!(relays, vec![eu_relay]);
    }

    #[tokio::test]
    async fn verify_single_peer_online_expires_file_seeds_on_private_swarm_auth_failure() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        // Pre-warm Argon2id auth keys so the 800ms private auth handshake never times out on CPU.
        let _ = crate::p2p::sync::derive_swarm_auth_key("private-alpha-verify-test");
        let _ = crate::p2p::sync::derive_swarm_auth_key("private-beta-verify-test");

        let (state_a, _dir_a) = AppState::new_for_test().await;
        state_a
            .db
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        state_a
            .db
            .switch_network("private-alpha-verify-test")
            .unwrap();
        let store_a = state_a.snapshot_store().await.unwrap();
        let engine_a = crate::p2p::engine::IrohEngine::start_for_test(
            &state_a.data_dir,
            state_a.db.clone(),
            store_a,
        )
        .await
        .unwrap();
        *state_a.engine.write().await = Some(engine_a.clone());

        let (state_b, _dir_b) = AppState::new_for_test().await;
        state_b
            .db
            .set_setting("network_profile_override", "trusted")
            .unwrap();
        state_b
            .db
            .switch_network("private-beta-verify-test")
            .unwrap();
        let store_b = state_b.snapshot_store().await.unwrap();
        let engine_b = crate::p2p::engine::IrohEngine::start_for_test(
            &state_b.data_dir,
            state_b.db.clone(),
            store_b,
        )
        .await
        .unwrap();
        *state_b.engine.write().await = Some(engine_b.clone());

        // Establish transport address knowledge so engine_a can reach engine_b on PRIVATE_SYNC_ALPN.
        let conn = engine_a
            .endpoint
            .connect(engine_b.endpoint.addr(), crate::p2p::sync::PRIVATE_SYNC_ALPN)
            .await
            .unwrap();
        conn.close(0u32.into(), b"addr_warmup");

        let peer_b_id = engine_b.node_id();
        let peer_b_str = peer_b_id.to_string();
        let hash = "abababababababababababababababababababababababababababababababab";
        crate::p2p::sync::register_active_peer_for_gen(
            peer_b_id,
            state_a.db.network_generation(),
            &state_a.db,
        );
        {
            let conn = state_a.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![hash, &peer_b_str, crate::storage::blob_tracker::now_unix()],
            )
            .unwrap();
        }

        // Peer B is reachable on PRIVATE_SYNC_ALPN but holds a different passphrase -> auth fails.
        assert!(
            !verify_single_peer_online(&engine_a.endpoint, &state_a.db, &peer_b_str).await
        );
        let expired_seen: i64 = state_a
            .db
            .lock()
            .query_row(
                "SELECT last_seen_at FROM file_seeds WHERE hash = ?1 AND peer_node_id = ?2",
                rusqlite::params![hash, &peer_b_str],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            expired_seen, 0,
            "failed private-swarm auth must expire stale file_seeds.last_seen_at to 0"
        );
        assert!(
            !crate::p2p::sync::get_active_peer_ids_for_swarm(
                state_a.db.swarm_id(),
                state_a.db.network_generation()
            )
            .contains(&peer_b_id)
        );

        crate::p2p::sync::clear_active_peers();
    }
}
