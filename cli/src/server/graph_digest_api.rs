use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::AppState;

#[derive(Deserialize)]
struct DigestQuery {
    tenant_id: String,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/internal/graph/digest", get(handle_digest))
        .with_state(state)
}

#[tracing::instrument(skip_all)]
async fn handle_digest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<DigestQuery>,
) -> impl IntoResponse {
    if let Err(resp) = crate::server::authz::require_platform_admin(&state, &headers).await {
        return resp;
    }

    let graph_store = match state.graph_store.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "graph_store_unavailable",
                    "message": "Graph store is not configured"
                })),
            )
                .into_response();
        }
    };

    let conn = graph_store.db_handle();
    let conn = conn.lock();
    match storage::graph_verify::compute_digest_hex(&conn, &params.tenant_id) {
        Ok(digest) => (
            StatusCode::OK,
            Json(json!({
                "tenant_id": params.tenant_id,
                "digest": digest
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "digest_failed",
                "message": e.to_string()
            })),
        )
            .into_response(),
    }
}
