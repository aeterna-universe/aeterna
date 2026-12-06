use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{AppState, authenticated_tenant_context};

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
}

#[derive(Debug, Deserialize)]
pub struct MemoryAddRequest {
    pub content: String,
    pub layer: String,
    #[serde(default)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct MemoryDeleteRequest {
    pub layer: String,
}

#[derive(Debug, Deserialize)]
pub struct MemoryListRequest {
    pub layer: String,
    #[serde(default = "default_list_limit")]
    pub limit: usize,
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
    let ctx = match tenant_context_from_request(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let (graph_mode, as_of) =
        match parse_graph_params(req.graph_mode.as_deref(), req.as_of.as_deref()) {
            Ok(params) => params,
            Err(response) => return response,
        };

    let options = search_options(&req, graph_mode, as_of);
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
                tokio::spawn(async move {
                    let res = sqlx::query(
                        "UPDATE memory_entries SET last_accessed_at = $1 WHERE id = ANY($2)",
                    )
                    .bind(now_epoch)
                    .bind(&ids)
                    .execute(&pool)
                    .await;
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
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_search_failed",
                &err.to_string(),
            )
        }
    }
}

async fn add_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemoryAddRequest>,
) -> impl IntoResponse {
    let ctx = match tenant_context_from_request(&state, &headers).await {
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

    match state
        .memory_manager
        .add_with_metadata(ctx, &req.content, layer, req.metadata.into_iter().collect())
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
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_add_failed",
                &err.to_string(),
            )
        }
    }
}

/// `GET /api/v1/memory/link-status`: the caller's tenant's graph-linker
/// jobs by status. Clients use `open == 0 && total >= memories added` to know
/// that linking of what they wrote has finished (enqueue is asynchronous, so
/// `total` can lag the adds briefly).
async fn link_status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    use storage::graph_link_queue::{GraphLinkQueue, PgGraphLinkQueue};

    let ctx = match tenant_context_from_request(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let enabled = state.config.providers.graph.linker.enabled;
    let queue = PgGraphLinkQueue::new(state.postgres.pool().clone());
    match queue.tenant_status_counts(ctx.tenant_id.as_str()).await {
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
    let ctx = match tenant_context_from_request(&state, &headers).await {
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
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_list_failed",
                &err.to_string(),
            )
        }
    }
}

async fn feedback_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MemoryFeedbackRequest>,
) -> impl IntoResponse {
    let ctx = match tenant_context_from_request(&state, &headers).await {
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
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_feedback_failed",
                &err.to_string(),
            )
        }
    }
}

async fn delete_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(memory_id): Path<String>,
    Json(req): Json<MemoryDeleteRequest>,
) -> impl IntoResponse {
    let ctx = match tenant_context_from_request(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };

    let layer = match parse_memory_layer(&req.layer) {
        Ok(layer) => layer,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_layer", message),
    };

    match state
        .memory_manager
        .delete_existing_from_layer(ctx, layer, &memory_id)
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
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "memory_delete_failed",
                &err.to_string(),
            )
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
) -> impl IntoResponse {
    let ctx = match tenant_context_from_request(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    uncompact_response(&state.memory_manager, &ctx, &summary_id).await
}

/// Status and error code of a failed uncompact, by message (the manager
/// reports its failures as boxed string errors).
fn uncompact_error_status(message: &str) -> (StatusCode, &'static str) {
    if message.contains("Permission denied") {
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

fn parse_memory_layer(layer: &str) -> Result<mk_core::types::MemoryLayer, &'static str> {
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

pub(crate) async fn tenant_context_from_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<mk_core::types::TenantContext, axum::response::Response> {
    authenticated_tenant_context(state, headers).await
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
                .search_hierarchical(ctx(), vec![1.0, 0.0, 0.0], 100, HashMap::new())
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
                    .add_to_layer(ctx(), MemoryLayer::Project, source(id, emb))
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
            let response = uncompact_response(&memory, &ctx(), "cmp_does_not_exist").await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_of(response).await["error"], "summary_not_found");
        }

        #[tokio::test]
        async fn existing_summary_is_a_200_and_restores_the_sources() {
            let (memory, summary) = compacted().await;
            assert_eq!(visible(&memory).await, vec![summary.clone()]);

            let response = uncompact_response(&memory, &ctx(), &summary).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_of(response).await;
            assert_eq!(body["success"], true);
            assert_eq!(body["summaryId"], summary.as_str());

            assert_eq!(visible(&memory).await, vec!["s1", "s2", "s3"]);
            // Second call: the summary is gone.
            let again = uncompact_response(&memory, &ctx(), &summary).await;
            assert_eq!(again.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn manager_without_compaction_is_a_501() {
            let memory = MemoryManager::new();
            let response = uncompact_response(&memory, &ctx(), "cmp_x").await;
            assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        }
    }
}
