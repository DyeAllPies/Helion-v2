//! Boundary validation, ported from `internal/webhooks/webhooks.go`'s
//! `ValidateURL`/`ValidateTopics`.

use std::net::IpAddr;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("webhooks: invalid url: {0}")]
    InvalidUrl(String),
    #[error("webhooks: at least one topic is required")]
    NoTopics,
    #[error("webhooks: empty topic")]
    EmptyTopic,
    #[error("webhooks: secret is required")]
    EmptySecret,
    #[error("webhooks: secret must be at least 32 bytes, got {0}")]
    SecretTooShort(usize),
}

/// Minimum HMAC-SHA256 secret length in bytes (a 256-bit key keeps the
/// signature at full strength against Grover's algorithm).
pub const MIN_SECRET_BYTES: usize = 32;

/// Requires an absolute http or https URL whose host is not an IP-literal
/// pointing at loopback/link-local/private/multicast/unspecified space
/// (issue #150: webhook registration is admin-gated, but delivery is
/// coordinator-initiated, so an SSRF guard is a defense-in-depth measure
/// against a compromised or over-trusted admin session — same trust tier
/// as the guard on #42's cluster-fetch outbound calls). Rejecting other
/// schemes (`file://`, etc.) keeps the delivery dispatcher from being used
/// as an arbitrary-protocol proxy.
///
/// Registration checks only IP-literal hosts. Hostnames are not resolved
/// here — DNS can change between validation and delivery (rebinding). The
/// address actually dialled is checked at connection time by
/// `BlockedTargetFilterResolver` on the delivery client, IP-literal hosts are
/// re-checked at delivery in `Dispatcher::deliver_once`, and redirects are
/// not followed.
pub fn validate_url(raw: &str) -> Result<(), ValidationError> {
    if raw.is_empty() {
        return Err(ValidationError::InvalidUrl("empty".to_string()));
    }
    let parsed = url::Url::parse(raw).map_err(|e| ValidationError::InvalidUrl(e.to_string()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ValidationError::InvalidUrl(
            "scheme must be http or https".to_string(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ValidationError::InvalidUrl("missing host".to_string()));
    }
    let blocked = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => is_blocked_target(IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => is_blocked_target(IpAddr::V6(v6)),
        _ => false,
    };
    if blocked {
        return Err(ValidationError::InvalidUrl(
            "host resolves to a loopback, link-local, private, or multicast address".to_string(),
        ));
    }
    Ok(())
}

/// Shared SSRF blocklist for admin-controlled outbound HTTP targets
/// (webhook delivery here, cluster-fetch in `helion-api::analytics_handlers`
/// for #42). Blocks loopback, link-local (including the
/// `169.254.169.254` cloud-metadata address), RFC1918/ULA private ranges,
/// 100.64.0.0/10 shared address space (CGNAT), multicast, and unspecified
/// addresses. IPv4-mapped IPv6 addresses are
/// unwrapped first so `::ffff:127.0.0.1` doesn't bypass the IPv4 checks.
pub fn is_blocked_target(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(mapped) => mapped,
            None => {
                return v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || v6.is_unicast_link_local()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00; // fc00::/7 (unique local)
            }
        },
    };
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64) // 100.64.0.0/10 shared address space (CGNAT)
}

/// Requires at least one non-empty topic pattern. Patterns follow the same
/// glob rules as `helion_events::EventBus::subscribe` (`"job.*"`, `"*"`, or
/// an exact topic).
pub fn validate_topics(topics: &[String]) -> Result<(), ValidationError> {
    if topics.is_empty() {
        return Err(ValidationError::NoTopics);
    }
    if topics.iter().any(String::is_empty) {
        return Err(ValidationError::EmptyTopic);
    }
    Ok(())
}

pub fn validate_secret(secret: &str) -> Result<(), ValidationError> {
    if secret.is_empty() {
        return Err(ValidationError::EmptySecret);
    }
    if secret.len() < MIN_SECRET_BYTES {
        return Err(ValidationError::SecretTooShort(secret.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_https_url() {
        assert!(validate_url("https://example.com/hook").is_ok());
    }

    #[test]
    fn rejects_empty_url() {
        assert_eq!(
            validate_url(""),
            Err(ValidationError::InvalidUrl("empty".to_string()))
        );
    }

    #[test]
    fn rejects_non_http_scheme() {
        assert!(validate_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn rejects_blocked_ip_literal_hosts() {
        for url in [
            "http://127.0.0.1/hook",
            "http://169.254.169.254/",
            "http://[::1]/",
        ] {
            assert_eq!(
                validate_url(url),
                Err(ValidationError::InvalidUrl(
                    "host resolves to a loopback, link-local, private, or multicast address"
                        .to_string()
                )),
                "{url}"
            );
        }
    }

    #[test]
    fn rejects_no_topics() {
        assert_eq!(validate_topics(&[]), Err(ValidationError::NoTopics));
    }

    #[test]
    fn rejects_empty_topic() {
        assert_eq!(
            validate_topics(&["".to_string()]),
            Err(ValidationError::EmptyTopic)
        );
    }

    #[test]
    fn rejects_empty_secret() {
        assert_eq!(validate_secret(""), Err(ValidationError::EmptySecret));
    }

    #[test]
    fn accepts_32_byte_secret() {
        assert_eq!(validate_secret(&"a".repeat(32)), Ok(()));
        assert_eq!(validate_secret(&"a".repeat(64)), Ok(()));
    }

    #[test]
    fn rejects_31_byte_secret() {
        assert_eq!(
            validate_secret(&"a".repeat(31)),
            Err(ValidationError::SecretTooShort(31))
        );
        assert_eq!(
            validate_secret("shh"),
            Err(ValidationError::SecretTooShort(3))
        );
    }

    #[test]
    fn secret_length_counts_bytes_not_chars() {
        // 16 two-byte chars = 32 bytes: accepted.
        assert_eq!(validate_secret(&"\u{e9}".repeat(16)), Ok(()));
        // 15 two-byte chars + 1 ASCII = 31 bytes (16 chars): rejected.
        let s = format!("{}a", "\u{e9}".repeat(15));
        assert_eq!(s.chars().count(), 16);
        assert_eq!(
            validate_secret(&s),
            Err(ValidationError::SecretTooShort(31))
        );
    }

    #[test]
    fn blocks_loopback_link_local_private_and_metadata_targets() {
        for addr in [
            "127.0.0.1",
            "127.53.0.1",
            "::1",
            "169.254.169.254", // cloud metadata endpoint
            "169.254.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "0.0.0.0",
            "224.0.0.1",        // multicast
            "fc00::1",          // unique local
            "fe80::1",          // link-local
            "::ffff:127.0.0.1", // IPv4-mapped loopback
        ] {
            let ip: std::net::IpAddr = addr.parse().unwrap();
            assert!(is_blocked_target(ip), "{addr} should be blocked");
        }
    }

    #[test]
    fn allows_public_targets() {
        for addr in ["93.184.216.34", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: std::net::IpAddr = addr.parse().unwrap();
            assert!(!is_blocked_target(ip), "{addr} should not be blocked");
        }
    }

    #[test]
    fn blocks_shared_address_space_edges() {
        for addr in ["100.64.0.1", "100.127.255.254", "::ffff:100.64.0.1"] {
            let ip: std::net::IpAddr = addr.parse().unwrap();
            assert!(is_blocked_target(ip), "{addr} should be blocked");
        }
        for addr in ["100.63.255.255", "100.128.0.1"] {
            let ip: std::net::IpAddr = addr.parse().unwrap();
            assert!(!is_blocked_target(ip), "{addr} should not be blocked");
        }
    }
}
