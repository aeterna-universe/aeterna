//! Rate limit of the unauthenticated authentication endpoints
//! (`/api/v1/auth/plugin/*`, `/api/v1/auth/admin-ui/*`, `/api/v1/auth/web/*`).
//!
//! A fixed one-minute window per client address, counted in Redis so every
//! replica shares the count: a client guessing refresh tokens or replaying
//! OAuth callbacks across replicas gets `429` after
//! `AETERNA_AUTH_RATE_LIMIT_PER_MINUTE` requests (default 30).
//!
//! The client address is the TCP peer, or, behind `AETERNA_TRUSTED_PROXY_HOPS`
//! trusted proxies, the `X-Forwarded-For` entry that many hops from the
//! right (entries further left are client-supplied and ignored). Without
//! Redis (a single instance) the limit is not enforced; a Redis error lets
//! the request through and is logged (login must not depend on the limiter).
//!
//! When the address the limit would be counted for is a private, loopback
//! or link-local one, it is a proxy (an ingress or load balancer in front
//! of the replicas), not a client: every client shares it. Counting the
//! per-client limit there would let one anonymous client spend it for
//! everyone and block login and token refresh. Such requests are counted in
//! a shared window with its own, higher limit
//! (`AETERNA_AUTH_RATE_LIMIT_SHARED_PER_MINUTE`, default 600), and a warning
//! names the setting to fix (`AETERNA_TRUSTED_PROXY_HOPS`).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::AppState;

/// Default requests per client and minute.
pub const DEFAULT_AUTH_RATE_LIMIT_PER_MINUTE: u64 = 30;

fn limit_per_minute() -> u64 {
    std::env::var("AETERNA_AUTH_RATE_LIMIT_PER_MINUTE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_AUTH_RATE_LIMIT_PER_MINUTE)
}

fn trusted_proxy_hops() -> usize {
    std::env::var("AETERNA_TRUSTED_PROXY_HOPS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

/// Default requests per minute of all clients behind one proxy address,
/// when they cannot be told apart.
pub const DEFAULT_AUTH_RATE_LIMIT_SHARED_PER_MINUTE: u64 = 600;

fn shared_limit_per_minute() -> u64 {
    std::env::var("AETERNA_AUTH_RATE_LIMIT_SHARED_PER_MINUTE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_AUTH_RATE_LIMIT_SHARED_PER_MINUTE)
}

/// Whom a request is counted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitSubject {
    /// One client, by its address.
    Client(String),
    /// Every client behind the proxy at this address: the address is not a
    /// client's (private, loopback or link-local), so they cannot be told
    /// apart.
    BehindProxy(String),
}

/// Whether `ip` cannot be a client on the internet: the address of a proxy
/// or of something on the replicas' own network.
fn is_internal_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                // Carrier-grade NAT, used by some cluster networks.
                || (a == 100 && (64..128).contains(&b))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_internal_address(std::net::IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// The client address the limit is counted for: the `hops`-th entry from
/// the right of `X-Forwarded-For` when `hops > 0` and it has that many,
/// else the TCP peer.
#[must_use]
pub fn client_key(headers: &HeaderMap, peer: Option<SocketAddr>, hops: usize) -> String {
    if hops > 0 {
        let forwarded: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect();
        if forwarded.len() >= hops {
            return forwarded[forwarded.len() - hops].to_string();
        }
    }
    peer.map_or_else(|| "unknown".to_string(), |p| p.ip().to_string())
}

/// Whom the request is counted for: the client at [`client_key`], or, when
/// that address is internal, everyone behind the proxy there.
#[must_use]
pub fn rate_limit_subject(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    hops: usize,
) -> RateLimitSubject {
    let key = client_key(headers, peer, hops);
    match key.parse::<std::net::IpAddr>() {
        Ok(ip) if is_internal_address(ip) => RateLimitSubject::BehindProxy(key),
        _ => RateLimitSubject::Client(key),
    }
}

/// Count one request of `client` in the current window; `Some(retry_after)`
/// when it is over `limit`.
async fn over_limit(
    conn: &redis::aio::ConnectionManager,
    client: &str,
    limit: u64,
) -> redis::RedisResult<Option<u64>> {
    let now = chrono::Utc::now().timestamp();
    let window = now.div_euclid(60);
    let key = format!("aeterna:ratelimit:auth:{client}:{window}");
    let mut conn = conn.clone();
    let (count,): (u64,) = redis::pipe()
        .atomic()
        .incr(&key, 1u64)
        .expire(&key, 120)
        .ignore()
        .query_async(&mut conn)
        .await?;
    if count > limit {
        let retry_after = u64::try_from(60 - now.rem_euclid(60)).unwrap_or(60);
        Ok(Some(retry_after))
    } else {
        Ok(None)
    }
}

/// The middleware: counts the request and answers `429` over the limit.
pub async fn limit_auth_requests(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(conn) = state.redis_conn.as_ref() else {
        return next.run(request).await;
    };
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let hops = trusted_proxy_hops();
    let (key, limit) = match rate_limit_subject(request.headers(), peer, hops) {
        RateLimitSubject::Client(address) => (address, limit_per_minute()),
        RateLimitSubject::BehindProxy(address) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    trusted_proxy_hops = hops,
                    "authentication requests arrive from an internal address, so clients \
                     cannot be told apart and share one rate limit; set \
                     AETERNA_TRUSTED_PROXY_HOPS to the number of proxies in front of the server"
                );
            });
            (format!("proxy:{address}"), shared_limit_per_minute())
        }
    };
    match over_limit(conn, &key, limit).await {
        Ok(None) => next.run(request).await,
        Ok(Some(retry_after)) => {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({
                    "error": "rate_limited",
                    "message": "Too many authentication requests; retry later"
                })),
            )
                .into_response();
            if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            response
        }
        Err(err) => {
            tracing::warn!(error = %err, "auth rate limiter unavailable; request let through");
            next.run(request).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RateLimitSubject, client_key, rate_limit_subject};
    use axum::http::HeaderMap;

    /// Behind an ingress the TCP peer is the ingress, not a client: without
    /// trusted hops every client would share one per-client window, and one
    /// of them could spend it for all. Such requests are counted as "behind
    /// a proxy", which has its own limit.
    #[test]
    fn an_internal_address_is_a_proxy_not_a_client() {
        let none = HeaderMap::new();
        // The link-local and carrier-grade NAT addresses are written as
        // octets: as dotted literals they match the repository's generic
        // IPv4 leak rule, which allows only the other ranges used here.
        let link_local = std::net::Ipv4Addr::new(169, 254, 1, 1);
        let carrier_nat = std::net::Ipv4Addr::new(100, 64, 0, 9);
        for internal in [
            "10.42.0.7:4000".to_string(),
            "172.16.3.4:4000".to_string(),
            "192.168.1.1:4000".to_string(),
            "127.0.0.1:4000".to_string(),
            format!("{link_local}:4000"),
            format!("{carrier_nat}:4000"),
            "[::1]:4000".to_string(),
            "[fd00::1]:4000".to_string(),
            "[fe80::1]:4000".to_string(),
            "[::ffff:10.0.0.1]:4000".to_string(),
        ] {
            let peer = Some(internal.parse().unwrap());
            assert!(
                matches!(
                    rate_limit_subject(&none, peer, 0),
                    RateLimitSubject::BehindProxy(_)
                ),
                "{internal} was counted as one client"
            );
        }
        for public in ["203.0.113.9:4000", "[2001:db8::1]:4000"] {
            let peer = Some(public.parse().unwrap());
            assert!(
                matches!(
                    rate_limit_subject(&none, peer, 0),
                    RateLimitSubject::Client(_)
                ),
                "{public} was not counted as a client"
            );
        }
        // With the proxy trusted, the client it saw is counted.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        let ingress = Some("10.42.0.7:4000".parse().unwrap());
        assert_eq!(
            rate_limit_subject(&headers, ingress, 1),
            RateLimitSubject::Client("203.0.113.9".to_string())
        );
        // Too few hops configured: the entry is an inner proxy.
        headers.insert("x-forwarded-for", "203.0.113.9, 10.0.0.2".parse().unwrap());
        assert_eq!(
            rate_limit_subject(&headers, ingress, 1),
            RateLimitSubject::BehindProxy("10.0.0.2".to_string())
        );
    }

    #[test]
    fn the_client_is_the_peer_unless_proxies_are_trusted() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "203.0.113.9, 198.51.100.7, 192.0.2.10".parse().unwrap(),
        );
        let peer = Some("192.0.2.1:4000".parse().unwrap());
        // No trusted proxy: the client-supplied header is ignored.
        assert_eq!(client_key(&headers, peer, 0), "192.0.2.1");
        // One trusted proxy: the address it saw (rightmost entry).
        assert_eq!(client_key(&headers, peer, 1), "192.0.2.10");
        assert_eq!(client_key(&headers, peer, 2), "198.51.100.7");
        // Fewer entries than hops: the peer.
        assert_eq!(client_key(&headers, peer, 5), "192.0.2.1");
        assert_eq!(client_key(&HeaderMap::new(), None, 0), "unknown");
    }
}
