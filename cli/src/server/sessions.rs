use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::AppState;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionStartRequest {
    project: Option<String>,
    directory: Option<String>,
    team: Option<String>,
    org: Option<String>,
    user_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionEndRequest {
    summary: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionContextResponse {
    session_id: String,
    user_id: String,
    project: Option<String>,
    team: Option<String>,
    org: Option<String>,
    tenant: Option<String>,
    started_at: String,
}

#[derive(Debug, Serialize)]
struct SessionEndResponse {
    session_id: String,
    ended: bool,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
    message: String,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/sessions", post(start_session_handler))
        .route("/sessions/{id}/end", post(end_session_handler))
        .with_state(state)
}

async fn start_session_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SessionStartRequest>,
) -> impl IntoResponse {
    let user_id = match authenticated_user_id(&state, &headers).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };

    let _ = req.directory;

    (
        StatusCode::OK,
        Json(SessionContextResponse {
            session_id: Uuid::new_v4().to_string(),
            user_id,
            project: req.project,
            team: req.team,
            org: req.org,
            tenant: None,
            started_at: chrono::Utc::now().to_rfc3339(),
        }),
    )
        .into_response()
}

async fn end_session_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(req): Json<SessionEndRequest>,
) -> impl IntoResponse {
    if let Err(response) = authenticated_user_id(&state, &headers).await {
        return response;
    }

    let _ = req.summary;

    (
        StatusCode::OK,
        Json(SessionEndResponse {
            session_id,
            ended: true,
        }),
    )
        .into_response()
}

/// The authenticated user (its Aeterna user id), from the shared identity
/// resolution; never from the request body.
async fn authenticated_user_id(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<String, axum::response::Response> {
    super::authenticated_platform_context(state, headers)
        .await
        .map(|(user_id, _)| user_id.as_str().to_string())
}

fn error_response(status: StatusCode, error: &str, message: &str) -> axum::response::Response {
    (
        status,
        Json(ErrorBody {
            error: error.to_string(),
            message: message.to_string(),
        }),
    )
        .into_response()
}
