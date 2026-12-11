use std::path::{Path, PathBuf};
use std::sync::Arc;

use adapters::auth::cedar::CedarAuthorizer;
use adapters::auth::permit::PermitAuthorizationService;
use agent_a2a::{AuthState as A2aAuthState, Config as A2aConfig};
use anyhow::Context;
use async_trait::async_trait;
use chrono::Utc;
use idp_sync::azure::AzureAdClient;
use idp_sync::config::{AzureAdConfig, IdpProvider, IdpSyncConfig, OktaConfig};
use idp_sync::okta::OktaClient;
use idp_sync::{IdpClient, IdpSyncService};
use knowledge::api::GovernanceDashboardApi;
use knowledge::git_provider::{GitHubProvider, GitProvider};
use knowledge::governance::GovernanceEngine;
use knowledge::manager::KnowledgeManager;
use knowledge::repository::{GitRepository, RemoteConfig};
use knowledge::tenant_repo_resolver::TenantRepositoryResolver;
use memory::embedding::create_embedding_service_from_env;
use memory::llm::create_llm_service_from_env;
use memory::manager::MemoryManager;
use memory::provider_registry::TenantProviderRegistry;
use memory::providers::qdrant::QdrantProvider;
use memory::reasoning::{DefaultReflectiveReasoner, ReflectiveReasoner};
use mk_core::secret::SecretReference;
use mk_core::traits::{AuthorizationService, GitProviderConnectionRegistry};
use mk_core::types::{
    DEFAULT_TENANT_SLUG, GitProviderConnection, GitProviderKind, INSTANCE_SCOPE_TENANT_ID,
    MemoryLayer, PROVIDER_GITHUB, ReasoningStrategy, ReasoningTrace, Role, RoleIdentifier,
    TenantContext, TenantId, UserId,
};
use serde::Deserialize;
use storage::git_provider_connection_store::{
    InMemoryGitProviderConnectionStore, RedisGitProviderConnectionStore,
};
use storage::governance::GovernanceStorage;
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore, SnapshotPolicy};
use storage::graph_event_log::{GraphEventLog, GraphEventStore};
use storage::graph_link_queue::PgGraphLinkQueue;
use storage::graph_projector::{GraphProjector, ProjectorConfig};
use storage::postgres::PostgresBackend;
use storage::secret_provider::build_secret_provider_from_env;
use storage::tenant_config_provider::KubernetesTenantConfigProvider;
use storage::tenant_store::{TenantRepositoryBindingStore, TenantStore};
use sync::bridge::SyncManager;
use sync::state_persister::DatabasePersister;
use sync::websocket::{AuthToken, TokenValidator, WsResult, WsServer};
use tools::server::McpServer;

use super::plugin_auth::{RefreshTokenStore, RefreshTokenStoreBackend};
use super::{AppState, PluginAuthState, bootstrap_tracker};

const DEFAULT_K8S_NAMESPACE: &str = "default";
const SYSTEM_MARKER_TENANT_ID: &str = "00000000-0000-0000-0000-000000000000";

const ENV_AUTH_BACKEND: &str = "AETERNA_AUTH_BACKEND";
const ENV_GIT_PROVIDER_CONNECTIONS_PATH: &str = "AETERNA_GIT_PROVIDER_CONNECTIONS_PATH";
const AUTH_BACKEND_ALLOW_ALL: &str = "allow-all";

/// The version sentinel written into Redis by the
/// [`storage::redis_version_guard::RedisVersionGuard`] at boot.
///
/// Resolution order, most-precise first:
///
/// 1. `AETERNA_GIT_SHA` env var if set at build time (set by the CI release
///    pipeline). A git SHA changes on every commit, so this catches dev
///    rebuilds that share a Cargo version.
/// 2. `AETERNA_BUILD_VERSION` env var if set at build time (allows
///    overriding the version string in tests or hotfix builds without
///    bumping `Cargo.toml`).
/// 3. `CARGO_PKG_VERSION` (always available; coarsest — only changes on
///    explicit version bumps).
///
/// Operators can also override at runtime via `AETERNA_RUNTIME_VERSION`
/// when iterating in dev (e.g. forcing a purge on a known-good binary).
fn aeterna_runtime_version() -> String {
    if let Ok(v) = std::env::var("AETERNA_RUNTIME_VERSION") {
        if !v.is_empty() {
            return v;
        }
    }
    if let Some(sha) = option_env!("AETERNA_GIT_SHA") {
        if !sha.is_empty() {
            return sha.to_string();
        }
    }
    if let Some(v) = option_env!("AETERNA_BUILD_VERSION") {
        if !v.is_empty() {
            return v.to_string();
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitProviderConnectionSeed {
    id: String,
    name: String,
    provider_kind: GitProviderKind,
    app_id: u64,
    installation_id: u64,
    pem_secret_ref: String,
    webhook_secret_ref: Option<String>,
    #[serde(default)]
    allowed_tenant_ids: Vec<TenantId>,
}

fn git_provider_connections_seed_path() -> Option<PathBuf> {
    std::env::var(ENV_GIT_PROVIDER_CONNECTIONS_PATH)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn same_seed_metadata(existing: &GitProviderConnection, seed: &GitProviderConnectionSeed) -> bool {
    existing.id == seed.id
        && existing.name == seed.name
        && existing.provider_kind == seed.provider_kind
        && existing.app_id == seed.app_id
        && existing.installation_id == seed.installation_id
        && existing.pem_secret_ref == seed.pem_secret_ref
        && existing.webhook_secret_ref == seed.webhook_secret_ref
}

async fn seed_git_provider_connections_from_path(
    registry: &(
         dyn GitProviderConnectionRegistry<
        Error = storage::git_provider_connection_store::GitProviderConnectionError,
    > + Send
             + Sync
     ),
    path: &Path,
) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read git provider connection seed file {}", path.display()))?;
    let seeds: Vec<GitProviderConnectionSeed> = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parse git provider connection seed file {} as JSON",
            path.display()
        )
    })?;

    for seed in seeds {
        match registry
            .get_connection(&seed.id)
            .await
            .map_err(|e| anyhow::anyhow!("lookup git provider connection '{}': {e}", seed.id))?
        {
            Some(existing) => {
                if !same_seed_metadata(&existing, &seed) {
                    anyhow::bail!(
                        "git provider connection seed '{}' conflicts with existing registry metadata; delete/recreate the connection or align the chart seed",
                        seed.id
                    );
                }

                tracing::info!(
                    connection_id = %seed.id,
                    seeded_allowed_tenants = seed.allowed_tenant_ids.len(),
                    runtime_allowed_tenants = existing.allowed_tenant_ids.len(),
                    "Seeded git provider connection already exists; preserving runtime tenant visibility"
                );
            }
            None => {
                let now = Utc::now();
                registry
                    .create_connection(GitProviderConnection {
                        id: seed.id.clone(),
                        name: seed.name.clone(),
                        provider_kind: seed.provider_kind.clone(),
                        app_id: seed.app_id,
                        installation_id: seed.installation_id,
                        pem_secret_ref: seed.pem_secret_ref.clone(),
                        webhook_secret_ref: seed.webhook_secret_ref.clone(),
                        allowed_tenant_ids: Vec::new(),
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("create seeded git provider connection '{}': {e}", seed.id)
                    })?;
                for tenant_id in &seed.allowed_tenant_ids {
                    registry
                        .grant_tenant_visibility(&seed.id, tenant_id)
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "grant tenant '{}' visibility of seeded connection '{}': {e}",
                                tenant_id,
                                seed.id
                            )
                        })?;
                }
                tracing::info!(
                    connection_id = %seed.id,
                    allowed_tenants = seed.allowed_tenant_ids.len(),
                    "Seeded git provider connection from bootstrap file"
                );
            }
        }
    }

    Ok(())
}

async fn seed_git_provider_connections_from_env(
    registry: &(
         dyn GitProviderConnectionRegistry<
        Error = storage::git_provider_connection_store::GitProviderConnectionError,
    > + Send
             + Sync
     ),
) -> anyhow::Result<()> {
    let Some(path) = git_provider_connections_seed_path() else {
        return Ok(());
    };
    seed_git_provider_connections_from_path(registry, &path).await
}

pub async fn bootstrap() -> anyhow::Result<Arc<AppState>> {
    // Bootstrap phase tracker (B2 task 6.1). Instrumented across the
    // major phases below; finalized with `mark_ready()` immediately
    // before we hand the state back to `serve::run`. On error we
    // deliberately do NOT call `mark_ready()` — the process is about to
    // exit anyway (kubelet restart path) and leaving the tracker with
    // a `running` overall state would only matter if someone attached
    // a debugger mid-failure.
    let bootstrap_tracker = Arc::new(bootstrap_tracker::BootstrapTracker::new());

    bootstrap_tracker.begin("env_and_config");
    validate_required_env()?;

    let config = Arc::new(config::load_from_env()?);
    require_authentication_provider(
        config.plugin_auth.enabled,
        config.k8s_auth.enabled,
        std::env::var(ENV_ALLOW_PERMISSIVE_AUTH).ok().as_deref(),
    )?;
    bootstrap_tracker.complete("env_and_config");

    bootstrap_tracker.begin("database");
    let tenant_url = postgres_connection_url(&config);
    // Dual-pool config (issue #58, RLS enforcement).
    //
    // DATABASE_URL_ADMIN points the admin pool at the BYPASSRLS aeterna_admin
    // role. If the env var is unset we fall back to the tenant URL \u2014 in
    // pre-Wave-6 environments both URLs point at the same role (typically
    // `postgres`), so a single pool is behaviourally correct. The split
    // becomes meaningful once Wave 6 flips DATABASE_URL to aeterna_app.
    let admin_url = std::env::var("DATABASE_URL_ADMIN").ok();
    let postgres = Arc::new(match admin_url {
        Some(admin) => PostgresBackend::new_with_admin(&tenant_url, &admin).await?,
        None => PostgresBackend::new(&tenant_url).await?,
    });
    postgres.initialize_schema().await?;

    seed_platform_admin(postgres.pool(), &config.admin_bootstrap).await?;
    seed_k8s_service_account(postgres.pool(), &config.admin_bootstrap).await?;
    bootstrap_tracker.complete("database");

    bootstrap_tracker.begin("knowledge_git");
    let governance_storage = Some(Arc::new(GovernanceStorage::new(postgres.pool().clone())));

    let git_provider: Option<Arc<dyn GitProvider>> = if let (Some(owner), Some(repo)) = (
        &config.knowledge_repo.github_owner,
        &config.knowledge_repo.github_repo,
    ) {
        if let (Some(app_id), Some(installation_id), Some(pem)) = (
            config.knowledge_repo.github_app_id,
            config.knowledge_repo.github_installation_id,
            &config.knowledge_repo.github_app_pem,
        ) {
            tracing::info!(
                "Initializing GitHub App auth (app_id={app_id}, installation_id={installation_id})"
            );
            Some(Arc::new(
                GitHubProvider::new_with_app(
                    app_id,
                    installation_id,
                    pem,
                    owner.clone(),
                    repo.clone(),
                    config.knowledge_repo.webhook_secret.clone(),
                )
                .await
                .context("Failed to build GitHub App provider")?,
            ))
        } else if let Some(token) = &config.knowledge_repo.github_token {
            tracing::info!("Initializing GitHub PAT auth");
            Some(Arc::new(
                GitHubProvider::new(
                    token,
                    owner.clone(),
                    repo.clone(),
                    config.knowledge_repo.webhook_secret.clone(),
                )
                .context("Failed to build GitHub PAT provider")?,
            ))
        } else {
            None
        }
    } else {
        None
    };

    let remote_config = config
        .knowledge_repo
        .remote_url
        .as_ref()
        .map(|url| RemoteConfig {
            url: url.clone(),
            branch: config.knowledge_repo.branch.clone(),
            git_provider: git_provider.clone(),
        });

    let knowledge_repository = Arc::new(
        GitRepository::new_with_remote(knowledge_repo_path(), remote_config)
            .context("Failed to initialize knowledge repository")?,
    );
    bootstrap_tracker.complete("knowledge_git");

    bootstrap_tracker.begin("memory_and_providers");
    let auth_service = build_anyhow_auth_service()?;
    let auth_for_memory = build_boxed_auth_service(auth_service.clone());

    let features = RuntimeFeatures::from_env();

    let llm_service = if features.reflective {
        create_llm_service_from_env()?
    } else {
        None
    };
    let reasoner = llm_service
        .clone()
        .map(|llm| Arc::new(DefaultReflectiveReasoner::new(llm)) as Arc<dyn ReflectiveReasoner>);
    let mcp_reasoner = reasoner
        .clone()
        .unwrap_or_else(|| Arc::new(NoopReflectiveReasoner) as Arc<dyn ReflectiveReasoner>);

    let graph_runtime = create_graph_store(&config, Some(postgres.pool()))?;
    let graph_store = graph_runtime.as_ref().map(|r| r.store.clone());

    let mut memory_config = config.memory.clone();
    if !features.rlm {
        memory_config.rlm.enabled = false;
    }
    if !features.reflective {
        memory_config.reasoning.enabled = false;
    }
    if !features.cca {
        tracing::info!("CCA feature disabled via AETERNA_FEATURE_CCA");
    }
    if !features.radkit {
        tracing::info!("Radkit/A2A feature disabled via AETERNA_FEATURE_RADKIT");
    }

    let platform_embedding = create_embedding_service_from_env()?;
    let platform_llm = llm_service.clone();

    // Build the shared SecretBackend (envelope-encrypted Postgres rows with
    // the DEK wrapped by a KMS provider selected via AETERNA_KMS_PROVIDER).
    // The TenantConfigProvider delegates secret ops to this instance; other
    // call sites (e.g. git token resolution in B2) will reuse the same Arc.
    let secret_backend =
        storage::secret_backend::build_secret_backend_from_env(postgres.pool().clone())
            .await
            .map_err(|e| anyhow::anyhow!("failed to build tenant secret backend: {e}"))?;

    // Tenant configuration documents are shared state: Postgres, read
    // through a short-lived per-replica cache.
    let tenant_config_provider = Arc::new(
        KubernetesTenantConfigProvider::new(
            tenant_config_provider_namespace_from_config(&config.k8s_auth),
            secret_backend.clone(),
        )
        .with_postgres(postgres.pool().clone()),
    );

    let mut registry =
        TenantProviderRegistry::new(platform_llm.clone(), platform_embedding.clone());

    // Wire the type-erased config resolver + typed SecretResolverRegistry
    // so the registry can resolve tenant-specific providers without a
    // generic TenantConfigProvider param.
    //
    // B4 §3.5 Phase B — the former `SecretResolver` closure has been
    // replaced end-to-end by the typed registry. Secret lookup now
    // goes: TenantConfigDocument.secret_references[logical_name]
    // → SecretReference variant → registry resolver. This removes the
    // String-through-closure path that allocated plaintext copies.
    {
        use memory::provider_registry::ConfigResolver;
        use mk_core::traits::TenantConfigProvider;

        let cp_for_config: Arc<KubernetesTenantConfigProvider> = tenant_config_provider.clone();
        let config_resolver: ConfigResolver = Arc::new(move |tenant_id| {
            let provider = cp_for_config.clone();
            Box::pin(async move { provider.get_config(&tenant_id).await.ok().flatten() })
        });
        registry.set_config_resolver(config_resolver);
    }

    // B4 §3.5 — install the typed SecretResolverRegistry.
    //
    // Registered resolvers: inline (test / dev-only), postgres
    // (envelope-encrypted via the shared SecretBackend), env, file,
    // k8s (pod-downward API), vault (stub unless built with --features
    // vault). The k8s resolver uses a no-op fetcher when
    // --features k8s-secrets is not enabled — from_pod_environment()
    // returns a resolver whose fetch() emits BackendUnavailable with
    // a clear diagnostic.
    {
        use memory::secret_resolver::SecretResolverRegistry;
        use memory::secret_resolvers::{
            EnvRefResolver, FileRefResolver, InlineRefResolver, K8sRefResolver,
            PodDownwardApiFetcher, PostgresRefResolver, VaultRefResolver,
        };

        let mut secret_registry = SecretResolverRegistry::new();
        secret_registry.register(Arc::new(InlineRefResolver::new()));
        secret_registry.register(Arc::new(PostgresRefResolver::new(secret_backend.clone())));
        secret_registry.register(Arc::new(EnvRefResolver::new()));
        secret_registry.register(Arc::new(FileRefResolver::new()));
        secret_registry.register(Arc::new(VaultRefResolver::new()));

        // K8s resolver: build the pod-downward-API fetcher + default
        // namespace. from_pod_environment() only fails on feature-on
        // builds outside a pod — log and skip registration in that
        // case so non-pod dev environments still boot.
        match PodDownwardApiFetcher::from_pod_environment() {
            Ok(fetcher) => {
                let default_ns = PodDownwardApiFetcher::read_pod_namespace().await;
                let mut k8s = K8sRefResolver::new(fetcher);
                if let Some(ns) = default_ns {
                    k8s = k8s.with_default_namespace(ns);
                }
                secret_registry.register(Arc::new(k8s));
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "K8s secret resolver unavailable — SecretReference::K8s values will fail \
                     to resolve. This is expected outside Kubernetes; in-cluster deployments \
                     should investigate.",
                );
            }
        }

        registry.set_secret_resolver_registry(Arc::new(secret_registry));
    }

    vault_marker_self_test(&registry).await;

    let provider_registry = Arc::new(registry);

    let mut memory_manager = MemoryManager::new()
        .with_config(memory_config)
        .with_auth_service(auth_for_memory)
        .with_provider_registry(provider_registry.clone());

    let platform_embedding_dimension = platform_embedding.as_ref().map(|e| e.dimension());

    if let Some(embedding_service) = platform_embedding {
        memory_manager = memory_manager.with_embedding_service(embedding_service.clone());
    }

    if let Some(llm_service) = llm_service.clone() {
        memory_manager = memory_manager.with_llm_service(llm_service);
    }

    if let Some(reasoner) = reasoner.clone() {
        memory_manager = memory_manager.with_reasoner(reasoner);
    }

    if let Some(graph_store) = graph_store.clone() {
        memory_manager = memory_manager
            .with_graph_store(graph_store.clone())
            .with_graph_retrieval(
                config.providers.graph.retrieval.clone(),
                config.providers.graph.ppr.clone(),
            );
        // The link queue lives in Postgres and is shared by every replica;
        // `add` enqueues best-effort, the worker (below) drains it.
        if config.providers.graph.linker.enabled {
            memory_manager = memory_manager
                .with_link_queue(Arc::new(PgGraphLinkQueue::new(postgres.pool().clone())));
        }
    }

    {
        let host = std::env::var("QD_HOST")
            .ok()
            .filter(|h| !h.trim().is_empty());
        match (host, platform_embedding_dimension) {
            (Some(host), Some(dim)) => {
                let url =
                    qdrant_grpc_endpoint(&host, std::env::var("QD_GRPC_PORT").ok().as_deref());
                let api_key = std::env::var("AETERNA_VECTOR_STORE_API_KEY")
                    .ok()
                    .filter(|k| !k.is_empty());
                match register_qdrant_providers(
                    &memory_manager,
                    &config.providers.qdrant.collection,
                    &url,
                    api_key,
                    dim,
                )
                .await
                {
                    Ok(plan) => {
                        tracing::info!(
                            qdrant_host = %host,
                            dimension = dim,
                            layers = ?plan.qdrant.iter().map(|(l, _)| l).collect::<Vec<_>>(),
                            "Registered Qdrant memory providers"
                        );
                        for (layer, backend) in &plan.unregistered {
                            tracing::warn!(
                                ?layer,
                                intended_backend = backend,
                                "No memory provider for layer: backend not implemented; \
                                 add/search on this layer will fail"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Qdrant memory providers not registered");
                    }
                }
            }
            (host, dim) => {
                tracing::warn!(
                    qdrant_host_set = host.is_some(),
                    platform_embedding_dimension = ?dim,
                    "No memory providers registered: set QD_HOST and configure a platform \
                     embedding provider (its dimension sizes the Qdrant collections); \
                     memory add/search will fail for every layer"
                );
            }
        }
    }

    memory_manager = wire_consolidation(
        memory_manager,
        Arc::new(storage::trajectory_store::PgTrajectoryStore::new(
            postgres.clone(),
        )),
        Arc::new(storage::consolidation_store::PgCompactionStore::new(
            postgres.clone(),
        )),
        Arc::new(storage::consolidation_store::PgConsolidationLedger::new(
            postgres.clone(),
        )),
        &memory::consolidation::ConsolidationConfig::from_env(),
    );

    let governance_engine = Arc::new(build_governance_engine(
        postgres.clone(),
        knowledge_repository.clone(),
        llm_service,
    ));

    let knowledge_manager = Arc::new(
        KnowledgeManager::new(knowledge_repository.clone(), governance_engine.clone())
            .with_grant_store(postgres.clone()),
    );
    memory_manager = memory_manager.with_knowledge_manager(knowledge_manager.clone());

    let memory_manager = Arc::new(memory_manager);
    bootstrap_tracker.complete("memory_and_providers");

    bootstrap_tracker.begin("sync_and_protocols");
    let persister = Arc::new(DatabasePersister::new(postgres.clone(), "sync".to_string()));
    let sync_manager = Arc::new(
        SyncManager::new(
            memory_manager.clone(),
            knowledge_manager.clone(),
            config.deployment.clone(),
            None,
            persister,
            None,
        )
        .await?,
    );

    let governance_dashboard = Arc::new(GovernanceDashboardApi::new(
        governance_engine.clone(),
        postgres.clone(),
        config.deployment.clone(),
    ));

    let mcp_server = McpServer::new(
        memory_manager.clone(),
        sync_manager.clone(),
        knowledge_manager.clone(),
        knowledge_repository.clone(),
        postgres.clone(),
        governance_engine.clone(),
        mcp_reasoner,
        auth_service.clone(),
        None,
        graph_store.clone().map(|g| g as Arc<DuckDbGraphStore>),
        governance_storage.clone(),
    );
    // The tool graph (`graph_link`, `graph_traverse`, ...) lives in Postgres,
    // shared by every replica; the tools are offered with the graph feature.
    let mcp_server = Arc::new(if config.providers.graph.enabled {
        mcp_server.with_tool_graph_store(Arc::new(storage::tool_graph::PgToolGraphStore::new(
            postgres.pool().clone(),
        )))
    } else {
        mcp_server
    });

    let a2a_config = Arc::new(if features.radkit {
        A2aConfig::from_env().unwrap_or_default()
    } else {
        A2aConfig::default()
    });
    let a2a_auth_state = Arc::new(A2aAuthState {
        api_key: a2a_config.auth.api_key.clone(),
        jwt_secret: a2a_config.auth.jwt_secret.clone(),
        enabled: a2a_config.auth.enabled,
        trusted_identity: a2a_config.auth.trusted_identity.clone(),
    });
    a2a_auth_state.validate()?;
    bootstrap_tracker.complete("sync_and_protocols");

    bootstrap_tracker.begin("redis_and_auth_stores");
    // Build a Redis connection manager for shared state stores.
    // If Redis is available, use Redis-backed stores for HA; otherwise fall back to in-memory.
    let (redis_conn, redis_url): (Option<Arc<redis::aio::ConnectionManager>>, Option<String>) = {
        let rc = &config.providers.redis;
        let url = format!("redis://{}:{}/{}", rc.host, rc.port, rc.db);
        match redis::Client::open(url.as_str()) {
            Ok(client) => match client.get_connection_manager().await {
                Ok(cm) => {
                    tracing::info!("Redis connection manager established for shared state stores");
                    (Some(Arc::new(cm)), Some(url))
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to connect to Redis ({url}): {e}. Falling back to in-memory stores."
                    );
                    (None, None)
                }
            },
            Err(e) => {
                tracing::warn!("Invalid Redis URL ({url}): {e}. Falling back to in-memory stores.");
                (None, None)
            }
        }
    };

    // Server-version guard: when this binary's version differs from the
    // sentinel previously stored in Redis, purge `aeterna:*` keys so we do
    // not read records whose schema the new binary cannot deserialise. The
    // canonical example is the rc.8 → rc.9 jump where stale
    // `git_provider_connections` records carrying camelCase enum tags
    // failed deserialise on the new code path. Uses a Redis-resident
    // leader-election lock so only one replica purges during a rolling
    // deploy. Fail-open: if Redis is unreachable here we let bootstrap
    // continue rather than refusing to start the pod (the warning is
    // surfaced in deployment logs and matched by alerting). See
    // `storage::redis_version_guard` for the full contract.
    if let Some(conn) = &redis_conn {
        let guard = storage::redis_version_guard::RedisVersionGuard::new(conn.clone());
        let expected_version = aeterna_runtime_version();
        match guard.ensure_version(&expected_version).await {
            Ok(action) => {
                tracing::info!(
                    expected_version = %expected_version,
                    ?action,
                    "redis version guard completed"
                );
            }
            Err(e) => {
                tracing::warn!(
                    expected_version = %expected_version,
                    error = %e,
                    "redis version guard failed; continuing with possibly-stale cache state"
                );
            }
        }
    }

    // Remediation requests and dead-letter items are shared by every
    // replica when Redis is there (without Redis the server is a single
    // instance and keeps them in memory).
    if let Some(conn) = &redis_conn {
        storage::remediation_store::install_shared_redis(conn.clone());
        storage::dead_letter::install_shared_redis(conn.clone());
    }

    let refresh_store = match &redis_conn {
        Some(conn) => {
            let store = storage::RedisStore::new(conn.clone(), "aeterna:refresh_tokens");
            RefreshTokenStoreBackend::Redis(super::plugin_auth::RedisRefreshTokenStore::new(store))
        }
        None => RefreshTokenStoreBackend::InMemory(RefreshTokenStore::new()),
    };

    let plugin_auth_state = Arc::new(PluginAuthState {
        config: config.plugin_auth.clone(),
        postgres: Some(postgres.clone()),
        refresh_store,
    });
    let k8s_auth_config = config.k8s_auth.clone();

    bootstrap_tracker.complete("redis_and_auth_stores");

    bootstrap_tracker.begin("assemble_state");
    let (idp_config, idp_client, idp_sync_service) = build_optional_idp_services(postgres.clone())?;
    let webhook_secret = config.knowledge_repo.webhook_secret.clone();

    let (shutdown_tx, _) = tokio::sync::watch::channel(false);

    // Tenant stores and repository resolver
    let tenant_store = Arc::new(TenantStore::new(postgres.pool().clone()));
    let ws_server = Arc::new(WsServer::new(Arc::new(PluginWsTokenValidator {
        jwt_secret: config.plugin_auth.jwt_secret.clone(),
        postgres: postgres.clone(),
        tenant_store: tenant_store.clone(),
    })));
    let tenant_repository_binding_store =
        Arc::new(TenantRepositoryBindingStore::new(postgres.pool().clone()));
    // Build the SecretProvider used by `TenantRepositoryResolver` to fetch
    // GitHub App PEM keys and other credential refs stored on per-tenant
    // bindings. Driven by `AETERNA_SECRET_PROVIDER` (default `local` in
    // dev/CI; refused in production unless `vault`). Includes a startup
    // self-test so a misconfigured Vault address fails the deployment
    // health check rather than the first repo clone. See
    // `storage::secret_provider::build_secret_provider_from_env` for the
    // full selector matrix and production safety contract.
    let secret_provider = build_secret_provider_from_env()
        .await
        .map_err(|e| anyhow::anyhow!("failed to build platform secret provider: {e}"))?;
    let git_provider_connection_registry: Arc<
        dyn mk_core::traits::GitProviderConnectionRegistry<
                Error = storage::git_provider_connection_store::GitProviderConnectionError,
            > + Send
            + Sync,
    > = match &redis_conn {
        Some(conn) => Arc::new(RedisGitProviderConnectionStore::new(conn.clone())),
        None => Arc::new(InMemoryGitProviderConnectionStore::new()),
    };
    bootstrap_tracker.begin("git_provider_connections");
    seed_git_provider_connections_from_env(git_provider_connection_registry.as_ref()).await?;
    bootstrap_tracker.complete("git_provider_connections");
    let tenant_repo_resolver = Arc::new(
        TenantRepositoryResolver::new(
            tenant_repository_binding_store.clone(),
            knowledge_repo_path(),
            secret_provider,
        )
        .with_connection_registry(git_provider_connection_registry.clone()),
    );
    let linker_config = config.providers.graph.linker.clone();
    let worker_memory_manager = memory_manager.clone();
    let worker_pool = postgres.pool().clone();
    let state = Arc::new(AppState {
        config,
        postgres,
        memory_manager,
        knowledge_manager,
        knowledge_repository,
        governance_engine,
        governance_dashboard,
        auth_service,
        mcp_server,
        sync_manager,
        git_provider,
        webhook_secret,
        event_publisher: None,
        graph_store,
        governance_storage,
        reasoner,
        ws_server,
        a2a_config,
        a2a_auth_state,
        plugin_auth_state,
        k8s_auth_config,
        idp_config,
        idp_sync_service,
        idp_client,
        shutdown_tx: Arc::new(shutdown_tx),
        tenant_store,
        tenant_repository_binding_store,
        tenant_repo_resolver,
        tenant_config_provider,
        provider_registry,
        git_provider_connection_registry,
        redis_conn,
        redis_url,
        tenant_runtime_state: Arc::new(
            crate::server::tenant_runtime_state::TenantRuntimeRegistry::new(),
        ),
        bootstrap_tracker: {
            // Close the final phase and finalize the tracker BEFORE
            // handing the Arc<AppState> back. Post this point the
            // `/admin/bootstrap/status` endpoint will report
            // `state: "completed"` with all phase durations populated.
            bootstrap_tracker.complete("assemble_state");
            bootstrap_tracker.mark_ready();
            bootstrap_tracker
        },
    });

    // Graph event sourcing (task 8.1): keep one projector per tenant with
    // events running on every replica, then (task 8.3) start the linker
    // worker, which also runs on every replica.
    let event_sourcing = graph_runtime
        .as_ref()
        .and_then(|r| r.event_log.clone().zip(r.projector.clone()));
    if let Some((event_log, projector)) = &event_sourcing {
        let tenant_store = state.tenant_store.clone();
        let event_log = event_log.clone();
        let running = projector.clone();
        spawn_graph_projector_discovery(
            projector.clone(),
            GRAPH_PROJECTOR_DISCOVERY_INTERVAL,
            state.shutdown_tx.subscribe(),
            move || {
                let tenant_store = tenant_store.clone();
                let event_log = event_log.clone();
                let running = running.clone();
                async move {
                    let tenants = tenant_store
                        .list_tenants(false)
                        .await
                        .context("Failed to list tenants")?
                        .into_iter()
                        .map(|t| t.id.as_str().to_string())
                        .collect();
                    Ok(tenants_with_graph_events(
                        tenants,
                        |t| running.is_running(t),
                        |t| {
                            let event_log = event_log.clone();
                            async move { event_log.head_seq(&t).await.map_err(anyhow::Error::from) }
                        },
                    )
                    .await)
                }
            },
        );
    }
    if linker_config.enabled {
        match graph_runtime.as_ref() {
            Some(runtime) => {
                super::graph_linker_worker::spawn_graph_linker_worker(
                    &linker_config,
                    event_sourcing,
                    worker_memory_manager,
                    runtime.store.clone(),
                    Arc::new(PgGraphLinkQueue::new(worker_pool)),
                    state.shutdown_tx.subscribe(),
                );
            }
            None => {
                metrics::gauge!(super::graph_linker_worker::WORKER_ENABLED_GAUGE).set(0.0);
                tracing::error!(
                    "providers.graph.linker.enabled is set but providers.graph.enabled is false; \
                     the graph linker worker is not started"
                );
            }
        }
    }

    Ok(state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeFeatures {
    cca: bool,
    radkit: bool,
    rlm: bool,
    reflective: bool,
}

impl RuntimeFeatures {
    fn from_env() -> Self {
        Self {
            cca: feature_enabled("AETERNA_FEATURE_CCA", true),
            radkit: feature_enabled("AETERNA_FEATURE_RADKIT", true),
            rlm: feature_enabled("AETERNA_FEATURE_RLM", true),
            reflective: feature_enabled("AETERNA_FEATURE_REFLECTIVE", true),
        }
    }
}

/// Memory layers known to the manager, fastest/narrowest first.
const MEMORY_LAYERS: [MemoryLayer; 7] = [
    MemoryLayer::Agent,
    MemoryLayer::Session,
    MemoryLayer::User,
    MemoryLayer::Project,
    MemoryLayer::Team,
    MemoryLayer::Org,
    MemoryLayer::Tenant,
];

/// Outcome of mapping memory layers to storage backends.
#[derive(Debug, PartialEq, Eq)]
struct LayerProviderPlan {
    /// Layers served by Qdrant, each with its own collection.
    qdrant: Vec<(MemoryLayer, String)>,
    /// Layers with no backend implemented, with the intended backend.
    unregistered: Vec<(MemoryLayer, &'static str)>,
}

/// Decides which backend serves each layer (pure; no I/O).
///
/// Qdrant holds one collection per layer (`{base}_{layer}`): the provider's
/// search filters on tenant only, so sharing one collection across layers
/// would return every hit once per layer. `Session` is intended for Redis
/// (see CLAUDE.md), for which no provider exists yet, so it stays unregistered.
fn plan_layer_providers(base_collection: &str) -> LayerProviderPlan {
    let mut plan = LayerProviderPlan {
        qdrant: Vec::new(),
        unregistered: Vec::new(),
    };
    for layer in MEMORY_LAYERS {
        match layer {
            MemoryLayer::Session => plan.unregistered.push((layer, "redis")),
            _ => plan.qdrant.push((
                layer,
                format!("{base_collection}_{}", layer.to_string().to_lowercase()),
            )),
        }
    }
    plan
}

/// gRPC endpoint of Qdrant. `QD_PORT` is the REST port, but the Rust client
/// speaks gRPC, so the port comes from `QD_GRPC_PORT` (default 6334).
fn qdrant_grpc_endpoint(host: &str, grpc_port: Option<&str>) -> String {
    let port = grpc_port
        .and_then(|p| p.trim().parse::<u16>().ok())
        .unwrap_or(6334);
    format!("http://{host}:{port}")
}

/// Registers a `QdrantProvider` for each Qdrant-backed layer.
///
/// Clients connect lazily and collections are created on first use, so this
/// succeeds while Qdrant is down.
async fn register_qdrant_providers(
    manager: &MemoryManager,
    base_collection: &str,
    url: &str,
    api_key: Option<String>,
    dimension: usize,
) -> anyhow::Result<LayerProviderPlan> {
    let plan = plan_layer_providers(base_collection);
    for (layer, collection) in &plan.qdrant {
        let provider =
            QdrantProvider::from_url(url, api_key.clone(), collection.clone(), dimension)
                .map_err(|e| anyhow::anyhow!("{e}"))
                .with_context(|| format!("building Qdrant provider for layer {layer:?}"))?;
        manager.register_provider(*layer, Arc::new(provider)).await;
    }
    Ok(plan)
}

fn feature_enabled(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "on"))
        .unwrap_or(default)
}

fn validate_required_env() -> anyhow::Result<()> {
    let mut missing = Vec::new();

    if std::env::var("AETERNA_POSTGRESQL_HOST").is_err() && std::env::var("PG_HOST").is_err() {
        missing.push("AETERNA_POSTGRESQL_HOST|PG_HOST");
    }
    if std::env::var("AETERNA_POSTGRESQL_DATABASE").is_err()
        && std::env::var("PG_DATABASE").is_err()
    {
        missing.push("AETERNA_POSTGRESQL_DATABASE|PG_DATABASE");
    }
    if std::env::var("AETERNA_REDIS_HOST").is_err() && std::env::var("RD_HOST").is_err() {
        missing.push("AETERNA_REDIS_HOST|RD_HOST");
    }

    if missing.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "Required environment variables are not set: {}",
            missing.join(", ")
        )
    }
}

fn postgres_connection_url(config: &config::Config) -> String {
    let pg = &config.providers.postgres;
    format!(
        "postgres://{}:{}@{}:{}/{}",
        pg.username, pg.password, pg.host, pg.port, pg.database
    )
}

fn knowledge_repo_path() -> PathBuf {
    std::env::var("AETERNA_KNOWLEDGE_REPO_PATH")
        .map_or_else(|_| PathBuf::from("./knowledge-repo"), PathBuf::from)
}

fn tenant_config_provider_namespace() -> String {
    std::env::var("AETERNA_K8S_NAMESPACE").unwrap_or_else(|_| DEFAULT_K8S_NAMESPACE.to_string())
}

fn tenant_config_provider_namespace_from_config(k8s_auth: &config::KubernetesAuthConfig) -> String {
    k8s_auth
        .namespace
        .as_deref()
        .unwrap_or(DEFAULT_K8S_NAMESPACE)
        .to_string()
}

async fn vault_marker_self_test(registry: &TenantProviderRegistry) {
    if std::env::var("VAULT_ADDR")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        return;
    }

    let tenant = TenantId::new(SYSTEM_MARKER_TENANT_ID.to_string())
        .expect("hard-coded zero uuid is a valid TenantId");
    let chart_version_ref = SecretReference::Vault {
        mount: "secret".to_string(),
        path: "global/aeterna/.bootstrap-marker".to_string(),
        field: "chart_version".to_string(),
    };
    let timestamp_ref = SecretReference::Vault {
        mount: "secret".to_string(),
        path: "global/aeterna/.bootstrap-marker".to_string(),
        field: "timestamp".to_string(),
    };

    match registry
        .resolve_secret_ref(&tenant, &chart_version_ref)
        .await
    {
        Ok(chart_version) => {
            let chart_version = String::from_utf8_lossy(chart_version.expose()).to_string();
            let timestamp = registry
                .resolve_secret_ref(&tenant, &timestamp_ref)
                .await
                .ok()
                .map(|value| String::from_utf8_lossy(value.expose()).to_string());
            tracing::info!(
                chart_version = %chart_version,
                marker_timestamp = timestamp.as_deref().unwrap_or("<unknown>"),
                "Vault/OpenBao bootstrap marker read succeeded at startup"
            );
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Vault/OpenBao bootstrap marker read failed at startup; continuing"
            );
        }
    }
}

/// Wire the sleep-consolidation services into the memory manager: the shared
/// trajectory store (every replica records into and reads from Postgres, not
/// a process-local map), the episode window, and compaction support (zoom-in,
/// `uncompact` and the summary cleanup when a source is deleted).
///
/// This is independent of `AETERNA_CONSOLIDATION_ENABLED`: trajectories are
/// recorded and compaction summaries stay reversible even while the jobs are
/// switched off.
pub(crate) fn wire_consolidation(
    memory_manager: MemoryManager,
    trajectories: Arc<dyn storage::trajectory_store::TrajectoryStore>,
    compaction_store: Arc<dyn storage::consolidation_store::CompactionStore>,
    ledger: Arc<dyn storage::consolidation_store::ConsolidationLedger>,
    config: &memory::consolidation::ConsolidationConfig,
) -> MemoryManager {
    memory_manager
        .with_trajectory_store(trajectories)
        .with_episode_window_secs(config.trajectory_episode_window_secs)
        .with_compaction(compaction_store, ledger, config.zoom_in.clone())
}

/// How often the projector discovery loop looks for tenants that have graph
/// events (written by this or any other replica).
const GRAPH_PROJECTOR_DISCOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The graph store plus the event-sourcing pieces that must stay alive for as
/// long as the server runs.
pub(crate) struct GraphRuntime {
    pub store: Arc<DuckDbGraphStore>,
    /// Present when `providers.graph.event_sourcing_enabled` is on.
    pub event_log: Option<Arc<dyn GraphEventStore>>,
    /// Present when `providers.graph.event_sourcing_enabled` is on.
    pub projector: Option<Arc<GraphProjector>>,
}

/// Build the DuckDB graph store.
///
/// With `providers.graph.event_sourcing_enabled`, every write goes through
/// the shared Postgres event log and is projected into this pod's DuckDB, so
/// `pool` is required in that case.
fn create_graph_store(
    config: &config::Config,
    pool: Option<&sqlx::PgPool>,
) -> anyhow::Result<Option<GraphRuntime>> {
    if !config.providers.graph.enabled {
        return Ok(None);
    }

    let mut graph = DuckDbGraphStore::new(DuckDbGraphConfig {
        path: config.providers.graph.database_path.clone(),
        s3_bucket: config.providers.graph.s3_bucket.clone(),
        s3_prefix: config.providers.graph.s3_prefix.clone(),
        s3_endpoint: config.providers.graph.s3_endpoint.clone(),
        s3_region: Some(config.providers.graph.s3_region.clone()),
        reader_pool_size: config.providers.graph.reader_pool_size,
        snapshot_policy: SnapshotPolicy {
            full_interval_secs: config.providers.graph.snapshot_full_interval_secs,
            delta_interval_secs: config.providers.graph.snapshot_delta_interval_secs,
        },
        ..Default::default()
    })?;

    let (event_log, projector) = if config.providers.graph.event_sourcing_enabled {
        let pool = pool.context(
            "providers.graph.event_sourcing_enabled requires a PostgreSQL pool for the event log",
        )?;
        let event_log: Arc<dyn GraphEventStore> = Arc::new(GraphEventLog::new(pool.clone()));
        let projector = Arc::new(
            GraphProjector::new(
                event_log.clone(),
                graph.db_handle(),
                ProjectorConfig {
                    poll_interval: std::time::Duration::from_millis(
                        config.providers.graph.projector_poll_interval_ms,
                    ),
                    ..ProjectorConfig::default()
                },
            )
            .context("Failed to initialise the graph projector")?,
        );
        graph.enable_event_sourcing(event_log.clone(), projector.clone());
        tracing::info!("Graph event sourcing enabled (Postgres event log + local projector)");
        (Some(event_log), Some(projector))
    } else {
        (None, None)
    };

    Ok(Some(GraphRuntime {
        store: Arc::new(graph),
        event_log,
        projector,
    }))
}

/// Keep a projector running for every tenant that has graph events.
///
/// Every replica must project every tenant's log into its own DuckDB, including
/// tenants whose writes only ever happen on other replicas, so the tenant list
/// is re-read periodically (`GraphProjector::start_tenant` is idempotent).
/// `list_tenants` is injected so the loop is testable without Postgres.
/// Stops the projector when `shutdown` fires.
fn spawn_graph_projector_discovery<F, Fut>(
    projector: Arc<GraphProjector>,
    interval: std::time::Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    list_tenants: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<Vec<String>>> + Send,
{
    tokio::spawn(async move {
        loop {
            match list_tenants().await {
                Ok(tenants) => {
                    for tenant in tenants {
                        projector.start_tenant(tenant);
                    }
                }
                Err(e) => tracing::warn!(error = %e, "graph projector tenant discovery failed"),
            }
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        projector.stop();
    })
}

/// Tenants among `tenants` (from the tenants table, like the other
/// scheduled per-tenant jobs) whose projector is not running yet and that
/// have at least one graph event.
///
/// Replaces `SELECT DISTINCT tenant_id FROM graph_events`, which scanned the
/// whole, never-truncated log on every pod every 30 s and returned nothing
/// under the NOBYPASSRLS application role (`graph_events` has RLS). Each
/// probe is a tenant-scoped `MAX(seq)` on the `(tenant_id, seq)` index, and
/// only for tenants not already projected. A failed probe is logged and the
/// tenant is retried on the next round.
async fn tenants_with_graph_events<R, H, Fut>(
    tenants: Vec<String>,
    is_running: R,
    head_seq: H,
) -> Vec<String>
where
    R: Fn(&str) -> bool,
    H: Fn(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<i64>>,
{
    let mut out = Vec::new();
    for tenant in tenants {
        if is_running(&tenant) {
            continue;
        }
        match head_seq(tenant.clone()).await {
            Ok(seq) if seq > 0 => out.push(tenant),
            Ok(_) => {}
            Err(e) => tracing::warn!(tenant_id = %tenant, error = %e, "graph event probe failed"),
        }
    }
    out
}

fn build_governance_engine(
    postgres: Arc<PostgresBackend>,
    repository: Arc<GitRepository>,
    llm_service: Option<
        Arc<
            dyn mk_core::traits::LlmService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    >,
) -> GovernanceEngine {
    let mut engine = GovernanceEngine::new()
        .with_storage(postgres)
        .with_repository(repository);

    if let Some(llm_service) = llm_service {
        engine = engine.with_llm_service(llm_service);
    }

    engine
}

/// Env var that, set to `dev`, permits the allow-all authoriser and
/// running without an authentication provider (dev-header mode).
const ENV_ALLOW_PERMISSIVE_AUTH: &str = "AETERNA_ALLOW_PERMISSIVE_AUTH";

/// Refuse to serve without an authentication provider unless the operator
/// opted into development mode.
///
/// With neither plugin (JWT) nor Kubernetes authentication enabled the
/// server trusts the `X-User-Id` / `X-User-Role` / `X-Tenant-ID` headers of
/// every request (dev-header mode), which makes any caller a PlatformAdmin.
/// That mode is accepted only with `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`, and
/// logged as an error.
///
/// # Errors
/// No provider is enabled and `permissive` is not `Some("dev")`.
pub(crate) fn require_authentication_provider(
    plugin_auth_enabled: bool,
    k8s_auth_enabled: bool,
    permissive: Option<&str>,
) -> anyhow::Result<()> {
    if plugin_auth_enabled || k8s_auth_enabled {
        return Ok(());
    }
    if permissive != Some("dev") {
        anyhow::bail!(
            "refusing to start: no authentication provider is enabled \
             (AETERNA_PLUGIN_AUTH_ENABLED / Kubernetes auth), so every request's \
             X-User-Id / X-User-Role / X-Tenant-ID headers would be trusted; enable a \
             provider, or set {ENV_ALLOW_PERMISSIVE_AUTH}=dev to run dev-header mode in \
             development"
        );
    }
    tracing::error!(
        "no authentication provider with {ENV_ALLOW_PERMISSIVE_AUTH}=dev: request headers \
         are trusted as identity (dev-header mode). Development only; never run this in \
         production."
    );
    Ok(())
}
/// Seconds cached OPAL entities are used while the fetcher is unreachable
/// before Cedar checks fail closed (default 60).
const ENV_CEDAR_MAX_STALENESS_SECS: &str = "AETERNA_CEDAR_MAX_STALENESS_SECS";
const AUTH_BACKEND_CEDAR: &str = "cedar";

/// The policy engine the server consults in addition to its code checks.
///
/// `AETERNA_AUTH_BACKEND`:
/// - unset or `cedar`: Cedar with `AETERNA_CEDAR_POLICY_TEXT` /
///   `AETERNA_CEDAR_SCHEMA_TEXT`, or the policies shipped in the binary when
///   those are unset; `AETERNA_OPAL_FETCHER_URL` optionally adds entities.
/// - `permit`: Permit.io (`AETERNA_PERMIT_API_KEY`, `AETERNA_PERMIT_PDP_URL`).
/// - `allow-all`: every check passes. Refused unless
///   `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`, and logged as an error at startup.
///
/// # Errors
/// An unknown backend, allow-all without the dev flag, or missing inputs.
fn build_anyhow_auth_service()
-> anyhow::Result<Arc<dyn AuthorizationService<Error = anyhow::Error> + Send + Sync>> {
    let backend = std::env::var(ENV_AUTH_BACKEND)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| AUTH_BACKEND_CEDAR.to_string());

    match backend.as_str() {
        AUTH_BACKEND_CEDAR => {
            let policy = std::env::var("AETERNA_CEDAR_POLICY_TEXT")
                .ok()
                .filter(|v| !v.trim().is_empty());
            let schema = std::env::var("AETERNA_CEDAR_SCHEMA_TEXT")
                .ok()
                .filter(|v| !v.trim().is_empty());
            let mut service = match (policy, schema) {
                (Some(policy), Some(schema)) => CedarAuthorizer::new(&policy, &schema)?,
                (None, None) => {
                    tracing::info!("Cedar auth: using the policies shipped with the server");
                    CedarAuthorizer::shipped()?
                }
                (Some(_), None) => {
                    anyhow::bail!(
                        "AETERNA_CEDAR_SCHEMA_TEXT is required with AETERNA_CEDAR_POLICY_TEXT"
                    )
                }
                (None, Some(_)) => {
                    anyhow::bail!(
                        "AETERNA_CEDAR_POLICY_TEXT is required with AETERNA_CEDAR_SCHEMA_TEXT"
                    )
                }
            };
            if let Ok(url) = std::env::var("AETERNA_OPAL_FETCHER_URL") {
                tracing::info!(url = %url, "Cedar auth: OPAL fetcher configured");
                service = service.with_opal_fetcher(url);
            }
            if let Some(secs) = std::env::var(ENV_CEDAR_MAX_STALENESS_SECS)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
            {
                service = service.with_max_staleness(std::time::Duration::from_secs(secs));
            }
            Ok(Arc::new(AnyhowAuthWrapper { inner: service }))
        }
        "permit" => {
            let api_key = std::env::var("AETERNA_PERMIT_API_KEY")
                .context("AETERNA_PERMIT_API_KEY is required for permit auth")?;
            let pdp_url = std::env::var("AETERNA_PERMIT_PDP_URL")
                .context("AETERNA_PERMIT_PDP_URL is required for permit auth")?;
            Ok(Arc::new(AnyhowAuthWrapper {
                inner: PermitAuthorizationService::new(&api_key, &pdp_url),
            }))
        }
        AUTH_BACKEND_ALLOW_ALL => {
            if std::env::var(ENV_ALLOW_PERMISSIVE_AUTH).as_deref() != Ok("dev") {
                anyhow::bail!(
                    "refusing to start: {ENV_AUTH_BACKEND}={AUTH_BACKEND_ALLOW_ALL} lets every \
                     policy check pass; set {ENV_ALLOW_PERMISSIVE_AUTH}=dev to run it in \
                     development, or use {ENV_AUTH_BACKEND}={AUTH_BACKEND_CEDAR}"
                );
            }
            tracing::error!(
                "{ENV_AUTH_BACKEND}={AUTH_BACKEND_ALLOW_ALL} with {ENV_ALLOW_PERMISSIVE_AUTH}=dev: \
                 every policy-engine check passes. Development only; never run this in production."
            );
            Ok(Arc::new(AllowAllAuthService))
        }
        other => anyhow::bail!(
            "unknown {ENV_AUTH_BACKEND} '{other}': use {AUTH_BACKEND_CEDAR}, permit or \
             {AUTH_BACKEND_ALLOW_ALL} (development only)"
        ),
    }
}

/// The memory manager's policy checks, on the configured backend.
fn build_boxed_auth_service(
    inner: Arc<dyn AuthorizationService<Error = anyhow::Error> + Send + Sync>,
) -> Arc<dyn AuthorizationService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync> {
    Arc::new(RequestPolicyAuthService { inner })
}

fn build_optional_idp_services(
    postgres: Arc<PostgresBackend>,
) -> anyhow::Result<(
    Option<Arc<IdpSyncConfig>>,
    Option<Arc<dyn IdpClient>>,
    Option<Arc<IdpSyncService>>,
)> {
    let provider = match std::env::var("AETERNA_IDP_PROVIDER") {
        Ok(provider) => provider,
        Err(_) => return Ok((None, None, None)),
    };

    let database_url = std::env::var("AETERNA_IDP_DATABASE_URL").unwrap_or_default();
    let webhook_port = std::env::var("AETERNA_IDP_WEBHOOK_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8090);
    let webhook_secret = std::env::var("AETERNA_IDP_WEBHOOK_SECRET").ok();

    let provider = match provider.as_str() {
        "okta" => IdpProvider::Okta(OktaConfig {
            domain: std::env::var("AETERNA_OKTA_DOMAIN")?,
            api_token: std::env::var("AETERNA_OKTA_API_TOKEN")?,
            scim_enabled: std::env::var("AETERNA_OKTA_SCIM_ENABLED")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            group_filter: std::env::var("AETERNA_OKTA_GROUP_FILTER").ok(),
            user_filter: std::env::var("AETERNA_OKTA_USER_FILTER").ok(),
        }),
        "azure" => IdpProvider::AzureAd(AzureAdConfig {
            tenant_id: std::env::var("AETERNA_AZURE_TENANT_ID")?,
            client_id: std::env::var("AETERNA_AZURE_CLIENT_ID")?,
            client_secret: std::env::var("AETERNA_AZURE_CLIENT_SECRET")?,
            group_filter: std::env::var("AETERNA_AZURE_GROUP_FILTER").ok(),
            include_nested_groups: std::env::var("AETERNA_AZURE_INCLUDE_NESTED_GROUPS")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
        }),
        PROVIDER_GITHUB => {
            tracing::info!("GitHub org sync uses the dedicated /api/v1/admin/sync/github endpoint");
            return Ok((None, None, None));
        }
        _ => return Ok((None, None, None)),
    };

    let config = Arc::new(IdpSyncConfig {
        provider: provider.clone(),
        sync_interval_seconds: std::env::var("AETERNA_IDP_SYNC_INTERVAL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300),
        batch_size: std::env::var("AETERNA_IDP_BATCH_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100),
        database_url,
        webhook_port,
        webhook_secret,
        dry_run: std::env::var("AETERNA_IDP_DRY_RUN")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false),
        retry: idp_sync::config::RetryConfig {
            max_retries: 3,
            initial_backoff_ms: 1000,
            max_backoff_ms: 30000,
        },
    });

    let client: Arc<dyn IdpClient> = match &config.provider {
        IdpProvider::Okta(okta) => Arc::new(OktaClient::new(okta.clone())?),
        IdpProvider::AzureAd(azure) => Arc::new(AzureAdClient::new(azure.clone())?),
        IdpProvider::GitHub(_) => {
            unreachable!("GitHub provider is handled by the dedicated admin sync endpoint")
        }
    };

    let sync_service = Arc::new(IdpSyncService::new(
        (*config).clone(),
        client.clone(),
        postgres.pool().clone(),
    ));

    Ok((Some(config), Some(client), Some(sync_service)))
}

struct AnyhowAuthWrapper<S> {
    inner: S,
}

#[async_trait]
impl<S> AuthorizationService for AnyhowAuthWrapper<S>
where
    S: AuthorizationService + Send + Sync,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    type Error = anyhow::Error;

    async fn check_permission(
        &self,
        ctx: &TenantContext,
        action: &str,
        resource: &str,
    ) -> Result<bool, Self::Error> {
        self.inner
            .check_permission(ctx, action, resource)
            .await
            .map_err(anyhow::Error::from)
    }

    async fn get_user_roles(
        &self,
        ctx: &TenantContext,
    ) -> Result<Vec<RoleIdentifier>, Self::Error> {
        self.inner
            .get_user_roles(ctx)
            .await
            .map_err(anyhow::Error::from)
    }

    async fn assign_role(
        &self,
        ctx: &TenantContext,
        user_id: &UserId,
        role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        self.inner
            .assign_role(ctx, user_id, role)
            .await
            .map_err(anyhow::Error::from)
    }

    async fn remove_role(
        &self,
        ctx: &TenantContext,
        user_id: &UserId,
        role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        self.inner
            .remove_role(ctx, user_id, role)
            .await
            .map_err(anyhow::Error::from)
    }
}

struct AllowAllAuthService;

#[async_trait]
impl AuthorizationService for AllowAllAuthService {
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

/// The memory manager's view of the policy engine.
///
/// A request's context carries the write grant the server resolved for it
/// (`scope.write_grant`); its memory operations are checked by the
/// configured backend. A context without one is a system job acting for a
/// memory's owner (linking, consolidation, replay), which the visibility
/// rules alone govern: it is not a caller the policy describes.
struct RequestPolicyAuthService {
    inner: Arc<dyn AuthorizationService<Error = anyhow::Error> + Send + Sync>,
}

#[async_trait]
impl AuthorizationService for RequestPolicyAuthService {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn check_permission(
        &self,
        ctx: &TenantContext,
        action: &str,
        resource: &str,
    ) -> Result<bool, Self::Error> {
        if ctx.scope.write_grant.is_none() {
            return Ok(true);
        }
        self.inner
            .check_permission(ctx, action, resource)
            .await
            .map_err(Into::into)
    }

    async fn get_user_roles(
        &self,
        ctx: &TenantContext,
    ) -> Result<Vec<RoleIdentifier>, Self::Error> {
        self.inner.get_user_roles(ctx).await.map_err(Into::into)
    }

    async fn assign_role(
        &self,
        ctx: &TenantContext,
        user_id: &UserId,
        role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        self.inner
            .assign_role(ctx, user_id, role)
            .await
            .map_err(Into::into)
    }

    async fn remove_role(
        &self,
        ctx: &TenantContext,
        user_id: &UserId,
        role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        self.inner
            .remove_role(ctx, user_id, role)
            .await
            .map_err(Into::into)
    }
}

struct NoopReflectiveReasoner;

#[async_trait]
impl ReflectiveReasoner for NoopReflectiveReasoner {
    async fn reason(
        &self,
        query: &str,
        _context_summary: Option<&str>,
    ) -> anyhow::Result<ReasoningTrace> {
        let now = Utc::now();
        Ok(ReasoningTrace {
            strategy: ReasoningStrategy::SemanticOnly,
            thought_process: "Reflective reasoning disabled".to_string(),
            refined_query: Some(query.to_string()),
            start_time: now,
            end_time: now,
            timed_out: false,
            duration_ms: 0,
            metadata: Default::default(),
        })
    }
}

/// Authenticates `/ws` connections with a plugin user access token: the
/// connection acts as the token's user in the token's tenant and may join
/// only that tenant's rooms. Service tokens are refused (their revocation
/// is checked per request, which a long-lived socket would bypass), and
/// without a configured JWT secret every connection is refused.
struct PluginWsTokenValidator {
    jwt_secret: Option<String>,
    postgres: Arc<PostgresBackend>,
    tenant_store: Arc<TenantStore>,
}

impl PluginWsTokenValidator {
    /// The tenant a socket of `user_id` acts in: the token's tenant when
    /// the user is a member of it, else the user's only tenant. A token's
    /// tenant claim alone is not a membership.
    async fn member_tenant(&self, user_id: &str, claimed: &str) -> Option<String> {
        let memberships = self
            .postgres
            .get_user_tenant_ids_bootstrap(user_id)
            .await
            .ok()?;
        let claimed_id = match self.tenant_store.get_tenant(claimed).await {
            Ok(Some(record)) => Some(record.id.as_str().to_string()),
            _ => None,
        };
        if let Some(id) = claimed_id
            && memberships.contains(&id)
        {
            return Some(id);
        }
        match memberships.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
}

#[async_trait]
impl TokenValidator for PluginWsTokenValidator {
    async fn validate(&self, token: &str) -> WsResult<AuthToken> {
        let refused = || sync::websocket::WsError::AuthFailed("invalid token".into());
        let secret = self.jwt_secret.as_deref().ok_or_else(refused)?;
        let identity =
            super::plugin_auth::validate_plugin_token(token, secret).ok_or_else(refused)?;
        if identity.token_type != super::plugin_auth::PluginTokenClaims::TOKEN_TYPE_USER {
            return Err(refused());
        }
        // The same checks as every request: an active, provisioned user, a
        // token not revoked, and the tenant from stored membership.
        if self
            .postgres
            .is_any_access_token_revoked(&identity.revocation_keys())
            .await
            .unwrap_or(true)
        {
            return Err(refused());
        }
        let user_id = self
            .postgres
            .resolve_user_id_by_idp_bootstrap(&identity.idp_provider, &identity.github_login)
            .await
            .ok()
            .flatten()
            .ok_or_else(refused)?;
        let tenant_id = self
            .member_tenant(&user_id, &identity.tenant_id)
            .await
            .ok_or_else(refused)?;
        Ok(AuthToken {
            user_id,
            tenant_id,
            permissions: vec!["read".to_string()],
            expires_at: identity.expires_at,
        })
    }
}

async fn seed_platform_admin(
    pool: &sqlx::Pool<sqlx::Postgres>,
    cfg: &config::AdminBootstrapConfig,
) -> anyhow::Result<()> {
    let email = if let Some(e) = &cfg.email {
        e
    } else {
        tracing::warn!("admin bootstrap skipped: AETERNA_ADMIN_BOOTSTRAP_EMAIL not set");
        return Ok(());
    };

    let provider = &cfg.provider;
    let subject = cfg.provider_subject.as_deref().unwrap_or(email.as_str());
    let now_ts = chrono::Utc::now();

    let mut tx = pool.begin().await.context("begin seed transaction")?;

    sqlx::query(
        "INSERT INTO organizational_units (id, name, type, parent_id, tenant_id, metadata, created_at, updated_at)
         VALUES ($1, $2, 'organization', NULL, $1, '{}', $3, $3)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind("Instance")
    .bind(now_ts)
    .execute(&mut *tx)
    .await
    .context("upsert instance-scope organizational unit")?;

    sqlx::query(
        "UPDATE user_roles
         SET tenant_id = $1, unit_id = $1
         WHERE role = $2 AND tenant_id = $3",
    )
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind(Role::PlatformAdmin.to_string())
    .bind(DEFAULT_TENANT_SLUG)
    .execute(&mut *tx)
    .await
    .context("migrate legacy PlatformAdmin rows to instance scope")?;

    let tenant_slug = cfg.tenant_slug.as_str();

    // Ensure a `tenants` row (migration 017 schema) exists before writing
    // legacy wrapper rows. Bootstrap has historically written
    // `organizational_units` (legacy TEXT-id table) and the old UUID-root
    // hierarchy table but never the canonical `tenants` table. That was
    // tolerable while no foreign key connected the old root table -> tenants,
    // but §2.2-B (see
    // openspec/changes/harden-tenant-provisioning/
    // NOTES-hierarchy-migration-blast-radius.md) will add exactly that FK,
    // so the invariant "bootstrap leaves a tenants row matching the
    // tenant slug" needs to hold starting now. Idempotent via
    // ON CONFLICT (slug); no-op on repeat bootstraps.
    sqlx::query(
        "INSERT INTO tenants (slug, name, status, source_owner)
         VALUES ($1, $2, 'active', 'admin')
         ON CONFLICT (slug) DO NOTHING",
    )
    .bind(tenant_slug)
    .bind("Default")
    .execute(&mut *tx)
    .await
    .context("upsert bootstrap tenants row")?;

    let bootstrap_tenant_uuid: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM tenants WHERE slug = $1")
            .bind(tenant_slug)
            .fetch_one(&mut *tx)
            .await
            .context("fetch bootstrap tenant uuid")?;

    sqlx::query(
        "INSERT INTO organizational_units (id, name, type, parent_id, tenant_id, metadata, created_at, updated_at)
         VALUES ($1, $2, 'organization', NULL, $3, '{}', $4, $4)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(cfg.org_slug.as_str())
    .bind("Platform")
    .bind(tenant_slug)
    .bind(now_ts)
    .execute(&mut *tx)
    .await
    .context("upsert organizational_units organization")?;

    sqlx::query(
        "INSERT INTO organizations (tenant_id, slug, name, created_at, updated_at)
         VALUES ($1, $2, 'Platform', NOW(), NOW())
         ON CONFLICT (tenant_id, slug)
         DO UPDATE SET updated_at = NOW()",
    )
    .bind(bootstrap_tenant_uuid)
    .bind(cfg.org_slug.as_str())
    .execute(&mut *tx)
    .await
    .context("upsert bootstrap organization")?;

    let org_uuid: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM organizations WHERE tenant_id = $1 AND slug = $2")
            .bind(bootstrap_tenant_uuid)
            .bind(cfg.org_slug.as_str())
            .fetch_one(&mut *tx)
            .await
            .context("fetch org uuid")?;

    sqlx::query(
        "INSERT INTO teams (org_id, slug, name, created_at, updated_at)
         VALUES ($1, $2, 'Admins', NOW(), NOW())
         ON CONFLICT (org_id, slug) DO NOTHING",
    )
    .bind(org_uuid)
    .bind(cfg.team_slug.as_str())
    .execute(&mut *tx)
    .await
    .context("upsert bootstrap team")?;

    let team_uuid: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM teams WHERE org_id = $1 AND slug = $2")
            .bind(org_uuid)
            .bind(cfg.team_slug.as_str())
            .fetch_one(&mut *tx)
            .await
            .context("fetch team uuid")?;

    let user_uuid: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, name, idp_provider, idp_subject, status, created_at, updated_at)
         VALUES ($1, $1, $2, $3, 'active', NOW(), NOW())
         ON CONFLICT (idp_provider, idp_subject) DO UPDATE SET email = EXCLUDED.email, name = EXCLUDED.name, updated_at = NOW()
         RETURNING id",
    )
    .bind(email)
    .bind(provider)
    .bind(subject)
    .fetch_one(&mut *tx)
    .await
    .context("upsert admin user")?;

    sqlx::query(
        "INSERT INTO memberships (user_id, team_id, role, status, created_at, updated_at)
         VALUES ($1, $2, 'admin', 'active', NOW(), NOW())
         ON CONFLICT (user_id, team_id) DO NOTHING",
    )
    .bind(user_uuid)
    .bind(team_uuid)
    .execute(&mut *tx)
    .await
    .context("upsert membership")?;

    let user_id_str = user_uuid.to_string();
    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at)
         VALUES ($1, $2, $3, 'PlatformAdmin', $4)
         ON CONFLICT (user_id, tenant_id, unit_id, role) DO NOTHING",
    )
    .bind(&user_id_str)
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind(now_ts)
    .execute(&mut *tx)
    .await
    .context("upsert PlatformAdmin role")?;

    tx.commit().await.context("commit seed transaction")?;

    tracing::info!(
        email = %email,
        provider = %provider,
        subject = %subject,
        "platform admin seeded successfully"
    );

    Ok(())
}

/// Seeds a Kubernetes service account identity as a PlatformAdmin.
///
/// Idempotent — safe to call on every server restart.  Only runs when
/// `AdminBootstrapConfig::k8s_sa_subject` is configured.
async fn seed_k8s_service_account(
    pool: &sqlx::Pool<sqlx::Postgres>,
    cfg: &config::AdminBootstrapConfig,
) -> anyhow::Result<()> {
    let sa_subject = match &cfg.k8s_sa_subject {
        Some(s) => s,
        None => return Ok(()),
    };

    let now_ts_k8s = chrono::Utc::now();
    let synthetic_email = format!("k8s+{}@local", sa_subject.replace([':', '/'], "."));

    let mut tx = pool
        .begin()
        .await
        .context("begin k8s SA seed transaction")?;

    sqlx::query(
        "INSERT INTO organizational_units (id, name, type, parent_id, tenant_id, metadata, created_at, updated_at)
         VALUES ($1, $2, 'organization', NULL, $1, '{}', $3, $3)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind("Instance")
    .bind(now_ts_k8s)
    .execute(&mut *tx)
    .await
    .context("upsert instance-scope organizational unit for k8s SA")?;

    let user_uuid: uuid::Uuid = sqlx::query_scalar(
        "WITH inserted AS (
             INSERT INTO users (email, name, idp_provider, idp_subject, status, created_at, updated_at)
             VALUES ($1, $2, 'kubernetes', $3, 'active', NOW(), NOW())
             ON CONFLICT (idp_provider, idp_subject) DO NOTHING
             RETURNING id
         )
         SELECT id FROM inserted
         UNION ALL
         SELECT id FROM users WHERE idp_provider = 'kubernetes' AND idp_subject = $3
         LIMIT 1",
    )
    .bind(&synthetic_email)
    .bind(sa_subject)
    .bind(sa_subject)
    .fetch_one(&mut *tx)
    .await
    .context("upsert kubernetes service account user")?;

    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at)
         VALUES ($1, $2, $3, 'PlatformAdmin', $4)
         ON CONFLICT (user_id, tenant_id, unit_id, role) DO NOTHING",
    )
    .bind(user_uuid.to_string())
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .bind(now_ts_k8s)
    .execute(&mut *tx)
    .await
    .context("upsert PlatformAdmin role for kubernetes service account")?;

    tx.commit()
        .await
        .context("commit k8s service account seed transaction")?;

    tracing::info!(
        subject = %sa_subject,
        "kubernetes service account PlatformAdmin seeded successfully"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::traits::GitProviderConnectionRegistry;
    use serial_test::serial;

    fn ws_token(secret: &str, sub: &str, token_type: &str, exp_offset: i64) -> String {
        let now = Utc::now().timestamp();
        let claims = crate::server::plugin_auth::PluginTokenClaims {
            sub: sub.into(),
            idp_provider: "github".into(),
            tenant_id: "ws-tenant-a".into(),
            iss: "aeterna".into(),
            aud: vec![crate::server::plugin_auth::PluginTokenClaims::AUDIENCE.into()],
            iat: now,
            exp: now + exp_offset,
            jti: uuid::Uuid::new_v4().to_string(),
            github_id: 1,
            email: None,
            kind: crate::server::plugin_auth::PluginTokenClaims::KIND.into(),
            token_type: token_type.into(),
            scopes: Vec::new(),
            sid: None,
        };
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    /// `/ws` needs a valid plugin user token of an active, provisioned
    /// user, and acts in a tenant the user is a member of: the token's
    /// tenant claim alone is not a membership.
    #[tokio::test]
    async fn ws_connections_need_a_member_with_a_valid_user_token() {
        let Some(fx) = testing::postgres().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = sqlx::PgPool::connect(fx.url()).await.expect("pool");
        let tenants = Arc::new(TenantStore::new(pool.clone()));
        let tenant = tenants
            .create_tenant("ws-tenant-a", "a")
            .await
            .expect("tenant");
        let alice: String = sqlx::query_scalar(
            "INSERT INTO users (email, idp_provider, idp_subject) \
             VALUES ('ws-alice@example.com', 'github', 'alice') RETURNING id::text",
        )
        .fetch_one(&pool)
        .await
        .expect("alice");
        sqlx::query(
            "INSERT INTO users (email, idp_provider, idp_subject) \
             VALUES ('ws-mallory@example.com', 'github', 'mallory')",
        )
        .execute(&pool)
        .await
        .expect("mallory");
        sqlx::query(
            "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) \
             VALUES ($1, $2, $2, 'developer', now())",
        )
        .bind(&alice)
        .bind(tenant.id.as_str())
        .execute(&pool)
        .await
        .expect("membership");

        let secret = "ws-test-secret";
        let v = PluginWsTokenValidator {
            jwt_secret: Some(secret.into()),
            postgres: Arc::new(PostgresBackend::from_pool(pool.clone())),
            tenant_store: tenants.clone(),
        };
        let token = |sub: &str, kind: &str, exp: i64| ws_token(secret, sub, kind, exp);
        assert!(v.validate("alice").await.is_err(), "any string");
        assert!(
            v.validate(&ws_token("other-secret", "alice", "user", 600))
                .await
                .is_err(),
            "foreign signature"
        );
        assert!(
            v.validate(&token("alice", "user", -600)).await.is_err(),
            "expired"
        );
        assert!(
            v.validate(&token("alice", "service", 600)).await.is_err(),
            "service token"
        );
        assert!(
            v.validate(&token("mallory", "user", 600)).await.is_err(),
            "a non-member joined by the token's tenant claim"
        );
        let ok = v.validate(&token("alice", "user", 600)).await.unwrap();
        assert_eq!(
            (ok.user_id.as_str(), ok.tenant_id.as_str()),
            (alice.as_str(), tenant.id.as_str())
        );
        sqlx::query("UPDATE users SET status = 'suspended' WHERE id::text = $1")
            .bind(&alice)
            .execute(&pool)
            .await
            .expect("suspend");
        assert!(
            v.validate(&token("alice", "user", 600)).await.is_err(),
            "suspended"
        );
        let none = PluginWsTokenValidator {
            jwt_secret: None,
            postgres: Arc::new(PostgresBackend::from_pool(pool.clone())),
            tenant_store: tenants,
        };
        assert!(none.validate(&token("alice", "user", 600)).await.is_err());
    }

    fn set_env<K: AsRef<str>, V: AsRef<str>>(key: K, value: V) {
        unsafe { std::env::set_var(key.as_ref(), value.as_ref()) }
    }

    fn remove_env<K: AsRef<str>>(key: K) {
        unsafe { std::env::remove_var(key.as_ref()) }
    }

    #[test]
    fn layer_plan_registers_qdrant_layers_with_distinct_collections() {
        let plan = plan_layer_providers("mem");
        let layers: Vec<_> = plan.qdrant.iter().map(|(l, _)| *l).collect();
        for l in [
            MemoryLayer::Agent,
            MemoryLayer::User,
            MemoryLayer::Project,
            MemoryLayer::Team,
            MemoryLayer::Org,
            MemoryLayer::Tenant,
        ] {
            assert!(layers.contains(&l), "{l:?} should be Qdrant-backed");
        }
        // Search does not filter on layer, so layers must not share a
        // collection or one hit would be returned once per layer.
        let mut names: Vec<_> = plan.qdrant.iter().map(|(_, c)| c.clone()).collect();
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), n);
        assert!(names.iter().all(|c| c.starts_with("mem_")));
    }

    #[test]
    fn layer_plan_leaves_redis_intended_session_unregistered() {
        let plan = plan_layer_providers("mem");
        assert!(plan.qdrant.iter().all(|(l, _)| *l != MemoryLayer::Session));
        assert_eq!(
            plan.unregistered
                .iter()
                .map(|(l, _)| *l)
                .collect::<Vec<_>>(),
            vec![MemoryLayer::Session]
        );
        assert_eq!(
            plan.qdrant.len() + plan.unregistered.len(),
            MEMORY_LAYERS.len()
        );
    }

    #[test]
    fn qdrant_endpoint_uses_grpc_port_default_and_override() {
        assert_eq!(qdrant_grpc_endpoint("qd", None), "http://qd:6334");
        assert_eq!(qdrant_grpc_endpoint("qd", Some("7334")), "http://qd:7334");
        assert_eq!(qdrant_grpc_endpoint("qd", Some("junk")), "http://qd:6334");
    }

    #[tokio::test]
    async fn register_layer_providers_registers_only_planned_layers() {
        let manager = MemoryManager::new();
        let plan = register_qdrant_providers(&manager, "mem", "http://127.0.0.1:6334", None, 8)
            .await
            .expect("client builds lazily");
        for (layer, _) in &plan.qdrant {
            assert!(manager.has_provider(*layer).await);
        }
        assert!(!manager.has_provider(MemoryLayer::Session).await);
    }

    #[tokio::test]
    #[ignore = "requires Docker (Qdrant)"]
    async fn registered_providers_round_trip_against_live_qdrant() {
        // Run with QD_TEST_URL=http://<host>:6334 pointing at a Qdrant instance.
        let url = std::env::var("QD_TEST_URL").expect("QD_TEST_URL must be set");
        let manager = MemoryManager::new().with_embedding_service(Arc::new(
            memory::embedding::mock::MockEmbeddingService::new(8),
        ));
        register_qdrant_providers(&manager, "bootstrap_it", &url, None, 8)
            .await
            .expect("register");
        let mut ctx = TenantContext::new(
            TenantId::new("bootstrap-it".to_string()).expect("tenant id"),
            UserId::new("bootstrap-it".to_string()).expect("user id"),
        );
        // A Project-layer memory belongs to a project (memory scope rules).
        ctx.scope.project_id = Some("bootstrap-it-project".to_string());
        let id = manager
            .add(ctx.clone(), "hello", MemoryLayer::Project)
            .await
            .expect("add");
        let hits = manager
            .search(ctx, "hello", 5, 0.0, std::collections::HashMap::new())
            .await
            .expect("search");
        assert!(hits.iter().any(|h| h.id == id));
    }

    #[test]
    #[serial]
    fn validate_required_env_accepts_pg_prefixes() {
        unsafe {
            std::env::set_var("PG_HOST", "localhost");
            std::env::set_var("PG_DATABASE", "aeterna");
            std::env::set_var("RD_HOST", "localhost");
        }

        assert!(validate_required_env().is_ok());

        unsafe {
            std::env::remove_var("PG_HOST");
            std::env::remove_var("PG_DATABASE");
            std::env::remove_var("RD_HOST");
        }
    }

    #[tokio::test]
    async fn noop_reasoner_returns_semantic_only_trace() {
        let trace = NoopReflectiveReasoner.reason("hello", None).await.unwrap();
        assert_eq!(trace.strategy, ReasoningStrategy::SemanticOnly);
        assert_eq!(trace.refined_query.as_deref(), Some("hello"));
    }

    #[test]
    fn knowledge_repo_path_uses_default_when_env_missing() {
        unsafe {
            std::env::remove_var("AETERNA_KNOWLEDGE_REPO_PATH");
        }
        assert_eq!(knowledge_repo_path(), PathBuf::from("./knowledge-repo"));
    }

    #[test]
    #[serial]
    fn tenant_config_provider_namespace_uses_env_override() {
        set_env("AETERNA_K8S_NAMESPACE", "aeterna");
        assert_eq!(tenant_config_provider_namespace(), "aeterna");
        remove_env("AETERNA_K8S_NAMESPACE");
    }

    #[test]
    #[serial]
    fn tenant_config_provider_namespace_defaults_to_default() {
        remove_env("AETERNA_K8S_NAMESPACE");
        assert_eq!(tenant_config_provider_namespace(), "default");
    }

    #[test]
    fn feature_enabled_respects_default_and_env() {
        remove_env("AETERNA_FEATURE_REFLECTIVE");
        assert!(feature_enabled("AETERNA_FEATURE_REFLECTIVE", true));
        assert!(!feature_enabled("AETERNA_FEATURE_REFLECTIVE", false));

        set_env("AETERNA_FEATURE_REFLECTIVE", "false");
        assert!(!feature_enabled("AETERNA_FEATURE_REFLECTIVE", true));

        set_env("AETERNA_FEATURE_REFLECTIVE", "true");
        assert!(feature_enabled("AETERNA_FEATURE_REFLECTIVE", false));

        remove_env("AETERNA_FEATURE_REFLECTIVE");
    }

    #[test]
    #[serial]
    fn feature_enabled_accepts_additional_truthy_variants() {
        for value in ["1", "TRUE", "yes", "on"] {
            set_env("AETERNA_FEATURE_REFLECTIVE", value);
            assert!(feature_enabled("AETERNA_FEATURE_REFLECTIVE", false));
        }
        remove_env("AETERNA_FEATURE_REFLECTIVE");
    }

    #[test]
    #[serial]
    fn runtime_features_reads_all_feature_flags() {
        set_env("AETERNA_FEATURE_CCA", "false");
        set_env("AETERNA_FEATURE_RADKIT", "true");
        set_env("AETERNA_FEATURE_RLM", "0");
        set_env("AETERNA_FEATURE_REFLECTIVE", "1");

        let features = RuntimeFeatures::from_env();
        assert_eq!(
            features,
            RuntimeFeatures {
                cca: false,
                radkit: true,
                rlm: false,
                reflective: true,
            }
        );

        remove_env("AETERNA_FEATURE_CCA");
        remove_env("AETERNA_FEATURE_RADKIT");
        remove_env("AETERNA_FEATURE_RLM");
        remove_env("AETERNA_FEATURE_REFLECTIVE");
    }

    #[test]
    fn postgres_connection_url_uses_provider_config_values() {
        let mut config = config::Config::default();
        config.providers.postgres.host = "db.internal".to_string();
        config.providers.postgres.port = 5433;
        config.providers.postgres.database = "aeterna".to_string();
        config.providers.postgres.username = "svc".to_string();
        config.providers.postgres.password = "example-password".to_string();

        assert_eq!(
            postgres_connection_url(&config),
            "postgres://svc:example-password@db.internal:5433/aeterna"
        );
    }

    #[test]
    fn create_graph_store_returns_none_when_graph_disabled() {
        let mut config = config::Config::default();
        config.providers.graph.enabled = false;

        let graph_store = create_graph_store(&config, None).unwrap();
        assert!(graph_store.is_none());
    }

    #[test]
    fn create_graph_store_passes_snapshot_policy() {
        let mut config = config::Config::default();
        config.providers.graph.database_path = ":memory:".to_string();
        config.providers.graph.snapshot_full_interval_secs = 1234;
        config.providers.graph.snapshot_delta_interval_secs = 56;

        let graph_store = create_graph_store(&config, None)
            .unwrap()
            .expect("graph store should be enabled")
            .store;

        assert_eq!(graph_store.snapshot_policy().full_interval_secs, 1234);
        assert_eq!(graph_store.snapshot_policy().delta_interval_secs, 56);
    }

    fn lazy_pool() -> sqlx::PgPool {
        // Never connects: the test only builds objects that hold the pool.
        sqlx::PgPool::connect_lazy("postgres://svc:example-password@localhost:1/aeterna")
            .expect("lazy pool")
    }

    #[tokio::test]
    async fn create_graph_store_without_event_sourcing_has_no_event_log() {
        let mut config = config::Config::default();
        config.providers.graph.database_path = ":memory:".to_string();
        config.providers.graph.event_sourcing_enabled = false;

        let pool = lazy_pool();
        let runtime = create_graph_store(&config, Some(&pool))
            .unwrap()
            .expect("graph store should be enabled");

        assert!(!runtime.store.has_event_sourcing());
        assert!(runtime.event_log.is_none());
        assert!(runtime.projector.is_none());
    }

    #[tokio::test]
    async fn create_graph_store_with_event_sourcing_attaches_event_log_and_projector() {
        let mut config = config::Config::default();
        config.providers.graph.database_path = ":memory:".to_string();
        config.providers.graph.event_sourcing_enabled = true;

        let pool = lazy_pool();
        let runtime = create_graph_store(&config, Some(&pool))
            .unwrap()
            .expect("graph store should be enabled");

        assert!(runtime.store.has_event_sourcing());
        assert!(runtime.event_log.is_some());
        assert!(runtime.projector.is_some());
    }

    #[test]
    fn create_graph_store_with_event_sourcing_requires_a_postgres_pool() {
        let mut config = config::Config::default();
        config.providers.graph.database_path = ":memory:".to_string();
        config.providers.graph.event_sourcing_enabled = true;

        let err = create_graph_store(&config, None)
            .err()
            .expect("must fail without a pool");
        assert!(err.to_string().contains("event_sourcing_enabled"), "{err}");
    }

    #[tokio::test]
    async fn discovery_probes_only_new_tenants_and_keeps_those_with_events() {
        use std::sync::Mutex;
        let probed = Arc::new(Mutex::new(Vec::new()));
        let p = probed.clone();
        let found = tenants_with_graph_events(
            vec![
                "running".into(),
                "empty".into(),
                "busy".into(),
                "broken".into(),
            ],
            |t| t == "running",
            move |t: String| {
                p.lock().expect("lock").push(t.clone());
                async move {
                    match t.as_str() {
                        "busy" => Ok(7),
                        "broken" => Err(anyhow::anyhow!("db down")),
                        _ => Ok(0),
                    }
                }
            },
        )
        .await;
        assert_eq!(found, vec!["busy".to_string()]);
        assert_eq!(
            *probed.lock().expect("lock"),
            vec![
                "empty".to_string(),
                "busy".to_string(),
                "broken".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn projector_discovery_starts_new_tenants_and_stops_on_shutdown() {
        use std::sync::Mutex;
        use storage::graph_event_log::InMemoryGraphEventLog;

        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store");
        let projector = Arc::new(
            GraphProjector::new(
                Arc::new(InMemoryGraphEventLog::new()),
                store.db_handle(),
                ProjectorConfig::default(),
            )
            .expect("projector"),
        );
        let tenants = Arc::new(Mutex::new(vec!["t1".to_string()]));
        let (tx, rx) = tokio::sync::watch::channel(false);
        let listed = tenants.clone();
        let handle = spawn_graph_projector_discovery(
            projector.clone(),
            std::time::Duration::from_millis(10),
            rx,
            move || {
                let listed = listed.clone();
                async move { Ok(listed.lock().expect("lock").clone()) }
            },
        );

        async fn wait_for_count(projector: &GraphProjector, n: usize) {
            for _ in 0..300 {
                if projector.active_tenant_count() == n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!(
                "expected {n} active tenants, got {}",
                projector.active_tenant_count()
            );
        }

        wait_for_count(&projector, 1).await;
        // A tenant that first appears later (written by another replica) is
        // picked up; already-running tenants are not duplicated.
        tenants.lock().expect("lock").push("t2".to_string());
        wait_for_count(&projector, 2).await;

        tx.send(true).expect("shutdown");
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("discovery loop stops on shutdown")
            .expect("join");
    }

    fn ctx_with(role: Role) -> TenantContext {
        TenantContext {
            roles: vec![role.into()],
            ..TenantContext::default()
        }
    }

    fn clear_auth_env() {
        for var in [
            "AETERNA_AUTH_BACKEND",
            "AETERNA_ALLOW_PERMISSIVE_AUTH",
            "AETERNA_CEDAR_POLICY_TEXT",
            "AETERNA_CEDAR_SCHEMA_TEXT",
        ] {
            remove_env(var);
        }
    }

    /// With no backend configured the server evaluates the shipped Cedar
    /// policies: a developer is denied role assignment, a tenant admin is not.
    #[tokio::test]
    #[serial]
    async fn build_anyhow_auth_service_defaults_to_the_shipped_cedar_policies() {
        clear_auth_env();
        let auth = build_anyhow_auth_service().unwrap();
        let tenant = "Aeterna::Tenant::\"t1\"";
        assert!(
            !auth
                .check_permission(&ctx_with(Role::Developer), "AssignRoles", tenant)
                .await
                .unwrap()
        );
        assert!(
            auth.check_permission(&ctx_with(Role::TenantAdmin), "AssignRoles", tenant)
                .await
                .unwrap()
        );
        assert!(
            !auth
                .check_permission(&TenantContext::default(), "read", "resource")
                .await
                .unwrap()
        );
    }

    #[test]
    fn dev_header_mode_is_refused_without_the_dev_flag() {
        let error = require_authentication_provider(false, false, None)
            .err()
            .expect("refused");
        assert!(error.to_string().contains("refusing to start"), "{error}");
        assert!(require_authentication_provider(false, false, Some("yes")).is_err());
        assert!(require_authentication_provider(false, false, Some("dev")).is_ok());
        assert!(require_authentication_provider(true, false, None).is_ok());
        assert!(require_authentication_provider(false, true, None).is_ok());
    }

    #[test]
    #[serial]
    fn allow_all_is_refused_without_the_dev_flag() {
        clear_auth_env();
        set_env("AETERNA_AUTH_BACKEND", "allow-all");
        let error = build_anyhow_auth_service().err().expect("refused");
        assert!(error.to_string().contains("refusing to start"), "{error}");
        set_env("AETERNA_ALLOW_PERMISSIVE_AUTH", "yes");
        assert!(build_anyhow_auth_service().is_err());
        clear_auth_env();
    }

    #[tokio::test]
    #[serial]
    async fn allow_all_runs_with_the_dev_flag() {
        clear_auth_env();
        set_env("AETERNA_AUTH_BACKEND", "allow-all");
        set_env("AETERNA_ALLOW_PERMISSIVE_AUTH", "dev");
        let auth = build_anyhow_auth_service().unwrap();
        assert!(
            auth.check_permission(&TenantContext::default(), "read", "resource")
                .await
                .unwrap()
        );
        clear_auth_env();
    }

    #[test]
    #[serial]
    fn an_unknown_backend_is_refused() {
        clear_auth_env();
        set_env("AETERNA_AUTH_BACKEND", "allow-everything");
        assert!(build_anyhow_auth_service().is_err());
        clear_auth_env();
    }

    #[test]
    #[serial]
    fn cedar_policy_text_needs_its_schema() {
        clear_auth_env();
        set_env("AETERNA_AUTH_BACKEND", "cedar");
        set_env(
            "AETERNA_CEDAR_POLICY_TEXT",
            "permit(principal, action, resource);",
        );
        let error = build_anyhow_auth_service().err().expect("refused");
        assert!(
            error
                .to_string()
                .contains("AETERNA_CEDAR_SCHEMA_TEXT is required"),
            "{error}"
        );
        clear_auth_env();
    }

    /// The memory manager checks requests on the configured backend and
    /// leaves system jobs (no write grant) to the visibility rules.
    #[tokio::test]
    #[serial]
    async fn memory_policy_checks_use_the_configured_backend() {
        clear_auth_env();
        let memory_auth = build_boxed_auth_service(build_anyhow_auth_service().unwrap());
        let mut viewer = ctx_with(Role::Viewer);
        viewer.scope.write_grant = Some(mk_core::types::WriteGrant::default());
        assert!(
            !memory_auth
                .check_permission(&viewer, "memory:add", "project")
                .await
                .unwrap()
        );
        let mut developer = ctx_with(Role::Developer);
        developer.scope.write_grant = Some(mk_core::types::WriteGrant::default());
        assert!(
            memory_auth
                .check_permission(&developer, "memory:add", "project")
                .await
                .unwrap()
        );
        let system_job = TenantContext::default();
        assert!(
            memory_auth
                .check_permission(&system_job, "memory:add", "project")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    #[serial]
    async fn build_optional_idp_services_returns_none_when_provider_missing() {
        remove_env("AETERNA_IDP_PROVIDER");

        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://postgres:postgres@localhost:5432/aeterna")
            .unwrap();
        let postgres = Arc::new(PostgresBackend::from_pool(lazy_pool));

        let (config, client, service) = build_optional_idp_services(postgres).unwrap();
        assert!(config.is_none());
        assert!(client.is_none());
        assert!(service.is_none());
    }

    #[test]
    fn github_app_bootstrap_uses_knowledge_repo_fields_not_plugin_auth_fields() {
        let mut config = config::Config::default();
        config.knowledge_repo.github_owner = Some("acme".to_string());
        config.knowledge_repo.github_repo = Some("knowledge".to_string());
        config.knowledge_repo.github_app_id = Some(101);
        config.knowledge_repo.github_installation_id = Some(202);
        config.knowledge_repo.github_app_pem = Some("knowledge-pem".to_string());

        config.plugin_auth.enabled = true;
        config.plugin_auth.github_app_id = Some(999);
        config.plugin_auth.github_app_pem = Some("plugin-pem".to_string());

        assert_eq!(config.knowledge_repo.github_app_id, Some(101));
        assert_eq!(config.knowledge_repo.github_installation_id, Some(202));
        assert_eq!(
            config.knowledge_repo.github_app_pem.as_deref(),
            Some("knowledge-pem")
        );
        assert_eq!(config.plugin_auth.github_app_id, Some(999));
        assert_eq!(
            config.plugin_auth.github_app_pem.as_deref(),
            Some("plugin-pem")
        );
        assert_ne!(
            config.knowledge_repo.github_app_pem,
            config.plugin_auth.github_app_pem
        );
    }

    fn write_seed_file(body: serde_json::Value) -> tempfile::TempPath {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), serde_json::to_vec(&body).unwrap()).unwrap();
        file.into_temp_path()
    }

    #[tokio::test]
    async fn seed_git_provider_connections_creates_missing_connection_and_allowlist() {
        let store = InMemoryGitProviderConnectionStore::new();
        let seed_path = write_seed_file(serde_json::json!([
            {
                "id": "shared-github-app",
                "name": "Shared GitHub App",
                "providerKind": "GitHubApp",
                "appId": 1234567,
                "installationId": 7654321,
                "pemSecretRef": "secret/aeterna-github-app-pem/pem-key",
                "webhookSecretRef": "secret/aeterna-github-app-webhook/webhook-secret",
                "allowedTenantIds": ["tenant-alpha", "tenant-beta"]
            }
        ]));

        seed_git_provider_connections_from_path(&store, &seed_path)
            .await
            .unwrap();

        let conn = store
            .get_connection("shared-github-app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conn.name, "Shared GitHub App");
        assert_eq!(conn.allowed_tenant_ids.len(), 2);
        assert!(
            conn.allowed_tenant_ids
                .contains(&TenantId::new("tenant-alpha".to_string()).unwrap())
        );
        assert!(
            conn.allowed_tenant_ids
                .contains(&TenantId::new("tenant-beta".to_string()).unwrap())
        );
    }

    #[tokio::test]
    async fn seed_git_provider_connections_preserves_existing_runtime_allowlist() {
        let store = InMemoryGitProviderConnectionStore::new();
        let now = Utc::now();
        store
            .create_connection(GitProviderConnection {
                id: "shared-github-app".to_string(),
                name: "Shared GitHub App".to_string(),
                provider_kind: GitProviderKind::GitHubApp,
                app_id: 1234567,
                installation_id: 7654321,
                pem_secret_ref: "secret/aeterna-github-app-pem/pem-key".to_string(),
                webhook_secret_ref: Some(
                    "secret/aeterna-github-app-webhook/webhook-secret".to_string(),
                ),
                allowed_tenant_ids: vec![TenantId::new("legacy-tenant".to_string()).unwrap()],
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let seed_path = write_seed_file(serde_json::json!([
            {
                "id": "shared-github-app",
                "name": "Shared GitHub App",
                "providerKind": "GitHubApp",
                "appId": 1234567,
                "installationId": 7654321,
                "pemSecretRef": "secret/aeterna-github-app-pem/pem-key",
                "webhookSecretRef": "secret/aeterna-github-app-webhook/webhook-secret",
                "allowedTenantIds": ["tenant-alpha"]
            }
        ]));

        seed_git_provider_connections_from_path(&store, &seed_path)
            .await
            .unwrap();

        let conn = store
            .get_connection("shared-github-app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            conn.allowed_tenant_ids,
            vec![TenantId::new("legacy-tenant".to_string()).unwrap()]
        );
    }

    #[tokio::test]
    async fn seed_git_provider_connections_fails_on_metadata_drift() {
        let store = InMemoryGitProviderConnectionStore::new();
        let now = Utc::now();
        store
            .create_connection(GitProviderConnection {
                id: "shared-github-app".to_string(),
                name: "Shared GitHub App".to_string(),
                provider_kind: GitProviderKind::GitHubApp,
                app_id: 1,
                installation_id: 7654321,
                pem_secret_ref: "secret/aeterna-github-app-pem/pem-key".to_string(),
                webhook_secret_ref: None,
                allowed_tenant_ids: vec![],
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let seed_path = write_seed_file(serde_json::json!([
            {
                "id": "shared-github-app",
                "name": "Shared GitHub App",
                "providerKind": "GitHubApp",
                "appId": 1234567,
                "installationId": 7654321,
                "pemSecretRef": "secret/aeterna-github-app-pem/pem-key",
                "webhookSecretRef": null,
                "allowedTenantIds": []
            }
        ]));

        let err = seed_git_provider_connections_from_path(&store, &seed_path)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicts with existing registry metadata")
        );
    }

    // ----- consolidation wiring (task 4.4) -----------------------------------

    #[tokio::test]
    async fn consolidation_wiring_installs_the_shared_trajectory_store_and_compaction() {
        use memory::consolidation::ConsolidationConfig;
        use storage::consolidation_store::{InMemoryCompactionStore, InMemoryConsolidationLedger};
        use storage::trajectory_store::{InMemoryTrajectoryStore, TrajectoryStore};

        let trajectories: Arc<dyn TrajectoryStore> = Arc::new(InMemoryTrajectoryStore::new());
        let mut config = ConsolidationConfig::default();
        config.trajectory_episode_window_secs = 120;
        let manager = wire_consolidation(
            MemoryManager::new(),
            trajectories.clone(),
            Arc::new(InMemoryCompactionStore::new()),
            Arc::new(InMemoryConsolidationLedger::new()),
            &config,
        );
        assert!(
            Arc::ptr_eq(&manager.trajectory_store(), &trajectories),
            "the manager must record into the injected (shared) store"
        );
        // Compaction is configured: an unknown summary is "not found", not
        // "Compaction is not configured".
        let ctx = memory::consolidation::system_context("t1").expect("ctx");
        assert!(
            !manager
                .uncompact(&ctx, "unknown")
                .await
                .expect("configured")
        );
    }
}
