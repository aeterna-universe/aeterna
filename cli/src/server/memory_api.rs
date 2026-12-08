use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{AppState, authenticated_tenant_context};

/// The project and session a memory request acts in.
///
/// The user comes from the authenticated identity and the tenant from the
/// tenant header; neither can be named here. `projectId` must be a project
/// of the tenant on which the caller holds a role (on the project, its team
/// or org), or the caller must be a tenant or platform admin; its team and
/// org are derived from the unit hierarchy, never taken from the request.
/// `sessionId` is the caller's own client session: Session-layer memories
/// are scoped by user *and* session, so naming another session only ever
/// reaches the caller's own memories of it.
#[derive(Debug, Default, Deserialize)]
pub struct ScopeParams {
    #[serde(rename = "projectId", default)]
    pub project_id: Option<String>,
    /// The project by name, for clients that know only the name: it must
    /// name exactly one project of the tenant. Not together with
    /// `projectId`.
    #[serde(rename = "projectName", default)]
    pub project_name: Option<String>,
    #[serde(rename = "sessionId", default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MemorySearchRequest {
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Minimum vector similarity (`metadata.score`) of a hit; lower hits are
    /// dropped before graph re-ranking. Default `0`: no minimum.
    #[serde(default)]
    pub threshold: f32,
    #[serde(default)]
    pub filters: serde_json::Map<String, serde_json::Value>,
    #[serde(rename = "contextSummary")]
    pub context_summary: Option<String>,
    /// Graph retrieval mode: `off`, `fixed_depth`, `anchor_intersection` or
    /// `ppr`. Omitted: the configured default
    /// (`providers.graph.retrieval.default_mode`).
    #[serde(rename = "graphMode", default)]
    pub graph_mode: Option<String>,
    /// Valid-time instant (RFC 3339) at which graph edges are evaluated.
    /// Omitted: now.
    #[serde(rename = "asOf", default)]
    pub as_of: Option<String>,
    /// `true`: replace every compaction summary in the results by all the
    /// memories it replaced (up to `AETERNA_ZOOM_IN_MAX_SOURCES`, best first,
    /// tagged `metadata.expanded_from`), whatever their score; the list is
    /// then cut to `limit`. A summary stays only if its sources cannot be
    /// loaded within `AETERNA_ZOOM_IN_TIMEOUT_MS`. Default `false`: only
    /// summaries scoring below `AETERNA_ZOOM_IN_THRESHOLD` are zoomed, and
    /// only into sources that score at least as well as the summary.
    #[serde(rename = "expandCompacted", default)]
    pub expand_compacted: bool,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Deserialize)]
pub struct MemoryAddRequest {
    pub content: String,
    pub layer: String,
    #[serde(default)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
    /// When the memory happened (RFC 3339); default now. Sets its
    /// creation time and its graph edges' valid-from. At most
    /// `MAX_FUTURE_SKEW_SECS` ahead of the server.
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Deserialize)]
pub struct MemoryDeleteRequest {
    pub layer: String,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Deserialize)]
pub struct MemoryListRequest {
    pub layer: String,
    #[serde(default = "default_list_limit")]
    pub limit: usize,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Deserialize)]
pub struct MemoryFeedbackRequest {
    #[serde(rename = "memoryId")]
    pub memory_id: String,
    pub layer: String,
    #[serde(rename = "rewardType")]
    pub reward_type: String,
    pub score: f32,
    pub reasoning: Option<String>,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Serialize)]
pub struct DiscoveryResponse {
    pub service: &'static str,
    pub version: &'static str,
    pub endpoints: Vec<EndpointInfo>,
}

#[derive(Debug, Serialize)]
pub struct EndpointInfo {
    pub path: &'static str,
    pub method: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Serialize)]
pub struct MemorySearchResponse {
    pub items: Vec<mk_core::types::MemoryEntry>,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct MemoryAddResponse {
    #[serde(rename = "memoryId")]
    pub memory_id: String,
    pub layer: String,
}

#[derive(Debug, Serialize)]
pub struct MessageResponse {
    pub success: bool,
    pub message: String,
}

fn default_limit() -> usize {
    10
}

fn default_list_limit() -> usize {
    20
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/memory", get(discovery_handler))
        .route("/memory/search", post(search_handler))
        .route("/memory/add", post(add_handler))
        .route("/memory/list", post(list_handler))
        .route("/memory/feedback", post(feedback_handler))
        .route("/memory/link-status", get(link_status_handler))
        .route("/memory/{id}", delete(delete_handler))
        .route("/memory/{id}/uncompact", post(uncompact_handler))
        .with_state(state)
}

async fn discovery_handler() -> impl IntoResponse {
    Json(DiscoveryResponse {
        service: "aeterna-memory",
        version: env!("CARGO_PKG_VERSION"),
        endpoints: vec![
            EndpointInfo {
                path: "/api/v1/memory",
                method: "GET",
                description: "Memory service discovery",
            },
            EndpointInfo {
                path: "/api/v1/memory/search",
                method: "POST",
                description: "Search memories with optional reasoning",
            },
            EndpointInfo {
                path: "/api/v1/memory/add",
                method: "POST",
                description: "Store a new memory",
            },
            EndpointInfo {
                path: "/api/v1/memory/list",
                method: "POST",
                description: "List memories from a layer",
            },
            EndpointInfo {
                path: "/api/v1/memory/feedback",
                method: "POST",
                description: "Record memory feedback",
            },
            EndpointInfo {
                path: "/api/v1/memory/link-status",
                method: "GET",
                description: "Graph-linker job counts for the caller's tenant",
            },
            EndpointInfo {
                path: "/api/v1/memory/{id}",
                method: "DELETE",
                description: "Delete a memory from a layer",
            },
        ],
    })
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemorySearchRequest>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &req.scope, MEMORY_READ).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let (graph_mode, as_of) =
        match parse_graph_params(req.graph_mode.as_deref(), req.as_of.as_deref()) {
            Ok(params) => params,
            Err(response) => return response,
        };

    let options = search_options(&req, graph_mode, as_of);
    let ctx_for_touch = ctx.clone();
    match state
        .memory_manager
        .search_text_with_options(
            ctx,
            &req.query,
            req.limit,
            req.threshold,
            req.filters.into_iter().collect::<HashMap<_, _>>(),
            req.context_summary.as_deref(),
            options,
        )
        .await
    {
        Ok((items, reasoning_trace)) => {
            // Touch last_accessed_at for returned entries so importance decay
            // knows when a memory was last useful.
            if !items.is_empty() {
                let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
                let now_epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let pool = state.postgres.pool().clone();
                // Only rows of this tenant that the caller can see: the
                // touch feeds importance decay, so it must not reach another
                // owner's sync entries that happen to share an id.
                let mut touch = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                    "UPDATE memory_entries SET last_accessed_at = ",
                );
                touch
                    .push_bind(now_epoch)
                    .push(" WHERE tenant_id = ")
                    .push_bind(ctx_for_touch.tenant_id.as_str().to_string())
                    .push(" AND id = ANY(")
                    .push_bind(ids)
                    .push(") AND ");
                storage::owner_sql::push_visible(
                    &mut touch,
                    &ctx_for_touch,
                    &mk_core::visibility::ALL_LAYERS,
                );
                tokio::spawn(async move {
                    let res = touch.build().execute(&pool).await;
                    if let Err(e) = res {
                        tracing::debug!(error = %e, "Failed to update last_accessed_at");
                    }
                });
            }

            let reasoning = reasoning_trace.map(|trace| {
                serde_json::json!({
                    "strategy": trace.strategy.to_string(),
                    "refinedQuery": trace.refined_query,
                    "thoughtProcess": trace.thought_process,
                    "durationMs": trace.duration_ms,
                    "timedOut": trace.timed_out,
                })
            });

            (
                StatusCode::OK,
                Json(MemorySearchResponse {
                    total: items.len(),
                    items,
                    reasoning,
                }),
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "memory search failed");
            memory_error_response(&err.to_string(), "memory_search_failed")
        }
    }
}

async fn add_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemoryAddRequest>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &req.scope, MEMORY_WRITE).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let layer = match parse_memory_layer(&req.layer) {
        Ok(layer) => layer,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_layer", message),
    };

    if let Err(response) = check_add_metadata(&req.metadata) {
        return response;
    }
    let occurred_at = match req
        .timestamp
        .as_deref()
        .map(|raw| memory::manager::parse_occurred_at(raw, chrono::Utc::now()))
        .transpose()
    {
        Ok(at) => at,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_timestamp", &message);
        }
    };

    match state
        .memory_manager
        .add_at(
            ctx,
            &req.content,
            layer,
            req.metadata.into_iter().collect(),
            occurred_at,
        )
        .await
    {
        Ok(memory_id) => (
            StatusCode::OK,
            Json(MemoryAddResponse {
                memory_id,
                layer: req.layer,
            }),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error = %err, layer = %req.layer, "memory add failed");
            memory_error_response(&err.to_string(), "memory_add_failed")
        }
    }
}

/// `GET /api/v1/memory/link-status`: the graph-linker jobs, by status, of
/// the memories the caller can see in the scope the query names
/// (`projectId` / `projectName`, `sessionId`, as for search; without a
/// project, the caller's own private-layer memories and the Tenant layer).
/// Clients use `open == 0 && total >= memories added` to know that linking
/// of what they wrote has finished (enqueue is asynchronous, so `total` can
/// lag the adds briefly).
async fn link_status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(scope): Query<ScopeParams>,
) -> impl IntoResponse {
    use storage::graph_link_queue::{GraphLinkQueue, PgGraphLinkQueue};

    let ctx = match scoped_context(&state, &headers, &scope, MEMORY_READ).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let enabled = state.config.providers.graph.linker.enabled;
    let queue = PgGraphLinkQueue::new(state.postgres.pool().clone());
    match queue.visible_status_counts(&ctx).await {
        Ok(counts) => (
            StatusCode::OK,
            Json(link_status_body(enabled, ctx.tenant_id.as_str(), counts)),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "link status query failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "link_status_failed",
                &err.to_string(),
            )
        }
    }
}

fn link_status_body(
    linker_enabled: bool,
    tenant_id: &str,
    counts: storage::graph_link_queue::LinkStatusCounts,
) -> serde_json::Value {
    serde_json::json!({
        "tenantId": tenant_id,
        "linkerEnabled": linker_enabled,
        "pending": counts.pending,
        "leased": counts.leased,
        "done": counts.done,
        "skipped": counts.skipped,
        "dead": counts.dead,
        "open": counts.open(),
        "total": counts.total(),
    })
}

async fn list_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemoryListRequest>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &req.scope, MEMORY_READ).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let layer = match parse_memory_layer(&req.layer) {
        Ok(layer) => layer,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_layer", message),
    };

    match state.memory_manager.list_all_from_layer(ctx, layer).await {
        Ok(mut items) => {
            items.truncate(req.limit);
            (
                StatusCode::OK,
                Json(MemorySearchResponse {
                    total: items.len(),
                    items,
                    reasoning: None,
                }),
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, layer = %req.layer, "memory list failed");
            memory_error_response(&err.to_string(), "memory_list_failed")
        }
    }
}

async fn feedback_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemoryFeedbackRequest>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &req.scope, MEMORY_WRITE).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let layer = match parse_memory_layer(&req.layer) {
        Ok(layer) => layer,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_layer", message),
    };

    let reward_type = match parse_reward_type(&req.reward_type) {
        Ok(reward_type) => reward_type,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_feedback_type", message);
        }
    };

    let reward = mk_core::types::RewardSignal {
        reward_type,
        score: req.score,
        reasoning: req.reasoning,
        agent_id: ctx.agent_id.clone(),
        timestamp: chrono::Utc::now().timestamp(),
    };

    match state
        .memory_manager
        .record_reward(ctx, layer, &req.memory_id, reward)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(MessageResponse {
                success: true,
                message: "Reward recorded successfully".to_string(),
            }),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(
                error = %err,
                memory_id = %req.memory_id,
                layer = %req.layer,
                "memory feedback failed"
            );
            memory_error_response(&err.to_string(), "memory_feedback_failed")
        }
    }
}

async fn delete_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(memory_id): Path<String>,
    Json(req): Json<MemoryDeleteRequest>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &req.scope, MEMORY_DELETE).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let layer = match parse_memory_layer(&req.layer) {
        Ok(layer) => layer,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_layer", message),
    };

    match state
        .memory_manager
        .delete_from_layer(ctx, layer, &memory_id)
        .await
    {
        // Unknown in this tenant (also: another tenant's id): nothing was
        // deleted, so do not report success.
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "memory_not_found",
            "No memory with this id in this layer",
        ),
        Ok(true) => (
            StatusCode::OK,
            Json(MessageResponse {
                success: true,
                message: "Memory deleted successfully".to_string(),
            }),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(
                error = %err,
                memory_id = %memory_id,
                layer = %req.layer,
                "memory delete failed"
            );
            memory_error_response(&err.to_string(), "memory_delete_failed")
        }
    }
}

/// `400 reserved_metadata_key` when the caller's metadata sets a key the
/// system writes itself (`memory::providers::RESERVED_METADATA_KEYS`).
fn check_add_metadata(
    metadata: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), axum::response::Response> {
    let reserved = memory::providers::reserved_metadata_keys(metadata.keys());
    if reserved.is_empty() {
        return Ok(());
    }
    Err(error_response(
        StatusCode::BAD_REQUEST,
        "reserved_metadata_key",
        &format!(
            "metadata key(s) reserved for internal use: {}",
            reserved.join(", ")
        ),
    ))
}

/// Per-request search options from the parsed request.
fn search_options(
    req: &MemorySearchRequest,
    graph_mode: Option<memory::graph_retrieval::GraphRetrievalMode>,
    as_of: Option<chrono::DateTime<chrono::Utc>>,
) -> memory::manager::SearchOptions {
    memory::manager::SearchOptions {
        graph_mode,
        as_of,
        expand_compacted: req.expand_compacted,
    }
}

/// `POST /memory/{id}/uncompact`: undo a compaction. `id` is the summary id.
///
/// Tenant-scoped (the tenant comes from the authenticated context) and
/// guarded by the `memory:add` permission, which the memory manager checks
/// against the summary's layer. `200` restores the sources, `404` means the
/// summary does not exist in this tenant.
///
/// The handler body is not unit tested (it needs a Postgres-backed
/// `AppState`); the logic lives in [`uncompact_response`].
async fn uncompact_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(summary_id): Path<String>,
    Query(scope): Query<ScopeParams>,
) -> impl IntoResponse {
    let ctx = match scoped_context(&state, &headers, &scope, MEMORY_WRITE).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    uncompact_response(&state.memory_manager, &ctx, &summary_id).await
}

/// Status and error code of a failed uncompact, by message (the manager
/// reports its failures as boxed string errors).
fn uncompact_error_status(message: &str) -> (StatusCode, &'static str) {
    if message.starts_with(memory::manager::WRITE_DENIED_ERROR) {
        (StatusCode::FORBIDDEN, "forbidden_layer")
    } else if message.contains("Permission denied") {
        (StatusCode::FORBIDDEN, "permission_denied")
    } else if message.contains("Compaction is not configured") {
        (StatusCode::NOT_IMPLEMENTED, "compaction_not_configured")
    } else if message.contains("in progress") {
        (StatusCode::CONFLICT, "compaction_in_progress")
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "memory_uncompact_failed")
    }
}

async fn uncompact_response(
    memory: &memory::manager::MemoryManager,
    ctx: &mk_core::types::TenantContext,
    summary_id: &str,
) -> axum::response::Response {
    match memory.uncompact(ctx, summary_id).await {
        Ok(true) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "summaryId": summary_id,
                "message": "Compaction reverted; the sources are visible again",
            })),
        )
            .into_response(),
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "summary_not_found",
            "No compaction summary with this id",
        ),
        Err(err) => {
            let message = err.to_string();
            let (status, code) = uncompact_error_status(&message);
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                tracing::error!(error = %message, summary_id, "memory uncompact failed");
            }
            error_response(status, code, &message)
        }
    }
}

type GraphParams = (
    Option<memory::graph_retrieval::GraphRetrievalMode>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// Parse the optional `graphMode` / `asOf` search parameters. Both omitted
/// yields `(None, None)`, which leaves search behaviour exactly as before.
/// An unknown mode or an `asOf` that is not RFC 3339 is a 400.
fn parse_graph_params(
    graph_mode: Option<&str>,
    as_of: Option<&str>,
) -> Result<GraphParams, axum::response::Response> {
    let mode = graph_mode
        .map(str::parse::<memory::graph_retrieval::GraphRetrievalMode>)
        .transpose()
        .map_err(|e| {
            error_response(
                StatusCode::BAD_REQUEST,
                "invalid_graph_mode",
                &e.to_string(),
            )
        })?;
    let as_of = as_of
        .map(chrono::DateTime::parse_from_rfc3339)
        .transpose()
        .map_err(|e| {
            error_response(
                StatusCode::BAD_REQUEST,
                "invalid_as_of",
                &format!("asOf must be an RFC 3339 timestamp: {e}"),
            )
        })?
        .map(|t| t.with_timezone(&chrono::Utc));
    Ok((mode, as_of))
}

pub(crate) fn parse_memory_layer(layer: &str) -> Result<mk_core::types::MemoryLayer, &'static str> {
    match layer.to_lowercase().as_str() {
        "agent" => Ok(mk_core::types::MemoryLayer::Agent),
        "user" => Ok(mk_core::types::MemoryLayer::User),
        "session" => Ok(mk_core::types::MemoryLayer::Session),
        "project" => Ok(mk_core::types::MemoryLayer::Project),
        "team" => Ok(mk_core::types::MemoryLayer::Team),
        "org" => Ok(mk_core::types::MemoryLayer::Org),
        "tenant" => Ok(mk_core::types::MemoryLayer::Tenant),
        _ => Err("Unknown memory layer"),
    }
}

fn parse_reward_type(reward_type: &str) -> Result<mk_core::types::RewardType, &'static str> {
    match reward_type.to_lowercase().as_str() {
        "helpful" => Ok(mk_core::types::RewardType::Helpful),
        "irrelevant" => Ok(mk_core::types::RewardType::Irrelevant),
        "outdated" => Ok(mk_core::types::RewardType::Outdated),
        "inaccurate" => Ok(mk_core::types::RewardType::Inaccurate),
        "duplicate" => Ok(mk_core::types::RewardType::Duplicate),
        _ => Err("Unknown feedback type"),
    }
}

/// The authenticated tenant context with the request's memory scope
/// ([`ScopeParams`]) resolved and authorised.
///
/// `404 project_not_found` when `projectId` (or `projectName`) names no
/// project of the tenant on which the caller holds a role (nor on its team
/// or org) and the caller is not a tenant or platform admin; `400
/// invalid_session_id` for an empty session id.
async fn scoped_context(
    state: &AppState,
    headers: &HeaderMap,
    params: &ScopeParams,
    capability: &str,
) -> Result<mk_core::types::TenantContext, axum::response::Response> {
    let ctx = tenant_context_from_request(state, headers, capability).await?;
    apply_scope(state, ctx, params).await
}

/// Add the memory scope a request names (`params`) to the caller's
/// context: the session as given, the project (by id, or by a name that
/// names one project of the tenant) once the caller is found to hold a role
/// on it, its team and org from the unit hierarchy. Shared by the HTTP
/// memory API and the MCP transport.
pub(crate) async fn apply_scope(
    state: &AppState,
    mut ctx: mk_core::types::TenantContext,
    params: &ScopeParams,
) -> Result<mk_core::types::TenantContext, axum::response::Response> {
    use mk_core::types::UnitType;

    if ctx.scope.service_principal
        && (params.session_id.is_some()
            || params.project_id.is_some()
            || params.project_name.is_some())
    {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "service_scope_not_supported",
            "A service token reaches only the Agent and Tenant layers; \
             it cannot name a project or session",
        ));
    }
    // Shared-layer write rights (`mk_core::visibility::may_write`): admin
    // from the server-resolved roles; Team and Org once the project's units
    // are known below.
    let internal = |e: storage::postgres::PostgresError| {
        tracing::error!(error = %e, "memory scope lookup failed");
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scope_lookup_failed",
            "The memory scope could not be resolved",
        )
    };
    let assignments = state
        .postgres
        .get_user_roles_scoped(&ctx, &ctx.user_id, &ctx.tenant_id)
        .await
        .map_err(internal)?;
    // A writing role (Developer and up) on one of `units`.
    let writes_on = |units: &[&str]| {
        assignments.iter().any(|(unit, role)| {
            mk_core::authz::rank(role) >= WRITER_RANK && units.contains(&unit.as_str())
        })
    };
    // PlatformAdmin comes only from the instance-scope row
    // (`get_user_roles_for_auth` drops tenant rows naming it).
    let platform_admin = ctx.has_known_role(&mk_core::types::Role::PlatformAdmin);
    let mut grant = mk_core::types::WriteGrant {
        admin: platform_admin
            || assignments.iter().any(|(unit, role)| {
                unit == ctx.tenant_id.as_str()
                    && matches!(
                        role,
                        mk_core::types::RoleIdentifier::Known(mk_core::types::Role::TenantAdmin)
                    )
            }),
        tenant: assignments
            .iter()
            .any(|(_, role)| mk_core::authz::rank(role) >= WRITER_RANK),
        ..mk_core::types::WriteGrant::default()
    };
    ctx.scope.write_grant = Some(grant);
    if let Some(session) = &params.session_id {
        if session.trim().is_empty() {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_session_id",
                "sessionId must not be empty",
            ));
        }
        ctx.scope.session_id = Some(session.clone());
    }
    let candidates: Vec<String> = match (&params.project_id, &params.project_name) {
        (Some(_), Some(_)) => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_project",
                "Give projectId or projectName, not both",
            ));
        }
        (Some(id), None) => vec![id.clone()],
        (None, Some(name)) => state
            .postgres
            .project_ids_named_scoped(&ctx, name)
            .await
            .map_err(internal)?,
        (None, None) => return Ok(ctx),
    };
    // The named projects the caller may act in, with their team and org. A
    // project the caller holds no role on is answered exactly like one
    // that does not exist, by id and by name (and does not make a name
    // ambiguous), so the answer reveals nothing about others' projects.
    let mut actable = Vec::new();
    for project_id in candidates {
        let unit = state
            .postgres
            .get_unit_scoped(&ctx, &project_id)
            .await
            .map_err(internal)?;
        if !unit.is_some_and(|u| u.unit_type == UnitType::Project) {
            continue;
        }
        let ancestors = state
            .postgres
            .get_ancestors_scoped(&ctx, &project_id)
            .await
            .map_err(internal)?;
        let team_id = ancestors
            .iter()
            .find(|u| u.unit_type == UnitType::Team)
            .map(|u| u.id.clone());
        let org_id = ancestors
            .iter()
            .find(|u| u.unit_type == UnitType::Organization)
            .map(|u| u.id.clone());
        let units: Vec<&str> = std::iter::once(project_id.as_str())
            .chain(team_id.as_deref())
            .chain(org_id.as_deref())
            .collect();
        if may_act_in_project(&ctx, &assignments, &units) {
            actable.push((project_id, team_id, org_id));
        }
    }
    if actable.len() > 1 {
        return Err(error_response(
            StatusCode::CONFLICT,
            "ambiguous_project_name",
            "More than one of your projects has this name; use projectId",
        ));
    }
    let Some((project_id, team_id, org_id)) = actable.pop() else {
        return Err(project_not_found());
    };
    let project_units: Vec<&str> = std::iter::once(project_id.as_str())
        .chain(team_id.as_deref())
        .chain(org_id.as_deref())
        .collect();
    grant.project = writes_on(&project_units);
    grant.team = team_id.as_deref().is_some_and(|t| writes_on(&[t]));
    grant.org = org_id.as_deref().is_some_and(|o| writes_on(&[o]));
    ctx.scope.write_grant = Some(grant);
    ctx.scope.project_id = Some(project_id);
    ctx.scope.team_id = team_id;
    ctx.scope.org_id = org_id;
    Ok(ctx)
}

/// Least [`mk_core::authz::rank`] of a role that writes shared memory
/// layers (Developer); Viewer and Agent rank below it.
const WRITER_RANK: u8 = 1;

fn project_not_found() -> axum::response::Response {
    error_response(
        StatusCode::NOT_FOUND,
        "project_not_found",
        "No such project in this tenant",
    )
}

/// Whether the caller may act in a project: a tenant or platform admin, or
/// a role on one of `units` (the project, its team, its org).
fn may_act_in_project(
    ctx: &mk_core::types::TenantContext,
    assignments: &[(String, mk_core::types::RoleIdentifier)],
    units: &[&str],
) -> bool {
    use mk_core::types::{Role, RoleIdentifier};
    ctx.has_known_role(&Role::PlatformAdmin)
        || assignments.iter().any(|(unit, role)| {
            units.contains(&unit.as_str())
                || (unit == ctx.tenant_id.as_str()
                    && matches!(role, RoleIdentifier::Known(Role::TenantAdmin)))
        })
}

/// Status of a failed memory operation, by message (the manager reports
/// its failures as boxed string errors): `400 missing_identifier` when the
/// request lacks the identifier of the layer's scope, `404
/// memory_not_found` when the memory is not visible to the caller, `500`
/// otherwise.
fn memory_error_response(message: &str, fallback: &str) -> axum::response::Response {
    if message.starts_with(memory::manager::MISSING_IDENTIFIER_ERROR) {
        error_response(StatusCode::BAD_REQUEST, "missing_identifier", message)
    } else if message.starts_with(memory::manager::WRITE_DENIED_ERROR) {
        error_response(StatusCode::FORBIDDEN, "forbidden_layer", message)
    } else if message.starts_with("Memory ") && message.contains(" not found") {
        error_response(StatusCode::NOT_FOUND, "memory_not_found", message)
    } else {
        error_response(StatusCode::INTERNAL_SERVER_ERROR, fallback, message)
    }
}

/// Capability a service token needs for memory reads (search, list,
/// link status; MCP search and graph tools).
pub(crate) const MEMORY_READ: &str = "memory:read";
/// Capability a service token needs for memory writes (add, feedback,
/// uncompact).
pub(crate) const MEMORY_WRITE: &str = "memory:write";
/// Capability a service token needs to delete a memory.
pub(crate) const MEMORY_DELETE: &str = "memory:delete";

/// The caller of a memory request: a service token's agent (which needs
/// `capability`), else the authenticated user
/// ([`authenticated_tenant_context`]).
pub(crate) async fn tenant_context_from_request(
    state: &AppState,
    headers: &HeaderMap,
    capability: &str,
) -> Result<mk_core::types::TenantContext, axum::response::Response> {
    match service_context(state, headers, capability).await? {
        Some(ctx) => Ok(ctx),
        None => authenticated_tenant_context(state, headers).await,
    }
}

/// The context of a service-token caller, or `None` when the bearer is not
/// a service token.
///
/// The principal is the token's agent in the token's tenant: user
/// `agent:<agent id>`, agent `<agent id>`, no roles, and
/// [`mk_core::types::MemoryScope::service_principal`] set, so it reaches
/// its own Agent-layer memories and the Tenant layer only. The token must
/// hold `capability` (`403 missing_capability`), and an `X-Tenant-ID`
/// naming another tenant is refused (`403 forbidden_tenant`).
pub(crate) async fn service_context(
    state: &AppState,
    headers: &HeaderMap,
    capability: &str,
) -> Result<Option<mk_core::types::TenantContext>, axum::response::Response> {
    use super::service_token_validator::{require_capability, validate_service_token_from_headers};
    use mk_core::types::{MemoryScope, TenantContext, TenantId, UserId};

    let Some(principal) = validate_service_token_from_headers(state, headers).await? else {
        return Ok(None);
    };
    require_capability(Some(&principal), capability)?;
    let tenant = principal.tenant_id.to_string();
    if let Some(named) = super::context::named_tenant(headers)
        && named != tenant
    {
        let slug = state
            .tenant_store
            .get_tenant(&tenant)
            .await
            .ok()
            .flatten()
            .map(|t| t.slug);
        if slug.as_deref() != Some(named) {
            return Err(error_response(
                StatusCode::FORBIDDEN,
                "forbidden_tenant",
                "A service token acts only in its own tenant",
            ));
        }
    }
    let agent = principal.agent_id.to_string();
    let (Some(tenant_id), Some(user_id)) = (
        TenantId::new(tenant),
        UserId::new(mk_core::visibility::service_user_id(&agent)),
    ) else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_service_token",
            "Service token identity is malformed",
        ));
    };
    let mut ctx = TenantContext::new(tenant_id, user_id);
    ctx.agent_id = Some(agent);
    ctx.scope = MemoryScope {
        service_principal: true,
        agent_capabilities: principal.scopes.clone(),
        ..MemoryScope::default()
    };
    Ok(Some(ctx))
}

fn error_response(status: StatusCode, error: &str, message: &str) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({
            "error": error,
            "message": message,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory::graph_retrieval::GraphRetrievalMode;

    #[test]
    fn scope_params_are_read_from_the_body() {
        let req: MemorySearchRequest =
            serde_json::from_str(r#"{"query": "q", "projectId": "p1", "sessionId": "s1"}"#)
                .expect("parse");
        assert_eq!(req.scope.project_id.as_deref(), Some("p1"));
        assert_eq!(req.scope.session_id.as_deref(), Some("s1"));
        let add: MemoryAddRequest =
            serde_json::from_str(r#"{"content": "c", "layer": "user"}"#).expect("parse");
        assert!(add.scope.project_id.is_none());
    }

    #[test]
    fn project_access_needs_a_role_on_the_project_or_an_ancestor_or_admin() {
        use mk_core::types::{Role, RoleIdentifier, TenantContext, TenantId, UserId};
        let ctx = TenantContext::new(
            TenantId::new("tenant-a".to_string()).expect("tenant"),
            UserId::new("user-b".to_string()).expect("user"),
        );
        let dev = RoleIdentifier::Known(Role::Developer);
        let units = ["px", "team-1", "org-1"];
        assert!(!may_act_in_project(&ctx, &[], &units));
        assert!(!may_act_in_project(
            &ctx,
            &[("py".to_string(), dev.clone())],
            &units
        ));
        assert!(may_act_in_project(
            &ctx,
            &[("px".to_string(), dev.clone())],
            &units
        ));
        assert!(may_act_in_project(
            &ctx,
            &[("org-1".to_string(), dev)],
            &units
        ));
        let mut admin = ctx.clone();
        admin.roles = vec![RoleIdentifier::Known(Role::TenantAdmin)];
        assert!(may_act_in_project(&admin, &[], &units));
    }

    #[test]
    fn memory_errors_map_to_statuses() {
        let status = |m: &str| memory_error_response(m, "x").status();
        assert_eq!(
            status("missing identifier: the project layer needs a project_id"),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status("Memory m1 not found in layer User"),
            StatusCode::NOT_FOUND
        );
        assert_eq!(status("qdrant down"), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn link_status_body_reports_counts_open_and_total() {
        let body = link_status_body(
            true,
            "t-1",
            storage::graph_link_queue::LinkStatusCounts {
                pending: 2,
                leased: 1,
                done: 5,
                skipped: 1,
                dead: 0,
            },
        );
        assert_eq!(body["tenantId"], "t-1");
        assert_eq!(body["linkerEnabled"], true);
        assert_eq!(body["open"], 3);
        assert_eq!(body["total"], 9);
        assert_eq!(body["done"], 5);
    }

    #[test]
    fn legacy_search_request_without_graph_fields_deserializes_unchanged() {
        let req: MemorySearchRequest =
            serde_json::from_str(r#"{"query": "q", "limit": 3}"#).expect("legacy body");
        assert_eq!(req.limit, 3);
        assert!(req.graph_mode.is_none());
        assert!(req.as_of.is_none());
    }

    #[test]
    fn search_request_reads_camel_case_graph_fields() {
        let req: MemorySearchRequest = serde_json::from_str(
            r#"{"query": "q", "graphMode": "ppr", "asOf": "2025-01-02T03:04:05Z"}"#,
        )
        .expect("body");
        assert_eq!(req.graph_mode.as_deref(), Some("ppr"));
        assert_eq!(req.as_of.as_deref(), Some("2025-01-02T03:04:05Z"));
    }

    #[test]
    fn omitted_graph_params_leave_the_default_behaviour() {
        let (mode, as_of) = parse_graph_params(None, None).expect("ok");
        assert!(mode.is_none(), "None means: use the configured default");
        assert!(as_of.is_none());
    }

    #[test]
    fn every_documented_mode_parses() {
        for (raw, expected) in [
            ("off", GraphRetrievalMode::Off),
            ("fixed_depth", GraphRetrievalMode::FixedDepth),
            (
                "anchor_intersection",
                GraphRetrievalMode::AnchorIntersection,
            ),
            ("ppr", GraphRetrievalMode::Ppr),
        ] {
            let (mode, _) = parse_graph_params(Some(raw), None).expect(raw);
            assert_eq!(mode, Some(expected));
        }
    }

    #[test]
    fn as_of_is_normalised_to_utc() {
        let (_, as_of) = parse_graph_params(None, Some("2025-01-02T04:04:05+01:00")).expect("ok");
        assert_eq!(
            as_of.expect("as_of").to_rfc3339(),
            "2025-01-02T03:04:05+00:00"
        );
    }

    #[test]
    fn invalid_mode_is_a_400() {
        let response = parse_graph_params(Some("bogus"), None).expect_err("must reject");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn invalid_as_of_is_a_400() {
        let response = parse_graph_params(None, Some("yesterday")).expect_err("must reject");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn graph_annotations_are_serialised_under_metadata_graph() {
        let mut entry = mk_core::types::MemoryEntry::default();
        entry.metadata.insert(
            "graph".to_string(),
            serde_json::json!({
                "mode": "anchor_intersection",
                "score": 0.5,
                "viaGraph": false,
                "supersededBy": [],
                "conflictsWith": [],
                "fallback": null,
            }),
        );
        let json = serde_json::to_value(MemorySearchResponse {
            total: 1,
            items: vec![entry],
            reasoning: None,
        })
        .expect("serialise");
        let graph = &json["items"][0]["metadata"]["graph"];
        for key in [
            "mode",
            "score",
            "viaGraph",
            "supersededBy",
            "conflictsWith",
            "fallback",
        ] {
            assert!(graph.get(key).is_some(), "missing metadata.graph.{key}");
        }
    }

    #[test]
    fn add_metadata_with_reserved_keys_is_a_400() {
        let ok: MemoryAddRequest = serde_json::from_str(
            r#"{"content": "c", "layer": "project", "metadata": {"session_id": "s", "source": "x"}}"#,
        )
        .expect("body");
        assert!(check_add_metadata(&ok.metadata).is_ok());
        for key in memory::providers::RESERVED_METADATA_KEYS {
            let mut metadata = serde_json::Map::new();
            metadata.insert(key.to_string(), serde_json::json!("forged"));
            let response = check_add_metadata(&metadata).expect_err(key);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{key}");
        }
    }

    // ----- expandCompacted and uncompact (task 4.6) --------------------------

    #[test]
    fn search_request_reads_expand_compacted() {
        let req: MemorySearchRequest =
            serde_json::from_str(r#"{"query": "q"}"#).expect("legacy body");
        assert!(!req.expand_compacted, "omitted means false");
        let req: MemorySearchRequest =
            serde_json::from_str(r#"{"query": "q", "expandCompacted": true}"#).expect("body");
        assert!(req.expand_compacted);
    }

    #[test]
    fn search_options_carry_expand_compacted_and_graph_params() {
        let req: MemorySearchRequest =
            serde_json::from_str(r#"{"query": "q", "expandCompacted": true}"#).expect("body");
        let options = search_options(&req, Some(GraphRetrievalMode::Ppr), None);
        assert!(options.expand_compacted);
        assert_eq!(options.graph_mode, Some(GraphRetrievalMode::Ppr));
        let legacy: MemorySearchRequest = serde_json::from_str(r#"{"query": "q"}"#).expect("body");
        assert!(!search_options(&legacy, None, None).expand_compacted);
    }

    #[test]
    fn uncompact_errors_map_to_statuses() {
        assert_eq!(
            uncompact_error_status("Permission denied"),
            (StatusCode::FORBIDDEN, "permission_denied")
        );
        assert_eq!(
            uncompact_error_status("Compaction is not configured"),
            (StatusCode::NOT_IMPLEMENTED, "compaction_not_configured")
        );
        assert_eq!(
            uncompact_error_status("compaction of this cluster is in progress"),
            (StatusCode::CONFLICT, "compaction_in_progress")
        );
        assert_eq!(
            uncompact_error_status("database exploded"),
            (StatusCode::INTERNAL_SERVER_ERROR, "memory_uncompact_failed")
        );
    }

    mod uncompact_flow {
        use super::*;
        use async_trait::async_trait;
        use memory::consolidation::compaction::{CompactionJob, cluster_key, summary_id_for};
        use memory::consolidation::{
            ConsolidationConfig, ConsolidationJob, DynLlm, JobDeadline, TenantLlmResolver,
            ZoomInConfig, system_context,
        };
        use memory::manager::MemoryManager;
        use memory::providers::MockProvider;
        use mk_core::traits::LlmService;
        use mk_core::types::{MemoryEntry, MemoryLayer, Policy, TenantContext, TenantId};
        use std::time::Duration;
        use storage::consolidation_store::{InMemoryCompactionStore, InMemoryConsolidationLedger};
        use storage::graph_link_queue::InMemoryGraphLinkQueue;
        use storage::trajectory_store::InMemoryTrajectoryStore;

        struct FixedLlm;

        #[async_trait]
        impl LlmService for FixedLlm {
            type Error = Box<dyn std::error::Error + Send + Sync>;
            async fn generate(&self, _: &str) -> Result<String, Self::Error> {
                Ok("summary of the cluster".to_string())
            }
            async fn analyze_drift(
                &self,
                _: &str,
                _: &[Policy],
            ) -> Result<mk_core::types::ValidationResult, Self::Error> {
                Err("unused".into())
            }
        }

        struct Resolver;

        #[async_trait]
        impl TenantLlmResolver for Resolver {
            async fn resolve_llm(&self, _: &TenantId) -> Option<Arc<DynLlm>> {
                Some(Arc::new(FixedLlm) as Arc<DynLlm>)
            }
        }

        fn ctx() -> TenantContext {
            system_context("t1").expect("ctx")
        }

        /// A caller acting in project `p1`, with the system context's roles.
        fn member() -> TenantContext {
            let mut c = ctx();
            c.scope = mk_core::types::MemoryScope::default();
            c.scope.project_id = Some("p1".to_string());
            c
        }

        fn source(id: &str, embedding: [f32; 3]) -> MemoryEntry {
            let old = chrono::Utc::now().timestamp() - 8 * 86_400;
            MemoryEntry {
                id: id.to_string(),
                content: format!("content of {id}"),
                embedding: Some(embedding.to_vec()),
                layer: MemoryLayer::Project,
                importance_score: Some(0.2),
                created_at: old,
                updated_at: old,
                ..MemoryEntry::default()
            }
        }

        async fn visible(memory: &MemoryManager) -> Vec<String> {
            let mut ids: Vec<String> = memory
                .search_hierarchical(member(), vec![1.0, 0.0, 0.0], 100, HashMap::new())
                .await
                .expect("search")
                .into_iter()
                .map(|e| e.id)
                .collect();
            ids.sort();
            ids
        }

        /// A manager with compaction support and a compacted cluster of
        /// `s1..s3`; returns the summary id.
        async fn compacted() -> (MemoryManager, String) {
            let store = Arc::new(InMemoryCompactionStore::new());
            let ledger = Arc::new(InMemoryConsolidationLedger::new());
            let memory = Arc::new(MemoryManager::new().with_compaction(
                store.clone(),
                ledger.clone(),
                ZoomInConfig::default(),
            ));
            memory
                .register_provider(MemoryLayer::Project, Arc::new(MockProvider::new()))
                .await;
            for (id, emb) in [
                ("s1", [1.0, 0.0, 0.0]),
                ("s2", [0.99, 0.1, 0.0]),
                ("s3", [0.98, 0.05, 0.05]),
            ] {
                memory
                    .add_to_layer(member(), MemoryLayer::Project, source(id, emb))
                    .await
                    .expect("add");
            }
            let job = CompactionJob::new(
                memory.clone(),
                Arc::new(InMemoryTrajectoryStore::new()),
                ledger,
                store,
                Arc::new(InMemoryGraphLinkQueue::new()),
                Arc::new(Resolver),
                &ConsolidationConfig::default(),
            );
            job.run_for_tenant(&ctx(), &JobDeadline::after(Duration::from_secs(30)))
                .await
                .expect("compact");
            drop(job);
            let members: Vec<String> = ["s1", "s2", "s3"].map(String::from).to_vec();
            let summary = summary_id_for(&cluster_key("t1", MemoryLayer::Project, &members));
            let manager = Arc::try_unwrap(memory)
                .ok()
                .expect("the job is dropped, one owner left");
            (manager, summary)
        }

        async fn body_of(response: axum::response::Response) -> serde_json::Value {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body");
            serde_json::from_slice(&bytes).expect("json")
        }

        #[tokio::test]
        async fn unknown_summary_is_a_404() {
            let (memory, _) = compacted().await;
            let response = uncompact_response(&memory, &member(), "cmp_does_not_exist").await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_of(response).await["error"], "summary_not_found");
        }

        /// A caller of another project cannot undo (or learn of) the
        /// compaction of project `p1`.
        #[tokio::test]
        async fn another_projects_summary_is_a_404() {
            let (memory, summary) = compacted().await;
            let mut outsider = member();
            outsider.scope.project_id = Some("p2".to_string());
            let response = uncompact_response(&memory, &outsider, &summary).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(visible(&memory).await, vec![summary]);
        }

        #[tokio::test]
        async fn existing_summary_is_a_200_and_restores_the_sources() {
            let (memory, summary) = compacted().await;
            assert_eq!(visible(&memory).await, vec![summary.clone()]);

            let response = uncompact_response(&memory, &member(), &summary).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_of(response).await;
            assert_eq!(body["success"], true);
            assert_eq!(body["summaryId"], summary.as_str());

            assert_eq!(visible(&memory).await, vec!["s1", "s2", "s3"]);
            // Second call: the summary is gone.
            let again = uncompact_response(&memory, &member(), &summary).await;
            assert_eq!(again.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn manager_without_compaction_is_a_501() {
            let memory = MemoryManager::new();
            let response = uncompact_response(&memory, &member(), "cmp_x").await;
            assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        }
    }
}
