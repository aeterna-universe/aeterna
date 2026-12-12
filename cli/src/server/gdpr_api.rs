//! Data-subject requests (GDPR): export and erase one user's data in the
//! tenant the caller acts in.
//!
//! - `POST /api/v1/admin/gdpr/export` `{"userId": …}`
//! - `POST /api/v1/admin/gdpr/erase` `{"userId": …}`
//!
//! Both need TenantAdmin of the tenant on stored roles (or PlatformAdmin).
//! `userId` must be the id of an existing user who is a member of that
//! tenant (holds a role there, or a membership record that outlives revoked
//! roles, migration 064): `400` for anything that is not a user id, `404`
//! for a user who is not a member. A tenant's administrator cannot make
//! someone a member by granting a role: membership comes from registration
//! or an invitation in the tenant, its identity provider, or a
//! PlatformAdmin. Erasing the tenant's last TenantAdmin is
//! refused (`409`).
//!
//! Erasure, in the tenant:
//!
//! - the vector store: every memory the user wrote, in every layer, with
//!   its graph node and compaction state, and every copy promoted from one
//!   of them ([`memory::owner_data`]);
//! - Postgres ([`storage::gdpr`]): deletes the sync store rows
//!   (`memory_entries`), the trajectory history, the graph link jobs of the
//!   user's memories, the hindsight notes and error signatures derived from
//!   the user's episodes, consents, role assignments (each audited as
//!   `role_revoked` under the pseudonym) and the tenant's membership; the
//!   `users` identity itself only when no other tenant holds a membership or
//!   a role of the user and the user's home tenant is this tenant, unknown,
//!   or gone, with the copies of that row in `referential_audit_log`;
//! - audit and governance records of this tenant only (`governance_events`,
//!   `approval_requests`, `gdpr_audit_logs` by `tenant_id`;
//!   `governance_audit_log` and `referential_audit_log` by
//!   `acting_as_tenant_id`; another tenant's records are never rewritten,
//!   and one tenant's erasure never stops another's) keep their trail: every
//!   value equal to the user's id (whole values only, never substrings) is
//!   replaced by a pseudonym, a keyed HMAC of (tenant, user id) under the
//!   instance's key, so it is the same on every erasure and links to nothing
//!   else; the erasure is logged under the pseudonym;
//! - knowledge the user authored (repository items and `knowledge_items`)
//!   stays the tenant's, attributed to the pseudonym;
//! - a tombstone (`gdpr_erasures`, pseudonym only) makes archive import drop
//!   the subject's records, so restoring an older backup does not bring them
//!   back;
//! - Redis: the user's cached keys (when Redis is configured).
//!
//! Not covered: hindsight notes written before their owner was recorded
//! (migration 057), free text in which another user typed the subject's
//! name, the history of the knowledge repository, and backup archives
//! themselves, which expire with the archive retention
//! (`AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS`).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use storage::gdpr::{GdprOperations, PostgresGdprStorage};

use super::AppState;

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

fn last_tenant_admin() -> axum::response::Response {
    error(
        StatusCode::CONFLICT,
        "last_tenant_admin",
        "refusing to erase the last TenantAdmin of the tenant",
    )
}

/// The tenant to act in, if the caller may handle its data-subject
/// requests (TenantAdmin of the tenant, on stored roles, or PlatformAdmin)
/// and the subject is an existing user who is a member of that tenant.
///
/// The subject is checked before anything is read or changed: `400` for a
/// value that is not a user id, `404` for a user who is not a member of the
/// tenant (an unknown id, a member of another tenant).
async fn admin_tenant(
    state: &AppState,
    headers: &HeaderMap,
    req: &DataSubjectRequest,
) -> Result<(mk_core::types::TenantId, String), axum::response::Response> {
    let (ctx, _caller) = super::authz::require_tenant_admin(state, headers).await?;
    let subject = req.user_id.trim();
    if uuid::Uuid::parse_str(subject).is_err() || subject != req.user_id {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "userId must be the id of a user",
        ));
    }
    match gdpr_storage(state)
        .is_member(ctx.tenant_id.as_str(), subject)
        .await
    {
        Ok(true) => Ok((ctx.tenant_id, ctx.user_id.as_str().to_string())),
        Ok(false) => Err(error(
            StatusCode::NOT_FOUND,
            "subject_not_found",
            "No member of this tenant has that user id",
        )),
        Err(e) => {
            tracing::error!(error = %e, "GDPR subject lookup failed");
            Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "subject_lookup_failed",
                "The subject could not be looked up",
            ))
        }
    }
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
        Ok((t, _)) => t,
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
    let (tenant, actor) = match admin_tenant(&state, &headers, &req).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };
    let gdpr = gdpr_storage(&state);
    // The database refuses to remove the last TenantAdmin at commit
    // (migration 059); refuse before the vector store is touched.
    match gdpr
        .is_last_tenant_admin(tenant.as_str(), &req.user_id)
        .await
    {
        Ok(false) => {}
        Ok(true) => return last_tenant_admin(),
        Err(e) => {
            tracing::error!(error = %e, "GDPR last-admin check failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "erase_failed",
                "Erasure failed",
            );
        }
    }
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
        .erase_subject(tenant.as_str(), &req.user_id, Some(&actor), redis)
        .await
    {
        Ok(result) => {
            // Knowledge the subject authored stays the tenant's, attributed
            // to the pseudonym.
            let reassigned = match state
                .knowledge_manager
                .reassign_author(&tenant, &req.user_id, &result.pseudonym)
                .await
            {
                Ok(paths) => paths,
                Err(e) => {
                    tracing::error!(error = %e, "GDPR reassignment of knowledge failed");
                    return error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "erase_failed",
                        "Erasure failed",
                    );
                }
            };
            (
                StatusCode::OK,
                Json(json!({
                    "result": result,
                    "erasedVectorMemoryIds": erased,
                    "reassignedKnowledgePaths": reassigned,
                })),
            )
                .into_response()
        }
        Err(storage::gdpr::GdprError::LastTenantAdmin) => last_tenant_admin(),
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
