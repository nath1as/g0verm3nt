//! T4 SSRF Egress Guard: blocks loopback, RFC1918, link-local/metadata, CGNAT, and IPv6 ULA/mapped ranges.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EgressError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("disallowed URL scheme: {0}")]
    DisallowedScheme(String),
    #[error("blocked egress host: {0}")]
    BlockedHost(String),
    #[error("blocked egress IP address: {0}")]
    BlockedIp(IpAddr),
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || is_cgnat
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    let is_ula = (first & 0xfe00) == 0xfc00;
    let is_link_local = (first & 0xffc0) == 0xfe80;
    ip.is_loopback() || ip.is_unspecified() || is_ula || is_link_local || ip.is_multicast()
}

/// Validates that `ip` is a routable public address (blocking private, loopback, metadata, CGNAT, ULA, and mapped variants).
pub fn validate_egress_ip(ip: IpAddr) -> Result<(), EgressError> {
    match ip {
        IpAddr::V4(v4) => {
            if is_blocked_ipv4(v4) {
                Err(EgressError::BlockedIp(ip))
            } else {
                Ok(())
            }
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return validate_egress_ip(IpAddr::V4(mapped));
            }
            if is_blocked_ipv6(v6) {
                Err(EgressError::BlockedIp(ip))
            } else {
                Ok(())
            }
        }
    }
}

/// Validates an outbound HTTP/HTTPS URL against SSRF targets.
pub fn validate_egress_url(url: &str, allow_loopback: bool) -> Result<(), EgressError> {
    let trimmed = url.trim();
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return Err(EgressError::InvalidUrl("missing scheme".to_string()));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(EgressError::DisallowedScheme(scheme));
    }

    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(EgressError::InvalidUrl("empty authority".to_string()));
    }

    // Strip optional userinfo (`user:pass@host`) so `https://ok@127.0.0.1` cannot trick parsing.
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };

    let host_raw = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((inside, tail)) = after_open.split_once(']') else {
            return Err(EgressError::InvalidUrl("unclosed IPv6 bracket".to_string()));
        };
        if !tail.is_empty() {
            let Some(port_str) = tail.strip_prefix(':') else {
                return Err(EgressError::InvalidUrl("invalid port after IPv6 host".to_string()));
            };
            if port_str.parse::<u16>().is_err() {
                return Err(EgressError::InvalidUrl("invalid port number".to_string()));
            }
        }
        if inside.contains('%') {
            return Err(EgressError::BlockedHost(inside.to_string()));
        }
        inside
    } else if let Some((h, port_str)) = host_port.split_once(':') {
        if port_str.parse::<u16>().is_err() {
            return Err(EgressError::InvalidUrl("invalid port number".to_string()));
        }
        h
    } else {
        host_port
    };

    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err(EgressError::InvalidUrl("empty host".to_string()));
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        let is_loopback = match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
        if allow_loopback && is_loopback {
            return Ok(());
        }
        return validate_egress_ip(ip);
    }

    if host == "localhost" || host.ends_with(".localhost") {
        if allow_loopback && host == "localhost" {
            return Ok(());
        }
        return Err(EgressError::BlockedHost(host));
    }

    if host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
        || host == "metadata"
        || host == "instance-data"
    {
        return Err(EgressError::BlockedHost(host));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_all_required_private_and_metadata_ips() {
        let blocked = [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ];
        for ip_s in blocked {
            let ip: IpAddr = ip_s.parse().unwrap();
            assert!(
                validate_egress_ip(ip).is_err(),
                "expected {ip_s} to be blocked"
            );
        }
    }

    #[test]
    fn blocks_ssrf_urls_and_allows_public_urls() {
        let blocked_urls = [
            "http://127.0.0.1/",
            "http://[::1]:8080/health",
            "http://localhost/",
            "http://metadata.google.internal/",
            "https://foo.local/bar",
            "https://secret.internal/api",
            "https://ok@169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
        ];
        for url in blocked_urls {
            assert!(
                validate_egress_url(url, false).is_err(),
                "expected {url} to be blocked"
            );
        }

        assert!(validate_egress_url("http://127.0.0.1:8085/", true).is_ok());
        assert!(validate_egress_url("http://localhost:8085/", true).is_ok());
        assert!(validate_egress_url("https://api.anthropic.com", false).is_ok());
        assert!(validate_egress_url("https://93.184.216.34/v1", false).is_ok());
    }
}
