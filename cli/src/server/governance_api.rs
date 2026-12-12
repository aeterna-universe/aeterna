//! `/api/v1/governance/*`: drift status and configuration, suppressions,
//! proposal review, job status and governance-event replay.
//!
//! Every handler resolves the caller with [`authz::tenant_caller`] (the
//! authenticated identity, its membership-checked tenant and its stored
//! roles) and decides in code before calling the dashboard functions of
//! [`knowledge::api`]:
//!
//! | Route | Who |
//! |---|---|
//! | `GET /governance/drift/{project}`, `GET /governance/drift-config/{project}`, `GET /governance/projects/{project}/suppressions` | a role on the project or an ancestor |
//! | `GET /governance/reports/{org}` | a role on the organization or an ancestor |
//! | `PUT /governance/drift-config/{project}`, `POST /governance/suppressions`, `DELETE /governance/suppressions/{id}` | Admin on the project or an ancestor |
//! | `GET /governance/proposals` | a role in the tenant |
//! | `POST /governance/proposals/{path}/approve`, `.../reject` | curation rights at the item's layer ([`knowledge::manager::KnowledgeManager::review_item`]) |
//! | `GET /governance/jobs`, `GET /governance/events/replay` | TenantAdmin |

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use knowledge::api as dashboard;
use knowledge::manager::KnowledgeManagerError;
use mk_core::types::{GovernanceEvent, KnowledgeLayer};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use super::authz::{authz_response, tenant_caller};

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/governance/drift/{project_id}", get(get_drift_status))
        .route("/governance/reports/{org_id}", get(get_org_report))
        .route(
            "/governance/proposals/{proposal_id}/approve",
            post(approve_proposal),
        )
        .route(
            "/governance/proposals/{proposal_id}/reject",
            post(reject_proposal),
        )
        .route("/governance/proposals", get(list_proposals))
        .route("/governance/jobs", get(get_job_status))
        .route("/governance/events/replay", get(replay_events))
        .route("/governance/suppressions", post(create_suppression))
        .route(
            "/governance/projects/{project_id}/suppressions",
            get(list_suppressions),
        )
        .route(
            "/governance/suppressions/{suppression_id}",
            delete(delete_suppression),
        )
        .route(
            "/governance/drift-config/{project_id}",
            get(get_drift_config).put(save_drift_config),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct ReviewQuery {
    layer: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RejectQuery {
    reason: String,
    layer: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JobStatusQuery {
    job_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReplayEventsQuery {
    since_timestamp: i64,
    limit: usize,
}

#[derive(Debug, Deserialize)]
struct CreateSuppressionQuery {
    project_id: String,
    policy_id: String,
    reason: String,
    rule_pattern: Option<String>,
    expires_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct SaveDriftConfigBody {
    threshold: f32,
    low_confidence_threshold: Option<f32>,
    auto_suppress_info: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ListProposalsQuery {
    layer: Option<String>,
}

/// Most events one replay returns.
const MAX_REPLAY_LIMIT: usize = 1000;

fn parse_layer(value: Option<&str>) -> Result<KnowledgeLayer, Response> {
    match value.unwrap_or("project") {
        "tenant" => Ok(KnowledgeLayer::Tenant),
        "org" | "organization" => Ok(KnowledgeLayer::Org),
        "team" => Ok(KnowledgeLayer::Team),
        "project" => Ok(KnowledgeLayer::Project),
        other => Err(error(
            StatusCode::BAD_REQUEST,
            "invalid_layer",
            &format!("unknown knowledge layer '{other}'"),
        )),
    }
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({"error": code, "message": message}))).into_response()
}

/// A failure of the dashboard functions: logged, never passed to the
/// caller verbatim.
fn internal(err: &anyhow::Error) -> Response {
    tracing::error!(error = %err, "governance dashboard request failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "governance_error",
        "The governance request failed",
    )
}

/// The caller, if it holds a role on `unit_id` (or an ancestor).
macro_rules! member_of_unit {
    ($state:expr, $headers:expr, $unit:expr) => {{
        let (ctx, caller) = match tenant_caller(&$state, &$headers).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Err(e) = caller
            .require_unit_member($state.postgres.as_ref(), $unit)
            .await
        {
            return authz_response(&e);
        }
        ctx
    }};
}

/// The caller, if it is an Admin of `unit_id` (or an ancestor).
macro_rules! admin_of_unit {
    ($state:expr, $headers:expr, $unit:expr) => {{
        let (ctx, caller) = match tenant_caller(&$state, &$headers).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Err(e) = caller
            .require_unit_admin($state.postgres.as_ref(), $unit)
            .await
        {
            return authz_response(&e);
        }
        ctx
    }};
}

async fn get_drift_status(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = member_of_unit!(state, headers, &project_id);
    match dashboard::get_drift_status(state.governance_dashboard.clone(), &ctx, &project_id).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn get_org_report(
    State(state): State<Arc<AppState>>,
    Path(org_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = member_of_unit!(state, headers, &org_id);
    match dashboard::get_org_report(state.governance_dashboard.clone(), &ctx, &org_id).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn review(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    layer: Option<&str>,
    rejection_reason: Option<&str>,
) -> Response {
    let (ctx, _caller) = match tenant_caller(state, headers).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let layer = match parse_layer(layer) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    match state
        .knowledge_manager
        .review_item(ctx.clone(), layer, path, rejection_reason)
        .await
    {
        Ok(_) => {
            let timestamp = chrono::Utc::now().timestamp();
            let event = match rejection_reason {
                None => GovernanceEvent::RequestApproved {
                    request_id: path.to_string(),
                    approver_id: ctx.user_id.to_string(),
                    fully_approved: true,
                    tenant_id: ctx.tenant_id.clone(),
                    timestamp,
                },
                Some(reason) => GovernanceEvent::RequestRejected {
                    request_id: path.to_string(),
                    rejector_id: ctx.user_id.to_string(),
                    reason: reason.to_string(),
                    tenant_id: ctx.tenant_id.clone(),
                    timestamp,
                },
            };
            if let Err(e) = state.governance_engine.publish_event(event).await {
                tracing::warn!(error = ?e, "failed to publish the review event");
            }
            StatusCode::OK.into_response()
        }
        Err(KnowledgeManagerError::Authorization(message)) => {
            error(StatusCode::FORBIDDEN, "forbidden", &message)
        }
        Err(KnowledgeManagerError::ForbiddenCrossTenant) => error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "cross-tenant review is not permitted",
        ),
        Err(KnowledgeManagerError::SourceNotFound(_)) => {
            error(StatusCode::NOT_FOUND, "not_found", "no such knowledge item")
        }
        Err(err) => internal(&anyhow::anyhow!(err)),
    }
}

async fn approve_proposal(
    State(state): State<Arc<AppState>>,
    Path(proposal_id): Path<String>,
    Query(query): Query<ReviewQuery>,
    headers: HeaderMap,
) -> Response {
    review(&state, &headers, &proposal_id, query.layer.as_deref(), None).await
}

async fn reject_proposal(
    State(state): State<Arc<AppState>>,
    Path(proposal_id): Path<String>,
    Query(query): Query<RejectQuery>,
    headers: HeaderMap,
) -> Response {
    review(
        &state,
        &headers,
        &proposal_id,
        query.layer.as_deref(),
        Some(&query.reason),
    )
    .await
}

async fn list_proposals(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListProposalsQuery>,
    headers: HeaderMap,
) -> Response {
    let (ctx, caller) = match tenant_caller(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = caller.require_tenant_member() {
        return authz_response(&e);
    }
    let layer = match query.layer.as_deref().map(|l| parse_layer(Some(l))) {
        Some(Ok(l)) => Some(l),
        Some(Err(resp)) => return resp,
        None => None,
    };
    match state.governance_dashboard.list_proposals(&ctx, layer).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn get_job_status(
    State(state): State<Arc<AppState>>,
    Query(query): Query<JobStatusQuery>,
    headers: HeaderMap,
) -> Response {
    let (ctx, caller) = match tenant_caller(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = caller.require_tenant_admin() {
        return authz_response(&e);
    }
    match dashboard::get_job_status(
        state.governance_dashboard.clone(),
        &ctx,
        query.job_name.as_deref(),
    )
    .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn replay_events(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ReplayEventsQuery>,
    headers: HeaderMap,
) -> Response {
    let (ctx, caller) = match tenant_caller(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = caller.require_tenant_admin() {
        return authz_response(&e);
    }
    match dashboard::replay_events(
        state.governance_dashboard.clone(),
        &ctx,
        query.since_timestamp,
        query.limit.min(MAX_REPLAY_LIMIT),
    )
    .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn create_suppression(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CreateSuppressionQuery>,
    headers: HeaderMap,
) -> Response {
    let ctx = admin_of_unit!(state, headers, &query.project_id);
    match dashboard::create_suppression(
        state.governance_dashboard.clone(),
        &ctx,
        &query.project_id,
        &query.policy_id,
        &query.reason,
        query.rule_pattern.as_deref(),
        query.expires_at,
    )
    .await
    {
        Ok(result) => (StatusCode::CREATED, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn list_suppressions(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = member_of_unit!(state, headers, &project_id);
    match dashboard::list_suppressions(state.governance_dashboard.clone(), &ctx, &project_id).await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn delete_suppression(
    State(state): State<Arc<AppState>>,
    Path(suppression_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (ctx, caller) = match tenant_caller(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let project = match state
        .postgres
        .suppression_project(ctx.tenant_id.as_str(), &suppression_id)
        .await
    {
        Ok(Some(p)) => p,
        Ok(None) => {
            return error(StatusCode::NOT_FOUND, "not_found", "no such suppression");
        }
        Err(err) => return internal(&anyhow::anyhow!(err)),
    };
    if let Err(e) = caller
        .require_unit_admin(state.postgres.as_ref(), &project)
        .await
    {
        return authz_response(&e);
    }
    match dashboard::delete_suppression(state.governance_dashboard.clone(), &ctx, &suppression_id)
        .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(err) => internal(&err),
    }
}

async fn get_drift_config(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = member_of_unit!(state, headers, &project_id);
    match dashboard::get_drift_config(state.governance_dashboard.clone(), &ctx, &project_id).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => internal(&err),
    }
}

async fn save_drift_config(
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SaveDriftConfigBody>,
) -> Response {
    let ctx = admin_of_unit!(state, headers, &project_id);
    match dashboard::save_drift_config(
        state.governance_dashboard.clone(),
        &ctx,
        &project_id,
        body.threshold,
        body.low_confidence_threshold,
        body.auto_suppress_info,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(err) => internal(&err),
    }
}
