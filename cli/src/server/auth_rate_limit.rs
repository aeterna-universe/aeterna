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
    let client = client_key(request.headers(), peer, trusted_proxy_hops());
    match over_limit(conn, &client, limit_per_minute()).await {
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
    use super::client_key;
    use axum::http::HeaderMap;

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
