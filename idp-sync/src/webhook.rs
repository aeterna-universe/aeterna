use crate::config::IdpSyncConfig;
use crate::error::{IdpSyncError, IdpSyncResult};
use crate::okta::IdpClient;
use crate::sync::IdpSyncService;
use axum::{
    Router,
    extract::{Json, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sha2::Sha256;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::{debug, error, info, warn};

pub struct WebhookServer {
    config: IdpSyncConfig,
    sync_service: Arc<IdpSyncService>,
    client: Arc<dyn IdpClient>,
}

#[derive(Clone)]
struct AppState {
    webhook_secret: Option<String>,
    sync_service: Arc<IdpSyncService>,
    client: Arc<dyn IdpClient>,
}

pub fn router(
    config: &IdpSyncConfig,
    sync_service: Arc<IdpSyncService>,
    client: Arc<dyn IdpClient>,
) -> Router {
    let state = AppState {
        webhook_secret: config.webhook_secret.clone(),
        sync_service,
        client,
    };

    Router::new()
        .route("/okta", post(handle_okta_webhook))
        .route("/azure", post(handle_azure_webhook))
        .route("/health", axum::routing::get(health_check))
        .with_state(state)
}

impl WebhookServer {
    pub fn new(
        config: IdpSyncConfig,
        sync_service: Arc<IdpSyncService>,
        client: Arc<dyn IdpClient>,
    ) -> Self {
        Self {
            config,
            sync_service,
            client,
        }
    }

    pub async fn run(&self) -> IdpSyncResult<()> {
        let app = Router::new().nest(
            "/webhooks",
            router(&self.config, self.sync_service.clone(), self.client.clone()),
        );

        let addr = format!("0.0.0.0:{}", self.config.webhook_port);
        info!(addr = %addr, "Starting webhook server");

        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| IdpSyncError::ConfigError(format!("Failed to bind: {e}")))?;

        axum::serve(listener, app)
            .await
            .map_err(|e| IdpSyncError::ConfigError(format!("Server error: {e}")))?;

        Ok(())
    }
}

async fn health_check() -> StatusCode {
    StatusCode::OK
}

#[derive(Debug, Deserialize)]
struct OktaWebhookPayload {
    #[serde(rename = "eventType")]
    event_type: String,
    data: OktaEventData,
}

#[derive(Debug, Deserialize)]
struct OktaEventData {
    events: Vec<OktaEvent>,
}

#[derive(Debug, Deserialize)]
struct OktaEvent {
    #[serde(rename = "eventType")]
    event_type: String,
    target: Vec<OktaTarget>,
    published: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct OktaTarget {
    id: String,
    #[serde(rename = "type")]
    target_type: String,
    #[serde(rename = "alternateId")]
    alternate_id: Option<String>,
}

async fn handle_okta_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    // The signature covers the raw body: verify it before parsing anything.
    if !okta_request_is_authentic(
        state.webhook_secret.as_deref(),
        &headers,
        &body,
        Utc::now().timestamp(),
    ) {
        warn!("Refused an Okta webhook without a valid, fresh signature");
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(payload) = serde_json::from_slice::<OktaWebhookPayload>(&body) else {
        return StatusCode::BAD_REQUEST;
    };

    debug!(event_type = %payload.event_type, "Received Okta webhook");

    for event in payload.data.events {
        let result = process_okta_event(&state, &event).await;
        if let Err(e) = result {
            error!(error = %e, event_type = %event.event_type, "Failed to process Okta event");
        }
    }

    StatusCode::OK
}

async fn process_okta_event(state: &AppState, event: &OktaEvent) -> IdpSyncResult<()> {
    match event.event_type.as_str() {
        "user.lifecycle.create" | "user.lifecycle.activate" => {
            for target in &event.target {
                if target.target_type == "User" {
                    info!(user_id = %target.id, "Processing user create/activate event");
                    if let Ok(user) = state.client.get_user(&target.id).await {
                        info!(email = %user.email, "User synced from webhook");
                    }
                }
            }
        }
        "user.lifecycle.deactivate" | "user.lifecycle.suspend" => {
            for target in &event.target {
                if target.target_type == "User" {
                    info!(user_id = %target.id, "Processing user deactivate/suspend event");
                }
            }
        }
        "group.user_membership.add" => {
            info!("Processing group membership add event");
        }
        "group.user_membership.remove" => {
            info!("Processing group membership remove event");
        }
        _ => {
            debug!(event_type = %event.event_type, "Ignoring unhandled event type");
        }
    }

    Ok(())
}

/// How far an Okta webhook timestamp may be from the server clock.
const OKTA_MAX_SKEW_SECS: i64 = 300;

/// An Okta webhook is accepted only when a secret is configured (no secret
/// means every call is refused), the signature is the HMAC-SHA256 of the
/// timestamp and the raw body under the secret, and the timestamp is within
/// [`OKTA_MAX_SKEW_SECS`] of `now`. Covering the body means a captured
/// signature cannot authenticate any other payload.
fn okta_request_is_authentic(
    secret: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    now: i64,
) -> bool {
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return false;
    };
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(signature), Some(timestamp)) = (
        header("x-okta-request-signature"),
        header("x-okta-request-timestamp"),
    ) else {
        return false;
    };
    let Ok(sent_at) = timestamp.parse::<i64>() else {
        return false;
    };
    if (now - sent_at).abs() > OKTA_MAX_SKEW_SECS {
        return false;
    }
    constant_time_eq(
        signature.as_bytes(),
        compute_okta_signature(secret, timestamp, body).as_bytes(),
    )
}

/// An Azure AD change notification batch is accepted only when a secret is
/// configured and every notification carries it as its `clientState` (the
/// value set when the subscription was created).
fn azure_payload_is_authentic(secret: Option<&str>, payload: &AzureWebhookPayload) -> bool {
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return false;
    };
    !payload.value.is_empty()
        && payload.value.iter().all(|n| {
            n.client_state
                .as_deref()
                .is_some_and(|cs| constant_time_eq(cs.as_bytes(), secret.as_bytes()))
        })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Hex HMAC-SHA256 of `timestamp`, `.`, `body` under `secret`.
fn compute_okta_signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    use hmac::{KeyInit, Mac};
    let Ok(mut mac) = hmac::Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Debug, Deserialize)]
struct AzureWebhookPayload {
    value: Vec<AzureNotification>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzureNotification {
    change_type: String,
    resource: String,
    #[serde(default)]
    client_state: Option<String>,
    resource_data: AzureResourceData,
}

#[derive(Debug, Deserialize)]
struct AzureResourceData {
    id: String,
    #[serde(rename = "@odata.type")]
    odata_type: Option<String>,
}

async fn handle_azure_webhook(
    State(state): State<AppState>,
    Json(payload): Json<AzureWebhookPayload>,
) -> StatusCode {
    if !azure_payload_is_authentic(state.webhook_secret.as_deref(), &payload) {
        warn!("Refused an Azure AD webhook without the subscription clientState");
        return StatusCode::UNAUTHORIZED;
    }
    debug!("Received Azure AD webhook");

    for notification in payload.value {
        let result = process_azure_notification(&state, &notification).await;
        if let Err(e) = result {
            error!(error = %e, change_type = %notification.change_type, "Failed to process Azure notification");
        }
    }

    StatusCode::OK
}

async fn process_azure_notification(
    state: &AppState,
    notification: &AzureNotification,
) -> IdpSyncResult<()> {
    let resource_type = notification
        .resource_data
        .odata_type
        .as_deref()
        .unwrap_or("unknown");

    match (notification.change_type.as_str(), resource_type) {
        ("created" | "updated", "#microsoft.graph.user") => {
            info!(
                user_id = %notification.resource_data.id,
                change_type = %notification.change_type,
                "Processing user change"
            );
            if let Ok(user) = state.client.get_user(&notification.resource_data.id).await {
                info!(email = %user.email, "User synced from webhook");
            }
        }
        ("deleted", "#microsoft.graph.user") => {
            info!(
                user_id = %notification.resource_data.id,
                "Processing user deletion"
            );
        }
        _ => {
            debug!(
                change_type = %notification.change_type,
                resource_type = %resource_type,
                "Ignoring unhandled notification"
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_okta_signature() {
        let secret = "test-secret";
        let timestamp = "1234567890";
        let sig = compute_okta_signature(secret, timestamp, b"{}");
        assert!(!sig.is_empty());
        assert_eq!(sig.len(), 64);
    }

    fn okta_headers(signature: &str, timestamp: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-okta-request-signature", signature.parse().unwrap());
        headers.insert("x-okta-request-timestamp", timestamp.parse().unwrap());
        headers
    }

    #[test]
    fn okta_webhooks_are_refused_without_a_configured_secret() {
        let now = Utc::now().timestamp();
        let ts = now.to_string();
        let headers = okta_headers(&compute_okta_signature("anything", &ts, b"{}"), &ts);
        assert!(!okta_request_is_authentic(None, &headers, b"{}", now));
    }

    #[test]
    fn okta_webhooks_need_a_fresh_signed_timestamp() {
        let now = Utc::now().timestamp();
        let ts = now.to_string();
        let good = okta_headers(&compute_okta_signature("s3cret", &ts, b"{}"), &ts);
        assert!(okta_request_is_authentic(Some("s3cret"), &good, b"{}", now));

        let wrong = okta_headers(&compute_okta_signature("other", &ts, b"{}"), &ts);
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &wrong,
            b"{}",
            now
        ));

        let old = (now - 3600).to_string();
        let replayed = okta_headers(&compute_okta_signature("s3cret", &old, b"{}"), &old);
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &replayed,
            b"{}",
            now
        ));

        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &HeaderMap::new(),
            b"{}",
            now
        ));
    }

    /// F14: the signature covers the body, so a captured header pair does
    /// not sign another payload.
    #[test]
    fn okta_signature_covers_the_body() {
        let now = Utc::now().timestamp();
        let ts = now.to_string();
        let signed = okta_headers(
            &compute_okta_signature("s3cret", &ts, br#"{"eventType":"a"}"#),
            &ts,
        );
        assert!(okta_request_is_authentic(
            Some("s3cret"),
            &signed,
            br#"{"eventType":"a"}"#,
            now
        ));
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &signed,
            br#"{"eventType":"b"}"#,
            now
        ));
    }

    fn azure(client_state: Option<&str>) -> AzureWebhookPayload {
        serde_json::from_value(serde_json::json!({
            "value": [{
                "changeType": "updated",
                "resource": "users/1",
                "clientState": client_state,
                "resourceData": {"id": "1", "@odata.type": "#microsoft.graph.user"}
            }]
        }))
        .unwrap()
    }

    #[test]
    fn azure_notifications_need_the_subscription_client_state() {
        assert!(azure_payload_is_authentic(
            Some("s3cret"),
            &azure(Some("s3cret"))
        ));
        assert!(!azure_payload_is_authentic(
            Some("s3cret"),
            &azure(Some("guess"))
        ));
        assert!(!azure_payload_is_authentic(Some("s3cret"), &azure(None)));
        assert!(!azure_payload_is_authentic(None, &azure(Some("s3cret"))));
        assert!(!azure_payload_is_authentic(
            Some("s3cret"),
            &AzureWebhookPayload { value: vec![] }
        ));
    }

    #[test]
    fn test_okta_payload_deserialization() {
        let json = r#"{
            "eventType": "com.okta.event_hook",
            "data": {
                "events": [
                    {
                        "eventType": "user.lifecycle.create",
                        "target": [
                            {
                                "id": "00u123",
                                "type": "User",
                                "alternateId": "test@example.com"
                            }
                        ],
                        "published": "2024-01-01T00:00:00Z"
                    }
                ]
            }
        }"#;

        let payload: OktaWebhookPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.event_type, "com.okta.event_hook");
        assert_eq!(payload.data.events.len(), 1);
    }
}
