//! Egress guards shared by the webhook delivery client and the federation
//! fetch client in `helion-api` (#176 F4, #222).

use crate::validate::is_blocked_target;

/// Resolver for the webhook and federation clients that drops every address
/// [`is_blocked_target`] blocks (#176 F4). reqwest resolves at connect time,
/// so this checks the address actually dialled, which also closes the
/// resolve-then-rebind gap. IP-literal hosts never reach a resolver and keep
/// their own check at the call site.
pub struct BlockedTargetFilterResolver;

pub const BLOCKED_TARGET_MSG: &str = "host resolves to a blocked network target";

impl reqwest::dns::Resolve for BlockedTargetFilterResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let allowed: Vec<std::net::SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| !is_blocked_target(addr.ip()))
                .collect();
            if allowed.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = BLOCKED_TARGET_MSG.into();
                return Err(err);
            }
            let addrs: reqwest::dns::Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

/// Text for a failed send. reqwest's `Display` for a send error is
/// `error sending request for url (<URL>)` and omits the source chain that
/// carries the resolver message, so the URL would reach the caller and the
/// fixed blocked-target message would not (#176 F4). Strip the URL and, when
/// the chain holds the resolver's fixed message, return exactly that.
pub fn send_error_text(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut parts = vec![e.to_string()];
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        let text = s.to_string();
        if text.contains(BLOCKED_TARGET_MSG) {
            return BLOCKED_TARGET_MSG.to_string();
        }
        parts.push(text);
        src = s.source();
    }
    parts.join(": ")
}

/// True when `raw` parses as a URL whose host is an IP literal that
/// [`is_blocked_target`] blocks. Hostnames and unparsable input are `false`;
/// hostnames are the resolver's job.
pub fn literal_host_blocked(raw: &str) -> bool {
    match url::Url::parse(raw).ok().as_ref().and_then(url::Url::host) {
        Some(url::Host::Ipv4(v4)) => is_blocked_target(v4.into()),
        Some(url::Host::Ipv6(v6)) => is_blocked_target(v6.into()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_host_blocked_reads_ip_literals_only() {
        for url in [
            "http://169.254.169.254/",
            "http://[::1]/",
            "http://100.64.0.1/",
        ] {
            assert!(literal_host_blocked(url), "{url} should be blocked");
        }
        for url in ["http://example.com/", "http://8.8.8.8/"] {
            assert!(!literal_host_blocked(url), "{url} should not be blocked");
        }
    }
}
