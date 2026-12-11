//! Kubernetes TokenReview authentication.
//!
//! Validates a bearer token by calling the Kubernetes TokenReview API
//! (`POST /apis/authentication.k8s.io/v1/tokenreviews`).  On success returns
//! the authenticated username (e.g. `system:serviceaccount:aeterna:aeterna-sync`).

use std::path::Path;

use reqwest::{Certificate, Client};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use config::KubernetesAuthConfig;

const DEFAULT_API_SERVER_URL: &str = "https://kubernetes.default.svc";
const DEFAULT_SA_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const DEFAULT_CA_BUNDLE_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";

/// The result of a successful TokenReview validation.
#[derive(Debug, Clone)]
pub struct K8sIdentity {
    /// The authenticated username, e.g. `system:serviceaccount:aeterna:aeterna-sync`.
    pub username: String,
}

#[derive(Debug, Serialize)]
struct TokenReviewRequest {
    #[serde(rename = "apiVersion")]
    api_version: &'static str,
    kind: &'static str,
    spec: TokenReviewSpec,
}

#[derive(Debug, Serialize)]
struct TokenReviewSpec {
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    audiences: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TokenReviewResponse {
    #[serde(default)]
    status: Option<TokenReviewStatus>,
}

#[derive(Debug, Deserialize)]
struct TokenReviewStatus {
    #[serde(default)]
    authenticated: bool,
    #[serde(default)]
    user: Option<TokenReviewUser>,
}

#[derive(Debug, Deserialize)]
struct TokenReviewUser {
    #[serde(default)]
    username: Option<String>,
}

/// Validates a Kubernetes SA bearer token via TokenReview API.
///
/// Returns `None` if the token is invalid, expired, or the API call fails.
pub async fn validate_k8s_bearer(token: &str, cfg: &KubernetesAuthConfig) -> Option<K8sIdentity> {
    let dev = std::env::var("AETERNA_ALLOW_PERMISSIVE_AUTH").is_ok_and(|v| v == "dev");
    validate_with(token, cfg, dev).await
}

/// [`validate_k8s_bearer`] with the development allowance explicit: only
/// with `allow_insecure` may the API server be reached without TLS or
/// without a CA bundle to verify it. Otherwise the reviewer's own token
/// and the decision would be exposed to whoever answers on that address.
async fn validate_with(
    token: &str,
    cfg: &KubernetesAuthConfig,
    allow_insecure: bool,
) -> Option<K8sIdentity> {
    if !looks_like_service_account_token(token) {
        debug!("k8s auth: bearer is not a JWT; not reviewed");
        return None;
    }
    let reviewer_token_path = cfg
        .sa_token_path
        .as_deref()
        .unwrap_or(DEFAULT_SA_TOKEN_PATH);
    let reviewer_token = tokio::fs::read_to_string(reviewer_token_path).await.ok()?;
    let reviewer_token = reviewer_token.trim();
    if reviewer_token.is_empty() {
        debug!(
            path = reviewer_token_path,
            "k8s auth reviewer token file was empty"
        );
        return None;
    }

    let api_server_url = cfg
        .api_server_url
        .as_deref()
        .unwrap_or(DEFAULT_API_SERVER_URL)
        .trim_end_matches('/');
    if !api_server_url.starts_with("https://") && !allow_insecure {
        warn!(
            url = api_server_url,
            "k8s auth refuses an API server address without TLS"
        );
        return None;
    }
    let client = build_client(cfg, allow_insecure).await?;
    let url = format!("{api_server_url}/apis/authentication.k8s.io/v1/tokenreviews");
    let request = TokenReviewRequest {
        api_version: "authentication.k8s.io/v1",
        kind: "TokenReview",
        spec: TokenReviewSpec {
            token: token.to_string(),
            audiences: cfg
                .token_review_audience
                .as_ref()
                .map(|audience| vec![audience.clone()]),
        },
    };

    let response = match client
        .post(&url)
        .bearer_auth(reviewer_token)
        .json(&request)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            debug!(error = %error, "k8s TokenReview request failed");
            return None;
        }
    };

    if !response.status().is_success() {
        debug!(status = %response.status(), "k8s TokenReview returned non-success status");
        return None;
    }

    let body = match response.json::<TokenReviewResponse>().await {
        Ok(body) => body,
        Err(error) => {
            debug!(error = %error, "k8s TokenReview response parsing failed");
            return None;
        }
    };

    parse_token_review_response(body)
}

/// Largest bearer sent for review (service-account tokens are a few KB).
const MAX_REVIEWED_TOKEN_LEN: usize = 8 * 1024;

/// Whether `token` is shaped like a service-account token: a JWT of three
/// base64url segments whose header is a JSON object naming `alg`. Anything
/// else is refused without calling the API server, so garbage bearers cost
/// no TokenReview. (This is not verification: TokenReview decides.)
fn looks_like_service_account_token(token: &str) -> bool {
    if token.len() > MAX_REVIEWED_TOKEN_LEN {
        return false;
    }
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3
        || segments.iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    {
        return false;
    }
    // The header decodes as a JWT header (base64url JSON with `alg`).
    jsonwebtoken::decode_header(token).is_ok()
}

/// The HTTP client for the API server. With a CA bundle, it trusts only
/// that bundle (every certificate in it), not the built-in roots: the
/// bundle pins the API server.
async fn build_client(cfg: &KubernetesAuthConfig, allow_insecure: bool) -> Option<Client> {
    let ca_bundle_path = cfg
        .ca_bundle_path
        .as_deref()
        .unwrap_or(DEFAULT_CA_BUNDLE_PATH);
    let ca_path = Path::new(ca_bundle_path);

    let mut builder = Client::builder();
    if ca_path.exists() {
        match tokio::fs::read(ca_path).await {
            Ok(ca_bytes) => match Certificate::from_pem_bundle(&ca_bytes)
                .ok()
                .filter(|certs| !certs.is_empty())
                .map_or_else(|| Certificate::from_der(&ca_bytes).map(|c| vec![c]), Ok)
            {
                Ok(certificates) => {
                    builder = builder.tls_certs_only(certificates);
                }
                Err(error) => {
                    debug!(path = %ca_bundle_path, error = %error, "k8s CA bundle could not be parsed");
                    return None;
                }
            },
            Err(error) => {
                debug!(path = %ca_bundle_path, error = %error, "k8s CA bundle could not be read");
                return None;
            }
        }
    } else if allow_insecure {
        warn!(path = %ca_bundle_path, "k8s CA bundle missing; accepting any certificate (development mode)");
        builder = builder.danger_accept_invalid_certs(true);
    } else {
        warn!(path = %ca_bundle_path, "k8s CA bundle missing; refusing to call the API server");
        return None;
    }

    match builder.build() {
        Ok(client) => Some(client),
        Err(error) => {
            debug!(error = %error, "k8s auth HTTP client construction failed");
            None
        }
    }
}

fn parse_token_review_response(body: TokenReviewResponse) -> Option<K8sIdentity> {
    let status = body.status?;
    if !status.authenticated {
        debug!("k8s TokenReview reported unauthenticated token");
        return None;
    }

    let Some(username) = status.user?.username else {
        debug!("k8s TokenReview authenticated user was missing username");
        return None;
    };
    if username.is_empty() {
        debug!("k8s TokenReview authenticated user had empty username");
        return None;
    }

    Some(K8sIdentity { username })
}

#[cfg(test)]
mod tests {
    use super::{K8sIdentity, TokenReviewResponse, parse_token_review_response, validate_with};
    use config::KubernetesAuthConfig;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A bearer shaped like a service-account token (a JWT whose header is
    /// `{"alg":"RS256"}`, payload `{"iss":"kubernetes"}`, signature "sig"):
    /// a test value that signs nothing.
    fn jwt_shaped() -> String {
        [
            "eyJhbGciOiJSUzI1NiJ9",
            "eyJpc3MiOiJrdWJlcm5ldGVzIn0",
            "c2ln",
        ]
        .join(".")
    }

    /// An API server that would accept any token, reached over plain HTTP
    /// with no CA bundle: only development mode may ask it.
    #[tokio::test]
    async fn an_unverified_api_server_is_not_asked() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/apis/authentication.k8s.io/v1/tokenreviews"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "status": {"authenticated": true, "user": {"username": "system:serviceaccount:ns:sa"}}
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let reviewer = dir.path().join("token");
        std::fs::write(&reviewer, "reviewer-token").unwrap();
        let cfg = KubernetesAuthConfig {
            enabled: true,
            api_server_url: Some(server.uri()),
            sa_token_path: Some(reviewer.to_string_lossy().into_owned()),
            ca_bundle_path: Some(
                dir.path()
                    .join("missing-ca.crt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..KubernetesAuthConfig::default()
        };

        // JWT-shaped, so only the TLS rule can refuse it.
        let shaped = jwt_shaped();
        assert!(validate_with(&shaped, &cfg, false).await.is_none());
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "the reviewer token was sent to an unverified server"
        );
        assert!(validate_with(&shaped, &cfg, true).await.is_some());
    }

    /// A bearer that is not even shaped like a service-account token (a
    /// JWT) never causes a TokenReview call: an unauthenticated client
    /// cannot make the server call the API server for every garbage token.
    #[tokio::test]
    async fn a_token_that_is_not_a_jwt_is_not_reviewed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "status": {"authenticated": true, "user": {"username": "u"}}
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let reviewer = dir.path().join("token");
        std::fs::write(&reviewer, "reviewer-token").unwrap();
        let cfg = KubernetesAuthConfig {
            enabled: true,
            api_server_url: Some(server.uri()),
            sa_token_path: Some(reviewer.to_string_lossy().into_owned()),
            ca_bundle_path: Some(dir.path().join("none").to_string_lossy().into_owned()),
            ..KubernetesAuthConfig::default()
        };
        for garbage in ["any-token", "a.b.c", "x".repeat(10_000).as_str()] {
            assert!(validate_with(garbage, &cfg, true).await.is_none());
        }
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "a garbage bearer reached the API server"
        );
        // A JWT-shaped token is reviewed (development mode, plain HTTP).
        assert!(validate_with(&jwt_shaped(), &cfg, true).await.is_some());
    }

    #[tokio::test]
    async fn parses_authenticated_tokenreview_response() {
        let response: TokenReviewResponse = serde_json::from_str(
            r#"{
                "status": {
                    "authenticated": true,
                    "user": {
                        "username": "system:serviceaccount:aeterna:aeterna-sync"
                    }
                }
            }"#,
        )
        .unwrap();

        let identity = parse_token_review_response(response);

        assert!(matches!(
            identity,
            Some(K8sIdentity {
                username
            }) if username == "system:serviceaccount:aeterna:aeterna-sync"
        ));
    }

    #[tokio::test]
    async fn rejects_unauthenticated_tokenreview_response() {
        let response: TokenReviewResponse = serde_json::from_str(
            r#"{
                "status": {
                    "authenticated": false,
                    "user": {
                        "username": "system:serviceaccount:aeterna:aeterna-sync"
                    }
                }
            }"#,
        )
        .unwrap();

        assert!(parse_token_review_response(response).is_none());
    }

    #[tokio::test]
    async fn rejects_missing_username_in_tokenreview_response() {
        let response: TokenReviewResponse = serde_json::from_str(
            r#"{
                "status": {
                    "authenticated": true,
                    "user": {}
                }
            }"#,
        )
        .unwrap();

        assert!(parse_token_review_response(response).is_none());
    }
}
