use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use std::convert::Infallible;
use std::sync::Arc;
use tools::server::{JsonRpcRequest, McpCaller, McpServer};

use super::AppState;
use super::plugin_auth::validate_plugin_bearer;

/// Combined state for MCP transport: MCP server + app config for auth enforcement.
#[derive(Clone)]
pub(super) struct McpTransportState {
    pub server: Arc<McpServer>,
    pub app: Arc<AppState>,
}

pub fn router(mcp_server: Arc<McpServer>, app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/sse", get(handle_sse))
        .route("/message", post(handle_message))
        .with_state(McpTransportState {
            server: mcp_server,
            app: app_state,
        })
}

#[tracing::instrument(skip_all)]
async fn handle_sse() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = stream::once(async {
        Ok::<_, Infallible>(
            Event::default()
                .event("endpoint")
                .data(serde_json::json!({"endpoint": "/mcp/message"}).to_string()),
        )
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[tracing::instrument(skip_all, fields(method = %request.method))]
async fn handle_message(
    State(state): State<McpTransportState>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    if request.method != "tools/call" {
        return Json(state.server.handle_request(request).await);
    }
    match mcp_caller(&state.app, &headers, &request).await {
        Ok(caller) => Json(state.server.handle_request_for(request, &caller).await),
        Err(error) => Json(tools::server::JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: None,
            error: Some(error),
        }),
    }
}

/// The authenticated caller of a `tools/call`, resolved exactly as for the
/// HTTP API ([`super::authenticated_tenant_context`]): the user from the
/// credential, the tenant membership-checked, the roles the user holds in
/// the tenant from the server's records. Nothing is taken from the payload
/// except, without any auth provider (local development), the tenant and
/// user it names when no `X-Tenant-ID` / `X-User-Id` header does.
///
/// The tenant is `X-Tenant-ID`, otherwise the payload's, otherwise the
/// token's tenant claim. A service token acts as its agent in its own
/// tenant ([`super::memory_api::service_context`]) and may call only the
/// tools of [`service_tool_capability`], with that capability.
///
/// The memory scope the arguments name (`projectId`, `projectName`,
/// `sessionId`) is authorised with [`super::memory_api::apply_scope`].
async fn mcp_caller(
    app: &AppState,
    headers: &HeaderMap,
    request: &JsonRpcRequest,
) -> Result<McpCaller, tools::server::JsonRpcError> {
    // The memory scope the arguments name, authorised like HTTP.
    let scope: super::memory_api::ScopeParams = request
        .params
        .as_ref()
        .and_then(|p| p.get("arguments"))
        .filter(|a| a.is_object())
        .map(|a| serde_json::from_value(a.clone()))
        .transpose()
        .map_err(|e| tools::server::JsonRpcError::invalid_params(e.to_string()))?
        .unwrap_or_default();
    let tool = request
        .params
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let capability =
        service_tool_capability(tool).map_or_else(|| format!("tool:{tool}"), str::to_string);
    match super::memory_api::service_context(app, headers, &capability).await {
        Ok(Some(ctx)) => {
            let context = match super::memory_api::apply_scope(app, ctx, &scope).await {
                Ok(ctx) => ctx,
                Err(response) => return Err(rpc_error(response).await),
            };
            let mut tenant_names = vec![context.tenant_id.as_str().to_string()];
            if let Ok(Some(record)) = app
                .tenant_store
                .get_tenant(context.tenant_id.as_str())
                .await
            {
                tenant_names.push(record.slug);
            }
            return Ok(McpCaller {
                context,
                tenant_names,
                agent_authenticated: true,
            });
        }
        Ok(None) => {}
        Err(response) => return Err(rpc_error(response).await),
    }
    let payload = request.params.as_ref().and_then(|p| p.get("tenantContext"));
    let payload_field = |snake: &str, camel: &str| {
        payload
            .and_then(|ctx| ctx.get(snake).or_else(|| ctx.get(camel)))
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let token_tenant = if app.plugin_auth_state.config.enabled {
        app.plugin_auth_state
            .config
            .jwt_secret
            .as_deref()
            .and_then(|secret| validate_plugin_bearer(headers, secret))
            .map(|identity| identity.tenant_id)
    } else {
        None
    };
    let any_provider = app.plugin_auth_state.config.enabled || app.k8s_auth_config.enabled;
    let mut effective = headers.clone();
    // The tenant the caller targets, as for HTTP: the `X-Tenant-ID` header,
    // else the payload's tenant, else the token's tenant claim. Membership
    // in it is checked by the shared resolution below.
    let hint = headers
        .get("x-tenant-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| payload_field("tenant_id", "tenantId"))
        .or(token_tenant);
    if let Some(hint) = &hint
        && let Ok(value) = HeaderValue::from_str(hint)
    {
        effective.insert("x-tenant-id", value);
    }
    if !any_provider
        && !headers.contains_key("x-user-id")
        && let Some(user) = payload_field("user_id", "userId")
        && let Ok(value) = HeaderValue::from_str(&user)
    {
        effective.insert("x-user-id", value);
    }
    let resolved = match super::authenticated_tenant_context(app, &effective).await {
        Ok(ctx) => super::memory_api::apply_scope(app, ctx, &scope).await,
        Err(response) => Err(response),
    };
    let context = match resolved {
        Ok(ctx) => ctx,
        Err(response) => return Err(rpc_error(response).await),
    };
    let mut tenant_names = vec![context.tenant_id.as_str().to_string()];
    tenant_names.extend(hint);
    if let Ok(Some(record)) = app
        .tenant_store
        .get_tenant(context.tenant_id.as_str())
        .await
    {
        tenant_names.push(record.slug);
    }
    Ok(McpCaller {
        context,
        tenant_names,
        agent_authenticated: false,
    })
}

/// The capability a service token needs for an MCP tool, or `None` when
/// service tokens may not call it.
fn service_tool_capability(tool: &str) -> Option<&'static str> {
    use super::memory_api::{MEMORY_DELETE, MEMORY_READ, MEMORY_WRITE};
    match tool {
        "memory_search" | "graph_query" | "graph_neighbors" | "graph_path" => Some(MEMORY_READ),
        "memory_add" | "memory_feedback" => Some(MEMORY_WRITE),
        "memory_delete" => Some(MEMORY_DELETE),
        _ => None,
    }
}

/// The JSON-RPC error for an HTTP error response of the shared auth and
/// scope resolution: 401 and 403 are `unauthorized` (-32003), 404 is
/// `not found` (-32004), 400 `invalid params`, anything else internal. The
/// HTTP error code and status travel in `data`.
async fn rpc_error(response: axum::response::Response) -> tools::server::JsonRpcError {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .unwrap_or_default();
    let message = body["message"]
        .as_str()
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("error"))
        .to_string();
    let code = match status.as_u16() {
        401 | 403 => -32003,
        404 => -32004,
        400 => -32602,
        _ => -32000,
    };
    tools::server::JsonRpcError {
        code,
        message,
        data: Some(serde_json::json!({"status": status.as_u16(), "error": body["error"]})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::PluginAuthState;
    use crate::server::plugin_auth::{RefreshTokenStore, RefreshTokenStoreBackend};
    use agent_a2a::config::TrustedIdentityConfig;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use knowledge::api::GovernanceDashboardApi;
    use knowledge::governance::GovernanceEngine;
    use knowledge::manager::KnowledgeManager;
    use knowledge::repository::RepositoryError;
    use knowledge::tenant_repo_resolver::TenantRepositoryResolver;
    use memory::manager::MemoryManager;
    use memory::reasoning::ReflectiveReasoner;
    use mk_core::traits::{AuthorizationService, KnowledgeRepository};
    use mk_core::types::{
        KnowledgeEntry, KnowledgeLayer, ReasoningStrategy, ReasoningTrace, Role, RoleIdentifier,
        TenantContext, UserId,
    };
    use std::collections::HashMap;
    use storage::git_provider_connection_store::InMemoryGitProviderConnectionStore;
    use storage::postgres::PostgresBackend;
    use storage::secret_provider::LocalSecretProvider;
    use storage::tenant_config_provider::KubernetesTenantConfigProvider;
    use storage::tenant_store::{TenantRepositoryBindingStore, TenantStore};
    use sync::bridge::SyncManager;
    use sync::state_persister::FilePersister;
    use sync::websocket::{AuthToken, TokenValidator, WsResult, WsServer};
    use tempfile::TempDir;
    use tower::ServiceExt;

    struct MockAuth;

    #[async_trait]
    impl AuthorizationService for MockAuth {
        type Error = anyhow::Error;

        async fn check_permission(
            &self,
            _ctx: &TenantContext,
            _action: &str,
            _resource: &str,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn get_user_roles(
            &self,
            _ctx: &TenantContext,
        ) -> Result<Vec<RoleIdentifier>, Self::Error> {
            Ok(vec![Role::Developer.into()])
        }

        async fn assign_role(
            &self,
            _ctx: &TenantContext,
            _user_id: &UserId,
            _role: RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn remove_role(
            &self,
            _ctx: &TenantContext,
            _user_id: &UserId,
            _role: RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    struct MockRepo;

    #[async_trait]
    impl KnowledgeRepository for MockRepo {
        type Error = RepositoryError;

        async fn get(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _path: &str,
        ) -> Result<Option<KnowledgeEntry>, Self::Error> {
            Ok(None)
        }

        async fn store(
            &self,
            _ctx: TenantContext,
            _entry: KnowledgeEntry,
            _message: &str,
        ) -> Result<String, Self::Error> {
            Ok("mock-commit".to_string())
        }

        async fn list(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _prefix: &str,
        ) -> Result<Vec<KnowledgeEntry>, Self::Error> {
            Ok(vec![])
        }

        async fn delete(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _path: &str,
            _message: &str,
        ) -> Result<String, Self::Error> {
            Ok("mock-commit".to_string())
        }

        async fn get_head_commit(
            &self,
            _ctx: TenantContext,
        ) -> Result<Option<String>, Self::Error> {
            Ok(Some("mock-commit".to_string()))
        }

        async fn get_affected_items(
            &self,
            _ctx: TenantContext,
            _since_commit: &str,
        ) -> Result<Vec<(KnowledgeLayer, String)>, Self::Error> {
            Ok(vec![])
        }

        async fn search(
            &self,
            _ctx: TenantContext,
            _query: &str,
            _layers: Vec<KnowledgeLayer>,
            _limit: usize,
        ) -> Result<Vec<KnowledgeEntry>, Self::Error> {
            Ok(vec![])
        }

        fn root_path(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    struct TestNoopReasoner;

    #[async_trait]
    impl ReflectiveReasoner for TestNoopReasoner {
        async fn reason(
            &self,
            query: &str,
            _context_summary: Option<&str>,
        ) -> anyhow::Result<ReasoningTrace> {
            let now = chrono::Utc::now();
            Ok(ReasoningTrace {
                strategy: ReasoningStrategy::SemanticOnly,
                thought_process: "test noop".to_string(),
                refined_query: Some(query.to_string()),
                start_time: now,
                end_time: now,
                timed_out: false,
                duration_ms: 0,
                metadata: HashMap::new(),
            })
        }
    }

    struct MockTokenValidator;

    #[async_trait]
    impl TokenValidator for MockTokenValidator {
        async fn validate(&self, token: &str) -> WsResult<AuthToken> {
            Ok(AuthToken {
                user_id: token.to_string(),
                tenant_id: "default".to_string(),
                permissions: vec![],
                expires_at: 0,
            })
        }
    }

    async fn test_mcp_server() -> (Arc<McpServer>, Arc<AppState>, TempDir) {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Arc::new(MockRepo);
        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://postgres:postgres@localhost:5432/aeterna")
            .unwrap();
        let postgres = Arc::new(PostgresBackend::from_pool(lazy_pool));
        let governance_engine = Arc::new(GovernanceEngine::new());
        let git_repo = Arc::new(knowledge::repository::GitRepository::new(tempdir.path()).unwrap());
        let knowledge_manager =
            Arc::new(KnowledgeManager::new(git_repo, governance_engine.clone()));
        let memory_manager = Arc::new(MemoryManager::new());
        let sync_manager = Arc::new(
            SyncManager::new(
                memory_manager.clone(),
                knowledge_manager.clone(),
                config::config::DeploymentConfig::default(),
                None,
                Arc::new(FilePersister::new(std::env::temp_dir())),
                None,
            )
            .await
            .unwrap(),
        );
        let auth_service: Arc<dyn AuthorizationService<Error = anyhow::Error> + Send + Sync> =
            Arc::new(MockAuth);
        let _dashboard = Arc::new(GovernanceDashboardApi::new(
            governance_engine.clone(),
            postgres.clone(),
            config::config::DeploymentConfig::default(),
        ));
        let _ws_server = Arc::new(WsServer::new(Arc::new(MockTokenValidator)));
        let _a2a_auth = Arc::new(agent_a2a::AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: false,
            trusted_identity: TrustedIdentityConfig::default(),
        });

        let server = Arc::new(McpServer::new(
            memory_manager.clone(),
            sync_manager.clone(),
            knowledge_manager.clone(),
            repo,
            postgres.clone(),
            governance_engine.clone(),
            Arc::new(TestNoopReasoner),
            auth_service.clone(),
            None,
            None,
            None,
        ));

        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let tenant_store = Arc::new(TenantStore::new(postgres.pool().clone()));
        let tenant_repository_binding_store =
            Arc::new(TenantRepositoryBindingStore::new(postgres.pool().clone()));
        let git_provider_connection_registry = Arc::new(InMemoryGitProviderConnectionStore::new());
        let tenant_repo_resolver = Arc::new(
            TenantRepositoryResolver::new(
                tenant_repository_binding_store.clone(),
                std::env::temp_dir(),
                Arc::new(LocalSecretProvider::new(std::collections::HashMap::new())),
            )
            .with_connection_registry(git_provider_connection_registry.clone()),
        );
        let knowledge_manager = Arc::new(knowledge::manager::KnowledgeManager::new(
            Arc::new(knowledge::repository::GitRepository::new(tempdir.path()).unwrap()),
            governance_engine.clone(),
        ));
        let app_state = Arc::new(AppState {
            config: Arc::new(config::Config::default()),
            postgres: postgres.clone(),
            memory_manager: memory_manager.clone(),
            knowledge_manager,
            knowledge_repository: Arc::new(MockRepo),
            governance_engine: governance_engine.clone(),
            governance_dashboard: Arc::new(knowledge::api::GovernanceDashboardApi::new(
                governance_engine,
                postgres.clone(),
                config::config::DeploymentConfig::default(),
            )),
            auth_service,
            mcp_server: server.clone(),
            sync_manager,
            git_provider: None,
            webhook_secret: None,
            event_publisher: None,
            graph_store: None,
            governance_storage: None,
            reasoner: None,
            ws_server: Arc::new(WsServer::new(Arc::new(MockTokenValidator))),
            a2a_config: Arc::new(agent_a2a::Config::default()),
            a2a_auth_state: Arc::new(agent_a2a::AuthState {
                api_key: None,
                jwt_secret: None,
                enabled: false,
                trusted_identity: TrustedIdentityConfig::default(),
            }),
            plugin_auth_state: Arc::new(PluginAuthState {
                config: config::PluginAuthConfig::default(),
                postgres: Some(postgres.clone()),
                refresh_store: RefreshTokenStoreBackend::InMemory(RefreshTokenStore::new()),
            }),
            revocation_cache: Default::default(),
            k8s_auth_config: config::KubernetesAuthConfig::default(),
            idp_config: None,
            idp_sync_service: None,
            idp_client: None,
            shutdown_tx: Arc::new(shutdown_tx),
            tenant_store,
            tenant_repository_binding_store,
            tenant_repo_resolver,
            tenant_config_provider: Arc::new(
                KubernetesTenantConfigProvider::new_in_memory_for_tests("default".to_string()),
            ),
            provider_registry: Arc::new(memory::provider_registry::TenantProviderRegistry::new(
                None, None,
            )),
            git_provider_connection_registry,
            redis_conn: None,
            redis_url: None,
            tenant_runtime_state: std::sync::Arc::new(
                crate::server::tenant_runtime_state::TenantRuntimeRegistry::new(),
            ),
            bootstrap_tracker: std::sync::Arc::new(
                crate::server::bootstrap_tracker::BootstrapTracker::new(),
            ),
        });

        (server, app_state, tempdir)
    }

    #[tokio::test]
    async fn sse_endpoint_returns_ok() {
        let app = Router::new().route("/sse", get(handle_sse));
        let response = app
            .oneshot(Request::builder().uri("/sse").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(content_type.contains("text/event-stream"));
    }

    #[tokio::test]
    async fn message_endpoint_returns_json_rpc_tools_list() {
        let (server, app_state, _tmp) = test_mcp_server().await;
        let expected_tools = server.list_tools().len();
        let app = router(server, app_state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/message")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/list"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 1);
        assert_eq!(json["result"].as_array().unwrap().len(), expected_tools);
    }
}
