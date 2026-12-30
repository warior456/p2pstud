// src-tauri/src/p2p/lan_discovery.rs
// Local Area Network (LAN) & loopback peer discovery via UDP broadcast.
// Discovers swarm peers on the same local network within seconds, completely
// offline without any external server dependency.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::{Endpoint, SecretKey};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::Semaphore;

use crate::p2p::network_profile::{
    get_cached_or_detect_ssid, get_sanitized_our_addr, is_campus_stealth_active,
    resolve_network_profile, NetworkProfile,
};
use crate::p2p::rate_limit::BoundedTtlMap;
use crate::p2p::rendezvous::{
    connect_and_sync_discovered_peer, deobfuscate_ticket, derive_rendezvous_topic,
    get_active_peer_count, is_valid_announcement_timestamp, obfuscate_ticket,
    RendezvousAnnouncement, ALLOW_LEGACY_OPEN_SIGNATURES, CHANNEL_LAN_V3,
};
use crate::storage::db::Database;

pub const LAN_DISCOVERY_PORT: u16 = 27888;
const LAN_DIAL_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_COOLDOWN_ENTRIES: usize = 256;

/// Returns true when Campus stealth rules apply (either resolved profile is Campus
/// or the atomic OS-transition stealth flag is active).
fn is_campus_stealth(profile: NetworkProfile, stealth_flag: bool) -> bool {
    profile == NetworkProfile::Campus || stealth_flag
}

/// Compute delay before the next LAN discovery broadcast announcement.
fn broadcast_delay(is_campus: bool, active_peer_count: usize) -> Duration {
    if is_campus {
        Duration::from_secs(15)
    } else if active_peer_count == 0 {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(12)
    }
}

/// Returns true when subnet-wide UDP broadcast (`255.255.255.255`) is permitted.
/// Suppressed on Campus/Eduroam networks to avoid WIDS/WIPS alerts.
fn should_broadcast_to_subnet(is_campus: bool) -> bool {
    !is_campus
}

/// Returns true when an incoming discovery packet must be dropped due to Campus stealth.
/// Loopback packets remain allowed for same-host multi-instance testing.
fn should_drop_packet(profile: NetworkProfile, stealth_flag: bool, from_addr: SocketAddr) -> bool {
    is_campus_stealth(profile, stealth_flag) && !from_addr.ip().is_loopback()
}

/// Returns true if `canonical_peer` was dialed within `LAN_DIAL_COOLDOWN`.
fn is_peer_in_cooldown(
    peer_cooldowns: &BoundedTtlMap<String, ()>,
    canonical_peer: &str,
    now: Instant,
) -> bool {
    peer_cooldowns
        .get_strict_remaining_at(canonical_peer, now)
        .is_some()
}

/// Record a peer dial timestamp in the bounded cooldown map (max `MAX_COOLDOWN_ENTRIES`).
/// Evicts expired entries when at capacity; returns `false` if still full after eviction.
fn record_peer_cooldown(
    peer_cooldowns: &mut BoundedTtlMap<String, ()>,
    canonical_peer: String,
    now: Instant,
) -> bool {
    peer_cooldowns.try_insert_strict_at(canonical_peer, (), now)
}

/// Returns true when the active discovery socket should be rebound because either
/// its bound IPv4 address differs from `desired_ip` (Campus <-> Trusted transition)
/// or it fell back to an ephemeral port instead of `expected_port`.
fn should_rebind_discovery_socket(
    bound_ip: Ipv4Addr,
    bound_port: Option<u16>,
    desired_ip: Ipv4Addr,
    expected_port: u16,
) -> bool {
    bound_ip != desired_ip || bound_port != Some(expected_port)
}

/// Returns true when a newly created discovery socket should replace the active socket.
/// Always replaces on an IP transition (Campus <-> Trusted); when retrying for the same IP,
/// replaces only if the new socket successfully claimed `expected_port`.
fn should_replace_discovery_socket(
    current_ip: Ipv4Addr,
    desired_ip: Ipv4Addr,
    new_port: Option<u16>,
    expected_port: u16,
) -> bool {
    current_ip != desired_ip || new_port == Some(expected_port)
}

/// Create a reusable discovery UDP socket bound to `bind_ip`.
fn create_discovery_socket_for_ip(port: u16, bind_ip: Ipv4Addr) -> Option<tokio::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    let _ = socket.set_reuse_address(true);
    #[cfg(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))
    ))]
    let _ = socket.set_reuse_port(true);
    if bind_ip == Ipv4Addr::UNSPECIFIED {
        let _ = socket.set_broadcast(true);
    }
    let _ = socket.set_nonblocking(true);

    let bind_addr = SocketAddrV4::new(bind_ip, port);
    if let Err(err) = socket.bind(&bind_addr.into()) {
        tracing::warn!(
            %bind_ip,
            port,
            error = %err,
            "Failed to bind LAN discovery socket to port; falling back to ephemeral port"
        );
        // Fallback: bind to an ephemeral port to allow outgoing announcements even if port is occupied
        let fallback_addr = SocketAddrV4::new(bind_ip, 0);
        let _ = socket.bind(&fallback_addr.into());
    }
    let std_socket: std::net::UdpSocket = socket.into();
    tokio::net::UdpSocket::from_std(std_socket).ok()
}

/// Start local LAN & loopback peer discovery in the background.
pub fn start_lan_discovery(
    endpoint: Endpoint,
    secret_key: SecretKey,
    db: Arc<Database>,
    store: iroh_blobs::store::fs::FsStore,
) {
    let initial_campus = is_campus_stealth_active();
    let initial_bind_ip = if initial_campus {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let initial_socket = match create_discovery_socket_for_ip(LAN_DISCOVERY_PORT, initial_bind_ip) {
        Some(s) => Arc::new(s),
        None => {
            tracing::warn!("Failed to bind LAN discovery socket on port {}", LAN_DISCOVERY_PORT);
            return;
        }
    };

    // Shared socket handle allowing dynamic Campus <-> Trusted rebinding without holding locks across I/O.
    let shared_socket: Arc<tokio::sync::RwLock<(Ipv4Addr, Arc<tokio::net::UdpSocket>)>> =
        Arc::new(tokio::sync::RwLock::new((initial_bind_ip, initial_socket)));
    let our_node_id = endpoint.id().to_string();

    // 1. Broadcast Task (announces our presence to 255.255.255.255 and 127.0.0.1)
    let ep_send = endpoint.clone();
    let db_send = db.clone();
    let sk_send = secret_key.clone();
    let node_id_broadcast = our_node_id.clone();
    let send_socket_state = shared_socket.clone();

    tokio::spawn(async move {
        let broadcast_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, LAN_DISCOVERY_PORT));
        let loopback_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, LAN_DISCOVERY_PORT));

        let mut next_due_by_swarm: std::collections::HashMap<
            crate::storage::db::SwarmId,
            std::time::Instant,
        > = std::collections::HashMap::new();

        loop {
            // Offload blocking OS SSID detection (`netsh`/`iwgetid`), SQLite lookup, and Argon2id (VULN-01, Track 8, HIGH-4).
            let db_prof = db_send.clone();
            let ep_for_addr = ep_send.clone();
            let node_id_for_count = node_id_broadcast.clone();
            let sk_for_sign = sk_send.clone();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let now_inst = std::time::Instant::now();
            let mut due_map = next_due_by_swarm.clone();

            let (is_campus, next_delay, payloads, updated_due_map) =
                tokio::task::spawn_blocking(move || {
                    let our_addr = get_sanitized_our_addr(&ep_for_addr, &db_prof);
                    let our_ticket =
                        iroh_tickets::endpoint::EndpointTicket::new(our_addr).to_string();
                    let (profile, _) =
                        resolve_network_profile(&db_prof, get_cached_or_detect_ssid().as_deref());
                    let is_campus = is_campus_stealth(profile, is_campus_stealth_active());
                    let workspaces = db_prof.enabled_sync_workspaces();
                    let active_ids: std::collections::HashSet<crate::storage::db::SwarmId> =
                        workspaces.iter().map(|(_, w)| w.swarm_id()).collect();
                    due_map.retain(|sid, _| active_ids.contains(sid));

                    let mut payloads = Vec::new();
                    let mut min_wait = Duration::from_secs(15);
                    for (idx, (secret, ws_db)) in workspaces.into_iter().enumerate() {
                        let sid = ws_db.swarm_id();
                        let peer_count = get_active_peer_count(&ws_db, &node_id_for_count);
                        let ws_delay = broadcast_delay(is_campus, peer_count);
                        let due_at = due_map.get(&sid).copied().unwrap_or(now_inst);
                        if now_inst >= due_at {
                            let masked_ticket = obfuscate_ticket(&our_ticket, &secret);
                            let topic = derive_rendezvous_topic(&secret);
                            // Add minor per-workspace timestamp offset (0..N seconds) to reduce
                            // exact-timestamp correlation across simultaneous LAN announcements (LOW-1).
                            let ann_ts = now.saturating_sub(idx as u64);
                            let announcement = RendezvousAnnouncement::sign_for_channel(
                                CHANNEL_LAN_V3,
                                node_id_for_count.clone(),
                                masked_ticket,
                                ann_ts,
                                &topic,
                                &sk_for_sign,
                            );
                            if let Ok(payload) = serde_json::to_vec(&announcement) {
                                payloads.push(payload);
                            }
                            due_map.insert(sid, now_inst + ws_delay);
                            min_wait = min_wait.min(ws_delay);
                        } else {
                            min_wait = min_wait.min(due_at.saturating_duration_since(now_inst));
                        }
                    }
                    let next_delay = min_wait.max(Duration::from_secs(1));
                    (is_campus, next_delay, payloads, due_map)
                })
                .await
                .unwrap_or((true, Duration::from_secs(15), Vec::new(), next_due_by_swarm));
            next_due_by_swarm = updated_due_map;

            // Dynamically rebind socket when transitioning between Campus (loopback-only) and Trusted.
            let desired_ip = if is_campus {
                Ipv4Addr::LOCALHOST
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            let send_socket = {
                let current = send_socket_state.read().await;
                let current_port = current.1.local_addr().ok().map(|addr| addr.port());
                if !should_rebind_discovery_socket(
                    current.0,
                    current_port,
                    desired_ip,
                    LAN_DISCOVERY_PORT,
                ) {
                    current.1.clone()
                } else {
                    drop(current);
                    let mut write = send_socket_state.write().await;
                    let write_port = write.1.local_addr().ok().map(|addr| addr.port());
                    if should_rebind_discovery_socket(
                        write.0,
                        write_port,
                        desired_ip,
                        LAN_DISCOVERY_PORT,
                    ) {
                        if let Some(new_sock) =
                            create_discovery_socket_for_ip(LAN_DISCOVERY_PORT, desired_ip)
                        {
                            let new_port = new_sock.local_addr().ok().map(|addr| addr.port());
                            if should_replace_discovery_socket(
                                write.0,
                                desired_ip,
                                new_port,
                                LAN_DISCOVERY_PORT,
                            ) {
                                *write = (desired_ip, Arc::new(new_sock));
                            }
                        }
                    }
                    write.1.clone()
                }
            };

            for payload in payloads {
                if should_broadcast_to_subnet(is_campus) {
                    let _ = send_socket.send_to(&payload, broadcast_addr).await;
                }
                let _ = send_socket.send_to(&payload, loopback_addr).await;
            }

            tokio::time::sleep(next_delay).await;
        }
    });

    // 2. Receiver Task (listens for peer broadcasts and auto-connects)
    let ep_recv = endpoint.clone();
    let db_recv = db.clone();
    let store_recv = store.clone();
    let recv_socket_state = shared_socket;

    tokio::spawn(async move {
        const MAX_CONCURRENT_LAN_DIALS: usize = 4;

        let dial_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_LAN_DIALS));
        let mut peer_cooldowns: BoundedTtlMap<String, ()> =
            BoundedTtlMap::new(LAN_DIAL_COOLDOWN, MAX_COOLDOWN_ENTRIES);
        let mut buf = [0u8; 4096];
        loop {
            let recv_socket = recv_socket_state.read().await.1.clone();
            let recv_res = tokio::time::timeout(
                Duration::from_secs(5),
                recv_socket.recv_from(&mut buf),
            )
            .await;
            match recv_res {
                Err(_) => continue, // Timeout allows picking up a rebound socket after Campus <-> Trusted transition.
                Ok(Ok((len, from_addr))) => {
                    // Fast-path lock-free drop: never touch SQLite or spawn netsh/iwgetid per packet on Campus.
                    if is_campus_stealth_active() && !from_addr.ip().is_loopback() {
                        continue;
                    }

                    let Ok(peer) = serde_json::from_slice::<RendezvousAnnouncement>(&buf[..len]) else {
                        continue;
                    };
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    if crate::storage::db::is_matching_node_id(&peer.node_id, &our_node_id)
                        || !is_valid_announcement_timestamp(peer.timestamp, now)
                    {
                        continue;
                    }
                    let canonical_peer = crate::storage::db::to_canonical_node_id(&peer.node_id);
                    let now_inst = Instant::now();

                    // Offload SSID/DB checks and Argon2id key derivation to blocking pool (VULN-01, Track 8).
                    let db_prof = db_recv.clone();
                    let our_id_chk = our_node_id.clone();
                    let peer_for_val = peer.clone();
                    let matched_workspace = tokio::task::spawn_blocking(move || {
                        let (profile, _) = resolve_network_profile(
                            &db_prof,
                            get_cached_or_detect_ssid().as_deref(),
                        );
                        if should_drop_packet(profile, is_campus_stealth_active(), from_addr) {
                            return None;
                        }
                        for (secret, ws_db) in db_prof.enabled_sync_workspaces() {
                            if let Some(ticket) =
                                validate_lan_announcement(&peer_for_val, &our_id_chk, now, &secret)
                            {
                                return Some((ticket, ws_db));
                            }
                        }
                        None
                    })
                    .await
                    .ok()
                    .flatten();

                    let Some((ticket_str, ws_db)) = matched_workspace else {
                        continue;
                    };

                    let swarm_id = ws_db.swarm_id();
                    let cooldown_key = format!("{}:{canonical_peer}", hex::encode(swarm_id));
                    if is_peer_in_cooldown(&peer_cooldowns, &cooldown_key, now_inst) {
                        continue;
                    }

                    let Ok(parsed_peer_id) = peer.node_id.parse::<iroh::EndpointId>() else {
                        continue;
                    };
                    if !crate::p2p::sync::is_peer_sync_due_for_swarm(
                        parsed_peer_id,
                        swarm_id,
                        crate::p2p::sync::DEFAULT_PEER_SYNC_COOLDOWN,
                    ) {
                        continue;
                    }

                    // Bound cooldown map size (only updated after signature + ticket auth succeed)
                    if !record_peer_cooldown(&mut peer_cooldowns, cooldown_key, now_inst) {
                        continue;
                    }

                    let Ok(permit) = dial_semaphore.clone().try_acquire_owned() else {
                        continue;
                    };

                    let ep_task = ep_recv.clone();
                    let store_task = store_recv.clone();
                    let peer_id = peer.node_id;

                    // AUDIT-19: Spawn bounded dial task so UDP receive loop never blocks
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = tokio::time::timeout(
                            Duration::from_secs(15),
                            connect_and_sync_discovered_peer(
                                &ep_task,
                                &ws_db,
                                &store_task,
                                &ticket_str,
                                &peer_id,
                            ),
                        )
                        .await;
                    });
                }
                Ok(Err(_)) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
}

/// Validate a LAN discovery announcement and return the decrypted ticket string on success.
///
/// On private swarms (`!secret.trim().is_empty()`), this strictly requires:
/// - A valid Ed25519 signature bound to `derive_rendezvous_topic(secret)` (rejects `"default"` and v1).
/// - A valid `v3:` `XChaCha20Poly1305` authenticated-encrypted ticket decryptable with `secret` (no plaintext/legacy fallback).
///
/// On the public open swarm (`secret.trim().is_empty()`), compatibility with legacy `"default"`-topic
/// and v1 announcements is preserved.
pub(crate) fn validate_lan_announcement(
    peer: &RendezvousAnnouncement,
    our_node_id: &str,
    now: u64,
    secret: &str,
) -> Option<String> {
    if crate::storage::db::is_matching_node_id(&peer.node_id, our_node_id)
        || !is_valid_announcement_timestamp(peer.timestamp, now)
    {
        return None;
    }

    let is_open_swarm = secret.trim().is_empty();
    let topic = derive_rendezvous_topic(secret);

    let allow_legacy = is_open_swarm && ALLOW_LEGACY_OPEN_SIGNATURES;
    let sig_valid = peer.verify_for_channel(CHANNEL_LAN_V3, &topic, allow_legacy)
        || (allow_legacy && peer.verify_for_channel(CHANNEL_LAN_V3, "default", true));
    if !sig_valid {
        tracing::debug!(
            peer = %peer.node_id,
            "Rejected LAN discovery announcement with invalid or wrong-topic signature"
        );
        return None;
    }

    let Some(ticket_str) = deobfuscate_ticket(&peer.ticket, secret) else {
        tracing::warn!(
            peer = %peer.node_id,
            "Rejected LAN discovery announcement with invalid/unauthenticated ticket"
        );
        return None;
    };

    Some(ticket_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv6Addr};

    #[test]
    fn campus_stealth_suppresses_subnet_broadcast_and_slows_cadence() {
        // Campus profile or active stealth transition flag both enforce stealth.
        assert!(is_campus_stealth(NetworkProfile::Campus, false));
        assert!(is_campus_stealth(NetworkProfile::Trusted, true));
        assert!(is_campus_stealth(NetworkProfile::Campus, true));
        assert!(!is_campus_stealth(NetworkProfile::Trusted, false));

        assert!(!should_broadcast_to_subnet(true));
        assert!(should_broadcast_to_subnet(false));

        // Cadence: 15s on campus, 3s on trusted with 0 peers, 12s on trusted with >=1 peers.
        assert_eq!(broadcast_delay(true, 0), Duration::from_secs(15));
        assert_eq!(broadcast_delay(true, 5), Duration::from_secs(15));
        assert_eq!(broadcast_delay(false, 0), Duration::from_secs(3));
        assert_eq!(broadcast_delay(false, 1), Duration::from_secs(12));
    }

    #[test]
    fn campus_stealth_drops_non_loopback_packets_but_allows_loopback() {
        let lan_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), LAN_DISCOVERY_PORT);
        let campus_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 42, 0, 7)), LAN_DISCOVERY_PORT);
        let lan_v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            LAN_DISCOVERY_PORT,
        );
        let loopback_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), LAN_DISCOVERY_PORT);
        let loopback_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), LAN_DISCOVERY_PORT);

        // Campus profile drops non-loopback packets, allows loopback.
        assert!(should_drop_packet(NetworkProfile::Campus, false, lan_v4));
        assert!(should_drop_packet(NetworkProfile::Campus, false, campus_v4));
        assert!(should_drop_packet(NetworkProfile::Campus, false, lan_v6));
        assert!(!should_drop_packet(NetworkProfile::Campus, false, loopback_v4));
        assert!(!should_drop_packet(NetworkProfile::Campus, false, loopback_v6));

        // Atomic transition stealth flag also drops non-loopback even if profile resolved Trusted.
        assert!(should_drop_packet(NetworkProfile::Trusted, true, lan_v4));
        assert!(!should_drop_packet(NetworkProfile::Trusted, true, loopback_v4));

        // Trusted profile with stealth inactive allows both LAN and loopback packets.
        assert!(!should_drop_packet(NetworkProfile::Trusted, false, lan_v4));
        assert!(!should_drop_packet(NetworkProfile::Trusted, false, lan_v6));
        assert!(!should_drop_packet(NetworkProfile::Trusted, false, loopback_v4));
    }

    #[test]
    fn cooldown_blocks_within_30s_and_expires_at_30s() {
        let t0 = Instant::now();
        let mut cooldowns = BoundedTtlMap::new(LAN_DIAL_COOLDOWN, MAX_COOLDOWN_ENTRIES);

        assert!(!is_peer_in_cooldown(&cooldowns, "peer-a", t0));
        assert!(record_peer_cooldown(&mut cooldowns, "peer-a".to_string(), t0));

        assert!(is_peer_in_cooldown(&cooldowns, "peer-a", t0));
        assert!(is_peer_in_cooldown(
            &cooldowns,
            "peer-a",
            t0 + Duration::from_secs(29)
        ));
        assert!(!is_peer_in_cooldown(
            &cooldowns,
            "peer-a",
            t0 + Duration::from_secs(30)
        ));
        assert!(!is_peer_in_cooldown(
            &cooldowns,
            "peer-a",
            t0 + Duration::from_secs(31)
        ));
    }

    #[test]
    fn cooldown_map_caps_at_256_active_entries_and_evicts_expired() {
        let t0 = Instant::now();
        let mut cooldowns = BoundedTtlMap::new(LAN_DIAL_COOLDOWN, MAX_COOLDOWN_ENTRIES);

        // Fill to 256 entries: first 100 at t0, remaining 156 at t0 + 10s.
        for i in 0..100 {
            assert!(record_peer_cooldown(
                &mut cooldowns,
                format!("old-peer-{i}"),
                t0
            ));
        }
        let t10 = t0 + Duration::from_secs(10);
        for i in 0..156 {
            assert!(record_peer_cooldown(
                &mut cooldowns,
                format!("recent-peer-{i}"),
                t10
            ));
        }
        assert_eq!(cooldowns.len(), MAX_COOLDOWN_ENTRIES);

        // At t0 + 20s, all 256 entries are still active (< 30s), so the 257th peer is rejected.
        let t20 = t0 + Duration::from_secs(20);
        assert!(!record_peer_cooldown(
            &mut cooldowns,
            "overflow-peer".to_string(),
            t20
        ));
        assert_eq!(cooldowns.len(), MAX_COOLDOWN_ENTRIES);
        assert!(cooldowns.get_strict_remaining_at("overflow-peer", t20).is_none());

        // At t0 + 30s, the first 100 entries have expired (>= 30s) while the 156 recent entries
        // are still active (20s old). Recording a new peer evicts the 100 expired entries and succeeds.
        let t30 = t0 + Duration::from_secs(30);
        assert!(record_peer_cooldown(
            &mut cooldowns,
            "new-peer".to_string(),
            t30
        ));
        assert_eq!(cooldowns.len(), 156 + 1);
        assert!(cooldowns.get_strict_remaining_at("new-peer", t30).is_some());
        assert!(cooldowns.get_strict_remaining_at("old-peer-0", t30).is_none());
        assert!(cooldowns.get_strict_remaining_at("recent-peer-0", t30).is_some());
    }

    #[test]
    fn private_swarm_rejects_plaintext_ticket_and_wrong_secret_and_default_topic() {
        let now = 1_700_000_000u64;
        let our_id = SecretKey::generate().public().to_string();
        let peer_sk = SecretKey::generate();
        let peer_id = peer_sk.public().to_string();
        let secret = "private-course-secret-2026";
        let topic = derive_rendezvous_topic(secret);
        let raw_ticket = "endpoint-ticket-plaintext-payload";

        // 1. Plaintext ticket signed with the private topic must be rejected (no unwrap_or fallback)
        let plaintext_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            peer_id.clone(),
            raw_ticket.to_string(),
            now,
            &topic,
            &peer_sk,
        );
        assert!(
            validate_lan_announcement(&plaintext_ann, &our_id, now, secret).is_none(),
            "Private swarm must reject plaintext tickets"
        );

        // 2. Wrong-secret v3: ticket signed with the private topic must be rejected
        let wrong_secret_ticket = obfuscate_ticket(raw_ticket, "wrong-secret");
        let wrong_secret_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            peer_id.clone(),
            wrong_secret_ticket,
            now,
            &topic,
            &peer_sk,
        );
        assert!(
            validate_lan_announcement(&wrong_secret_ann, &our_id, now, secret).is_none(),
            "Private swarm must reject wrong-secret v3 tickets"
        );

        // 3. Valid v3: ticket signed with static "default" topic must be rejected on private swarms
        let valid_ticket = obfuscate_ticket(raw_ticket, secret);
        let default_topic_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            peer_id.clone(),
            valid_ticket.clone(),
            now,
            "default",
            &peer_sk,
        );
        assert!(
            validate_lan_announcement(&default_topic_ann, &our_id, now, secret).is_none(),
            "Private swarm must reject default-topic signatures"
        );

        // 4. Valid v3: ticket signed with secret-derived topic on CHANNEL_LAN_V3 must be accepted
        let valid_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            peer_id,
            valid_ticket,
            now,
            &topic,
            &peer_sk,
        );
        let decrypted = validate_lan_announcement(&valid_ann, &our_id, now, secret)
            .expect("Valid secret-bound LAN announcement must be accepted");
        assert_eq!(decrypted, raw_ticket);
    }

    #[test]
    fn open_swarm_accepts_topic_bound_and_rejects_legacy_default_announcements() {
        let now = 1_700_000_000u64;
        let our_id = SecretKey::generate().public().to_string();
        let peer_sk = SecretKey::generate();
        let peer_id = peer_sk.public().to_string();
        let open_topic = derive_rendezvous_topic("");
        let raw_ticket = "endpoint-ticket-open-swarm";
        let masked_ticket = obfuscate_ticket(raw_ticket, "");

        // 1. New topic-bound open-swarm announcement on CHANNEL_LAN_V3
        let topic_ann = RendezvousAnnouncement::sign_for_channel(
            CHANNEL_LAN_V3,
            peer_id.clone(),
            masked_ticket.clone(),
            now,
            &open_topic,
            &peer_sk,
        );
        assert_eq!(
            validate_lan_announcement(&topic_ann, &our_id, now, "").as_deref(),
            Some(raw_ticket)
        );

        // 2. Legacy "default"-topic v2 announcement on open swarm MUST be rejected
        let legacy_payload = format!("p2pstud-rendezvous-v2:default:{peer_id}:{masked_ticket}:{now}");
        let legacy_sig = peer_sk.sign(legacy_payload.as_bytes());
        let default_ann = RendezvousAnnouncement {
            node_id: peer_id.clone(),
            ticket: masked_ticket,
            timestamp: now,
            signature: hex::encode(legacy_sig.to_bytes()),
        };
        assert!(
            validate_lan_announcement(&default_ann, &our_id, now, "").is_none(),
            "legacy v2 default-topic signature must be rejected"
        );

        // 3. Self-announcement is always ignored
        assert!(validate_lan_announcement(&topic_ann, &peer_id, now, "").is_none());
    }

    #[test]
    fn vuln_03_lan_rejects_rendezvous_channel_replay() {
        let now = 1_700_000_000u64;
        let our_id = SecretKey::generate().public().to_string();
        let peer_sk = SecretKey::generate();
        let peer_id = peer_sk.public().to_string();

        // Open swarm cross-channel replay must be rejected
        let open_topic = derive_rendezvous_topic("");
        let open_ticket = obfuscate_ticket("open-ticket", "");
        let wan_open_ann = RendezvousAnnouncement::sign_for_topic(
            peer_id.clone(),
            open_ticket,
            now,
            &open_topic,
            &peer_sk,
        );
        assert!(validate_lan_announcement(&wan_open_ann, &our_id, now, "").is_none());

        // Private swarm cross-channel replay must be rejected
        let secret = "private-course-secret-2026";
        let priv_topic = derive_rendezvous_topic(secret);
        let priv_ticket = obfuscate_ticket("priv-ticket", secret);
        let wan_priv_ann = RendezvousAnnouncement::sign_for_topic(
            peer_id,
            priv_ticket,
            now,
            &priv_topic,
            &peer_sk,
        );
        assert!(validate_lan_announcement(&wan_priv_ann, &our_id, now, secret).is_none());
    }

    #[tokio::test]
    async fn vuln_05_create_discovery_socket_for_ip_respects_loopback_lock() {
        let loopback_sock = create_discovery_socket_for_ip(0, Ipv4Addr::LOCALHOST)
            .expect("loopback discovery socket must bind");
        assert_eq!(loopback_sock.local_addr().unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let any_sock = create_discovery_socket_for_ip(0, Ipv4Addr::UNSPECIFIED)
            .expect("unspecified discovery socket must bind");
        assert_eq!(any_sock.local_addr().unwrap().ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    fn rebind_and_replace_predicates_handle_ip_and_port_mismatches() {
        // Matching IP and expected discovery port does not trigger a rebind.
        assert!(!should_rebind_discovery_socket(
            Ipv4Addr::LOCALHOST,
            Some(LAN_DISCOVERY_PORT),
            Ipv4Addr::LOCALHOST,
            LAN_DISCOVERY_PORT,
        ));
        assert!(!should_rebind_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Some(LAN_DISCOVERY_PORT),
            Ipv4Addr::UNSPECIFIED,
            LAN_DISCOVERY_PORT,
        ));

        // IP mismatch (Campus <-> Trusted) triggers a rebind even when on the discovery port.
        assert!(should_rebind_discovery_socket(
            Ipv4Addr::LOCALHOST,
            Some(LAN_DISCOVERY_PORT),
            Ipv4Addr::UNSPECIFIED,
            LAN_DISCOVERY_PORT,
        ));
        assert!(should_rebind_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Some(LAN_DISCOVERY_PORT),
            Ipv4Addr::LOCALHOST,
            LAN_DISCOVERY_PORT,
        ));

        // Ephemeral or unknown port on the desired IP triggers a retry rebind.
        assert!(should_rebind_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Some(54321),
            Ipv4Addr::UNSPECIFIED,
            LAN_DISCOVERY_PORT,
        ));
        assert!(should_rebind_discovery_socket(
            Ipv4Addr::LOCALHOST,
            None,
            Ipv4Addr::LOCALHOST,
            LAN_DISCOVERY_PORT,
        ));

        // IP transitions always replace the active socket (even on ephemeral fallback) so
        // Campus loopback isolation / Trusted broadcast takes effect and the old socket can drop.
        assert!(should_replace_discovery_socket(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Some(54321),
            LAN_DISCOVERY_PORT,
        ));
        assert!(should_replace_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Some(LAN_DISCOVERY_PORT),
            LAN_DISCOVERY_PORT,
        ));

        // Same-IP retries replace the active socket only if the new socket claimed the expected port.
        assert!(should_replace_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED,
            Some(LAN_DISCOVERY_PORT),
            LAN_DISCOVERY_PORT,
        ));
        assert!(!should_replace_discovery_socket(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED,
            Some(54322),
            LAN_DISCOVERY_PORT,
        ));
        assert!(!should_replace_discovery_socket(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::LOCALHOST,
            None,
            LAN_DISCOVERY_PORT,
        ));
    }

    #[cfg(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))
    ))]
    #[tokio::test]
    async fn create_discovery_socket_allows_overlapping_loopback_and_unspecified_binds() {
        // Campus -> Trusted: hold 127.0.0.1:<shared_port> while binding 0.0.0.0:<shared_port>.
        let loopback_first = create_discovery_socket_for_ip(0, Ipv4Addr::LOCALHOST)
            .expect("initial loopback socket must bind");
        let shared_port = loopback_first.local_addr().unwrap().port();
        assert_ne!(shared_port, 0);

        let unspecified_overlap =
            create_discovery_socket_for_ip(shared_port, Ipv4Addr::UNSPECIFIED)
                .expect("overlapping unspecified socket must bind");
        let overlap_addr = unspecified_overlap.local_addr().unwrap();
        assert_eq!(overlap_addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(
            overlap_addr.port(),
            shared_port,
            "SO_REUSEPORT should allow 0.0.0.0 to claim the same port while 127.0.0.1 is still open"
        );
        drop(unspecified_overlap);
        drop(loopback_first);

        // Trusted -> Campus: hold 0.0.0.0:<shared_port_2> while binding 127.0.0.1:<shared_port_2>.
        let unspecified_first = create_discovery_socket_for_ip(0, Ipv4Addr::UNSPECIFIED)
            .expect("initial unspecified socket must bind");
        let shared_port_2 = unspecified_first.local_addr().unwrap().port();
        assert_ne!(shared_port_2, 0);

        let loopback_overlap = create_discovery_socket_for_ip(shared_port_2, Ipv4Addr::LOCALHOST)
            .expect("overlapping loopback socket must bind");
        let overlap_addr_2 = loopback_overlap.local_addr().unwrap();
        assert_eq!(overlap_addr_2.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(
            overlap_addr_2.port(),
            shared_port_2,
            "SO_REUSEPORT should allow 127.0.0.1 to claim the same port while 0.0.0.0 is still open"
        );
    }
}
