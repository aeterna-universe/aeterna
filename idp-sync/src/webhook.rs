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
        .route(
            "/okta",
            post(handle_okta_webhook).get(handle_okta_verification),
        )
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
    // Authenticate before parsing anything.
    if !okta_request_is_authentic(state.webhook_secret.as_deref(), &headers) {
        warn!("Refused an Okta webhook without the configured authorization header");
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

/// Okta Event Hooks authenticate every request (the one-time verification
/// and each delivery) with the authorization header configured on the hook:
/// Okta sends that value verbatim and signs nothing
/// (developer.okta.com, "Event hooks concepts", Security). A request is
/// accepted only when a secret is configured (`webhook_secret`; none means
/// every call is refused) and the `Authorization` header equals it
/// (constant-time). The value travels in every request, so the hook must use
/// HTTPS; a captured request can be replayed, which only makes the handler
/// re-read the named users from Okta.
fn okta_request_is_authentic(secret: Option<&str>, headers: &HeaderMap) -> bool {
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return false;
    };
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| constant_time_eq(value.as_bytes(), secret.as_bytes()))
}

/// The answer to Okta's one-time verification request (`GET` with
/// `x-okta-verification-challenge`): the challenge echoed as
/// `{"verification": "<value>"}`, to an authenticated request only.
fn okta_verification(
    secret: Option<&str>,
    headers: &HeaderMap,
) -> (StatusCode, Option<serde_json::Value>) {
    if !okta_request_is_authentic(secret, headers) {
        return (StatusCode::UNAUTHORIZED, None);
    }
    match headers
        .get("x-okta-verification-challenge")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty() && v.len() <= 256)
    {
        Some(challenge) => (
            StatusCode::OK,
            Some(serde_json::json!({ "verification": challenge })),
        ),
        None => (StatusCode::BAD_REQUEST, None),
    }
}

async fn handle_okta_verification(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match okta_verification(state.webhook_secret.as_deref(), &headers) {
        (status, Some(body)) => (status, Json(body)).into_response(),
        (status, None) => status.into_response(),
    }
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

    fn with_authorization(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", value.parse().unwrap());
        headers
    }

    /// Okta Event Hooks are authenticated by the authorization header value
    /// configured on the hook (Okta signs nothing): exact, constant-time
    /// match, refused when no secret is configured.
    #[test]
    fn okta_event_hooks_authenticate_with_the_configured_authorization_header() {
        assert!(okta_request_is_authentic(
            Some("s3cret"),
            &with_authorization("s3cret")
        ));
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &with_authorization("guess")
        ));
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &with_authorization("s3cret2")
        ));
        assert!(!okta_request_is_authentic(
            Some("s3cret"),
            &HeaderMap::new()
        ));
        assert!(!okta_request_is_authentic(
            None,
            &with_authorization("s3cret")
        ));
        assert!(!okta_request_is_authentic(
            Some(""),
            &with_authorization("")
        ));
    }

    /// The one-time verification request: the `x-okta-verification-challenge`
    /// value is echoed as `{"verification": …}`, only to an authenticated
    /// request.
    #[test]
    fn okta_verification_challenge_is_echoed_only_when_authenticated() {
        let mut headers = with_authorization("s3cret");
        headers.insert("x-okta-verification-challenge", "abc123".parse().unwrap());
        let (status, body) = okta_verification(Some("s3cret"), &headers);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, Some(serde_json::json!({"verification": "abc123"})));

        let mut unauthenticated = HeaderMap::new();
        unauthenticated.insert("x-okta-verification-challenge", "abc123".parse().unwrap());
        assert_eq!(
            okta_verification(Some("s3cret"), &unauthenticated),
            (StatusCode::UNAUTHORIZED, None)
        );
        assert_eq!(
            okta_verification(Some("s3cret"), &with_authorization("s3cret")).0,
            StatusCode::BAD_REQUEST
        );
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
