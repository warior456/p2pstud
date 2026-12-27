// src-tauri/src/commands/diagnostic_cmds.rs
// Connection Doctor diagnostic tests for Eduroam / campus network traversal.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorTestResult {
    pub test: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorComplete {
    pub advice: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub results: Vec<DoctorTestResult>,
    pub advice: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum DoctorEvent {
    TestResult(DoctorTestResult),
    Complete(DoctorComplete),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DoctorEndpointSnapshot {
    pub engine_started: bool,
    pub bound_sockets: Vec<std::net::SocketAddr>,
    pub direct_addrs: Vec<std::net::SocketAddr>,
    pub relay_urls: Vec<String>,
}

async fn probe_relay_tcp_443(relay_host: String) -> bool {
    let probe = async {
        let addrs: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host((relay_host.as_str(), 443))
                .await
                .ok()?
                .collect();
        if addrs.is_empty()
            || addrs
                .iter()
                .any(|a| crate::p2p::relay::is_restricted_ip(a.ip()))
        {
            return None;
        }
        for addr in addrs {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return Some(());
            }
        }
        None
    };
    matches!(
        tokio::time::timeout(Duration::from_millis(2500), probe).await,
        Ok(Some(()))
    )
}

/// Run the connection doctor.
///
/// Tests are intentionally split into *critical* checks (relay reachability) and
/// *informational* checks (LAN discovery, direct UDP, swarm size). Only a relay failure
/// prevents syncing, so the informational checks never display as a scary "Blocked"
/// state just because a university firewall filters UDP or mDNS probes.
#[tauri::command]
pub async fn run_connection_doctor(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<DoctorReport, String> {
    run_connection_doctor_impl(
        &state,
        |event| match event {
            DoctorEvent::TestResult(res) => {
                let _ = app.emit("doctor-test-result", &res);
            }
            DoctorEvent::Complete(payload) => {
                let _ = app.emit("doctor-complete", &payload);
            }
        },
        probe_relay_tcp_443,
    )
    .await
}

pub(crate) async fn run_connection_doctor_impl<E, P, PFut>(
    state: &AppState,
    emit_event: E,
    relay_probe: P,
) -> Result<DoctorReport, String>
where
    E: FnMut(DoctorEvent),
    P: FnOnce(String) -> PFut,
    PFut: std::future::Future<Output = bool>,
{
    // Snapshot engine state without holding the read lock across network probes.
    let snapshot = match state.snapshot_engine().await {
        Some(engine) => {
            let addr = engine.endpoint.addr();
            let direct: Vec<std::net::SocketAddr> = addr.ip_addrs().cloned().collect();
            let relays: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
            DoctorEndpointSnapshot {
                engine_started: true,
                bound_sockets: engine.endpoint.bound_sockets(),
                direct_addrs: direct,
                relay_urls: relays,
            }
        }
        None => DoctorEndpointSnapshot::default(),
    };

    run_connection_doctor_with_snapshot(state, snapshot, emit_event, relay_probe).await
}

pub(crate) async fn run_connection_doctor_with_snapshot<E, P, PFut>(
    state: &AppState,
    snapshot: DoctorEndpointSnapshot,
    mut emit_event: E,
    relay_probe: P,
) -> Result<DoctorReport, String>
where
    E: FnMut(DoctorEvent),
    P: FnOnce(String) -> PFut,
    PFut: std::future::Future<Output = bool>,
{
    let mut results = Vec::new();
    let mut advice = Vec::new();

    let DoctorEndpointSnapshot {
        engine_started,
        bound_sockets,
        direct_addrs,
        relay_urls,
    } = snapshot;

    // 1. Local engine / LAN discovery (informational)
    let has_private_socket = bound_sockets.iter().any(|sock| {
        let ip = sock.ip();
        ip.is_loopback()
            || match ip {
                std::net::IpAddr::V4(v4) => v4.is_private(),
                std::net::IpAddr::V6(v6) => v6.is_loopback(),
            }
    });

    let local_detail = if !engine_started {
        "P2P engine is still starting. Run the doctor again in a few seconds.".to_string()
    } else if has_private_socket {
        "LAN discovery socket is active: peers on this Wi-Fi can find you directly.".to_string()
    } else {
        "LAN discovery is limited on this router (client isolation). Sync still works through the encrypted relay."
            .to_string()
    };

    let local_res = DoctorTestResult {
        test: "engine_local".to_string(),
        ok: engine_started,
        detail: local_detail,
    };
    emit_event(DoctorEvent::TestResult(local_res.clone()));
    results.push(local_res);

    // 2. Direct UDP / QUIC capability (informational).
    // We do NOT perform a raw UDP DNS probe: many campus networks block external
    // resolvers while QUIC to the relay on UDP 443 still works, which produced
    // misleading failures. Instead report whether the endpoint advertises a direct
    // address it could use on trusted networks.
    let direct_ok = engine_started;
    let direct_detail = if !engine_started {
        "P2P engine is not running yet, so direct UDP cannot be evaluated.".to_string()
    } else if !direct_addrs.is_empty() {
        let sample = direct_addrs
            .iter()
            .take(2)
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Endpoint advertises {} direct address(es) ({}); fast direct QUIC transfers are possible on trusted networks.",
            direct_addrs.len(),
            sample
        )
    } else {
        "No direct public address advertised. Transfers use the encrypted relay (slower, but fully functional). Campus Stealth Mode intentionally forces relay-only traffic."
            .to_string()
    };

    let direct_res = DoctorTestResult {
        test: "direct_udp".to_string(),
        ok: direct_ok,
        detail: direct_detail,
    };
    emit_event(DoctorEvent::TestResult(direct_res.clone()));
    results.push(direct_res);

    // 3. Relay over TCP port 443 (critical: this is the guaranteed sync path).
    // SECURITY (AUDIT-62): Do not mask blocked TCP 443 with a DNS-only lookup fallback.
    let relay_url = state
        .db
        .get_setting("relay_url")
        .ok()
        .flatten()
        .and_then(|u| crate::p2p::relay::parse_relay_url(&u).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| crate::p2p::relay::EU_RELAY_URL.to_string());
    let relay_host = url::Url::parse(&relay_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "euc1-1.relay.n0.iroh.link".to_string());
    let relay_tcp_ok = relay_probe(relay_host).await;

    let relay_detail = if relay_tcp_ok {
        match relay_urls.first() {
            Some(active) => format!("Reached relay {active} over TCP 443 — this is the encrypted sync fallback."),
            None => format!("Reached relay at {relay_url} over TCP 443."),
        }
    } else {
        format!(
            "Cannot reach relay at {relay_url} over TCP 443 (blocked or resolved to a restricted address). Syncing will fail until port 443 is allowed."
        )
    };

    let relay_res = DoctorTestResult {
        test: "relay_tcp".to_string(),
        ok: relay_tcp_ok,
        detail: relay_detail,
    };
    emit_event(DoctorEvent::TestResult(relay_res.clone()));
    results.push(relay_res);

    // 4. Recently seen swarm peers (informational).
    let recent_peers = {
        let conn = state.db.lock();
        let cutoff = crate::storage::blob_tracker::now_unix() - 300;
        conn.query_row(
            "SELECT COUNT(DISTINCT peer_node_id) FROM file_seeds WHERE last_seen_at > ?1",
            rusqlite::params![cutoff],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
    };

    let peers_ok = engine_started;
    let peers_detail = if !engine_started {
        "P2P engine is not running yet, so peers cannot be counted.".to_string()
    } else if recent_peers > 0 {
        format!(
            "{recent_peers} peer(s) seen in the last 5 minutes. Files can be fetched from the swarm."
        )
    } else {
        "No peers seen recently. This is normal for a new or small swarm; files you own remain reachable through the relay."
            .to_string()
    };

    let peers_res = DoctorTestResult {
        test: "swarm_peers".to_string(),
        ok: peers_ok,
        detail: peers_detail,
    };
    emit_event(DoctorEvent::TestResult(peers_res.clone()));
    results.push(peers_res);

    // Compile helpful advice based on results. Only relay failure is blocking.
    advice.push(
        "Relay on TCP 443 is the guaranteed connection path; LAN discovery and direct UDP only make transfers faster when available."
            .to_string(),
    );

    if !relay_tcp_ok {
        advice.push(
            "Sync is blocked: allow outbound TCP 443, disable captive-portal logins, or switch to a trusted network."
                .to_string(),
        );
    } else if direct_addrs.is_empty() {
        advice.push(
            "Direct peer-to-peer UDP is unavailable here; transfers will tunnel through the encrypted relay. This is normal on campus Wi-Fi."
                .to_string(),
        );
    } else if !has_private_socket {
        advice.push(
            "LAN discovery is blocked by router client isolation; peers will still connect through the relay."
                .to_string(),
        );
    } else {
        advice.push(
            "All connectivity paths are available: fastest direct LAN transfers plus relay fallback."
                .to_string(),
        );
    }

    let complete_payload = DoctorComplete {
        advice: advice.clone(),
    };
    emit_event(DoctorEvent::Complete(complete_payload));

    Ok(DoctorReport { results, advice })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn doctor_reports_engine_not_started_and_emits_all_events() {
        let (state, _dir) = AppState::new_for_test().await;
        let mut events = Vec::new();
        let mut probed_host = None;

        let report = run_connection_doctor_impl(
            &state,
            |ev| events.push(ev),
            |host| {
                probed_host = Some(host);
                async { true }
            },
        )
        .await
        .unwrap();

        assert_eq!(probed_host.as_deref(), Some("euc1-1.relay.n0.iroh.link"));
        assert_eq!(report.results.len(), 4);
        assert_eq!(report.results[0].test, "engine_local");
        assert!(!report.results[0].ok);
        assert!(report.results[0].detail.contains("still starting"));

        assert_eq!(report.results[1].test, "direct_udp");
        assert!(!report.results[1].ok);
        assert!(report.results[1].detail.contains("not running yet"));

        assert_eq!(report.results[2].test, "relay_tcp");
        assert!(report.results[2].ok);
        assert!(report.results[2].detail.contains("Reached relay at"));

        assert_eq!(report.results[3].test, "swarm_peers");
        assert!(!report.results[3].ok);
        assert!(report.results[3].detail.contains("peers cannot be counted"));

        // With engine stopped, direct_addrs is empty and relay_tcp_ok is true.
        assert_eq!(report.advice.len(), 2);
        assert!(report.advice[1].contains("Direct peer-to-peer UDP is unavailable"));

        // Verify emitted doctor-test-result (x4) + doctor-complete (x1) order and payloads.
        assert_eq!(events.len(), 5);
        for (idx, expected_name) in ["engine_local", "direct_udp", "relay_tcp", "swarm_peers"]
            .iter()
            .enumerate()
        {
            match &events[idx] {
                DoctorEvent::TestResult(res) => assert_eq!(res.test, *expected_name),
                other => panic!("expected TestResult at index {idx}, got {other:?}"),
            }
        }
        match &events[4] {
            DoctorEvent::Complete(c) => assert_eq!(c.advice, report.advice),
            other => panic!("expected Complete event at index 4, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn doctor_with_running_loopback_engine_counts_recent_peers_and_reports_direct_paths() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().lock().await;
        crate::p2p::sync::clear_active_peers();

        let (state, _dir) = AppState::new_for_test().await;
        let store = state.snapshot_store().await.unwrap();
        let engine = crate::p2p::engine::IrohEngine::start_for_test(
            &state.data_dir,
            state.db.clone(),
            store,
        )
        .await
        .unwrap();
        *state.engine.write().await = Some(engine);

        // Insert 2 distinct recent peers (one with 2 blobs) and 1 stale peer (>5 minutes old).
        let now = crate::storage::blob_tracker::now_unix();
        {
            let conn = state.db.lock();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["h1", "peer-recent-1", now - 10],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["h2", "peer-recent-1", now - 5],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["h3", "peer-recent-2", now - 60],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["h4", "peer-stale", now - 600],
            )
            .unwrap();
        }

        let mut events = Vec::new();
        let report = run_connection_doctor_impl(
            &state,
            |ev| events.push(ev),
            |_host| async { true },
        )
        .await
        .unwrap();

        assert!(report.results.iter().all(|r| r.ok));
        assert!(report.results[1].detail.contains("direct address(es)"));
        assert!(report.results[3]
            .detail
            .contains("2 peer(s) seen in the last 5 minutes"));
        assert_eq!(report.advice.len(), 2);
        assert_eq!(events.len(), 5);

        crate::p2p::sync::clear_active_peers();
    }

    #[tokio::test]
    async fn doctor_reports_all_paths_available_when_private_socket_and_direct_addrs_present() {
        let (state, _dir) = AppState::new_for_test().await;
        let full_snapshot = DoctorEndpointSnapshot {
            engine_started: true,
            bound_sockets: vec!["192.168.1.25:40000".parse().unwrap()],
            direct_addrs: vec!["192.168.1.25:40000".parse().unwrap()],
            relay_urls: vec!["https://euc1-1.relay.n0.iroh.link/".to_string()],
        };

        let report = run_connection_doctor_with_snapshot(
            &state,
            full_snapshot,
            |_| {},
            |_| async { true },
        )
        .await
        .unwrap();

        assert!(report.results.iter().all(|r| r.ok));
        assert!(report.results[0]
            .detail
            .contains("LAN discovery socket is active"));
        assert!(report.results[1].detail.contains("direct address(es)"));
        assert!(report.advice[1].contains("All connectivity paths are available"));
    }

    #[tokio::test]
    async fn doctor_reports_relay_blocked_and_rejects_restricted_relay_ips() {
        let (state, _dir) = AppState::new_for_test().await;
        // Configure an unsafe loopback relay_url in DB; doctor must fall back to EU_RELAY_URL.
        state
            .db
            .set_setting("relay_url", "https://127.0.0.1/")
            .unwrap();

        let mut probed_host = None;
        let report = run_connection_doctor_impl(
            &state,
            |_| {},
            |host| {
                probed_host = Some(host);
                async { false }
            },
        )
        .await
        .unwrap();

        assert_eq!(probed_host.as_deref(), Some("euc1-1.relay.n0.iroh.link"));
        let relay_res = report.results.iter().find(|r| r.test == "relay_tcp").unwrap();
        assert!(!relay_res.ok);
        assert!(relay_res.detail.contains("Cannot reach relay"));
        assert!(report.advice[1].contains("Sync is blocked: allow outbound TCP 443"));

        // Direct offline check of the real probe helper against a restricted loopback IP literal.
        assert!(
            !probe_relay_tcp_443("127.0.0.1".to_string()).await,
            "probe_relay_tcp_443 must reject restricted loopback IP addresses"
        );
    }

    #[tokio::test]
    async fn doctor_handles_relay_only_and_client_isolation_modes() {
        let (state, _dir) = AppState::new_for_test().await;

        // 1. Relay-only mode (e.g. Campus Stealth): no direct addresses, active relay URL, zero recent peers.
        let relay_only_snapshot = DoctorEndpointSnapshot {
            engine_started: true,
            bound_sockets: vec!["127.0.0.1:40000".parse().unwrap()],
            direct_addrs: vec![],
            relay_urls: vec!["https://euc1-1.relay.n0.iroh.link/".to_string()],
        };
        let report = run_connection_doctor_with_snapshot(
            &state,
            relay_only_snapshot,
            |_| {},
            |_| async { true },
        )
        .await
        .unwrap();

        assert!(report.results.iter().all(|r| r.ok));
        assert!(report.results[1]
            .detail
            .contains("No direct public address advertised"));
        assert!(report.results[2]
            .detail
            .contains("encrypted sync fallback"));
        assert!(report.results[3].detail.contains("No peers seen recently"));
        assert!(report.advice[1].contains("Direct peer-to-peer UDP is unavailable"));

        // 2. Client-isolation mode: direct addresses present, no private/loopback bound socket.
        let isolated_snapshot = DoctorEndpointSnapshot {
            engine_started: true,
            bound_sockets: vec!["203.0.113.10:40001".parse().unwrap()],
            direct_addrs: vec!["203.0.113.10:40001".parse().unwrap()],
            relay_urls: vec![],
        };
        let report_iso = run_connection_doctor_with_snapshot(
            &state,
            isolated_snapshot,
            |_| {},
            |_| async { true },
        )
        .await
        .unwrap();

        assert!(report_iso.results.iter().all(|r| r.ok));
        assert!(report_iso.results[0].detail.contains("client isolation"));
        assert!(report_iso.advice[1].contains("router client isolation"));
    }
}
