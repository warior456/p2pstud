// src-tauri/src/p2p/relay.rs
// Helpers for building the RelayMode configuration used by the Iroh node.
// Default relay connects to Number 0's official global relay pool with automatic lowest-latency selection (EU: euc1-1).

use iroh::{RelayMode, RelayUrl};

/// Default Iroh public relay — Western Europe (EU) relay on Iroh 1.4 infrastructure.
pub const DEFAULT_RELAY_URL: &str = "https://euc1-1.relay.n0.iroh.link/";

/// European primary public relay on Iroh 1.4 infrastructure.
pub const EU_RELAY_URL: &str = "https://euc1-1.relay.n0.iroh.link/";

/// Returns true if `ip` belongs to a loopback, private, link-local, unspecified,
/// broadcast, multicast, documentation, CGNAT, this-network, benchmark, ULA, or site-local range.
pub fn is_restricted_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
            let is_this_net = o[0] == 0;
            let is_benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
            let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let is_reserved_future = o[0] >= 240;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || is_cgnat
                || is_this_net
                || is_benchmark
                || is_ietf_protocol
                || is_reserved_future
        }
        std::net::IpAddr::V6(v6) => {
            let segs = v6.segments();
            let seg0 = segs[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_site_local = (seg0 & 0xffc0) == 0xfec0;
            let is_doc_v6 = seg0 == 0x2001 && segs[1] == 0x0db8;
            let is_teredo = seg0 == 0x2001 && segs[1] == 0x0000;
            let is_6to4 = seg0 == 0x2002;
            let is_nat64 = seg0 == 0x0064 && segs[1] == 0xff9b && segs[2..6].iter().all(|&s| s == 0);
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
                || is_site_local
                || is_doc_v6
                || is_teredo
                || is_6to4
                || is_nat64
            {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_restricted_ip(std::net::IpAddr::V4(v4));
            }
            false
        }
    }
}

/// Validate that a user-configured remote URL uses `https://` on port 443 and does not target
/// loopback, link-local, RFC1918 private, CGNAT, or local-only hostnames (AUDIT-45).
pub fn validate_https_remote_url(url_str: &str) -> anyhow::Result<url::Url> {
    let trimmed = url_str.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("invalid URL '{}': {}", trimmed, e))?;

    if parsed.scheme() != "https" {
        anyhow::bail!("URL must use https:// scheme (cleartext HTTP is not permitted)");
    }

    if let Some(port) = parsed.port() {
        if port != 443 {
            anyhow::bail!("URL port {} is not permitted (only port 443 is allowed)", port);
        }
    }

    let Some(host) = parsed.host() else {
        anyhow::bail!("URL must include a valid host");
    };

    match host {
        url::Host::Domain(d) => {
            let lower = d.to_ascii_lowercase();
            let clean = lower.trim_end_matches('.');
            if clean.is_empty()
                || clean == "localhost"
                || clean.ends_with(".localhost")
                || clean.ends_with(".local")
                || clean.ends_with(".internal")
            {
                anyhow::bail!("URL host '{}' is not permitted (local/internal host)", d);
            }
        }
        url::Host::Ipv4(ip) => {
            if is_restricted_ip(std::net::IpAddr::V4(ip)) {
                anyhow::bail!("URL IPv4 host '{}' is a restricted/private address", ip);
            }
        }
        url::Host::Ipv6(ip) => {
            if is_restricted_ip(std::net::IpAddr::V6(ip)) {
                anyhow::bail!("URL IPv6 host '{}' is a restricted/private address", ip);
            }
        }
    }

    Ok(parsed)
}

/// Parse a single relay URL string into an `iroh::RelayUrl`.
/// Migrates obsolete Iroh 0.x URLs (e.g. `euw1-1.relay.iroh.network`) to the active Iroh 1.4 endpoint.
pub fn parse_relay_url(url_str: &str) -> anyhow::Result<RelayUrl> {
    let trimmed = url_str.trim();
    let s = if trimmed.is_empty()
        || trimmed.contains("iroh.network")
        || trimmed.contains("use1-1.relay")
        || trimmed.contains("euw1-1")
    {
        DEFAULT_RELAY_URL
    } else {
        trimmed
    };
    validate_https_remote_url(s)?;
    s.parse::<RelayUrl>()
        .map_err(|e| anyhow::anyhow!("invalid relay URL '{}': {}", s, e))
}

/// Build appropriate RelayMode based on configuration.
/// Defaults to `RelayMode::Default` (Number 0's full anycast relay map including EU, US, AP)
/// for automatic lowest-latency holepunching and fallback connectivity.
pub fn build_relay_mode(configured: &str) -> (RelayMode, String) {
    let trimmed = configured.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("global")
    {
        return (RelayMode::Default, "Default Global Pool (Lowest Latency)".to_string());
    }

    if trimmed.eq_ignore_ascii_case("eu") || trimmed.contains("euw1-1") || trimmed.contains("euc1-1") {
        return match parse_relay_url(EU_RELAY_URL) {
            Ok(url) => (RelayMode::Custom(iroh::RelayMap::from(url)), EU_RELAY_URL.to_string()),
            Err(_) => (RelayMode::Default, "Default Global Pool (Lowest Latency)".to_string()),
        };
    }

    match parse_relay_url(trimmed) {
        Ok(url) => (RelayMode::Custom(iroh::RelayMap::from(url)), trimmed.to_string()),
        Err(e) => {
            tracing::warn!("Failed to parse custom relay URL '{}': {}. Falling back to RelayMode::Default.", trimmed, e);
            (RelayMode::Default, "Default Global Pool (Lowest Latency)".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_45_validate_https_remote_url_rejects_http_and_private_hosts() {
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link/").is_ok());
        assert!(validate_https_remote_url("http://euc1-1.relay.n0.iroh.link/").is_err());
        assert!(validate_https_remote_url("https://localhost/relay").is_err());
        assert!(validate_https_remote_url("https://127.0.0.1/relay").is_err());
        assert!(validate_https_remote_url("https://10.0.0.1/relay").is_err());
        assert!(validate_https_remote_url("https://192.168.1.1/relay").is_err());
        assert!(validate_https_remote_url("https://169.254.169.254/latest").is_err());
        assert!(validate_https_remote_url("https://[::1]/relay").is_err());
        assert!(validate_https_remote_url("https://[fe80::1]/relay").is_err());
    }

    #[test]
    fn validate_https_remote_url_rejects_cgnat_ipv4_mapped_ula_and_local_domains() {
        // CGNAT 100.64.0.0/10 rejected; adjacent public IPs allowed.
        assert!(validate_https_remote_url("https://100.64.0.1/relay").is_err());
        assert!(validate_https_remote_url("https://100.127.255.254/relay").is_err());
        assert!(validate_https_remote_url("https://100.63.255.254/relay").is_ok());
        assert!(validate_https_remote_url("https://100.128.0.1/relay").is_ok());

        // IPv4-mapped IPv6 addresses targeting private, loopback, link-local, or CGNAT ranges.
        assert!(validate_https_remote_url("https://[::ffff:127.0.0.1]/relay").is_err());
        assert!(validate_https_remote_url("https://[::ffff:10.0.0.1]/relay").is_err());
        assert!(validate_https_remote_url("https://[::ffff:192.168.1.10]/relay").is_err());
        assert!(validate_https_remote_url("https://[::ffff:169.254.169.254]/relay").is_err());
        assert!(validate_https_remote_url("https://[::ffff:100.64.0.5]/relay").is_err());
        assert!(validate_https_remote_url("https://[::ffff:1.1.1.1]/relay").is_ok());

        // IPv6 ULA (fc00::/7), unspecified, and multicast.
        assert!(validate_https_remote_url("https://[fc00::1]/relay").is_err());
        assert!(validate_https_remote_url("https://[fd12:3456:789a::1]/relay").is_err());
        assert!(validate_https_remote_url("https://[::]/relay").is_err());
        assert!(validate_https_remote_url("https://[ff02::1]/relay").is_err());

        // Local/internal domains (including uppercase and trailing dots).
        assert!(validate_https_remote_url("https://relay.local/").is_err());
        assert!(validate_https_remote_url("https://Relay.LOCAL./").is_err());
        assert!(validate_https_remote_url("https://relay.internal/").is_err());
        assert!(validate_https_remote_url("https://service.internal./").is_err());
        assert!(validate_https_remote_url("https://sub.localhost/").is_err());
        assert!(validate_https_remote_url("https://LOCALHOST./").is_err());
    }

    #[test]
    fn parse_relay_url_migrates_empty_and_legacy_urls_and_rejects_private() {
        // Empty / whitespace inputs migrate to DEFAULT_RELAY_URL.
        assert_eq!(parse_relay_url("").unwrap().as_str(), DEFAULT_RELAY_URL);
        assert_eq!(parse_relay_url("   ").unwrap().as_str(), DEFAULT_RELAY_URL);

        // Obsolete Iroh 0.x domains migrate to DEFAULT_RELAY_URL.
        for legacy in [
            "https://euw1-1.relay.iroh.network/",
            "https://use1-1.relay.iroh.network/",
            "https://use1-1.relay.n0.iroh.link/",
            "https://euw1-1.relay.n0.iroh.link/",
        ] {
            assert_eq!(
                parse_relay_url(legacy).unwrap().as_str(),
                DEFAULT_RELAY_URL,
                "expected legacy URL '{legacy}' to migrate to DEFAULT_RELAY_URL"
            );
        }

        // Valid custom HTTPS URL is preserved.
        assert_eq!(
            parse_relay_url("  https://relay.example.com/  ").unwrap().as_str(),
            "https://relay.example.com/"
        );

        // Private, local, and cleartext HTTP URLs are rejected.
        assert!(parse_relay_url("http://relay.example.com/").is_err());
        assert!(parse_relay_url("https://127.0.0.1/").is_err());
        assert!(parse_relay_url("https://10.0.0.5/").is_err());
        assert!(parse_relay_url("https://100.64.1.2/").is_err());
        assert!(parse_relay_url("https://relay.local/").is_err());
    }

    #[test]
    fn build_relay_mode_handles_default_eu_custom_and_invalid_fallbacks() {
        // Default / global / empty inputs select RelayMode::Default.
        for input in ["", "  ", "default", "DEFAULT", "global", "Global"] {
            let (mode, label) = build_relay_mode(input);
            assert!(
                matches!(mode, RelayMode::Default),
                "expected RelayMode::Default for '{input}'"
            );
            assert_eq!(label, "Default Global Pool (Lowest Latency)");
        }

        // EU shorthand and EU relay hostnames select RelayMode::Custom with EU_RELAY_URL.
        for input in [
            "eu",
            "EU",
            "https://euw1-1.relay.iroh.network/",
            "https://euc1-1.relay.n0.iroh.link/",
        ] {
            let (mode, label) = build_relay_mode(input);
            assert!(
                matches!(mode, RelayMode::Custom(_)),
                "expected RelayMode::Custom for '{input}'"
            );
            assert_eq!(label, EU_RELAY_URL);
        }

        // Valid custom HTTPS relay URL selects RelayMode::Custom with trimmed label.
        let (mode, label) = build_relay_mode("  https://relay.example.com/  ");
        assert!(matches!(mode, RelayMode::Custom(_)));
        assert_eq!(label, "https://relay.example.com/");

        // Invalid or rejected URLs fall back cleanly to RelayMode::Default.
        for invalid in [
            "not-a-valid-url",
            "http://relay.example.com/",
            "https://127.0.0.1/relay",
            "https://relay.internal/",
        ] {
            let (mode, label) = build_relay_mode(invalid);
            assert!(
                matches!(mode, RelayMode::Default),
                "expected fallback to RelayMode::Default for '{invalid}'"
            );
            assert_eq!(label, "Default Global Pool (Lowest Latency)");
        }
    }

    #[test]
    fn vuln_04_port_443_lock_and_expanded_ip_denylist() {
        use std::net::IpAddr;

        // Only port 443 allowed on https:// URLs.
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link/").is_ok());
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link:443/").is_ok());
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link:8443/").is_err());
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link:80/").is_err());
        assert!(validate_https_remote_url("https://euc1-1.relay.n0.iroh.link:12345/").is_err());

        // Expanded IPv4/IPv6 restricted ranges.
        for blocked in [
            "0.1.2.3",
            "198.18.0.1",
            "198.19.255.254",
            "100.64.0.1",
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "fec0::1",
            "fc00::1",
            "fe80::1",
            "::ffff:198.18.0.1",
            "::ffff:0.1.2.3",
            "::ffff:100.64.0.5",
            "192.0.0.1",
            "240.0.0.1",
            "2001:db8::1",
            "2001:0000::1",
            "2002:c0a8:0101::1",
            "64:ff9b::127.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_restricted_ip(ip), "expected {blocked} to be restricted");
        }

        // Public IPv4/IPv6 remain allowed.
        for allowed in ["1.1.1.1", "8.8.8.8", "198.17.255.254", "198.20.0.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_restricted_ip(ip), "expected {allowed} to be allowed");
        }
    }
}
