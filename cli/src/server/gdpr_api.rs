//! Data-subject requests (GDPR): export and erase one user's data in the
//! tenant the caller acts in.
//!
//! - `POST /api/v1/admin/gdpr/export` `{"userId": …}`
//! - `POST /api/v1/admin/gdpr/erase` `{"userId": …}`
//!
//! Both need TenantAdmin of the tenant (or PlatformAdmin). `userId` is the
//! id memories are stamped with (`user_id`, the caller's user id at write
//! time).
//!
//! Erasure, in the tenant:
//!
//! - the vector store: every memory the user wrote, in every layer, with
//!   its graph node and compaction state ([`memory::owner_data`]);
//! - Postgres ([`storage::gdpr`]): deletes the sync store rows
//!   (`memory_entries`), knowledge items the user authored, the trajectory
//!   history, the graph link jobs of the user's memories, the hindsight
//!   notes and error signatures derived from the user's episodes, consents
//!   and role assignments; the `users` identity itself once the user holds
//!   no role in any tenant;
//! - audit and governance records (`governance_events`,
//!   `governance_audit_log`, `approval_requests`, `gdpr_audit_logs`, and
//!   `referential_audit_log` once the identity is erased) keep their trail,
//!   but every occurrence of the user's id is replaced by a random pseudonym
//!   drawn for this erasure (the same within it, so records still link, and
//!   linked to nothing else); the erasure is logged under the pseudonym;
//! - Redis: the user's cached keys (when Redis is configured).
//!
//! Not covered: hindsight notes written before their owner was recorded
//! (migration 057), free text in which another user typed the subject's
//! name, and backup archives, which expire with the archive retention
//! (`AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS`).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use mk_core::types::Role;
use serde::Deserialize;
use serde_json::json;
use storage::gdpr::{GdprOperations, PostgresGdprStorage};

use super::{AppState, authenticated_tenant_context};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSubjectRequest {
    pub user_id: String,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/admin/gdpr/export", post(handle_export))
        .route("/admin/gdpr/erase", post(handle_erase))
        .with_state(state)
}

fn error(status: StatusCode, code: &str, message: &str) -> axum::response::Response {
    (status, Json(json!({"error": code, "message": message}))).into_response()
}

/// The tenant to act in, if the caller may handle its data-subject
/// requests.
async fn admin_tenant(
    state: &AppState,
    headers: &HeaderMap,
    req: &DataSubjectRequest,
) -> Result<mk_core::types::TenantId, axum::response::Response> {
    let ctx = authenticated_tenant_context(state, headers).await?;
    if !ctx.has_known_role(&Role::TenantAdmin) && !ctx.has_known_role(&Role::PlatformAdmin) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for data-subject requests",
        ));
    }
    if req.user_id.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "userId is required",
        ));
    }
    Ok(ctx.tenant_id)
}

/// The GDPR store; its tables are created by migration 052.
fn gdpr_storage(state: &AppState) -> PostgresGdprStorage {
    PostgresGdprStorage::new(state.postgres.pool().clone())
}

#[tracing::instrument(skip_all)]
async fn handle_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<DataSubjectRequest>,
) -> impl IntoResponse {
    let tenant = match admin_tenant(&state, &headers, &req).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let gdpr = gdpr_storage(&state);
    let mut export = match gdpr.export_user_data(tenant.as_str(), &req.user_id).await {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(error = %e, "GDPR export failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "export_failed",
                "Export failed",
            );
        }
    };
    match memory::owner_data::memories_of_user(&state.memory_manager, &tenant, &req.user_id).await {
        Ok(entries) => {
            export.vector_memories = entries
                .into_iter()
                .map(|mut e| {
                    // The embedding is derived data, not the user's.
                    e.embedding = None;
                    serde_json::to_value(e).unwrap_or_default()
                })
                .collect();
        }
        Err(e) => {
            tracing::error!(error = %e, "GDPR export of vector memories failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "export_failed",
                "Export failed",
            );
        }
    }
    (StatusCode::OK, Json(json!(export))).into_response()
}

#[tracing::instrument(skip_all)]
async fn handle_erase(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<DataSubjectRequest>,
) -> impl IntoResponse {
    let tenant = match admin_tenant(&state, &headers, &req).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let gdpr = gdpr_storage(&state);
    // Vector store first: its ids come from the store itself, and a retry
    // after a partial failure finds the rest.
    let erased = match memory::owner_data::erase_memories_of_user(
        &state.memory_manager,
        &tenant,
        &req.user_id,
    )
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!(error = %e, "GDPR erasure of vector memories failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "erase_failed",
                "Erasure failed",
            );
        }
    };
    let redis = state.redis_conn.as_deref();
    match gdpr
        .delete_user_data(tenant.as_str(), &req.user_id, redis)
        .await
    {
        Ok(result) => (
            StatusCode::OK,
            Json(json!({
                "result": result,
                "erasedVectorMemoryIds": erased,
            })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "GDPR erasure failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "erase_failed",
                "Erasure failed",
            )
        }
    }
}
