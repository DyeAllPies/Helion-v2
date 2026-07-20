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
}

/// Requires an absolute http or https URL whose host is not an IP-literal
/// pointing at loopback/link-local/private/multicast/unspecified space
/// (issue #150: webhook registration is admin-gated, but delivery is
/// coordinator-initiated, so an SSRF guard is a defense-in-depth measure
/// against a compromised or over-trusted admin session — same trust tier
/// as the guard on #42's cluster-fetch outbound calls). Rejecting other
/// schemes (`file://`, etc.) keeps the delivery dispatcher from being used
/// as an arbitrary-protocol proxy.
///
/// Hostnames (not IP literals) are not resolved here — DNS can change
/// between validation and delivery (rebinding), so this is a
/// registration-time guard against the obvious IP-literal case, not a
/// complete SSRF defense. `cfg(test)` builds skip the IP check so unit
/// tests can point webhooks at a loopback test receiver.
pub fn validate_url(raw: &str) -> Result<(), ValidationError> {
    if raw.is_empty() {
        return Err(ValidationError::InvalidUrl("empty".to_string()));
    }
    let parsed = url::Url::parse(raw).map_err(|e| ValidationError::InvalidUrl(e.to_string()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ValidationError::InvalidUrl("scheme must be http or https".to_string()));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ValidationError::InvalidUrl("missing host".to_string()));
    }
    if !cfg!(test) {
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
    }
    Ok(())
}

/// Shared SSRF blocklist for admin-controlled outbound HTTP targets
/// (webhook delivery here, cluster-fetch in `helion-api::analytics_handlers`
/// for #42). Blocks loopback, link-local (including the
/// `169.254.169.254` cloud-metadata address), RFC1918/ULA private ranges,
/// multicast, and unspecified addresses. IPv4-mapped IPv6 addresses are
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
        assert_eq!(validate_url(""), Err(ValidationError::InvalidUrl("empty".to_string())));
    }

    #[test]
    fn rejects_non_http_scheme() {
        assert!(validate_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn rejects_no_topics() {
        assert_eq!(validate_topics(&[]), Err(ValidationError::NoTopics));
    }

    #[test]
    fn rejects_empty_topic() {
        assert_eq!(validate_topics(&["".to_string()]), Err(ValidationError::EmptyTopic));
    }

    #[test]
    fn rejects_empty_secret() {
        assert_eq!(validate_secret(""), Err(ValidationError::EmptySecret));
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
            "224.0.0.1",  // multicast
            "fc00::1",    // unique local
            "fe80::1",    // link-local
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
}
