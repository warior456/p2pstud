// src-tauri/src/p2p/network_profile.rs
// Campus Wi-Fi Detection & Eduroam Stealth Mode state machine and SSID rules.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, Local, Timelike, Weekday};
use iroh::{Endpoint, EndpointAddr, RelayUrl};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::storage::db::Database;

pub const MAX_CAMPUS_BACKGROUND_BPS: u64 = 512 * 1024; // 512 KB/s
pub const MAX_LECTURE_BACKGROUND_BPS: u64 = 128 * 1024; // 128 KB/s

static CACHED_SSID: RwLock<Option<(Option<String>, Instant)>> = RwLock::new(None);
const CACHE_TTL_SECS: u64 = 60;

/// Atomic fast-path stealth flag (defaults to `true` = Campus fail-closed).
/// Updated whenever a network profile is resolved or an OS network transition begins.
static CURRENT_PROFILE_IS_CAMPUS: AtomicBool = AtomicBool::new(true);

/// Returns true if the last resolved profile (or an in-progress OS network transition)
/// requires Campus Stealth mode.
pub fn is_campus_stealth_active() -> bool {
    CURRENT_PROFILE_IS_CAMPUS.load(Ordering::Acquire)
}

/// Update the atomic stealth flag to match `profile`.
pub fn set_campus_stealth_flag(is_campus: bool) {
    CURRENT_PROFILE_IS_CAMPUS.store(is_campus, Ordering::Release);
}

/// Return cached SSID if valid, otherwise detect fresh SSID and update cache.
pub fn get_cached_or_detect_ssid() -> Option<String> {
    if let Ok(guard) = CACHED_SSID.read() {
        if let Some((ref ssid, instant)) = *guard {
            if instant.elapsed().as_secs() < CACHE_TTL_SECS {
                return ssid.clone();
            }
        }
    }
    let fresh = detect_os_ssid();
    if let Ok(mut guard) = CACHED_SSID.write() {
        *guard = Some((fresh.clone(), Instant::now()));
    }
    fresh
}

/// Async-safe SSID lookup: returns immediately on warm cache hit, otherwise offloads
/// OS Wi-Fi probing (`netsh`/`iwgetid`) to Tokio's blocking thread pool.
pub async fn get_cached_or_detect_ssid_async() -> Option<String> {
    if let Ok(guard) = CACHED_SSID.read() {
        if let Some((ref ssid, instant)) = *guard {
            if instant.elapsed().as_secs() < CACHE_TTL_SECS {
                return ssid.clone();
            }
        }
    }
    tokio::task::spawn_blocking(get_cached_or_detect_ssid)
        .await
        .ok()
        .flatten()
}

/// Invalidate cached SSID to force an immediate re-detection.
pub fn invalidate_ssid_cache() {
    if let Ok(mut guard) = CACHED_SSID.write() {
        *guard = None;
    }
}

/// Block the calling thread until a native OS network change event occurs.
/// Uses `NotifyAddrChange` on Windows, and Netlink route socket on Linux.
pub fn wait_for_os_network_change() {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::NetworkManagement::IpHelper::NotifyAddrChange;

        unsafe {
            // Blocks until an IP address or interface change occurs on the system
            let _ = NotifyAddrChange(std::ptr::null_mut(), std::ptr::null_mut());
        }
    }

    #[cfg(target_os = "linux")]
    {
        unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE);
            if fd >= 0 {
                let mut addr: libc::sockaddr_nl = std::mem::zeroed();
                addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
                addr.nl_groups =
                    (libc::RTMGRP_LINK | libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV6_IFADDR) as u32;
                if libc::bind(
                    fd,
                    (&raw const addr).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                ) == 0
                {
                    let mut buf = [0u8; 4096];
                    let _ = libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0);
                }
                libc::close(fd);
            } else {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkProfile {
    Campus,
    Trusted,
}

impl NetworkProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            NetworkProfile::Campus => "campus",
            NetworkProfile::Trusted => "trusted",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "campus" => Some(NetworkProfile::Campus),
            "trusted" => Some(NetworkProfile::Trusted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkProfileInfo {
    pub profile: String,
    pub ssid: Option<String>,
    pub lecture_throttle_active: bool,
    pub override_active: Option<String>,
    pub background_cap_bps: u64,
    pub is_known_network: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsidRule {
    pub ssid: String,
    pub profile: String,
    pub added_at: i64,
}

/// Detect the currently connected Wi-Fi SSID using native OS commands without shell invocation.
pub fn detect_os_ssid() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        let netsh_exe =
            crate::storage::path_utils::resolve_windows_system_exe(&["System32", "netsh.exe"])
                .ok()?;

        let output = std::process::Command::new(&netsh_exe)
            .args(["wlan", "show", "interfaces"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            // Match "SSID                   : MyNetwork" but NOT "BSSID"
            if trimmed.starts_with("SSID") && !trimmed.starts_with("BSSID") {
                if let Some((_, val)) = trimmed.split_once(':') {
                    let ssid = val.trim();
                    if !ssid.is_empty() {
                        return Some(ssid.to_string());
                    }
                }
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    {
        let output = std::process::Command::new("iwgetid")
            .arg("-r")
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let ssid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if ssid.is_empty() {
            None
        } else {
            Some(ssid)
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

/// Check if lecture hour throttling applies (Monday-Friday 09:00 - 17:00 local time).
pub fn is_lecture_hours_at(weekday: Weekday, hour: u32) -> bool {
    let is_weekday = matches!(
        weekday,
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu | Weekday::Fri
    );
    let is_hour = (9..17).contains(&hour);
    is_weekday && is_hour
}

/// Check if current local time is within lecture hours.
pub fn is_current_lecture_hours() -> bool {
    let now = Local::now();
    is_lecture_hours_at(now.weekday(), now.hour())
}

/// Look up a profile rule for an SSID using the app-global network profile (HIGH-2).
pub fn get_rule_for_ssid(db: &Database, ssid: &str) -> Result<Option<NetworkProfile>> {
    if let Some(s) = db.global_ssid_rule(ssid) {
        return Ok(NetworkProfile::from_str_opt(&s));
    }
    Ok(None)
}

/// Check if an SSID matches the automatic campus / metered mobile hotspot heuristic.
pub fn is_auto_campus_ssid(ssid: &str) -> bool {
    let lower = ssid.to_lowercase();
    lower.contains("eduroam")
        || lower.contains("campus")
        || lower.contains("kuleuven")
        || lower.contains("kotnet")
        || lower.contains("student")
        || lower.contains("associatie")
        || lower.contains("hotspot")
        || lower.contains("iphone")
        || lower.contains("androidap")
        || lower.contains("mobile")
        || lower.contains("tether")
}

/// Check if an SSID is classified either via the automatic campus heuristic or an explicit
/// rule stored in the database.
pub fn is_ssid_classified(db: &Database, ssid: &str) -> bool {
    is_auto_campus_ssid(ssid) || get_rule_for_ssid(db, ssid).unwrap_or(None).is_some()
}

/// Resolve the active profile based on the app-global manual override or detected SSID (HIGH-2).
pub fn resolve_network_profile(
    db: &Database,
    current_ssid: Option<&str>,
) -> (NetworkProfile, Option<String>) {
    if let Some(ov) = db.global_network_profile_override() {
        let ov_trimmed = ov.trim().to_lowercase();
        if ov_trimmed == "campus" {
            set_campus_stealth_flag(true);
            return (NetworkProfile::Campus, Some("campus".to_string()));
        } else if ov_trimmed == "trusted" {
            set_campus_stealth_flag(false);
            return (NetworkProfile::Trusted, Some("trusted".to_string()));
        }
    }

    if let Some(ssid) = current_ssid {
        // Automatic campus heuristic for university and metered mobile hotspot networks
        if is_auto_campus_ssid(ssid) {
            set_campus_stealth_flag(true);
            return (NetworkProfile::Campus, None);
        }

        if let Ok(Some(profile)) = get_rule_for_ssid(db, ssid) {
            set_campus_stealth_flag(profile == NetworkProfile::Campus);
            return (profile, None);
        }

        // AUDIT-12: Fail closed to Campus stealth mode for unrecognized SSIDs until the
        // user explicitly classifies the network as Trusted via save_ssid_rule.
        set_campus_stealth_flag(true);
        return (NetworkProfile::Campus, None);
    }

    // Default to Campus (conservative stealth mode) if SSID cannot be determined
    set_campus_stealth_flag(true);
    (NetworkProfile::Campus, None)
}

/// Check if the host operating system is currently running on battery power (discharging).
/// Returns true if running on battery, false if plugged into AC mains or on desktop.
pub fn is_running_on_battery() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

        let mut status = SYSTEM_POWER_STATUS {
            ACLineStatus: 255,
            BatteryFlag: 255,
            BatteryLifePercent: 255,
            SystemStatusFlag: 0,
            BatteryLifeTime: 0,
            BatteryFullLifeTime: 0,
        };

        let result = unsafe { GetSystemPowerStatus(&mut status) };
        if result != 0 {
            // ACLineStatus: 0 = Offline (battery), 1 = Online (AC), 255 = Unknown
            return status.ACLineStatus == 0;
        }
        false
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") {
            for entry in entries.flatten() {
                let path = entry.path();
                let online_path = path.join("online");
                if online_path.exists() {
                    if let Ok(s) = std::fs::read_to_string(online_path) {
                        if s.trim() == "1" {
                            return false; // AC power connected
                        }
                    }
                }
                let status_path = path.join("status");
                if status_path.exists() {
                    if let Ok(s) = std::fs::read_to_string(status_path) {
                        if s.trim().eq_ignore_ascii_case("discharging") {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

/// Battery behaviour for background replication and seeding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryMode {
    /// Stop all background seeding/replication while on battery.
    Pause,
    /// Protect only single-seed files, at a heavily throttled rate (1 file / 90 s).
    Eco,
    /// Full background activity regardless of power source.
    Normal,
}

/// Resolve the configured battery mode, migrating the legacy boolean setting.
pub fn get_battery_mode(db: &Database) -> BatteryMode {
    if let Ok(Some(val)) = db.get_setting("battery_mode") {
        return match val.trim().to_ascii_lowercase().as_str() {
            "normal" => BatteryMode::Normal,
            "eco" => BatteryMode::Eco,
            _ => BatteryMode::Pause,
        };
    }
    match db.get_setting("pause_on_battery") {
        Ok(Some(val)) if val.eq_ignore_ascii_case("false") => BatteryMode::Normal,
        _ => BatteryMode::Pause,
    }
}

/// Check if background seeding/transfers should be fully paused because the device is on battery.
pub fn should_pause_on_battery(db: &Database) -> bool {
    is_running_on_battery() && get_battery_mode(db) == BatteryMode::Pause
}

/// True when the device is on battery and the user selected the limited eco mode.
pub fn is_battery_eco_mode(db: &Database) -> bool {
    is_running_on_battery() && get_battery_mode(db) == BatteryMode::Eco
}

/// Retrieve user-configured background bandwidth limit (if any).
pub fn get_user_bandwidth_cap(db: &Database) -> Option<Option<u64>> {
    if let Ok(Some(val)) = db.get_setting("bandwidth_cap") {
        match val.to_lowercase().as_str() {
            "128kb" => return Some(Some(128 * 1024)),
            "512kb" => return Some(Some(512 * 1024)),
            "2mb" => return Some(Some(2 * 1024 * 1024)),
            "unlimited" => return Some(None),
            other => {
                if let Ok(num) = other.parse::<u64>() {
                    return Some(if num == 0 { None } else { Some(num) });
                }
            }
        }
    }
    None
}

/// Returns the background bandwidth limit (bytes per second) for a network profile.
/// On Campus networks during lecture hours (Mon-Fri 09:00-17:00), limits to MAX_LECTURE_BACKGROUND_BPS (128 KB/s) by default.
/// On Campus networks outside lecture hours, limits to MAX_CAMPUS_BACKGROUND_BPS (512 KB/s) by default.
/// On Trusted networks, returns None (unlimited) or user-configured cap.
pub fn get_background_bandwidth_limit(db: &Database, profile: NetworkProfile) -> Option<u64> {
    get_background_bandwidth_limit_at(db, profile, is_current_lecture_hours())
}

/// Calculate background bandwidth limit based on profile and whether lecture hours are active.
pub fn get_background_bandwidth_limit_at(
    db: &Database,
    profile: NetworkProfile,
    is_lecture: bool,
) -> Option<u64> {
    if let Some(user_cap) = get_user_bandwidth_cap(db) {
        match profile {
            NetworkProfile::Campus => {
                if is_lecture {
                    // On campus during lecture hours, throttle to min(user_cap, 128 KB/s)
                    return Some(user_cap.map_or(MAX_LECTURE_BACKGROUND_BPS, |c| c.min(MAX_LECTURE_BACKGROUND_BPS)));
                } else {
                    return user_cap;
                }
            }
            NetworkProfile::Trusted => {
                return user_cap;
            }
        }
    }

    match profile {
        NetworkProfile::Campus => {
            if is_lecture {
                let custom = db
                    .get_setting("lecture_bandwidth_cap_bps")
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse::<u64>().ok());
                Some(custom.unwrap_or(MAX_LECTURE_BACKGROUND_BPS))
            } else {
                let custom = db
                    .get_setting("campus_bandwidth_cap_bps")
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse::<u64>().ok());
                Some(custom.unwrap_or(MAX_CAMPUS_BACKGROUND_BPS))
            }
        }
        NetworkProfile::Trusted => {
            db.get_setting("trusted_bandwidth_cap_bps")
                .ok()
                .flatten()
                .and_then(|s| s.parse::<u64>().ok())
        }
    }
}

/// Add or update an SSID rule.
pub fn save_ssid_rule(db: &Database, ssid: &str, profile: &str) -> Result<()> {
    let valid_profile = match profile.to_lowercase().as_str() {
        "campus" => "campus",
        "trusted" => "trusted",
        _ => anyhow::bail!("Invalid profile: must be 'campus' or 'trusted'"),
    };

    let conn = db.lock();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    conn.execute(
        "INSERT INTO network_ssid_rules(ssid, profile, added_at)
         VALUES(?1, ?2, ?3)
         ON CONFLICT(ssid) DO UPDATE SET profile = excluded.profile, added_at = excluded.added_at",
        params![ssid.trim(), valid_profile, now],
    )?;
    drop(conn);
    db.set_global_ssid_rule(ssid.trim(), valid_profile)?;
    Ok(())
}

/// List all saved SSID rules from the authoritative app-global network profile,
/// enriched with `added_at` timestamps from the active workspace database when available.
pub fn list_all_ssid_rules(db: &Database) -> Result<Vec<SsidRule>> {
    let mut timestamps: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    {
        let conn = db.lock();
        let mut stmt = conn.prepare("SELECT ssid, added_at FROM network_ssid_rules")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for (ssid, added_at) in rows.flatten() {
            timestamps.insert(ssid, added_at);
        }
    }

    let mut rules: Vec<SsidRule> = db
        .list_global_ssid_rules()
        .into_iter()
        .map(|(ssid, profile)| {
            let added_at = timestamps.get(&ssid).copied().unwrap_or(0);
            SsidRule {
                ssid,
                profile,
                added_at,
            }
        })
        .collect();

    rules.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.ssid.cmp(&b.ssid)));
    Ok(rules)
}

/// Dynamically reconfigure the running Iroh endpoint's address filter based on the active profile.
/// On Campus networks, switches to `AddrFilter::relay_only()` so only the HTTPS port 443 relay is
/// published and used for peer connectivity.
pub fn apply_network_profile_to_endpoint(endpoint: &Endpoint, profile: NetworkProfile) {
    if let Ok(lookup) = endpoint.address_lookup() {
        let filter = match profile {
            NetworkProfile::Campus => iroh::endpoint_info::AddrFilter::relay_only(),
            NetworkProfile::Trusted => iroh::endpoint_info::AddrFilter::unfiltered(),
        };
        lookup.set_addr_filter(filter);
        tracing::info!(profile = profile.as_str(), "Updated Iroh endpoint address filter");
    }
}

fn is_valid_peer_relay_url(relay: &RelayUrl) -> bool {
    crate::p2p::relay::validate_https_remote_url(relay.as_str()).is_ok()
}

fn is_valid_campus_relay_url(relay: &RelayUrl) -> bool {
    crate::p2p::relay::validate_https_remote_url(relay.as_str())
        .map(|url| url.port_or_known_default() == Some(443))
        .unwrap_or(false)
}

/// Sanitize an `EndpointAddr` for the current network profile.
///
/// - In `Campus` (Eduroam) stealth mode: strips all direct socket IP addresses and discards
///   all peer-advertised relay URLs so untrusted peers cannot trigger high-port UDP alerts or
///   direct outbound connections to arbitrary servers. Only validated local `fallback_relays`
///   or `EU_RELAY_URL` on HTTPS port 443 are retained.
/// - In `Trusted` mode: retains direct IP addresses and only peer-advertised relay URLs that
///   pass `validate_https_remote_url`, falling back to validated `fallback_relays` or
///   `EU_RELAY_URL` when no valid relay URL remains.
///
/// Residual limitation: URL-level validation cannot prevent DNS rebinding against a public
/// hostname that resolves to a private IP at dial time unless Iroh adds a custom DNS/dialer hook.
pub fn sanitize_endpoint_addr(
    db: &Database,
    addr: EndpointAddr,
    fallback_relays: impl IntoIterator<Item = RelayUrl>,
) -> EndpointAddr {
    let ssid = get_cached_or_detect_ssid();
    sanitize_endpoint_addr_with_ssid(db, ssid.as_deref(), addr, fallback_relays)
}

/// Sanitize an `EndpointAddr` using an already-resolved SSID (avoids OS subprocess calls
/// on Tokio async workers when paired with [`get_cached_or_detect_ssid_async`]).
pub fn sanitize_endpoint_addr_with_ssid(
    db: &Database,
    ssid: Option<&str>,
    addr: EndpointAddr,
    fallback_relays: impl IntoIterator<Item = RelayUrl>,
) -> EndpointAddr {
    let (profile, _) = resolve_network_profile(db, ssid);

    if profile == NetworkProfile::Campus {
        let mut clean = EndpointAddr::from(addr.id);
        for relay in fallback_relays {
            if is_valid_campus_relay_url(&relay) {
                clean = clean.with_relay_url(relay);
            } else {
                tracing::warn!(
                    relay = %relay,
                    "Dropped unsafe or non-443 fallback relay URL in Campus mode"
                );
            }
        }
        if clean.relay_urls().next().is_none() {
            if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<RelayUrl>() {
                clean = clean.with_relay_url(relay);
            }
        }
        clean
    } else {
        let mut clean = EndpointAddr::from(addr.id);
        for ip in addr.ip_addrs() {
            clean = clean.with_ip_addr(*ip);
        }
        for relay in addr.relay_urls() {
            if is_valid_peer_relay_url(relay) {
                clean = clean.with_relay_url(relay.clone());
            } else {
                tracing::warn!(
                    relay = %relay,
                    "Dropped unsafe peer-supplied relay URL"
                );
            }
        }
        if clean.relay_urls().next().is_none() {
            for relay in fallback_relays {
                if is_valid_peer_relay_url(&relay) {
                    clean = clean.with_relay_url(relay);
                } else {
                    tracing::warn!(
                        relay = %relay,
                        "Dropped unsafe fallback relay URL"
                    );
                }
            }
            if clean.relay_urls().next().is_none() {
                if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<RelayUrl>() {
                    clean = clean.with_relay_url(relay);
                }
            }
        }
        clean
    }
}

/// Construct a fail-closed relay-only `EndpointAddr` containing only `EU_RELAY_URL`
/// and zero direct IP addresses, used if an async sanitization worker fails or panics.
fn fail_closed_relay_only_addr(peer_id: iroh::EndpointId) -> EndpointAddr {
    let mut clean = EndpointAddr::from(peer_id);
    if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<RelayUrl>() {
        clean = clean.with_relay_url(relay);
    }
    clean
}

/// Async-safe variant of [`sanitize_endpoint_addr`] that offloads both cold OS SSID probing
/// and SQLite profile lookups to Tokio's blocking thread pool.
/// Fails closed to a relay-only `EU_RELAY_URL` address if the blocking task fails.
pub async fn sanitize_endpoint_addr_async(
    db: Arc<Database>,
    addr: EndpointAddr,
    fallback_relays: Vec<RelayUrl>,
) -> EndpointAddr {
    let peer_id = addr.id;
    tokio::task::spawn_blocking(move || sanitize_endpoint_addr(&db, addr, fallback_relays))
        .await
        .unwrap_or_else(|_| fail_closed_relay_only_addr(peer_id))
}

/// Build our own node's `EndpointAddr` for announcements/tickets.
/// When in `Campus` mode, strips our local Wi-Fi/private IP addresses from the ticket/announcement
/// so peers only contact us via the port 443 relay, preventing direct inbound high-port UDP attacks
/// or port scanning of our campus device.
pub fn get_sanitized_our_addr(
    endpoint: &Endpoint,
    db: &Database,
) -> EndpointAddr {
    let ssid = get_cached_or_detect_ssid();
    let (profile, _) = resolve_network_profile(db, ssid.as_deref());

    if profile == NetworkProfile::Campus {
        let mut a = EndpointAddr::from(endpoint.id());
        for relay in endpoint.addr().relay_urls() {
            a = a.with_relay_url(relay.clone());
        }
        if a.relay_urls().next().is_none() {
            if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<RelayUrl>() {
                a = a.with_relay_url(relay);
            }
        }
        a
    } else {
        let mut a = endpoint.addr();
        if a.relay_urls().next().is_none() {
            if let Ok(relay) = crate::p2p::relay::EU_RELAY_URL.parse::<RelayUrl>() {
                a = a.with_relay_url(relay);
            }
        }
        a
    }
}

/// Delete an SSID rule.
pub fn delete_ssid_rule_db(db: &Database, ssid: &str) -> Result<()> {
    let trimmed = ssid.trim();
    let conn = db.lock();
    conn.execute("DELETE FROM network_ssid_rules WHERE ssid = ?1", params![trimmed])?;
    drop(conn);
    db.delete_global_ssid_rule(trimmed)?;
    Ok(())
}

/// Re-evaluate the active network profile after an OS network event settles.
/// Always calls `resolve_network_profile` BEFORE checking whether the SSID changed so the
/// fail-closed `CURRENT_PROFILE_IS_CAMPUS` flag is restored to `false` on Trusted Wi-Fi
/// after same-SSID DHCP renewals or interface flaps.
fn evaluate_network_change_event(
    db: &Database,
    last_detected_ssid: &mut Option<String>,
    current_ssid: Option<&str>,
) -> (NetworkProfile, Option<String>, bool) {
    let (profile, override_active) = resolve_network_profile(db, current_ssid);
    let ssid_changed = last_detected_ssid.as_deref() != current_ssid;
    if ssid_changed {
        tracing::info!(old = ?last_detected_ssid, new = ?current_ssid, "OS network change detected");
        *last_detected_ssid = current_ssid.map(str::to_string);
    }
    (profile, override_active, ssid_changed)
}

/// Background monitor task that subscribes to native OS network change events (Windows & Linux)
/// and emits 'network-new-ssid' and 'network-profile-changed' events to the frontend.
pub fn spawn_network_profile_monitor(
    db: Arc<Database>,
    app: AppHandle,
    engine_lock: Option<Arc<tokio::sync::RwLock<Option<crate::p2p::engine::IrohEngine>>>>,
) {
    std::thread::spawn(move || {
        let mut last_detected_ssid = get_cached_or_detect_ssid();

        loop {
            // Block waiting for native OS network change event
            wait_for_os_network_change();

            // AUDIT-12: Immediately fail closed and invalidate the SSID cache *before* the
            // debounce sleep so LAN discovery cannot broadcast on a newly joined campus Wi-Fi.
            set_campus_stealth_flag(true);
            invalidate_ssid_cache();

            // Debounce for 1 second in case the OS fires multiple interface/IP assignment events
            std::thread::sleep(Duration::from_millis(1000));

            // Re-invalidate cache and detect fresh SSID after interface settles
            invalidate_ssid_cache();
            let current_ssid = detect_os_ssid();

            // Always resolve the network profile before checking for an SSID change so
            // same-SSID DHCP/interface events do not leave Campus Stealth stuck `true`.
            let (profile, override_active, ssid_changed) =
                evaluate_network_change_event(&db, &mut last_detected_ssid, current_ssid.as_deref());

            if ssid_changed {
                // Immediately update Iroh endpoint address filter to reflect new network environment.
                // AUDIT-12: Use blocking_read() on this dedicated OS thread so profile application
                // is never silently skipped under write-lock contention.
                if let Some(ref lock) = engine_lock {
                    let guard = lock.blocking_read();
                    if let Some(ref eng) = *guard {
                        apply_network_profile_to_endpoint(&eng.endpoint, profile);
                    }
                }

                if let Some(ref ssid) = current_ssid {
                    // Check if unrecognized (not auto-classified as campus and no explicit DB rule)
                    if !is_ssid_classified(&db, ssid) {
                        #[derive(Clone, Serialize)]
                        struct NewSsidPayload {
                            ssid: String,
                        }
                        let _ = app.emit("network-new-ssid", NewSsidPayload { ssid: ssid.clone() });
                    }
                }

                // Broadcast updated profile info so frontend UI updates reactively without polling
                let is_lecture = is_current_lecture_hours();
                let cap = match profile {
                    NetworkProfile::Campus => {
                        if is_lecture {
                            MAX_LECTURE_BACKGROUND_BPS
                        } else {
                            MAX_CAMPUS_BACKGROUND_BPS
                        }
                    }
                    NetworkProfile::Trusted => u64::MAX,
                };

                let is_known = current_ssid
                    .as_ref()
                    .map(|s| is_ssid_classified(&db, s))
                    .unwrap_or(true)
                    || override_active.is_some();

                let _ = app.emit(
                    "network-profile-changed",
                    NetworkProfileInfo {
                        profile: profile.as_str().to_string(),
                        ssid: current_ssid,
                        lecture_throttle_active: is_lecture && profile == NetworkProfile::Campus,
                        override_active,
                        background_cap_bps: cap,
                        is_known_network: is_known,
                    },
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_test_db() -> (TempDir, Arc<Database>) {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        (dir, db)
    }

    #[test]
    fn test_eduroam_stealth_activates_campus_stealth_flag() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();
        // Eduroam is pre-seeded as 'campus' in migration 0007
        let rule = get_rule_for_ssid(&db, "eduroam").unwrap();
        assert_eq!(rule, Some(NetworkProfile::Campus));

        let (profile, _) = resolve_network_profile(&db, Some("eduroam"));
        assert_eq!(profile, NetworkProfile::Campus);
        assert!(
            is_campus_stealth_active(),
            "eduroam must activate campus stealth mode (suppressing LAN broadcasts and direct UDP)"
        );
    }

    #[test]
    fn test_trusted_profile_clears_campus_stealth_flag() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();
        save_ssid_rule(&db, "MyHomeFiber_5G", "trusted").unwrap();

        let (profile, _) = resolve_network_profile(&db, Some("MyHomeFiber_5G"));
        assert_eq!(profile, NetworkProfile::Trusted);
        assert!(
            !is_campus_stealth_active(),
            "explicitly trusted SSID must clear campus stealth mode"
        );
    }

    #[test]
    fn test_lecture_hour_throttling() {
        // Monday 10:00 -> within lecture hours (09:00 - 17:00 weekdays)
        assert!(is_lecture_hours_at(Weekday::Mon, 10));
        assert!(is_lecture_hours_at(Weekday::Fri, 9));
        assert!(is_lecture_hours_at(Weekday::Wed, 16));

        // Outside lecture hours
        assert!(!is_lecture_hours_at(Weekday::Mon, 8));
        assert!(!is_lecture_hours_at(Weekday::Mon, 17));
        assert!(!is_lecture_hours_at(Weekday::Mon, 20));

        // Weekends -> never lecture hours
        assert!(!is_lecture_hours_at(Weekday::Sat, 12));
        assert!(!is_lecture_hours_at(Weekday::Sun, 14));
    }

    #[test]
    fn test_ssid_rules_crud() {
        let (_dir, db) = make_test_db();
        save_ssid_rule(&db, "MyHomeWiFi", "trusted").unwrap();
        let rule = get_rule_for_ssid(&db, "MyHomeWiFi").unwrap();
        assert_eq!(rule, Some(NetworkProfile::Trusted));

        let rules = list_all_ssid_rules(&db).unwrap();
        assert!(rules.iter().any(|r| r.ssid == "MyHomeWiFi" && r.profile == "trusted"));

        delete_ssid_rule_db(&db, "MyHomeWiFi").unwrap();
        assert_eq!(get_rule_for_ssid(&db, "MyHomeWiFi").unwrap(), None);
    }

    #[test]
    fn test_hotspot_heuristic_resolves_to_campus() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();
        let (prof1, _) = resolve_network_profile(&db, Some("Matteo's iPhone"));
        assert_eq!(prof1, NetworkProfile::Campus);

        let (prof2, _) = resolve_network_profile(&db, Some("AndroidAP_5G"));
        assert_eq!(prof2, NetworkProfile::Campus);

        let (prof3, _) = resolve_network_profile(&db, Some("Tether_Hotspot"));
        assert_eq!(prof3, NetworkProfile::Campus);

        // AUDIT-12: Unknown/unclassified SSIDs must fail closed to Campus until explicitly trusted
        let (prof4, _) = resolve_network_profile(&db, Some("Home_Living_Room_5G"));
        assert_eq!(prof4, NetworkProfile::Campus);

        // Once explicitly classified as trusted, resolve_network_profile returns Trusted
        save_ssid_rule(&db, "Home_Living_Room_5G", "trusted").unwrap();
        let (prof5, _) = resolve_network_profile(&db, Some("Home_Living_Room_5G"));
        assert_eq!(prof5, NetworkProfile::Trusted);
    }

    #[test]
    fn test_background_bandwidth_limits() {
        let (_dir, db) = make_test_db();

        // 1. Campus during lecture hours: defaults to 128 KB/s
        let cap_lecture = get_background_bandwidth_limit_at(&db, NetworkProfile::Campus, true);
        assert_eq!(cap_lecture, Some(MAX_LECTURE_BACKGROUND_BPS));

        // 2. Campus outside lecture hours: defaults to 512 KB/s
        let cap_outside = get_background_bandwidth_limit_at(&db, NetworkProfile::Campus, false);
        assert_eq!(cap_outside, Some(MAX_CAMPUS_BACKGROUND_BPS));

        // 3. Trusted network: None (unmetered)
        let cap_trusted = get_background_bandwidth_limit_at(&db, NetworkProfile::Trusted, true);
        assert_eq!(cap_trusted, None);

        // 4. Custom setting override
        db.set_setting("lecture_bandwidth_cap_bps", "65536").unwrap();
        let cap_custom = get_background_bandwidth_limit_at(&db, NetworkProfile::Campus, true);
        assert_eq!(cap_custom, Some(65536));
    }

    #[test]
    fn test_sanitize_endpoint_addr_campus_strips_ip_addrs() {
        let (_dir, db) = make_test_db();
        db.set_setting("network_profile_override", "campus").unwrap();

        let secret = iroh::SecretKey::generate();
        let direct_ip: std::net::SocketAddr = "192.168.1.100:54321".parse().unwrap();
        let relay_url: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        let raw_addr = EndpointAddr::from(secret.public())
            .with_ip_addr(direct_ip)
            .with_relay_url(relay_url.clone());

        assert_eq!(raw_addr.ip_addrs().count(), 1);

        let sanitized = sanitize_endpoint_addr(&db, raw_addr, None);
        // On Campus: IP addresses must be stripped to prevent high-port UDP alerts
        assert_eq!(sanitized.ip_addrs().count(), 0);
        assert!(sanitized.relay_urls().any(|r| r == &relay_url));
    }

    #[test]
    fn test_sanitize_endpoint_addr_trusted_retains_ip_addrs() {
        let (_dir, db) = make_test_db();
        db.set_setting("network_profile_override", "trusted").unwrap();

        let secret = iroh::SecretKey::generate();
        let direct_ip: std::net::SocketAddr = "192.168.1.100:54321".parse().unwrap();
        let relay_url: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        let raw_addr = EndpointAddr::from(secret.public())
            .with_ip_addr(direct_ip)
            .with_relay_url(relay_url.clone());

        let sanitized = sanitize_endpoint_addr(&db, raw_addr, None);
        // On Trusted: Direct IP is retained for fast local/direct P2P transfer
        assert_eq!(sanitized.ip_addrs().count(), 1);
        assert!(sanitized.relay_urls().any(|r| r == &relay_url));
    }

    #[test]
    fn test_sanitize_endpoint_addr_campus_drops_peer_and_unsafe_or_non_443_relays() {
        let (_dir, db) = make_test_db();
        db.set_setting("network_profile_override", "campus").unwrap();

        let secret = iroh::SecretKey::generate();
        let direct_ip: std::net::SocketAddr = "192.168.1.100:54321".parse().unwrap();
        let eu_relay: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();
        let peer_public_relay: RelayUrl = "https://peer-relay.example.com/".parse().unwrap();
        let local_valid_relay: RelayUrl = "https://trusted-campus.example.com/".parse().unwrap();
        let non_443_relay: RelayUrl = "https://trusted-campus.example.com:8443/".parse().unwrap();
        let http_relay: RelayUrl = "http://peer-relay.example.com/".parse().unwrap();
        let loopback_relay: RelayUrl = "https://127.0.0.1/".parse().unwrap();
        let rfc1918_relay: RelayUrl = "https://10.0.0.5/".parse().unwrap();
        let link_local_relay: RelayUrl = "https://169.254.169.254/".parse().unwrap();
        let cgnat_relay: RelayUrl = "https://100.64.0.1/".parse().unwrap();
        let local_domain_relay: RelayUrl = "https://relay.local/".parse().unwrap();

        // Peer advertises both valid public and malicious/internal relays plus a direct IP
        let raw_addr = EndpointAddr::from(secret.public())
            .with_ip_addr(direct_ip)
            .with_relay_url(peer_public_relay.clone())
            .with_relay_url(http_relay.clone())
            .with_relay_url(loopback_relay.clone())
            .with_relay_url(rfc1918_relay.clone())
            .with_relay_url(link_local_relay.clone())
            .with_relay_url(cgnat_relay.clone())
            .with_relay_url(local_domain_relay.clone())
            .with_relay_url(non_443_relay.clone());

        // 1. With a valid port-443 local fallback plus invalid/non-443 fallbacks:
        //    only the validated port-443 local fallback survives.
        let sanitized = sanitize_endpoint_addr(
            &db,
            raw_addr.clone(),
            vec![
                non_443_relay.clone(),
                http_relay.clone(),
                loopback_relay.clone(),
                local_valid_relay.clone(),
            ],
        );
        assert_eq!(sanitized.ip_addrs().count(), 0);
        let relays: Vec<RelayUrl> = sanitized.relay_urls().cloned().collect();
        assert_eq!(relays, vec![local_valid_relay]);

        // 2. When only invalid/non-443 fallbacks are supplied, fall back to EU_RELAY_URL.
        let sanitized_fallback = sanitize_endpoint_addr(
            &db,
            raw_addr,
            vec![non_443_relay, http_relay, loopback_relay, rfc1918_relay],
        );
        assert_eq!(sanitized_fallback.ip_addrs().count(), 0);
        let fallback_relays: Vec<RelayUrl> = sanitized_fallback.relay_urls().cloned().collect();
        assert_eq!(fallback_relays, vec![eu_relay]);
    }

    #[test]
    fn test_sanitize_endpoint_addr_trusted_filters_unsafe_relays_and_keeps_valid() {
        let (_dir, db) = make_test_db();
        db.set_setting("network_profile_override", "trusted").unwrap();

        let secret = iroh::SecretKey::generate();
        let direct_ip: std::net::SocketAddr = "192.168.1.100:54321".parse().unwrap();
        let eu_relay: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();
        let valid_peer_relay: RelayUrl = "https://peer-relay.example.com/".parse().unwrap();
        let local_fallback: RelayUrl = "https://local-relay.example.com/".parse().unwrap();

        let unsafe_relays: Vec<RelayUrl> = [
            "http://relay.example.com/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://10.0.0.1/",
            "https://172.16.0.1/",
            "https://192.168.1.1/",
            "https://169.254.169.254/",
            "https://[fe80::1]/",
            "https://100.64.0.1/",
            "https://localhost/",
            "https://relay.local/",
            "https://relay.internal/",
            "https://relay.example.com:8443/",
        ]
        .into_iter()
        .map(|u| u.parse::<RelayUrl>().unwrap())
        .collect();

        // 1. Peer advertises unsafe relays + one valid public HTTPS relay -> keeps valid + direct IP.
        let mut mixed_addr = EndpointAddr::from(secret.public())
            .with_ip_addr(direct_ip)
            .with_relay_url(valid_peer_relay.clone());
        for bad in &unsafe_relays {
            mixed_addr = mixed_addr.with_relay_url(bad.clone());
        }

        let sanitized_mixed =
            sanitize_endpoint_addr(&db, mixed_addr, vec![local_fallback.clone()]);
        assert_eq!(sanitized_mixed.ip_addrs().count(), 1);
        let mixed_relays: Vec<RelayUrl> = sanitized_mixed.relay_urls().cloned().collect();
        assert_eq!(mixed_relays, vec![valid_peer_relay]);

        // 2. Peer advertises ONLY unsafe relays -> falls back to validated local fallback.
        let mut only_unsafe = EndpointAddr::from(secret.public()).with_ip_addr(direct_ip);
        for bad in &unsafe_relays {
            only_unsafe = only_unsafe.with_relay_url(bad.clone());
        }

        let sanitized_with_local =
            sanitize_endpoint_addr(&db, only_unsafe.clone(), vec![local_fallback.clone()]);
        assert_eq!(sanitized_with_local.ip_addrs().count(), 1);
        assert_eq!(
            sanitized_with_local.relay_urls().cloned().collect::<Vec<_>>(),
            vec![local_fallback]
        );

        // 3. Peer advertises ONLY unsafe relays and no valid fallback -> falls back to EU_RELAY_URL.
        let sanitized_eu = sanitize_endpoint_addr(&db, only_unsafe, unsafe_relays);
        assert_eq!(sanitized_eu.ip_addrs().count(), 1);
        assert_eq!(
            sanitized_eu.relay_urls().cloned().collect::<Vec<_>>(),
            vec![eu_relay]
        );
    }

    #[test]
    fn test_get_battery_mode_prefers_battery_mode_and_falls_back_to_pause_on_battery() {
        let (_dir, db) = make_test_db();

        // Default when neither key is set -> Pause
        assert_eq!(get_battery_mode(&db), BatteryMode::Pause);

        // Legacy fallback when only pause_on_battery is stored
        db.set_setting("pause_on_battery", "false").unwrap();
        assert_eq!(get_battery_mode(&db), BatteryMode::Normal);

        db.set_setting("pause_on_battery", "true").unwrap();
        assert_eq!(get_battery_mode(&db), BatteryMode::Pause);

        // Explicit battery_mode takes precedence over legacy pause_on_battery
        db.set_setting("battery_mode", "eco").unwrap();
        assert_eq!(get_battery_mode(&db), BatteryMode::Eco);

        db.set_setting("battery_mode", "normal").unwrap();
        assert_eq!(get_battery_mode(&db), BatteryMode::Normal);
    }

    #[test]
    fn test_campus_2_4_ssids_seeded_and_classified() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();

        for ssid in ["eduroam", "eduroam-2.4", "campusroam", "campusroam-2.4"] {
            assert_eq!(
                get_rule_for_ssid(&db, ssid).unwrap(),
                Some(NetworkProfile::Campus),
                "Expected {ssid} to be seeded as campus"
            );
            assert!(
                is_auto_campus_ssid(ssid),
                "Expected {ssid} to match auto campus heuristic"
            );
            assert!(
                is_ssid_classified(&db, ssid),
                "Expected {ssid} to be classified"
            );
            assert_eq!(
                resolve_network_profile(&db, Some(ssid)),
                (NetworkProfile::Campus, None)
            );
        }
    }

    #[test]
    fn test_auto_campus_heuristic_classification_case_variants_and_deleted_rows() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();

        // Case variants and other campus substrings are classified without explicit DB rows
        for ssid in ["Eduroam-2.4", "CAMPUSROAM-2.4", "kuleuven", "KULeuven-Guest"] {
            assert!(is_auto_campus_ssid(ssid));
            assert!(is_ssid_classified(&db, ssid));
            assert_eq!(
                resolve_network_profile(&db, Some(ssid)),
                (NetworkProfile::Campus, None)
            );
        }

        // Deleting an explicit campus row still keeps it classified via the substring heuristic
        delete_ssid_rule_db(&db, "eduroam-2.4").unwrap();
        assert_eq!(get_rule_for_ssid(&db, "eduroam-2.4").unwrap(), None);
        assert!(is_ssid_classified(&db, "eduroam-2.4"));
        assert_eq!(
            resolve_network_profile(&db, Some("eduroam-2.4")),
            (NetworkProfile::Campus, None)
        );

        // Unrecognized home SSID must remain unclassified and fail closed to Campus (AUDIT-12)
        assert!(!is_auto_campus_ssid("Home_Living_Room_5G"));
        assert!(!is_ssid_classified(&db, "Home_Living_Room_5G"));
        assert_eq!(
            resolve_network_profile(&db, Some("Home_Living_Room_5G")),
            (NetworkProfile::Campus, None)
        );

        // Once explicitly saved as trusted, it becomes classified and resolves to Trusted
        save_ssid_rule(&db, "Home_Living_Room_5G", "trusted").unwrap();
        assert!(is_ssid_classified(&db, "Home_Living_Room_5G"));
        assert_eq!(
            resolve_network_profile(&db, Some("Home_Living_Room_5G")),
            (NetworkProfile::Trusted, None)
        );
    }

    #[test]
    fn same_ssid_network_event_restores_trusted_flag_and_keeps_campus_true() {
        let _sync_guard = crate::p2p::sync::global_sync_state_test_lock().blocking_lock();
        let (_dir, db) = make_test_db();
        save_ssid_rule(&db, "HomeFiber_5G", "trusted").unwrap();

        // 1. Trusted SSID: OS event fails closed to `true`, then same-SSID re-evaluation
        //    must clear `CURRENT_PROFILE_IS_CAMPUS` back to `false` even when SSID is unchanged.
        let mut last_ssid = Some("HomeFiber_5G".to_string());
        set_campus_stealth_flag(true);
        assert!(is_campus_stealth_active());

        let (profile, override_active, ssid_changed) =
            evaluate_network_change_event(&db, &mut last_ssid, Some("HomeFiber_5G"));
        assert_eq!(profile, NetworkProfile::Trusted);
        assert_eq!(override_active, None);
        assert!(!ssid_changed);
        assert!(
            !is_campus_stealth_active(),
            "same-SSID re-evaluation on Trusted Wi-Fi must clear fail-closed campus stealth flag"
        );

        // 2. Campus SSID: same-SSID re-evaluation must keep `CURRENT_PROFILE_IS_CAMPUS` as `true`.
        let mut last_campus_ssid = Some("eduroam".to_string());
        set_campus_stealth_flag(true);

        let (campus_profile, campus_override, campus_changed) =
            evaluate_network_change_event(&db, &mut last_campus_ssid, Some("eduroam"));
        assert_eq!(campus_profile, NetworkProfile::Campus);
        assert_eq!(campus_override, None);
        assert!(!campus_changed);
        assert!(
            is_campus_stealth_active(),
            "same-SSID re-evaluation on Campus Wi-Fi must keep campus stealth flag active"
        );
    }

    #[test]
    fn test_fail_closed_relay_only_addr_strips_ips_and_pins_eu_relay() {
        let peer_id = iroh::SecretKey::generate().public();
        let eu_relay: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        let fallback = fail_closed_relay_only_addr(peer_id);
        assert_eq!(fallback.id, peer_id);
        assert_eq!(fallback.ip_addrs().count(), 0);
        assert_eq!(
            fallback.relay_urls().cloned().collect::<Vec<_>>(),
            vec![eu_relay]
        );
    }

    #[tokio::test]
    async fn test_sanitize_endpoint_addr_async_strips_ips_in_campus_mode() {
        let (_dir, db) = make_test_db();
        db.set_setting("network_profile_override", "campus").unwrap();

        let secret = iroh::SecretKey::generate();
        let direct_ip: std::net::SocketAddr = "192.168.1.55:44444".parse().unwrap();
        let peer_relay: RelayUrl = "https://untrusted-peer.example.com/".parse().unwrap();
        let eu_relay: RelayUrl = crate::p2p::relay::EU_RELAY_URL.parse().unwrap();

        let raw_addr = EndpointAddr::from(secret.public())
            .with_ip_addr(direct_ip)
            .with_relay_url(peer_relay);

        let sanitized = sanitize_endpoint_addr_async(db, raw_addr, Vec::new()).await;
        assert_eq!(sanitized.id, secret.public());
        assert_eq!(sanitized.ip_addrs().count(), 0);
        assert_eq!(
            sanitized.relay_urls().cloned().collect::<Vec<_>>(),
            vec![eu_relay]
        );
    }
}
