//! Whether `NO_PROXY` sends a request directly: the matching of Go's
//! `net/http/httpproxy`. reqwest's own list reads several entries differently,
//! and every difference sends the token through the proxy.
//!
//! Where this program's URL parser and Go's read a host differently, both
//! readings are tried, so the doubt ends in a direct connection.

use std::net::IpAddr;

/// `written` is the coordinator URL as the operator spelled it, `url` what it
/// parsed to: `10.1` is a name in the first and `10.0.0.1` in the second.
pub(crate) fn excludes(list: &str, written: &str, url: &reqwest::Url) -> bool {
    let written = written_host_port(written);
    // Go compares ports as text, so `080` is not `80`.
    let port = written
        .map(|(_, port)| port.to_string())
        .filter(|port| !port.is_empty())
        .or_else(|| url.port_or_known_default().map(|p| p.to_string()))
        .unwrap_or_default();
    let parsed = url
        .host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']'));
    let mut hosts = written.map(|(host, _)| host).into_iter().chain(parsed);
    hosts.any(|host| {
        let ip = host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical());
        list.split(',')
            .map(|entry| entry.trim().to_lowercase())
            .any(|entry| entry_matches(&entry, host, &port, ip))
    })
}

/// The host, without brackets, and port of an absolute URL, otherwise untouched.
fn written_host_port(url: &str) -> Option<(&str, &str)> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port),
        _ => (authority, ""),
    };
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    Some((bare.unwrap_or(host), port))
}

/// One `NO_PROXY` entry, trimmed and lower-cased, against a host, which is
/// lower-case punycode where it came from the parsed URL. `ip` is set
/// when the host is an address, and then no name entry applies.
fn entry_matches(entry: &str, host: &str, port: &str, ip: Option<IpAddr>) -> bool {
    if entry == "*" {
        return true;
    }
    if let Some((network, length)) = parse_cidr(entry) {
        return ip.is_some_and(|ip| cidr_contains(network, length, ip));
    }
    let (name, wanted) = split_host_port(entry).unwrap_or((entry, ""));
    let port_applies = wanted.is_empty() || wanted == port;
    if let Ok(wanted) = name.parse::<IpAddr>() {
        return port_applies && ip == Some(wanted.to_canonical());
    }
    if name.is_empty() || ip.is_some() {
        return false;
    }
    let name = match name.strip_prefix('*') {
        Some(rest) if rest.starts_with('.') => rest,
        _ => name,
    };
    // `.x` covers the names under `x`; `x` covers `x` as well.
    let itself = !name.starts_with('.');
    let suffix = idna_ascii(&match itself {
        true => format!(".{name}"),
        false => name.to_string(),
    });
    port_applies && (host.ends_with(&suffix) || (itself && suffix.get(1..) == Some(host)))
}

/// The punycode form of a non-ASCII name; an unusable one stays as it is.
fn idna_ascii(name: &str) -> String {
    if name.is_ascii() {
        return name.to_string();
    }
    idna::domain_to_ascii(name).unwrap_or_else(|_| name.to_string())
}

/// `address/length`; the length may have leading zeros.
fn parse_cidr(entry: &str) -> Option<(IpAddr, u32)> {
    let (address, length) = entry.split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    if !length.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let length = length.parse().ok()?;
    (length <= bits(address).1).then_some((address, length))
}

/// An address as a number, and its width in bits.
fn bits(ip: IpAddr) -> (u128, u32) {
    match ip {
        IpAddr::V4(ip) => (u128::from(u32::from(ip)), 32),
        IpAddr::V6(ip) => (u128::from(ip), 128),
    }
}

/// Whether the network holds `ip`, which is already canonical. A network that
/// lies inside the IPv4-mapped range is an IPv4 network.
fn cidr_contains(network: IpAddr, length: u32, ip: IpAddr) -> bool {
    let mask = |width: u32, length: u32| u128::MAX.checked_shl(width - length).unwrap_or(0);
    let (mut address, mut width) = bits(network);
    let mut length = length;
    address &= mask(width, length);
    if width == 128 && address >> 32 == 0xffff {
        (address, width, length) = (address & 0xffff_ffff, 32, length - 96);
    }
    let (ip, ip_width) = bits(ip);
    ip_width == width && ip & mask(width, length) == address
}

/// `host:port` or `[ipv6]:port`, as Go's `net.SplitHostPort` reads them.
fn split_host_port(entry: &str) -> Option<(&str, &str)> {
    let (host, port) = entry.rsplit_once(':')?;
    match host.strip_prefix('[') {
        Some(inner) => Some((inner.strip_suffix(']')?, port)),
        None => (!host.contains(':')).then_some((host, port)),
    }
}
