//! Client-IP resolution behind reverse proxies, and the request
//! header hygiene the sidecar forwarder needs (security hardening,
//! audit H-1 / H-6).
//!
//! `X-Forwarded-For` is a list every proxy *appends* to, so only its
//! right end is written by infrastructure we control; the left end is
//! whatever the client sent. The client IP is therefore found by
//! walking the list **right to left**:
//!
//! - `TRUSTED_PROXIES` (comma-separated IPs and/or CIDRs, e.g.
//!   `10.0.0.0/8,100.64.0.0/10,203.0.113.7`): the header is honoured
//!   only when the direct peer is inside one of them, and the walk
//!   skips every hop that is also trusted. The first untrusted hop is
//!   the client.
//! - `TRUSTED_PROXY_HOPS=N` (N > 0): a fixed number of proxies sits in
//!   front of the app (e.g. Railway's edge = 1). The client is the
//!   N-th entry from the right. Used when the proxy addresses are not
//!   known in advance. It takes effect even when the peer is not in
//!   `TRUSTED_PROXIES`.
//! - Neither set: the header is ignored and the peer address is used.
//!
//! Every module resolves the IP through [`client_ip`] (re-exported as
//! `authn::client_ip`), so rate-limit keys and audit rows agree.

use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{header, request::Parts, HeaderMap, HeaderName},
};

/// One trusted network: an address plus a prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    /// Parse `a.b.c.d`, `a.b.c.d/n`, `::1` or `fd00::/8`. A bare
    /// address is a host route (/32 or /128).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (addr_part, prefix_part) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = addr_part.trim().parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_part {
            Some(p) => {
                let p: u8 = p.trim().parse().ok()?;
                if p > max {
                    return None;
                }
                p
            }
            None => max,
        };
        Some(Self { addr, prefix })
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        let ip = normalize(*ip);
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = mask_u32(self.prefix);
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = mask_u128(self.prefix);
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

fn mask_u32(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask_u128(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

/// `::ffff:a.b.c.d` (a v4 peer on a dual-stack socket) compares as v4.
fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// The parsed `TRUSTED_PROXIES` / `TRUSTED_PROXY_HOPS` settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    nets: Vec<IpNet>,
    hops: usize,
    /// Entries that did not parse — reported at boot, never trusted.
    invalid: Vec<String>,
}

impl TrustedProxies {
    /// Parse a comma-separated list of IPs/CIDRs plus a hop count.
    pub fn new(list: &str, hops: usize) -> Self {
        let mut nets = Vec::new();
        let mut invalid = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            match IpNet::parse(entry) {
                Some(net) => nets.push(net),
                None => invalid.push(entry.to_string()),
            }
        }
        Self {
            nets,
            hops,
            invalid,
        }
    }

    pub fn from_env() -> Self {
        let list = std::env::var("TRUSTED_PROXIES").unwrap_or_default();
        let hops = std::env::var("TRUSTED_PROXY_HOPS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        Self::new(&list, hops)
    }

    pub fn is_empty(&self) -> bool {
        self.nets.is_empty() && self.hops == 0
    }

    pub fn hops(&self) -> usize {
        self.hops
    }

    pub fn invalid_entries(&self) -> &[String] {
        &self.invalid
    }

    pub fn is_trusted(&self, ip: &IpAddr) -> bool {
        self.nets.iter().any(|n| n.contains(ip))
    }
}

/// All `X-Forwarded-For` values, flattened in order (several header
/// lines are one list, RFC 9110 §5.3).
fn xff_entries(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_hop(s: &str) -> Option<IpAddr> {
    // Tolerate `[v6]:port` and `v4:port` forms some proxies write.
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(normalize(ip));
    }
    if let Ok(sock) = s.parse::<SocketAddr>() {
        return Some(normalize(sock.ip()));
    }
    None
}

/// Resolve the client IP; see the module docs. `None` only when there
/// is no peer address (in-process test calls) and no trusted header.
pub fn resolve_client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trusted: &TrustedProxies,
) -> Option<IpAddr> {
    let peer_ip = peer.map(|p| normalize(p.ip()));
    let entries = xff_entries(headers);
    if entries.is_empty() {
        return peer_ip;
    }

    if trusted.hops > 0 && peer_ip.is_some() {
        // N proxies in front: the outermost one appended the real
        // client, which is the N-th entry from the right.
        let idx = entries.len().saturating_sub(trusted.hops);
        return parse_hop(&entries[idx]).or(peer_ip);
    }

    let peer_trusted = peer_ip.is_some_and(|ip| trusted.is_trusted(&ip));
    if !peer_trusted {
        return peer_ip;
    }
    let mut last_trusted = None;
    for raw in entries.iter().rev() {
        let Some(ip) = parse_hop(raw) else {
            // A garbage hop means everything left of it is client
            // controlled; fall back to the nearest trusted hop.
            return last_trusted.or(peer_ip);
        };
        if !trusted.is_trusted(&ip) {
            return Some(ip);
        }
        last_trusted = Some(ip);
    }
    // Every hop is one of ours: the leftmost is the best we know.
    last_trusted.or(peer_ip)
}

/// String form used by rate-limit keys and audit rows.
pub fn client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trusted: &TrustedProxies,
) -> Option<String> {
    resolve_client_ip(headers, peer, trusted).map(|ip| ip.to_string())
}

/// The direct TCP peer, when the server was started with connect
/// info. Never rejects a request (in-process test calls have none).
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerAddr(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerAddr {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(PeerAddr(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
        ))
    }
}

/// Hop-by-hop headers (RFC 9110 §7.6.1) that must never be forwarded,
/// plus the framing / forwarding headers the forwarder recomputes.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    // Not hop-by-hop in RFC 9110, but it negotiates the CLIENT's
    // connection (100-continue): the forwarder has already read the
    // whole body, so a forwarded `Expect` would make the sidecar wait
    // for a continue the client will never send.
    "expect",
];

/// True when `name` must not be copied to an upstream request:
/// hop-by-hop headers, any `Proxy-*` header, anything named in the
/// `Connection` header, `Host`, `Content-Length` (the body is
/// re-buffered, so reqwest sets the real length) and every
/// client-supplied forwarding header (they are re-set from the
/// verified client IP).
pub fn strip_from_upstream_request(name: &HeaderName, connection_listed: &[String]) -> bool {
    let n = name.as_str();
    HOP_BY_HOP.contains(&n)
        || n.starts_with("proxy-")
        || name == header::HOST
        || name == header::CONTENT_LENGTH
        || name == header::FORWARDED
        || n == "x-forwarded-for"
        || n == "x-forwarded-proto"
        || n == "x-forwarded-host"
        || n == "x-real-ip"
        || connection_listed.iter().any(|c| c == n)
}

/// Header names listed in `Connection` (lowercased).
pub fn connection_listed(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// True for response headers from the sidecar that must not be copied
/// to the client (framing is recomputed by hyper for the stream).
pub fn strip_from_downstream_response(name: &HeaderName, connection_listed: &[String]) -> bool {
    let n = name.as_str();
    HOP_BY_HOP.contains(&n)
        || n.starts_with("proxy-")
        || name == header::CONTENT_LENGTH
        || connection_listed.iter().any(|c| c == n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn hdrs(xff: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in xff {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn peer(s: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(s.parse().unwrap(), 5555))
    }

    #[test]
    fn cidr_parsing_and_matching() {
        let n = IpNet::parse("10.0.0.0/8").unwrap();
        assert!(n.contains(&"10.200.3.4".parse().unwrap()));
        assert!(!n.contains(&"11.0.0.1".parse().unwrap()));
        let host = IpNet::parse("203.0.113.7").unwrap();
        assert!(host.contains(&"203.0.113.7".parse().unwrap()));
        assert!(!host.contains(&"203.0.113.8".parse().unwrap()));
        let v6 = IpNet::parse("fd00::/8").unwrap();
        assert!(v6.contains(&"fd12::1".parse().unwrap()));
        assert!(IpNet::parse("10.0.0.0/33").is_none());
        assert!(IpNet::parse("nope").is_none());
        let all = IpNet::parse("0.0.0.0/0").unwrap();
        assert!(all.contains(&"8.8.8.8".parse().unwrap()));
        // v4-mapped v6 peers compare as v4
        assert!(n.contains(&"::ffff:10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn untrusted_peer_ignores_xff() {
        let t = TrustedProxies::new("10.0.0.0/8", 0);
        let ip = client_ip(&hdrs(&["1.2.3.4"]), peer("198.51.100.9"), &t);
        assert_eq!(ip.as_deref(), Some("198.51.100.9"));
    }

    #[test]
    fn no_config_ignores_xff() {
        let t = TrustedProxies::default();
        let ip = client_ip(&hdrs(&["1.2.3.4"]), peer("10.0.0.2"), &t);
        assert_eq!(ip.as_deref(), Some("10.0.0.2"));
        // and with no peer at all, the header is still not trusted
        assert_eq!(client_ip(&hdrs(&["1.2.3.4"]), None, &t), None);
    }

    #[test]
    fn rightmost_untrusted_wins_over_spoofed_left_entries() {
        let t = TrustedProxies::new("10.0.0.0/8, 172.16.0.0/12", 0);
        // client spoofed "6.6.6.6"; the edge appended the real client
        // 203.0.113.50; an inner proxy appended 172.16.0.4.
        let h = hdrs(&["6.6.6.6, 203.0.113.50, 172.16.0.4"]);
        let ip = client_ip(&h, peer("10.0.0.2"), &t);
        assert_eq!(ip.as_deref(), Some("203.0.113.50"));
        // multiple header lines are one list
        let h = hdrs(&["6.6.6.6", "203.0.113.50"]);
        assert_eq!(
            client_ip(&h, peer("10.0.0.2"), &t).as_deref(),
            Some("203.0.113.50")
        );
    }

    #[test]
    fn garbage_hop_does_not_let_left_side_through() {
        let t = TrustedProxies::new("10.0.0.0/8", 0);
        let h = hdrs(&["1.1.1.1, not-an-ip, 10.0.0.9"]);
        assert_eq!(
            client_ip(&h, peer("10.0.0.2"), &t).as_deref(),
            Some("10.0.0.9")
        );
    }

    #[test]
    fn hop_count_mode() {
        let t = TrustedProxies::new("", 1);
        let h = hdrs(&["6.6.6.6, 203.0.113.50"]);
        assert_eq!(
            client_ip(&h, peer("100.64.0.3"), &t).as_deref(),
            Some("203.0.113.50")
        );
        let t2 = TrustedProxies::new("", 2);
        assert_eq!(
            client_ip(&h, peer("100.64.0.3"), &t2).as_deref(),
            Some("6.6.6.6")
        );
        // more hops configured than entries: the leftmost entry
        let t5 = TrustedProxies::new("", 5);
        assert_eq!(
            client_ip(&h, peer("100.64.0.3"), &t5).as_deref(),
            Some("6.6.6.6")
        );
    }

    #[test]
    fn invalid_entries_are_reported_not_trusted() {
        let t = TrustedProxies::new("10.0.0.1, bogus, 10.0.0.0/99", 0);
        assert_eq!(t.invalid_entries().len(), 2);
        assert!(t.is_trusted(&"10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn hop_by_hop_stripping() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, X-Secret"),
        );
        let listed = connection_listed(&h);
        for name in [
            "connection",
            "transfer-encoding",
            "keep-alive",
            "te",
            "upgrade",
            "proxy-authorization",
            "proxy-foo",
            "x-forwarded-for",
            "x-real-ip",
            "forwarded",
            "content-length",
            "host",
            "x-secret",
        ] {
            let n = HeaderName::from_bytes(name.as_bytes()).unwrap();
            assert!(strip_from_upstream_request(&n, &listed), "{name}");
        }
        for name in ["authorization", "content-type", "accept", "user-agent"] {
            let n = HeaderName::from_bytes(name.as_bytes()).unwrap();
            assert!(!strip_from_upstream_request(&n, &listed), "{name}");
        }
    }
}
