use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Once;

use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::SharedState;

/// Trusted proxy hops when `server.client_ip.trusted_hops` is unset and the
/// connection comes from an internal address: one proxy (an ingress or load
/// balancer) on the same network appends the client to `x-forwarded-for`
pub const DEFAULT_TRUSTED_HOPS: usize = 1;

/// Logged at startup when rate limiting is on and `trusted_hops` is unset.
///
/// The unset default trusts a private peer to have written the right-most
/// entry, which only holds when that peer is an HTTP proxy. An L4 hop that
/// rewrites the source address (a Kubernetes Service, docker-proxy, a TCP
/// load balancer on a private network) or a client on the same network
/// leaves the client writing that entry itself.
pub const UNSET_HOPS_WARNING: &str = "server.client_ip.trusted_hops is unset, so one X-Forwarded-For hop is \
     trusted for connections from private addresses. Count only HTTP proxies that set or append \
     X-Forwarded-For. If a load balancer, NAT or Kubernetes Service hands Lattice a private source \
     address, or clients share its network, set trusted_hops explicitly (0 when no such proxy exists)";

/// Warns once when requests arrive without a socket peer
static NO_PEER_WARNING: Once = Once::new();

/// Proxy hops to trust for one request.
///
/// A configured `trusted_hops` is always used. When it is unset, one hop is
/// trusted only if the socket peer is a private, loopback, link-local or
/// shared (CGNAT) address, the way a proxy on the same network connects. A
/// peer on a public address is treated as the client itself, so a client
/// reaching an exposed listener cannot choose its key with a forged header.
/// A private peer is not proof of an HTTP proxy, which is why an unset value
/// logs [`UNSET_HOPS_WARNING`] at startup.
pub const fn trusted_hops_for(configured: Option<usize>, peer: Option<IpAddr>) -> usize {
    match (configured, peer) {
        (Some(hops), _) => hops,
        (None, Some(peer)) if !is_internal(peer) => 0,
        (None, _) => DEFAULT_TRUSTED_HOPS,
    }
}

/// Whether an address belongs to a private network rather than the internet
const fn is_internal(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // 100.64.0.0/10, shared address space used by CGNAT and some
            // cluster networks
            let shared = a == 100 && (b & 0xc0) == 64;
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || shared
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Find the client address behind `trusted_hops` proxies.
///
/// The socket peer is hop 0 and `x-forwarded-for` is counted back from it,
/// so the client is the entry `trusted_hops` positions from the right. Entries
/// left of that were written by the client or an untrusted proxy and are
/// never decoded. When the header has fewer entries than `trusted_hops`, the
/// left-most entry present is used. `0` hops, a missing header, or a chosen
/// entry that is not an IP address all fall back to the socket peer. An IPv4
/// address written as IPv6 (`::ffff:192.0.2.1`) is returned as IPv4.
pub fn client_ip(headers: &HeaderMap, peer: Option<IpAddr>, trusted_hops: usize) -> Option<IpAddr> {
    let peer = peer.map(|ip| ip.to_canonical());
    if trusted_hops == 0 {
        return peer;
    }

    // walk entries right to left on the raw bytes, across every header line
    // (a proxy may add its own line instead of appending), so bytes a client
    // wrote further left can never fail the read
    let mut chosen = None;
    let mut remaining = trusted_hops;
    'lines: for value in headers.get_all("x-forwarded-for").iter().rev() {
        for entry in value.as_bytes().rsplit(|&byte| byte == b',') {
            chosen = Some(entry);
            remaining -= 1;
            if remaining == 0 {
                break 'lines;
            }
        }
    }

    chosen
        .and_then(|entry| std::str::from_utf8(entry).ok())
        .and_then(parse_ip)
        .or(peer)
}

/// Parse a forwarded entry: a bare address, one with a port (`1.2.3.4:5678`,
/// `[::1]:80`), a bracketed IPv6 address, or one with a zone id (`fe80::1%eth0`)
fn parse_ip(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let ip = entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|addr| addr.ip()))
        .or_else(|| {
            let bare = entry
                .strip_prefix('[')
                .and_then(|inner| inner.strip_suffix(']'))
                .unwrap_or(entry);
            let address = bare.split_once('%').map_or(bare, |(address, _zone)| address);
            address.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
        })?;
    Some(ip.to_canonical())
}

/// The rate limit bucket for a client address.
///
/// An IPv6 client is usually handed a whole /64, so keying each address apart
/// would give one client endless fresh buckets: an IPv6 address counts as its
/// /64 (`2001:db8:abcd:12::/64`). IPv4 addresses count as themselves.
pub fn rate_limit_address(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let network = Ipv6Addr::from(v6.to_bits() & (u128::MAX << 64));
            format!("{network}/64")
        }
    }
}

/// Rate limiting middleware.
///
/// Key the limiter on the client address (see [`client_ip`]) and return 429
/// Too Many Requests when the limit is exceeded. Fail open if the rate limiter
/// encounters an error.
pub async fn rate_limit(State(shared): State<SharedState>, request: Request<Body>, next: Next) -> Response {
    let state = shared.load_full();

    let Some(limiter) = &state.rate_limiter else {
        return next.run(request).await;
    };

    let Some((max_requests, window_seconds)) = state.rate_limit_defaults else {
        return next.run(request).await;
    };

    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    if peer.is_none() {
        NO_PEER_WARNING.call_once(|| {
            tracing::warn!(
                "rate limiter sees no socket peer: serve the router with \
                 into_make_service_with_connect_info::<SocketAddr>(), or requests \
                 without a forwarded address share one bucket"
            );
        });
    }
    let configured = state.config.server.client_ip.as_ref().and_then(|c| c.trusted_hops);
    let trusted_hops = trusted_hops_for(configured, peer);

    // "unknown" only when neither a forwarded entry nor a socket peer exists,
    // which a served listener never produces
    let key =
        client_ip(request.headers(), peer, trusted_hops).map_or_else(|| "unknown".to_string(), rate_limit_address);

    match limiter.check(&key, max_requests, window_seconds).await {
        Ok(result) if result.allowed => next.run(request).await,
        Ok(result) => {
            lattice_telemetry::prometheus::record_rate_limit_rejected();
            let body = serde_json::json!({
                "errors": [{
                    "message": format!(
                        "rate limit exceeded: {} requests per window, retry after {}s",
                        result.limit,
                        result.reset_after,
                    )
                }]
            });

            (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response()
        }
        Err(e) => {
            // Fail open: rate limiter errors should not block requests.
            tracing::warn!(error = %e, "rate limiter error, allowing request");
            next.run(request).await
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    const PEER: &str = "10.0.0.2";

    fn peer() -> IpAddr {
        PEER.parse().unwrap()
    }

    fn forwarded(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    fn key(values: &[&str], hops: usize) -> Option<String> {
        client_ip(&forwarded(values), Some(peer()), hops).map(|ip| ip.to_string())
    }

    #[test]
    fn default_trusts_one_hop() {
        assert_eq!(DEFAULT_TRUSTED_HOPS, 1);
    }

    #[test]
    fn one_hop_reads_right_most_entry() {
        assert_eq!(key(&["203.0.113.7"], 1).as_deref(), Some("203.0.113.7"));
        assert_eq!(key(&["1.2.3.4, 203.0.113.7"], 1).as_deref(), Some("203.0.113.7"));
    }

    #[test]
    fn hops_count_back_from_the_socket_peer() {
        let chain = ["1.2.3.4, 203.0.113.7, 10.0.0.9"];
        assert_eq!(key(&chain, 1).as_deref(), Some("10.0.0.9"));
        assert_eq!(key(&chain, 2).as_deref(), Some("203.0.113.7"));
        assert_eq!(key(&chain, 3).as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn more_hops_than_entries_uses_left_most_entry() {
        assert_eq!(key(&["203.0.113.7, 10.0.0.9"], 5).as_deref(), Some("203.0.113.7"));
    }

    #[test]
    fn zero_hops_uses_socket_peer() {
        assert_eq!(key(&["203.0.113.7"], 0).as_deref(), Some(PEER));
    }

    #[test]
    fn missing_header_uses_socket_peer() {
        assert_eq!(key(&[], 1).as_deref(), Some(PEER));
    }

    #[test]
    fn malformed_entry_uses_socket_peer() {
        assert_eq!(key(&["not-an-ip"], 1).as_deref(), Some(PEER));
        assert_eq!(key(&[""], 1).as_deref(), Some(PEER));
        assert_eq!(key(&["203.0.113.7, "], 1).as_deref(), Some(PEER));
    }

    #[test]
    fn non_utf8_header_uses_socket_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_bytes(b"203.0.113.7\xff").unwrap());
        assert_eq!(client_ip(&headers, Some(peer()), 1), Some(peer()));
    }

    #[test]
    fn entries_with_ports_are_parsed() {
        assert_eq!(key(&["203.0.113.7:5678"], 1).as_deref(), Some("203.0.113.7"));
        assert_eq!(key(&["[2001:db8::1]:443"], 1).as_deref(), Some("2001:db8::1"));
        assert_eq!(key(&["2001:db8::1"], 1).as_deref(), Some("2001:db8::1"));
    }

    #[test]
    fn multiple_header_lines_read_as_one_list() {
        assert_eq!(key(&["1.2.3.4", "203.0.113.7"], 1).as_deref(), Some("203.0.113.7"));
        assert_eq!(key(&["1.2.3.4, 5.6.7.8", "203.0.113.7"], 2).as_deref(), Some("5.6.7.8"));
    }

    #[test]
    fn no_header_and_no_peer_has_no_key() {
        assert_eq!(client_ip(&HeaderMap::new(), None, 1), None);
    }

    #[test]
    fn non_utf8_bytes_left_of_the_chosen_entry_are_never_decoded() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"\xff, 203.0.113.7").unwrap(),
        );
        assert_eq!(client_ip(&headers, Some(peer()), 1), "203.0.113.7".parse().ok());
        // the chosen entry itself is not UTF-8: fall back to the peer
        assert_eq!(client_ip(&headers, Some(peer()), 2), Some(peer()));
    }

    #[test]
    fn ipv4_mapped_addresses_count_as_ipv4() {
        let mapped: IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        assert_eq!(
            client_ip(&HeaderMap::new(), Some(mapped), 0),
            "203.0.113.7".parse().ok()
        );
        assert_eq!(key(&["::ffff:203.0.113.7"], 1).as_deref(), Some("203.0.113.7"));
        assert_eq!(rate_limit_address(mapped), "203.0.113.7");
    }

    #[test]
    fn ipv6_is_bucketed_by_its_slash_64() {
        assert_eq!(
            rate_limit_address("2001:db8:abcd:12:aaaa::1".parse().unwrap()),
            "2001:db8:abcd:12::/64"
        );
        assert_eq!(
            rate_limit_address("2001:db8:abcd:12::1".parse().unwrap()),
            rate_limit_address("2001:db8:abcd:12:ffff:ffff:ffff:ffff".parse().unwrap())
        );
        assert_ne!(
            rate_limit_address("2001:db8:abcd:12::1".parse().unwrap()),
            rate_limit_address("2001:db8:abcd:13::1".parse().unwrap())
        );
        assert_eq!(rate_limit_address("203.0.113.7".parse().unwrap()), "203.0.113.7");
    }

    #[test]
    fn unset_hops_trust_one_proxy_only_from_internal_peers() {
        for internal in [
            "10.0.0.2",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "100.64.0.1",
            "fd00::1",
            "::1",
            "::ffff:10.0.0.2",
        ] {
            assert_eq!(trusted_hops_for(None, internal.parse().ok()), 1, "{internal}");
        }
        for public in [
            "198.51.100.1",
            "203.0.113.7",
            "100.128.0.1",
            "2001:db8::1",
            "::ffff:198.51.100.1",
        ] {
            assert_eq!(trusted_hops_for(None, public.parse().ok()), 0, "{public}");
        }
        // no socket peer (an embedded router): only the header can say anything
        assert_eq!(trusted_hops_for(None, None), DEFAULT_TRUSTED_HOPS);
    }

    #[test]
    fn configured_hops_are_always_used() {
        assert_eq!(trusted_hops_for(Some(0), "10.0.0.2".parse().ok()), 0);
        assert_eq!(trusted_hops_for(Some(1), "198.51.100.1".parse().ok()), 1);
        assert_eq!(trusted_hops_for(Some(3), None), 3);
    }
}

#[cfg(test)]
mod review_tests {
    use axum::http::HeaderValue;

    use super::*;

    fn peer() -> IpAddr {
        "10.0.0.2".parse().unwrap()
    }

    /// The limiter key the middleware would use
    fn mw_key(headers: &HeaderMap, peer: Option<IpAddr>, hops: usize) -> String {
        client_ip(headers, peer, hops).map_or_else(|| "unknown".to_string(), rate_limit_address)
    }

    fn xff(values: &[&[u8]]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", HeaderValue::from_bytes(value).unwrap());
        }
        headers
    }

    // BUG 1: one IPv6 client owns a whole /64, so per-address keys let it rotate
    #[test]
    fn review_ipv6_same_slash64_shares_a_bucket() {
        let a = mw_key(&xff(&[b"2001:db8:abcd:12::1"]), Some(peer()), 1);
        let b = mw_key(&xff(&[b"2001:db8:abcd:12::ffff"]), Some(peer()), 1);
        assert_eq!(a, b, "two addresses in one /64 got separate buckets");
    }

    // BUG 1b: an IPv4 peer on a dual-stack listener arrives as ::ffff:a.b.c.d
    #[test]
    fn review_ipv4_mapped_peer_keys_as_ipv4() {
        let mapped: IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        assert_eq!(mw_key(&HeaderMap::new(), Some(mapped), 1), "203.0.113.7");
    }

    // BUG 2: a client-written (left, untrusted) non-UTF-8 entry changes the key
    #[test]
    fn review_untrusted_non_utf8_entry_is_not_read() {
        // proxy appends to the same line
        let same_line = xff(&[b"\xff, 203.0.113.7"]);
        assert_eq!(mw_key(&same_line, Some(peer()), 1), "203.0.113.7");
        // proxy adds its own line
        let own_line = xff(&[b"\xff", b"203.0.113.7"]);
        assert_eq!(mw_key(&own_line, Some(peer()), 1), "203.0.113.7");
    }

    // NIT: bracketed IPv6 without a port, and zone ids, are parsed. The
    // limiter key buckets IPv6 by /64, so the parsed address is checked here
    // and the key below
    #[test]
    fn review_bracketed_ipv6_without_port() {
        let ip = client_ip(&xff(&[b"[2001:db8::1]"]), Some(peer()), 1);
        assert_eq!(ip.map(|ip| ip.to_string()).as_deref(), Some("2001:db8::1"));
        assert_eq!(mw_key(&xff(&[b"[2001:db8::1]"]), Some(peer()), 1), "2001:db8::/64");
    }

    #[test]
    fn review_ipv6_zone_id() {
        let ip = client_ip(&xff(&[b"fe80::1%eth0"]), Some(peer()), 1);
        assert_eq!(ip.map(|ip| ip.to_string()).as_deref(), Some("fe80::1"));
        assert_eq!(mw_key(&xff(&[b"fe80::1%eth0"]), Some(peer()), 1), "fe80::/64");
    }

    // sanity: tabs and odd whitespace around entries
    #[test]
    fn review_whitespace_variants() {
        assert_eq!(
            mw_key(&xff(&[b"1.2.3.4 ,\t203.0.113.7\t"]), Some(peer()), 1),
            "203.0.113.7"
        );
        assert_eq!(mw_key(&xff(&[b"1.2.3.4,,203.0.113.7"]), Some(peer()), 2), "10.0.0.2");
    }
}
