use std::net::{IpAddr, SocketAddr};

use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::SharedState;

/// Trusted proxy hops when `server.client_ip.trusted_hops` is unset: one
/// proxy (an ingress or load balancer) appends the client to `x-forwarded-for`
pub const DEFAULT_TRUSTED_HOPS: usize = 1;

/// Find the client address to key the rate limiter on.
///
/// The socket peer is hop 0 and `x-forwarded-for` is counted back from it,
/// so the client is the entry `trusted_hops` positions from the right. Entries
/// left of that were written by the client or an untrusted proxy and are
/// never read. When the header has fewer entries than `trusted_hops`, the
/// left-most entry present is used. `0` hops, a missing header, or an entry
/// that is not an IP address all fall back to the socket peer.
pub fn client_ip(headers: &HeaderMap, peer: Option<IpAddr>, trusted_hops: usize) -> Option<IpAddr> {
    if trusted_hops == 0 {
        return peer;
    }

    // a proxy may add its own header line instead of appending, so read every
    // line in order as one list
    let mut entries = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        let Ok(value) = value.to_str() else {
            return peer;
        };
        entries.extend(value.split(',').map(str::trim));
    }

    // more hops than entries saturates to the left-most entry present
    let index = entries.len().saturating_sub(trusted_hops);
    let Some(entry) = entries.get(index) else {
        return peer;
    };

    parse_ip(entry).or(peer)
}

/// Parse a forwarded entry, which may carry a port (`1.2.3.4:5678`, `[::1]:80`)
fn parse_ip(entry: &str) -> Option<IpAddr> {
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|addr| addr.ip()))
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

    let trusted_hops = state
        .config
        .server
        .client_ip
        .as_ref()
        .and_then(|c| c.trusted_hops)
        .unwrap_or(DEFAULT_TRUSTED_HOPS);
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());

    // "unknown" only when neither a forwarded entry nor a socket peer exists,
    // which a served listener never produces
    let key =
        client_ip(request.headers(), peer, trusted_hops).map_or_else(|| "unknown".to_string(), |ip| ip.to_string());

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
}
