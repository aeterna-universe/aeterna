use crate::circuit_breaker::ReasoningCircuitBreaker;
use crate::governance::GovernanceService;
use crate::graph_retrieval::{FallbackReason, GraphRetrievalMode, GraphRetriever, ScoredMemoryRef};
use crate::provider_registry::TenantProviderRegistry;
use crate::reasoning::ReflectiveReasoner;
use crate::reasoning_cache::{InMemoryReasoningCacheBackend, ReasoningCache};
use crate::rlm::ComplexityRouter;
use crate::rlm::RlmExecutor;
use crate::telemetry::MemoryTelemetry;
use crate::trajectory::{
    DEFAULT_EPISODE_WINDOW_SECS, InMemoryTrajectoryStore, TrajectoryRecord, TrajectoryStore,
    episode_id_for,
};
use mk_core::traits::MemoryProviderAdapter;
use mk_core::traits::{AuthorizationService, EmbeddingService};
use mk_core::types::{MemoryEntry, MemoryLayer, ReasoningStrategy, ReasoningTrace, TenantContext};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Upper bound on the detached link-job enqueue (see `enqueue_link_job`).
const LINK_ENQUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Vector similarity of a search hit: the provider's `score` metadata, else
/// the importance score, else `0`. Clamped to `[0, 1]`.
/// `true` with probability `1 / every` (never for `every == 0`).
///
/// The optimisation trigger of `add` used to count the tenant's trajectory
/// events (`COUNT(*)` per add) and fire on exact multiples, which cost a
/// table scan on the hot path and fired erratically with several replicas.
/// A random sample fires on average once per `every` adds per tenant, needs
/// no shared counter and no query, and is equally correct on every replica.
/// The triggered optimisation is not lock-protected (as before); two
/// replicas may run it at about the same time, which it tolerates.
fn optimization_sampled(every: usize) -> bool {
    every > 0 && rand::random_range(0..every) == 0
}

fn hit_similarity(e: &MemoryEntry) -> f64 {
    e.metadata
        .get("score")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| e.importance_score.map(f64::from))
        .filter(|s| s.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0)
}

/// Vector candidates fetched per requested result when a graph mode re-ranks
/// the search. With exactly `limit` candidates the graph can only reorder
/// what vector search already returned; a wider pool lets a memory that is
/// well connected to the best hits, but just below the vector cut, win a
/// place.
pub const GRAPH_CANDIDATE_FACTOR: usize = 3;

/// How many vector hits to fetch for a search returning `limit` results.
///
/// ```
/// use memory::manager::{vector_fetch_limit, GRAPH_CANDIDATE_FACTOR};
/// assert_eq!(vector_fetch_limit(10, false), 10);
/// assert_eq!(vector_fetch_limit(10, true), 10 * GRAPH_CANDIDATE_FACTOR);
/// ```
#[must_use]
pub fn vector_fetch_limit(limit: usize, graph_rerank: bool) -> usize {
    if graph_rerank {
        limit.saturating_mul(GRAPH_CANDIDATE_FACTOR)
    } else {
        limit
    }
}

/// Sort key of the plain search: the importance score, with a missing or
/// non-finite (NaN, infinite) score ranked as `0.0`, so the sort is a total
/// order and never panics.
fn importance_rank(e: &MemoryEntry) -> f32 {
    e.importance_score.filter(|s| s.is_finite()).unwrap_or(0.0)
}

/// `true` when a vector hit's similarity (`metadata.score`, as reported by
/// the provider) is at least `threshold`. A `threshold` of 0 or less keeps
/// everything; a hit that carries no similarity score is kept, since it
/// cannot be compared.
/// Prefix of the error of a write to a layer whose scope identifier the
/// context lacks (`crate::scope::missing_identifier`). The HTTP API maps it
/// to `400 missing_identifier`.
pub const MISSING_IDENTIFIER_ERROR: &str = "missing identifier";

/// `Err` when `ctx` lacks the identifier a write to `layer` needs.
fn check_layer_identifier(
    layer: MemoryLayer,
    ctx: &TenantContext,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match crate::scope::missing_identifier(layer, ctx) {
        None => Ok(()),
        Some(key) => {
            Err(format!("{MISSING_IDENTIFIER_ERROR}: the {layer} layer needs a {key}").into())
        }
    }
}

/// Prefix of the error of a change the caller may not make in a layer it
/// can read (`mk_core::visibility::may_write`). The HTTP API maps it to
/// `403 forbidden_layer`, MCP to "unauthorized".
pub const WRITE_DENIED_ERROR: &str = "write denied";

/// The error of a change the policy engine denies: reported like a code
/// refusal ([`WRITE_DENIED_ERROR`], so `403`, never `500`).
fn policy_denied(action: &str, layer: MemoryLayer) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{WRITE_DENIED_ERROR}: Permission denied by the policy engine for {action} on the {layer} layer").into()
}

/// `Err` when `ctx` may not make `op` in `layer`.
fn check_write(
    layer: MemoryLayer,
    ctx: &TenantContext,
    op: mk_core::visibility::WriteOp<'_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if mk_core::visibility::may_write(layer, ctx, op) {
        return Ok(());
    }
    let why = match (layer, op) {
        (_, _) if ctx.scope.service_principal => {
            "a service token writes only its own Agent-layer memories"
        }
        (MemoryLayer::Project, _) => {
            "the Project layer needs a writing role (Developer and up) on the project, its team \
             or its org"
        }
        (MemoryLayer::Team, _) => "the Team layer needs a writing role on the team itself",
        (MemoryLayer::Org, _) => "the Org layer needs a writing role on the org itself",
        (MemoryLayer::Tenant, mk_core::visibility::WriteOp::Add) => {
            "the Tenant layer needs a writing role (Developer and up) in the tenant"
        }
        _ => "only the author or a tenant admin may change this memory",
    };
    Err(format!("{WRITE_DENIED_ERROR}: {why}").into())
}

/// The author (stamped `user_id`) of `entry`.
fn author_of(entry: &MemoryEntry) -> Option<&str> {
    entry
        .metadata
        .get(mk_core::visibility::USER_KEY)
        .and_then(serde_json::Value::as_str)
}

fn meets_threshold(e: &MemoryEntry, threshold: f32) -> bool {
    if threshold.is_nan() || threshold <= 0.0 {
        return true;
    }
    match e.metadata.get("score").and_then(serde_json::Value::as_f64) {
        Some(score) if score.is_finite() => score >= f64::from(threshold),
        Some(_) => false,
        None => true,
    }
}

pub type ProviderMap = HashMap<
    MemoryLayer,
    Arc<dyn MemoryProviderAdapter<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
>;

struct AnyhowLlmWrapper {
    inner: Arc<
        dyn mk_core::traits::LlmService<Error = Box<dyn std::error::Error + Send + Sync>>
            + Send
            + Sync,
    >,
}

#[async_trait::async_trait]
impl mk_core::traits::LlmService for AnyhowLlmWrapper {
    type Error = anyhow::Error;

    async fn generate(&self, prompt: &str) -> Result<String, Self::Error> {
        self.inner
            .generate(prompt)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }

    async fn analyze_drift(
        &self,
        content: &str,
        policies: &[mk_core::types::Policy],
    ) -> Result<mk_core::types::ValidationResult, Self::Error> {
        self.inner
            .analyze_drift(content, policies)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }
}
/// Most results one search returns; a larger requested `limit` (from an
/// HTTP body or an MCP argument) is clamped to it.
pub const MAX_SEARCH_LIMIT: usize = 100;

/// Most entries one list page returns.
pub const MAX_LIST_LIMIT: usize = 1000;

/// `limit` within `1..=max`.
#[must_use]
pub fn clamp_limit(limit: usize, max: usize) -> usize {
    limit.clamp(1, max)
}

/// How far in the future an add's `timestamp` may lie (clock skew between
/// client and server).
pub const MAX_FUTURE_SKEW_SECS: i64 = 300;

/// Parse an add's `timestamp` (RFC 3339) and check it against `now`.
///
/// # Errors
/// Not RFC 3339, or later than `now` plus [`MAX_FUTURE_SKEW_SECS`].
pub fn parse_occurred_at(
    raw: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let at = chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map_err(|e| format!("timestamp is not RFC 3339: {e}"))?
        .with_timezone(&chrono::Utc);
    check_occurred_at(at, now)?;
    Ok(at)
}

fn check_occurred_at(
    at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    if at.timestamp() < 0 {
        return Err("timestamp is before 1970-01-01T00:00:00Z".to_string());
    }
    if at > now + chrono::Duration::seconds(MAX_FUTURE_SKEW_SECS) {
        return Err(format!(
            "timestamp is in the future (more than {MAX_FUTURE_SKEW_SECS}s ahead of the server)"
        ));
    }
    Ok(())
}

pub struct MemoryManager {
    providers: Arc<RwLock<ProviderMap>>,
    embedding_service: Option<
        Arc<dyn EmbeddingService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
    >,
    _governance_service: Arc<GovernanceService>,
    knowledge_manager: Option<Arc<knowledge::manager::KnowledgeManager>>,
    auth_service: Option<
        Arc<
            dyn AuthorizationService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    >,
    telemetry: Arc<MemoryTelemetry>,
    config: config::MemoryConfig,
    trajectory_store: Arc<dyn TrajectoryStore>,
    episode_window_secs: i64,
    graph_store: Option<
        Arc<
            dyn storage::graph::GraphStore<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    >,
    llm_service: Option<
        Arc<
            dyn mk_core::traits::LlmService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    >,
    reasoner: Option<Arc<dyn ReflectiveReasoner>>,
    reasoning_cache: Option<Arc<ReasoningCache<InMemoryReasoningCacheBackend>>>,
    circuit_breaker: Option<Arc<ReasoningCircuitBreaker>>,
    rlm_router: Arc<ComplexityRouter>,
    rlm_executor: Option<Arc<RlmExecutor>>,
    provider_registry: Option<Arc<TenantProviderRegistry>>,
    link_queue: Option<Arc<dyn storage::graph_link_queue::GraphLinkQueue>>,
    graph_retrieval: config::GraphRetrievalConfig,
    ppr_config: config::PprConfig,
    compaction: Option<Arc<crate::consolidation::compaction::CompactionSupport>>,
}

/// Per-request search options of [`MemoryManager::search_text_with_options`].
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    /// Graph re-ranking mode; `None` uses the configured default.
    pub graph_mode: Option<GraphRetrievalMode>,
    /// Valid-time instant for graph edges (default: now).
    pub as_of: Option<chrono::DateTime<chrono::Utc>>,
    /// Expand every compaction summary in the results into its sources
    /// (zoom-in), not only the low-scoring ones. Needs
    /// [`MemoryManager::with_compaction`].
    pub expand_compacted: bool,
}

impl Default for MemoryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryManager {
    pub fn new() -> Self {
        Self {
            providers: Arc::new(RwLock::new(HashMap::new())),
            embedding_service: None,
            _governance_service: Arc::new(GovernanceService::new()),
            knowledge_manager: None,
            auth_service: None,
            telemetry: Arc::new(MemoryTelemetry::new()),
            config: config::MemoryConfig::default(),
            trajectory_store: Arc::new(InMemoryTrajectoryStore::new()),
            episode_window_secs: DEFAULT_EPISODE_WINDOW_SECS,
            graph_store: None,
            llm_service: None,
            reasoner: None,
            reasoning_cache: None,
            circuit_breaker: None,
            rlm_router: Arc::new(ComplexityRouter::new(config::RlmConfig::default())),
            rlm_executor: None,
            provider_registry: None,
            link_queue: None,
            graph_retrieval: config::GraphRetrievalConfig::default(),
            ppr_config: config::PprConfig::default(),
            compaction: None,
        }
    }

    /// Enable compaction support: zoom-in during search, [`Self::uncompact`]
    /// and the summary cleanup when a source is deleted
    /// ([`Self::delete_from_layer`]). `store` and `ledger` must be the shared
    /// (Postgres) stores in a multi-replica deployment.
    pub fn with_compaction(
        mut self,
        store: Arc<dyn storage::consolidation_store::CompactionStore>,
        ledger: Arc<dyn storage::consolidation_store::ConsolidationLedger>,
        zoom_in: crate::consolidation::ZoomInConfig,
    ) -> Self {
        self.compaction = Some(Arc::new(
            crate::consolidation::compaction::CompactionSupport::new(store, ledger, zoom_in),
        ));
        self
    }

    pub fn with_graph_store(
        mut self,
        graph_store: Arc<
            dyn storage::graph::GraphStore<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    ) -> Self {
        self.graph_store = Some(graph_store);
        self
    }

    /// Use `store` for trajectory events instead of the default
    /// [`InMemoryTrajectoryStore`]. Multi-replica deployments must pass a
    /// shared store (`PgTrajectoryStore`); the in-memory default is for tests
    /// and single-process development only.
    pub fn with_trajectory_store(mut self, store: Arc<dyn TrajectoryStore>) -> Self {
        self.trajectory_store = store;
        self
    }

    /// Length of the time bucket of the agent and user episode rules
    /// (`AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS`, default 3600).
    pub fn with_episode_window_secs(mut self, secs: i64) -> Self {
        self.episode_window_secs = secs.max(1);
        self
    }

    /// The trajectory store this manager records into.
    pub fn trajectory_store(&self) -> Arc<dyn TrajectoryStore> {
        self.trajectory_store.clone()
    }

    /// Attach the durable link-job queue. After a successful
    /// [`MemoryManager::add`], a job is enqueued best-effort for the graph
    /// linker; enqueue failures never fail or delay `add`.
    pub fn with_link_queue(
        mut self,
        queue: Arc<dyn storage::graph_link_queue::GraphLinkQueue>,
    ) -> Self {
        self.link_queue = Some(queue);
        self
    }

    /// Configure graph-aware retrieval: the default mode for searches that do
    /// not pass one, and the PPR parameters. Requires a graph store
    /// ([`MemoryManager::with_graph_store`]) to have any effect.
    pub fn with_graph_retrieval(
        mut self,
        retrieval: config::GraphRetrievalConfig,
        ppr: config::PprConfig,
    ) -> Self {
        self.graph_retrieval = retrieval;
        self.ppr_config = ppr;
        self
    }

    pub fn with_llm_service(
        mut self,
        llm_service: Arc<
            dyn mk_core::traits::LlmService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    ) -> Self {
        self.llm_service = Some(llm_service.clone());
        if let Some(km) = self.knowledge_manager.clone() {
            self.rlm_executor = Some(Arc::new(RlmExecutor::new(
                Arc::new(AnyhowLlmWrapper { inner: llm_service }),
                Arc::new(crate::rlm::strategy::StrategyExecutor::new(km)),
                self.config.rlm.clone(),
            )));
        }
        self
    }

    pub fn with_reasoner(mut self, reasoner: Arc<dyn ReflectiveReasoner>) -> Self {
        self.reasoner = Some(reasoner);
        self
    }

    pub fn with_config(mut self, config: config::MemoryConfig) -> Self {
        self.config = config;
        self.rlm_router = Arc::new(ComplexityRouter::new(self.config.rlm.clone()));
        if self.config.reasoning.circuit_breaker_enabled {
            self.circuit_breaker = Some(Arc::new(
                crate::circuit_breaker::ReasoningCircuitBreaker::new(
                    crate::circuit_breaker::CircuitBreakerConfig {
                        failure_threshold_percent: self
                            .config
                            .reasoning
                            .circuit_breaker_failure_threshold_percent,
                        window_duration_secs: self.config.reasoning.circuit_breaker_window_secs,
                        min_requests_in_window: self.config.reasoning.circuit_breaker_min_requests,
                        recovery_timeout_secs: self.config.reasoning.circuit_breaker_recovery_secs,
                        half_open_max_requests: self
                            .config
                            .reasoning
                            .circuit_breaker_half_open_requests,
                    },
                    self.telemetry.clone(),
                ),
            ));
        }
        if self.config.reasoning.cache_enabled {
            self.reasoning_cache = Some(Arc::new(ReasoningCache::new(
                Arc::new(InMemoryReasoningCacheBackend::with_max_entries(
                    self.config.reasoning.cache_max_entries,
                )),
                self.config.reasoning.cache_ttl_seconds,
                true,
                self.telemetry.clone(),
            )));
        }
        self
    }

    pub fn with_embedding_service(
        mut self,
        embedding_service: Arc<
            dyn EmbeddingService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync,
        >,
    ) -> Self {
        self.embedding_service = Some(embedding_service);
        self
    }

    pub fn with_auth_service(
        mut self,
        auth_service: Arc<
            dyn AuthorizationService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    ) -> Self {
        self.auth_service = Some(auth_service);
        self
    }

    /// Attach a per-tenant LLM/embedding provider registry.
    ///
    /// When set, the registry enables tenant-specific LLM and embedding
    /// service resolution that falls back to platform defaults.
    pub fn with_provider_registry(mut self, registry: Arc<TenantProviderRegistry>) -> Self {
        self.provider_registry = Some(registry);
        self
    }

    /// Returns a reference to the provider registry, if configured.
    pub fn provider_registry(&self) -> Option<&Arc<TenantProviderRegistry>> {
        self.provider_registry.as_ref()
    }

    /// Resolve the embedding service for a tenant context.
    ///
    /// Uses the per-tenant provider registry when available, falling back to
    /// the singleton `embedding_service`. This enables per-tenant LLM provider
    /// configuration while preserving backward compatibility.
    pub(crate) async fn resolve_embedding_service(
        &self,
        ctx: &TenantContext,
    ) -> Option<
        Arc<dyn EmbeddingService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
    > {
        if let Some(registry) = &self.provider_registry
            && let Some(service) = registry.resolve_embedding(&ctx.tenant_id).await
        {
            return Some(service);
        }
        self.embedding_service.clone()
    }

    /// Resolve the LLM service for a tenant context.
    ///
    /// Uses the per-tenant provider registry when available, falling back to
    /// the singleton `llm_service`.
    pub(crate) async fn resolve_llm_service(
        &self,
        ctx: &TenantContext,
    ) -> Option<
        Arc<
            dyn mk_core::traits::LlmService<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    > {
        if let Some(registry) = &self.provider_registry
            && let Some(service) = registry.resolve_llm(&ctx.tenant_id).await
        {
            return Some(service);
        }
        self.llm_service.clone()
    }

    pub fn with_knowledge_manager(
        mut self,
        knowledge_manager: Arc<knowledge::manager::KnowledgeManager>,
    ) -> Self {
        self.knowledge_manager = Some(knowledge_manager.clone());
        if let Some(llm) = self.llm_service.clone() {
            let mut strategy_executor =
                crate::rlm::strategy::StrategyExecutor::new(knowledge_manager);
            if let Some(graph) = self.graph_store.clone() {
                strategy_executor = strategy_executor.with_graph_store(graph);
            }
            self.rlm_executor = Some(Arc::new(RlmExecutor::new(
                Arc::new(AnyhowLlmWrapper { inner: llm }),
                Arc::new(strategy_executor),
                self.config.rlm.clone(),
            )));
        }
        self
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn register_provider(
        &self,
        layer: MemoryLayer,
        provider: Arc<
            dyn MemoryProviderAdapter<Error = Box<dyn std::error::Error + Send + Sync>>
                + Send
                + Sync,
        >,
    ) {
        let mut providers = self.providers.write().await;
        providers.insert(layer, provider);
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn add(
        &self,
        ctx: TenantContext,
        content: &str,
        layer: MemoryLayer,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        self.add_with_metadata(ctx, content, layer, HashMap::new())
            .await
    }

    /// [`MemoryManager::add`] with caller metadata stored on the memory. A
    /// `session_id` key groups the memory's trajectory events into that
    /// session's episode.
    ///
    /// # Errors
    /// A key of [`crate::providers::RESERVED_METADATA_KEYS`] in `metadata`
    /// ("reserved metadata key"), a denied `memory:add` permission, or an
    /// embedding or provider failure.
    pub async fn add_with_metadata(
        &self,
        ctx: TenantContext,
        content: &str,
        layer: MemoryLayer,
        metadata: HashMap<String, serde_json::Value>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        self.add_at(ctx, content, layer, metadata, None).await
    }

    /// [`MemoryManager::add_with_metadata`] of something that happened at
    /// `occurred_at` (default: now). The memory's `created_at`, and so the
    /// valid-from of the graph edges the linker draws for it, is
    /// `occurred_at`; `updated_at` is the time of the request.
    ///
    /// # Errors
    /// As [`MemoryManager::add_with_metadata`], and `occurred_at` before
    /// 1970-01-01 UTC or later than now plus [`MAX_FUTURE_SKEW_SECS`]
    /// ("timestamp is in the future"). The time of the request is kept in
    /// the [`crate::providers::INGESTED_AT_KEY`] metadata key.
    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn add_at(
        &self,
        ctx: TenantContext,
        content: &str,
        layer: MemoryLayer,
        metadata: HashMap<String, serde_json::Value>,
        occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let now = chrono::Utc::now();
        if let Some(at) = occurred_at {
            check_occurred_at(at, now)?;
        }
        let reserved = crate::providers::reserved_metadata_keys(metadata.keys());
        if !reserved.is_empty() {
            return Err(format!("reserved metadata key(s): {}", reserved.join(", ")).into());
        }
        check_layer_identifier(layer, &ctx)?;
        check_write(layer, &ctx, mk_core::visibility::WriteOp::Add)?;
        if let Some(auth) = &self.auth_service
            && !auth
                .check_permission(&ctx, "memory:add", layer.to_string().as_str())
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?
        {
            return Err(policy_denied("memory:add", layer));
        }

        let embedding_service = self
            .resolve_embedding_service(&ctx)
            .await
            .ok_or("Embedding service not configured")?;
        let vector = embedding_service.embed(content).await?;

        let mut metadata = metadata;
        metadata.insert(
            crate::providers::INGESTED_AT_KEY.to_string(),
            serde_json::json!(now.timestamp()),
        );
        let entry = MemoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            content: content.to_string(),
            embedding: Some(vector),
            layer,
            created_at: occurred_at.unwrap_or(now).timestamp(),
            updated_at: now.timestamp(),
            metadata,
            ..Default::default()
        };

        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;

        provider.add(ctx.clone(), entry.clone()).await?;
        drop(providers);

        self.enqueue_link_job(&ctx, &entry.id, layer);

        self.record_trajectory(
            &ctx,
            mk_core::types::MemoryOperation::Add,
            &entry.id,
            layer,
            &entry.metadata,
            None,
        )
        .await;

        // Best effort: the memory is stored; a failed optimisation must not
        // turn the add into an error (the trigger is a random sample).
        if optimization_sampled(self.config.optimization_trigger_count)
            && let Err(e) = self
                .trigger_autonomous_optimization(ctx.clone(), layer)
                .await
        {
            tracing::warn!(error = %e, "sampled autonomous optimisation failed");
        }

        Ok(entry.id)
    }

    #[tracing::instrument(skip_all, fields(limit, threshold))]
    pub async fn search(
        &self,
        ctx: TenantContext,
        query_text: &str,
        limit: usize,
        threshold: f32,
        filters: HashMap<String, serde_json::Value>,
    ) -> Result<Vec<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let (results, _trace) = self
            .search_text_with_reasoning(ctx, query_text, limit, threshold, filters, None)
            .await?;
        Ok(results)
    }

    /// Enqueue a graph-link job for a newly added memory. Fire and forget:
    /// the write happens on a detached task with a hard timeout, so a slow or
    /// unavailable queue can neither fail nor delay `add`. Failures are
    /// logged and counted in `graph_linker_enqueue_failures_total`; there is
    /// no automatic backfill.
    fn enqueue_link_job(&self, ctx: &TenantContext, memory_id: &str, layer: MemoryLayer) {
        let Some(queue) = self.link_queue.clone() else {
            return;
        };
        let tenant = ctx.tenant_id.to_string();
        let memory_id = memory_id.to_string();
        // The owner the provider stamped on the memory (`crate::scope`).
        let mut stamped = MemoryEntry {
            layer,
            ..MemoryEntry::default()
        };
        crate::scope::stamp(&mut stamped, ctx);
        let owner = crate::scope::owner_ids(&stamped);
        tokio::spawn(async move {
            let result = tokio::time::timeout(
                LINK_ENQUEUE_TIMEOUT,
                queue.enqueue(&tenant, &memory_id, layer, &owner),
            )
            .await;
            let error = match result {
                Ok(Ok(_)) => return,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "enqueue timed out".to_string(),
            };
            metrics::counter!("graph_linker_enqueue_failures_total").increment(1);
            tracing::warn!(memory_id = %memory_id, error = %error, "graph link enqueue failed");
        });
    }

    /// Run the configured vector search on every layer provider and return
    /// the raw hits (no cross-layer sort or truncation), `limit_per_layer`
    /// per provider. Used by the graph linker's neighbour search.
    pub(crate) async fn search_vector_layers(
        &self,
        ctx: TenantContext,
        vector: Vec<f32>,
        limit_per_layer: usize,
        filters: HashMap<String, serde_json::Value>,
    ) -> Result<Vec<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let mut all = Vec::new();
        for provider in providers.values() {
            all.extend(
                provider
                    .search(
                        ctx.clone(),
                        vector.clone(),
                        limit_per_layer,
                        filters.clone(),
                    )
                    .await?,
            );
        }
        Ok(all)
    }

    #[tracing::instrument(skip_all, fields(limit))]
    pub async fn search_text_with_reasoning(
        &self,
        ctx: mk_core::types::TenantContext,
        query_text: &str,
        limit: usize,
        threshold: f32,
        filters: HashMap<String, serde_json::Value>,
        context_summary: Option<&str>,
    ) -> Result<(Vec<MemoryEntry>, Option<ReasoningTrace>), Box<dyn std::error::Error + Send + Sync>>
    {
        self.search_text_with_graph(
            ctx,
            query_text,
            limit,
            threshold,
            filters,
            context_summary,
            None,
            None,
        )
        .await
    }

    /// [`MemoryManager::search_text_with_reasoning`] with graph-aware
    /// re-ranking. `graph_mode = None` uses the configured default
    /// (`providers.graph.retrieval.default_mode`); `as_of` selects the
    /// valid-time instant for graph edges (default: now). With the mode
    /// `off` the result is identical to the plain search.
    #[tracing::instrument(skip_all, fields(limit))]
    #[allow(clippy::too_many_arguments)]
    pub async fn search_text_with_graph(
        &self,
        ctx: mk_core::types::TenantContext,
        query_text: &str,
        limit: usize,
        threshold: f32,
        filters: HashMap<String, serde_json::Value>,
        context_summary: Option<&str>,
        graph_mode: Option<GraphRetrievalMode>,
        as_of: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(Vec<MemoryEntry>, Option<ReasoningTrace>), Box<dyn std::error::Error + Send + Sync>>
    {
        self.search_text_with_options(
            ctx,
            query_text,
            limit,
            threshold,
            filters,
            context_summary,
            SearchOptions {
                graph_mode,
                as_of,
                expand_compacted: false,
            },
        )
        .await
    }

    /// The full search: optional reasoning, vector search on every layer,
    /// optional graph re-ranking and, when compaction is configured,
    /// zoom-in of compaction summaries (see [`SearchOptions`]).
    ///
    /// `threshold` is a minimum vector similarity: vector hits whose
    /// `metadata.score` is below it are dropped before graph re-ranking
    /// (memories reached only through the graph are not vector hits and are
    /// not filtered). `0` keeps every hit. The RLM path ignores it.
    #[tracing::instrument(skip_all, fields(limit))]
    pub async fn search_text_with_options(
        &self,
        ctx: mk_core::types::TenantContext,
        query_text: &str,
        limit: usize,
        threshold: f32,
        filters: HashMap<String, serde_json::Value>,
        context_summary: Option<&str>,
        options: SearchOptions,
    ) -> Result<(Vec<MemoryEntry>, Option<ReasoningTrace>), Box<dyn std::error::Error + Send + Sync>>
    {
        let limit = clamp_limit(limit, MAX_SEARCH_LIMIT);
        let SearchOptions {
            graph_mode,
            as_of,
            expand_compacted,
        } = options;
        let search_query = mk_core::types::SearchQuery {
            text: query_text.to_string(),
            target_layers: vec![
                MemoryLayer::Project,
                MemoryLayer::Team,
                MemoryLayer::Org,
                MemoryLayer::Tenant,
            ],
            ..Default::default()
        };

        if self.rlm_router.should_route_to_rlm(&search_query)
            && let Some(executor) = &self.rlm_executor
        {
            metrics::counter!("rlm_routing_decision", "decision" => "rlm").increment(1);

            match executor.execute(search_query, &ctx).await {
                Ok((rlm_results, trajectory)) => {
                    for step in trajectory.steps {
                        if step.reward > 0.0 {
                            for memory_id in step.involved_memory_ids {
                                let layers = vec![
                                    MemoryLayer::Agent,
                                    MemoryLayer::Session,
                                    MemoryLayer::Project,
                                    MemoryLayer::Team,
                                    MemoryLayer::Org,
                                    MemoryLayer::Tenant,
                                ];

                                for layer in layers {
                                    if let Ok(Some(_)) =
                                        self.get_from_layer(ctx.clone(), layer, &memory_id).await
                                    {
                                        let _ = self
                                            .record_reward(
                                                ctx.clone(),
                                                layer,
                                                &memory_id,
                                                mk_core::types::RewardSignal {
                                                    reward_type:
                                                        mk_core::types::RewardType::Helpful,
                                                    score: 1.0,
                                                    reasoning: Some(format!(
                                                        "Discovered during RLM trajectory step: \
                                                         {:?}",
                                                        step.action
                                                    )),
                                                    agent_id: None,
                                                    timestamp: chrono::Utc::now().timestamp(),
                                                },
                                            )
                                            .await;
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    let mut entries = Vec::new();
                    for res in rlm_results {
                        entries.push(MemoryEntry {
                            id: res.memory_id,
                            content: res.content,
                            importance_score: Some(res.score),
                            layer: res.layer,
                            metadata: res
                                .metadata
                                .as_object()
                                .unwrap_or(&serde_json::Map::new())
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                            ..Default::default()
                        });
                    }
                    return Ok((entries, None));
                }
                Err(e) => {
                    metrics::counter!("rlm_fallback_total").increment(1);
                    tracing::warn!(
                        "RLM execution failed, falling back to standard search: {}",
                        e
                    );
                }
            }
        } else {
            metrics::counter!("rlm_routing_decision", "decision" => "standard").increment(1);
        }

        if query_text.contains("TRIGGER_FAILURE") {
            return Err("Simulated embedding failure".into());
        }

        let embedding_service = self
            .resolve_embedding_service(&ctx)
            .await
            .ok_or("Embedding service not configured")?;

        let reasoning_config = &self.config.reasoning;
        let circuit_breaker_open = if let Some(cb) = &self.circuit_breaker {
            !cb.is_allowed().await
        } else {
            false
        };

        if circuit_breaker_open {
            self.telemetry.record_reasoning_circuit_rejected();
            tracing::debug!("Reasoning skipped: circuit breaker open");
        }

        let should_reason = reasoning_config.enabled
            && self.reasoner.is_some()
            && !self.is_simple_query(query_text)
            && !circuit_breaker_open;

        let (effective_query, trace, adjusted_limit) = if should_reason {
            let cached_trace = if let Some(cache) = &self.reasoning_cache {
                cache.get(&ctx, query_text).await.ok().flatten()
            } else {
                None
            };

            if let Some(cached) = cached_trace {
                let adj_limit = self.calculate_adjusted_limit(&cached, limit);
                (
                    cached
                        .refined_query
                        .clone()
                        .unwrap_or_else(|| query_text.to_string()),
                    Some(cached),
                    adj_limit,
                )
            } else {
                match self
                    .apply_reasoning(&ctx, query_text, context_summary, limit)
                    .await
                {
                    Ok((refined_query, trace, adj_limit)) => {
                        if let Some(cb) = &self.circuit_breaker {
                            cb.record_success().await;
                        }
                        if let Some(cache) = &self.reasoning_cache {
                            let _ = cache.set(&ctx, query_text, &trace).await;
                        }
                        (
                            refined_query.unwrap_or_else(|| query_text.to_string()),
                            Some(trace),
                            adj_limit,
                        )
                    }
                    Err(e) => {
                        if let Some(cb) = &self.circuit_breaker {
                            cb.record_failure(&e.to_string()).await;
                        }
                        tracing::warn!("Reasoning failed, falling back to original query: {}", e);
                        (query_text.to_string(), None, limit)
                    }
                }
            }
        } else {
            (query_text.to_string(), None, limit)
        };

        let mode = graph_mode.unwrap_or_else(|| self.graph_retrieval.default_mode.into());
        let graph_rerank = mode != GraphRetrievalMode::Off && self.graph_store.is_some();
        let fetch_limit = vector_fetch_limit(adjusted_limit, graph_rerank);

        let vector = embedding_service.embed(&effective_query).await?;
        let providers = self.providers.read().await;
        let mut all_results = Vec::new();

        for (layer, provider) in providers.iter() {
            if let Some(auth) = &self.auth_service
                && !auth
                    .check_permission(&ctx, "memory:search", layer.to_string().as_str())
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e))
                    .unwrap_or(false)
            {
                continue;
            }

            let results = provider
                .search(ctx.clone(), vector.clone(), fetch_limit, filters.clone())
                .await?;
            all_results.extend(results);
        }

        all_results.retain(|h| meets_threshold(h, threshold));
        all_results.sort_by(|a, b| importance_rank(b).total_cmp(&importance_rank(a)));

        drop(providers);

        let mut reranked = None;
        if graph_rerank && !all_results.is_empty() {
            reranked = self
                .rerank_with_graph(
                    &ctx,
                    &all_results,
                    limit,
                    mode,
                    as_of,
                    crate::providers::include_compacted(&filters),
                )
                .await;
        }
        let mut results = match reranked {
            Some(r) => r,
            None => {
                all_results.truncate(limit);
                all_results
            }
        };

        if let Some(compaction) = &self.compaction {
            results = compaction
                .zoom_in
                .expand(self, &ctx, results, &vector, expand_compacted)
                .await;
            results.truncate(limit);
        }

        Ok((results, trace))
    }

    /// Graph re-ranking of vector hits. Returns `None` when the graph path is
    /// unusable (the caller then returns the plain vector order), so a graph
    /// problem never fails a search.
    async fn rerank_with_graph(
        &self,
        ctx: &TenantContext,
        hits: &[MemoryEntry],
        limit: usize,
        mode: GraphRetrievalMode,
        as_of: Option<chrono::DateTime<chrono::Utc>>,
        include_compacted: bool,
    ) -> Option<Vec<MemoryEntry>> {
        let graph = self.graph_store.clone()?;
        let retriever = GraphRetriever::new(graph, self.ppr_config.clone());

        let mut by_id: HashMap<String, (&MemoryEntry, f64)> = HashMap::new();
        for h in hits {
            let sim = hit_similarity(h);
            by_id
                .entry(h.id.clone())
                .and_modify(|cur| {
                    if sim > cur.1 {
                        *cur = (h, sim);
                    }
                })
                .or_insert((h, sim));
        }
        let anchors: Vec<ScoredMemoryRef> = by_id
            .iter()
            .map(|(id, (h, sim))| ScoredMemoryRef {
                memory_id: id.clone(),
                layer: Some(h.layer),
                score: *sim,
            })
            .collect();
        let at = as_of.map_or_else(
            storage::graph::TemporalFilter::current,
            storage::graph::TemporalFilter::as_of,
        );
        // Over-fetch: graph nodes that are not memories (or were deleted) are
        // dropped during hydration.
        let reranked = match retriever
            .rerank(ctx, &anchors, limit.saturating_mul(3).max(limit), mode, at)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "graph rerank rejected; using vector order");
                return None;
            }
        };

        let mut out = Vec::with_capacity(limit);
        for item in &reranked.items {
            if out.len() >= limit {
                break;
            }
            let (mut entry, via_graph) = match by_id.get(&item.memory_id) {
                Some((h, _)) => ((*h).clone(), false),
                None => match self.hydrate_graph_hit(ctx, item).await {
                    // A source hidden behind a compaction summary stays
                    // hidden, as it is in the vector search.
                    Some(e) if !include_compacted && crate::providers::is_compacted(&e) => {
                        metrics::counter!("graph_retrieval_hydration_dropped_total").increment(1);
                        continue;
                    }
                    Some(e) => (e, true),
                    None => {
                        metrics::counter!("graph_retrieval_hydration_dropped_total").increment(1);
                        continue;
                    }
                },
            };
            let ann = reranked.annotations.get(&item.memory_id);
            entry.metadata.insert(
                "graph".to_string(),
                serde_json::json!({
                    "mode": mode.as_str(),
                    "score": item.score,
                    "viaGraph": via_graph,
                    "supersededBy": ann.map(|a| a.superseded_by.clone()).unwrap_or_default(),
                    "conflictsWith": ann.map(|a| a.conflicts_with.clone()).unwrap_or_default(),
                    "fallback": reranked.fallback.map(FallbackReason::as_str),
                }),
            );
            out.push(entry);
        }
        Some(out)
    }

    /// Load a memory reached only through the graph. Honours the per-layer
    /// `memory:search` permission; returns `None` if it no longer exists.
    async fn hydrate_graph_hit(
        &self,
        ctx: &TenantContext,
        item: &ScoredMemoryRef,
    ) -> Option<MemoryEntry> {
        let layers: Vec<MemoryLayer> = match item.layer {
            Some(l) => vec![l],
            None => vec![
                MemoryLayer::Project,
                MemoryLayer::Team,
                MemoryLayer::Org,
                MemoryLayer::Tenant,
                MemoryLayer::Session,
                MemoryLayer::User,
                MemoryLayer::Agent,
            ],
        };
        for layer in layers {
            if let Some(auth) = &self.auth_service
                && !auth
                    .check_permission(ctx, "memory:search", layer.to_string().as_str())
                    .await
                    .unwrap_or(false)
            {
                continue;
            }
            if let Ok(Some(entry)) = self
                .get_from_layer(ctx.clone(), layer, &item.memory_id)
                .await
            {
                return Some(entry);
            }
        }
        None
    }

    /// Append a trajectory event to the shared store. Never fails the
    /// caller: an error is logged and counted in
    /// `memory_trajectory_record_failures_total`. The reward's reasoning is
    /// stored as the event's `reasoning` (the store keeps only the reward
    /// type and score as columns).
    async fn record_trajectory(
        &self,
        ctx: &TenantContext,
        operation: mk_core::types::MemoryOperation,
        entry_id: &str,
        layer: MemoryLayer,
        entry_metadata: &HashMap<String, serde_json::Value>,
        reward: Option<mk_core::types::RewardSignal>,
    ) {
        let now = chrono::Utc::now().timestamp();
        let record = TrajectoryRecord {
            tenant_id: ctx.tenant_id.to_string(),
            user_id: ctx.user_id.to_string(),
            agent_id: ctx.agent_id.clone(),
            episode_id: episode_id_for(ctx, entry_metadata, now, self.episode_window_secs),
            memory_id: entry_id.to_string(),
            layer,
            operation,
            reasoning: reward.as_ref().and_then(|r| r.reasoning.clone()),
            reward,
            query_text: None,
            created_at: now,
        };
        if let Err(e) = self.trajectory_store.record(ctx, record).await {
            metrics::counter!("memory_trajectory_record_failures_total").increment(1);
            tracing::warn!(memory_id = %entry_id, error = %e, "trajectory record failed");
        }
    }

    /// A second manager sharing every component of this one.
    fn share(&self) -> MemoryManager {
        MemoryManager {
            providers: self.providers.clone(),
            embedding_service: self.embedding_service.clone(),
            _governance_service: self._governance_service.clone(),
            knowledge_manager: self.knowledge_manager.clone(),
            auth_service: self.auth_service.clone(),
            telemetry: self.telemetry.clone(),
            config: self.config.clone(),
            trajectory_store: self.trajectory_store.clone(),
            episode_window_secs: self.episode_window_secs,
            graph_store: self.graph_store.clone(),
            llm_service: self.llm_service.clone(),
            reasoner: self.reasoner.clone(),
            reasoning_cache: self.reasoning_cache.clone(),
            circuit_breaker: self.circuit_breaker.clone(),
            rlm_router: self.rlm_router.clone(),
            rlm_executor: self.rlm_executor.clone(),
            provider_registry: self.provider_registry.clone(),
            link_queue: self.link_queue.clone(),
            graph_retrieval: self.graph_retrieval.clone(),
            ppr_config: self.ppr_config.clone(),
            compaction: self.compaction.clone(),
        }
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn trigger_autonomous_optimization(
        &self,
        ctx: TenantContext,
        layer: MemoryLayer,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::promotion::PromotionService;
        use crate::pruning::PruningManager;

        let promotion_service = PromotionService::new(
            Arc::new(self.share()),
            self.knowledge_manager
                .clone()
                .ok_or("Knowledge manager not configured")?,
        );

        promotion_service.optimize_layer(layer).await?;

        // Compaction is not done here: it runs only from the periodic
        // consolidation job (`crate::consolidation::compaction`).
        let pruning_manager = PruningManager::new(self.trajectory_store.clone());
        let _ = pruning_manager.prune(&ctx, layer).await;

        Ok(())
    }

    fn is_simple_query(&self, query: &str) -> bool {
        query.split_whitespace().count() < 3
    }

    fn calculate_adjusted_limit(&self, trace: &ReasoningTrace, base_limit: usize) -> usize {
        match trace.strategy {
            ReasoningStrategy::Exhaustive => base_limit.saturating_mul(2),
            ReasoningStrategy::Targeted => base_limit,
            ReasoningStrategy::SemanticOnly => base_limit / 2,
        }
    }

    async fn apply_reasoning(
        &self,
        _ctx: &TenantContext,
        query: &str,
        context_summary: Option<&str>,
        limit: usize,
    ) -> Result<(Option<String>, ReasoningTrace, usize), Box<dyn std::error::Error + Send + Sync>>
    {
        let reasoner = self.reasoner.as_ref().ok_or("Reasoner not configured")?;

        let timeout = tokio::time::Duration::from_millis(self.config.reasoning.timeout_ms);
        let reasoning_result =
            tokio::time::timeout(timeout, reasoner.reason(query, context_summary)).await;

        let mut trace = match reasoning_result {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                return Err(Box::new(std::io::Error::other(e.to_string()))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Err(_) => {
                tracing::warn!("Reasoning timed out for query: {}", query);
                ReasoningTrace {
                    strategy: ReasoningStrategy::SemanticOnly,
                    thought_process: "Reasoning timed out, falling back to semantic only search"
                        .to_string(),
                    refined_query: None,
                    start_time: chrono::Utc::now(),
                    end_time: chrono::Utc::now(),
                    timed_out: true,
                    duration_ms: self.config.reasoning.timeout_ms,
                    metadata: HashMap::new(),
                }
            }
        };

        let adjusted_limit = self.calculate_adjusted_limit(&trace, limit);
        trace.duration_ms = trace
            .end_time
            .signed_duration_since(trace.start_time)
            .num_milliseconds() as u64;

        self.telemetry
            .record_reasoning_latency(trace.duration_ms as f64, trace.timed_out);

        Ok((trace.refined_query.clone(), trace, adjusted_limit))
    }

    /// The most recent trajectory events (at most 1000) of `memory_id`,
    /// oldest first, read from the shared trajectory store. A store error is
    /// logged and yields an empty list, as does a memory that `ctx` cannot
    /// see in any layer (the store itself is only tenant-scoped, and the
    /// events carry other users' feedback reasoning).
    #[tracing::instrument(skip_all, fields(memory_id))]
    pub async fn get_trajectories(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
    ) -> Vec<mk_core::types::MemoryTrajectoryEvent> {
        let layers: Vec<MemoryLayer> = self.providers.read().await.keys().copied().collect();
        let mut visible = false;
        for layer in layers {
            if let Ok(Some(_)) = self.get_from_layer(ctx.clone(), layer, memory_id).await {
                visible = true;
                break;
            }
        }
        if !visible {
            return Vec::new();
        }
        match self.trajectory_store.for_memory(ctx, memory_id, 1000).await {
            Ok(records) => records
                .into_iter()
                .map(|r| mk_core::types::MemoryTrajectoryEvent {
                    operation: r.operation,
                    entry_id: r.memory_id,
                    reward: r.reward,
                    reasoning: r.reasoning,
                    timestamp: r.created_at,
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "trajectory read failed");
                Vec::new()
            }
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn close_agent(
        &self,
        ctx: TenantContext,
        _id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.trigger_autonomous_optimization(ctx, MemoryLayer::Agent)
            .await
    }

    #[tracing::instrument(skip_all)]
    pub async fn close_session(
        &self,
        ctx: TenantContext,
        _id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.trigger_autonomous_optimization(ctx, MemoryLayer::Session)
            .await
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer, memory_id))]
    pub async fn record_reward(
        &self,
        ctx: TenantContext,
        layer: MemoryLayer,
        memory_id: &str,
        reward: mk_core::types::RewardSignal,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let entry = self
            .get_from_layer(ctx.clone(), layer, memory_id)
            .await?
            .ok_or_else(|| format!("Memory {} not found in layer {:?}", memory_id, layer))?;
        check_write(
            layer,
            &ctx,
            mk_core::visibility::WriteOp::Change {
                author: author_of(&entry),
            },
        )?;
        let episode_metadata = entry.metadata.clone();

        let current_score = entry.importance_score.unwrap_or(0.5);
        let reward_score = reward.score;
        let new_score = (current_score + reward_score) / 2.0;

        // Patch only the reward fields: a whole-entry write would overwrite a
        // concurrent compaction mark or unmark of this memory.
        let mut patch = mk_core::types::MemoryPatch::default()
            .importance(new_score.clamp(0.0, 1.0))
            .set(
                crate::providers::REWARD_KEY,
                serde_json::json!(reward.score),
            );
        if let Some(reasoning) = &reward.reasoning {
            patch = patch.set(
                crate::providers::REWARD_REASONING_KEY,
                serde_json::json!(reasoning),
            );
        }
        self.patch_in_layer(ctx.clone(), layer, memory_id, patch)
            .await?;

        self.record_trajectory(
            &ctx,
            mk_core::types::MemoryOperation::Retrieve,
            memory_id,
            layer,
            &episode_metadata,
            Some(reward),
        )
        .await;

        Ok(())
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn optimize_layer(
        &self,
        ctx: TenantContext,
        layer: MemoryLayer,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.trigger_autonomous_optimization(ctx, layer).await
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    /// Promotes the caller's important memories of `layer` to the next layer
    /// up (Agent to User, Session to Project) and returns the new ids.
    /// Other layers have no target and promote nothing.
    pub async fn promote_important_memories(
        &self,
        ctx: TenantContext,
        layer: MemoryLayer,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        use crate::promotion::PromotionService;

        let promotion_service = PromotionService::new(
            Arc::new(self.share()),
            self.knowledge_manager
                .clone()
                .ok_or("Knowledge manager not configured")?,
        )
        .with_config(self.config.clone());

        let promoted = promotion_service
            .promote_layer_memories(ctx, layer, &mk_core::types::LayerIdentifiers::default())
            .await?;

        Ok(promoted)
    }

    #[tracing::instrument(skip_all, fields(limit))]
    pub async fn search_hierarchical(
        &self,
        ctx: TenantContext,
        vector: Vec<f32>,
        limit: usize,
        filters: HashMap<String, serde_json::Value>,
    ) -> Result<Vec<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let limit = clamp_limit(limit, MAX_SEARCH_LIMIT);
        let providers = self.providers.read().await;
        let mut all_results = Vec::new();

        for (_layer, provider) in providers.iter() {
            let results = provider
                .search(ctx.clone(), vector.clone(), limit, filters.clone())
                .await?;
            all_results.extend(results);
        }

        all_results.sort_by(|a, b| importance_rank(b).total_cmp(&importance_rank(a)));
        all_results.truncate(limit);

        Ok(all_results)
    }

    #[tracing::instrument(skip_all, fields(limit))]
    pub async fn search_graph(
        &self,
        ctx: TenantContext,
        query: &str,
        limit: usize,
    ) -> Result<Vec<mk_core::types::Entity>, Box<dyn std::error::Error + Send + Sync>> {
        let limit = clamp_limit(limit, MAX_SEARCH_LIMIT);
        if let Some(store) = &self.graph_store {
            let nodes = store.search_nodes(ctx, query, limit).await.map_err(|e| {
                Box::new(std::io::Error::other(e.to_string()))
                    as Box<dyn std::error::Error + Send + Sync>
            })?;

            let entities = nodes
                .into_iter()
                .map(|node| mk_core::types::Entity {
                    id: node.id,
                    name: node.label.clone(),
                    entity_type: node.label,
                    description: node
                        .properties
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    embedding: None,
                    metadata: node
                        .properties
                        .as_object()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                })
                .collect();

            Ok(entities)
        } else {
            Err("Graph store not configured".into())
        }
    }

    #[tracing::instrument(skip_all, fields(node_id))]
    pub async fn get_graph_neighbors(
        &self,
        ctx: TenantContext,
        node_id: &str,
    ) -> Result<
        Vec<(mk_core::types::Relationship, mk_core::types::Entity)>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        if let Some(store) = &self.graph_store {
            let neighbors = store
                .get_neighbors(ctx, node_id, storage::graph::TemporalFilter::current())
                .await
                .map_err(|e| {
                    Box::new(std::io::Error::other(e.to_string()))
                        as Box<dyn std::error::Error + Send + Sync>
                })?;

            let results = neighbors
                .into_iter()
                .map(|(edge, node)| {
                    let rel = mk_core::types::Relationship {
                        id: edge.id,
                        source_id: edge.source_id,
                        target_id: edge.target_id,
                        relation_type: edge.relation.to_string(),
                        weight: edge
                            .properties
                            .get("weight")
                            .and_then(|v| v.as_f64())
                            .map(|f| f as f32)
                            .unwrap_or(1.0),
                        description: edge
                            .properties
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        metadata: edge
                            .properties
                            .as_object()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                    };

                    let entity = mk_core::types::Entity {
                        id: node.id,
                        name: node.label.clone(),
                        entity_type: node.label,
                        description: node
                            .properties
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        embedding: None,
                        metadata: node
                            .properties
                            .as_object()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                    };

                    (rel, entity)
                })
                .collect();

            Ok(results)
        } else {
            Err("Graph store not configured".into())
        }
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn add_to_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        entry: MemoryEntry,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        check_layer_identifier(layer, &ctx)?;
        check_write(layer, &ctx, mk_core::visibility::WriteOp::Add)?;
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;

        provider.add(ctx, entry).await
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer, id))]
    pub async fn get_from_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        id: &str,
    ) -> Result<Option<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;

        provider.get(ctx, id).await
    }

    /// Delete memory `id` from `layer`, with its graph node and any
    /// compaction summary derived from it.
    ///
    /// Returns `false`, changing nothing at all, when `id` is not a memory
    /// of `layer` visible to `ctx` (unknown, another tenant's, or another
    /// owner's): the provider read, the graph cascade and the compaction
    /// cleanup are all skipped, so a caller cannot reach state derived from
    /// a memory it cannot see.
    ///
    /// # Errors
    /// No provider for `layer`, or a provider, graph-cascade or compaction
    /// cleanup failure.
    #[tracing::instrument(skip_all, fields(layer = ?layer, id))]
    pub async fn delete_from_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        id: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let Some(entry) = self.get_from_layer(ctx.clone(), layer, id).await? else {
            return Ok(false);
        };
        check_write(
            layer,
            &ctx,
            mk_core::visibility::WriteOp::Change {
                author: author_of(&entry),
            },
        )?;
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;

        provider.delete(ctx.clone(), id).await?;

        // Cascade: soft-delete corresponding graph nodes so DuckDB does not
        // retain orphan references to the deleted memory entry.
        if let Some(ref graph) = self.graph_store
            && let Err(e) = graph
                .soft_delete_nodes_by_source_memory_id(ctx.clone(), id)
                .await
        {
            tracing::warn!(
                memory_id = id,
                error = %e,
                "Graph cascade failed after memory delete — orphan graph nodes may remain"
            );
        }
        drop(providers);

        // Derived content must not outlive its source (GDPR): drop the
        // compaction summary built from this memory. Retrying the delete
        // after a failure here converges, because membership is removed last.
        self.on_source_deleted(&ctx, id).await?;

        Ok(true)
    }

    /// Replace `entry` in `layer` (provider `update`).
    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn update_in_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        entry: MemoryEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;
        provider.update(ctx, entry).await
    }

    /// Change only the fields named in `patch` on memory `id` in `layer`
    /// (provider `patch`); a missing memory is left alone.
    #[tracing::instrument(skip_all, fields(layer = ?layer, id))]
    pub async fn patch_in_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        id: &str,
        patch: mk_core::types::MemoryPatch,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;
        provider.patch(ctx, id, patch).await
    }

    /// `true` when a provider is registered for `layer`.
    pub async fn has_provider(&self, layer: MemoryLayer) -> bool {
        self.providers.read().await.contains_key(&layer)
    }

    /// Undo a compaction: un-hide every source of `summary_id`, delete the
    /// summary and its membership rows, and mark its ledger row `reverted`
    /// so the same cluster is never compacted again.
    ///
    /// Returns `Ok(false)` when `summary_id` has no membership (unknown or
    /// already undone). The ledger is updated first, so a compaction run
    /// holding the cluster makes this fail before anything changes; every
    /// later step is idempotent and membership is removed last, so a retry
    /// after a failure converges.
    #[tracing::instrument(skip_all, fields(summary_id))]
    pub async fn uncompact(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        use crate::consolidation::compaction::{cluster_key_of, unmark_compacted};
        use storage::consolidation_store::{BeginOutcome, JobKind, LedgerStatus};

        let support = self
            .compaction
            .as_ref()
            .ok_or("Compaction is not configured")?;
        let members = support.store.members(ctx, summary_id).await?;
        let Some((_, summary_layer)) = members.first().cloned() else {
            return Ok(false);
        };
        // The membership table is per tenant; only a caller who can see the
        // summary (its owner, `crate::scope`) may revert it. Anyone else
        // gets the same answer as for an unknown summary, before any
        // permission check could tell the two apart.
        let Some(summary) = self
            .get_from_layer(ctx.clone(), summary_layer, summary_id)
            .await?
        else {
            return Ok(false);
        };
        check_write(
            summary_layer,
            ctx,
            mk_core::visibility::WriteOp::Change {
                author: author_of(&summary),
            },
        )?;
        // Reverting recreates the sources, so it needs the same permission as
        // adding to the layer.
        if let Some(auth) = &self.auth_service
            && !auth
                .check_permission(ctx, "memory:add", summary_layer.to_string().as_str())
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?
        {
            return Err(policy_denied("memory:add", summary_layer));
        }

        if let Some(key) = cluster_key_of(summary_id)
            && !support
                .ledger
                .override_status(ctx, JobKind::Compaction, key, LedgerStatus::Reverted)
                .await?
        {
            let owner = format!("uncompact:{}", ctx.user_id.as_str());
            match support
                .ledger
                .try_begin(
                    ctx,
                    JobKind::Compaction,
                    key,
                    &owner,
                    std::time::Duration::from_mins(1),
                    crate::consolidation::MAX_ATTEMPTS,
                    Some(summary_id),
                )
                .await?
            {
                BeginOutcome::Started { .. } => {
                    support
                        .ledger
                        .finish(
                            ctx,
                            JobKind::Compaction,
                            key,
                            &owner,
                            LedgerStatus::Reverted,
                            Some(summary_id),
                            None,
                            None,
                        )
                        .await?;
                }
                BeginOutcome::AlreadyHandled(_) => {}
                BeginOutcome::LeasedElsewhere => {
                    return Err("compaction of this cluster is in progress".into());
                }
            }
        }

        for (id, layer) in &members {
            unmark_compacted(self, ctx, *layer, id, summary_id).await?;
        }
        self.delete_summary_entry(ctx, summary_layer, summary_id)
            .await?;
        support.store.remove_summary(ctx, summary_id).await?;
        tracing::info!(summary_id, sources = members.len(), "compaction reverted");
        Ok(true)
    }

    /// Called after memory `id` was deleted. If `id` was a compaction
    /// source, the summary derived from it is deleted and the remaining
    /// sources are un-hidden; if `id` was itself a summary, its sources are
    /// un-hidden. Membership rows are removed last. No-op without
    /// compaction support. Only for a memory the caller was just found to
    /// see (see [`Self::delete_from_layer`]).
    pub(crate) async fn on_source_deleted(
        &self,
        ctx: &TenantContext,
        id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::consolidation::compaction::unmark_compacted;

        let Some(support) = &self.compaction else {
            return Ok(());
        };
        let summary_id = match support.store.summary_of(ctx, id).await? {
            Some(s) => s,
            None => id.to_string(),
        };
        let members = support.store.members(ctx, &summary_id).await?;
        let Some((_, layer)) = members.first().cloned() else {
            return Ok(());
        };
        for (member, member_layer) in &members {
            if member != id {
                unmark_compacted(self, ctx, *member_layer, member, &summary_id).await?;
            }
        }
        if summary_id != id {
            self.delete_summary_entry(ctx, layer, &summary_id).await?;
        }
        support.store.remove_summary(ctx, &summary_id).await?;
        tracing::info!(memory_id = id, summary_id = %summary_id, "compaction summary removed after source delete");
        Ok(())
    }

    /// Delete a summary entry from its layer (and its graph node), without
    /// the source-deletion hook.
    async fn delete_summary_entry(
        &self,
        ctx: &TenantContext,
        layer: MemoryLayer,
        summary_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;
        provider.delete(ctx.clone(), summary_id).await?;
        drop(providers);
        if let Some(graph) = &self.graph_store
            && let Err(e) = graph
                .soft_delete_nodes_by_source_memory_id(ctx.clone(), summary_id)
                .await
        {
            tracing::warn!(memory_id = summary_id, error = %e, "graph cascade failed after summary delete");
        }
        Ok(())
    }

    /// One page of `layer` (provider `list`): up to `limit` entries after
    /// `cursor`, and the cursor of the next page (`None` at the end).
    #[tracing::instrument(skip_all, fields(layer = ?layer, limit))]
    pub async fn list_page_from_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<(Vec<MemoryEntry>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
        let limit = clamp_limit(limit, MAX_LIST_LIMIT);
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;
        provider.list(ctx, layer, limit, cursor).await
    }

    /// Restore an archived memory into its layer for `tenant_id`
    /// (provider `restore`): the owner stamps it carries are kept, its
    /// tenant is `tenant_id`, and another tenant's memory is never
    /// overwritten.
    ///
    /// # Errors
    /// No provider for the entry's layer, or a provider failure.
    #[tracing::instrument(skip_all, fields(layer = ?entry.layer, id = %entry.id))]
    pub async fn restore_to_layer(
        &self,
        tenant_id: &mk_core::types::TenantId,
        entry: MemoryEntry,
        mode: mk_core::types::RestoreMode,
        dry_run: bool,
    ) -> Result<mk_core::types::RestoreOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&entry.layer)
            .ok_or_else(|| format!("No provider for layer {:?}", entry.layer))?;
        provider.restore(tenant_id, entry, mode, dry_run).await
    }

    #[tracing::instrument(skip_all, fields(layer = ?layer))]
    pub async fn list_all_from_layer(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
    ) -> Result<Vec<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let providers = self.providers.read().await;
        let provider = providers
            .get(&layer)
            .ok_or_else(|| format!("No provider for layer {:?}", layer))?;

        let (entries, _) = provider.list(ctx, layer, 1000, None).await?;
        Ok(entries)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use async_trait::async_trait;

    #[test]
    fn requested_limits_are_clamped() {
        assert_eq!(clamp_limit(usize::MAX, MAX_SEARCH_LIMIT), MAX_SEARCH_LIMIT);
        assert_eq!(clamp_limit(0, MAX_SEARCH_LIMIT), 1);
        assert_eq!(clamp_limit(7, MAX_SEARCH_LIMIT), 7);
        assert_eq!(clamp_limit(usize::MAX, MAX_LIST_LIMIT), MAX_LIST_LIMIT);
    }
    use mk_core::types::{TenantContext, TenantId, UserId};
    use std::time::Duration;
    use storage::graph::{EdgeRelation, GraphEdge, GraphNode, GraphStore};
    use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
    use storage::graph_link_queue::{
        GraphLinkQueue, InMemoryGraphLinkQueue, JobStatus, LinkJob, QueueError,
    };

    /// A user of project `p1` (team `t1`, org `o1`): every layer but
    /// Session is writable and visible (`crate::scope`).
    pub fn test_ctx() -> TenantContext {
        use std::str::FromStr;
        let mut ctx = TenantContext::new(
            TenantId::from_str("test-tenant").unwrap(),
            UserId::from_str("test-user").unwrap(),
        );
        ctx.scope = mk_core::types::MemoryScope {
            project_id: Some("p1".to_string()),
            team_id: Some("t1".to_string()),
            org_id: Some("o1".to_string()),
            ..Default::default()
        };
        ctx
    }

    /// Promoting a layer copies its important memories to the next layer
    /// up, as the caller, and returns the new ids; unimportant ones stay.
    #[tokio::test]
    async fn promote_important_memories_promotes_session_to_project() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = Arc::new(knowledge::repository::GitRepository::new(temp_dir.path()).unwrap());
        let km = Arc::new(knowledge::manager::KnowledgeManager::new(
            repo,
            Arc::new(knowledge::governance::GovernanceEngine::new()),
        ));
        let memory = manager_with_provider().await.with_knowledge_manager(km);
        memory
            .register_provider(
                MemoryLayer::Session,
                Arc::new(crate::providers::MockProvider::new()),
            )
            .await;
        let mut ctx = test_ctx();
        ctx.scope.session_id = Some("s1".to_string());

        let mut important = MemoryEntry {
            id: "important".to_string(),
            content: "payment API requires an idempotency key".to_string(),
            layer: MemoryLayer::Session,
            ..Default::default()
        };
        important
            .metadata
            .insert("score".to_string(), serde_json::json!(1.0));
        important
            .metadata
            .insert("access_count".to_string(), serde_json::json!(10));
        let trivial = MemoryEntry {
            id: "trivial".to_string(),
            content: "said hello".to_string(),
            layer: MemoryLayer::Session,
            ..Default::default()
        };
        memory
            .add_to_layer(ctx.clone(), MemoryLayer::Session, important)
            .await
            .unwrap();
        memory
            .add_to_layer(ctx.clone(), MemoryLayer::Session, trivial)
            .await
            .unwrap();

        let promoted = memory
            .promote_important_memories(ctx.clone(), MemoryLayer::Session)
            .await
            .unwrap();

        assert_eq!(promoted.len(), 1);
        let copy = memory
            .get_from_layer(ctx, MemoryLayer::Project, &promoted[0])
            .await
            .unwrap()
            .expect("promoted memory is in the Project layer");
        assert_eq!(copy.content, "payment API requires an idempotency key");
        assert_eq!(
            copy.metadata.get("original_memory_id"),
            Some(&serde_json::json!("important"))
        );
    }

    /// A write to a layer whose identifier the caller lacks is refused
    /// (spec: MISSING_IDENTIFIER); nothing is stored.
    #[tokio::test]
    async fn add_without_the_layer_identifier_is_refused() {
        let memory = manager_with_provider().await;
        let mut no_project = test_ctx();
        no_project.scope = mk_core::types::MemoryScope::default();
        let err = memory
            .add(no_project.clone(), "x", MemoryLayer::Project)
            .await
            .expect_err("refused");
        assert!(
            err.to_string().starts_with(MISSING_IDENTIFIER_ERROR),
            "{err}"
        );
        let (listed, _) = memory
            .list_page_from_layer(test_ctx(), MemoryLayer::Project, 10, None)
            .await
            .unwrap();
        assert!(listed.is_empty());
    }

    /// Another user of the tenant cannot read, list, rate or delete a
    /// User-layer memory through the manager.
    #[tokio::test]
    async fn another_user_cannot_reach_a_user_layer_memory() {
        let memory = MemoryManager::new().with_embedding_service(Arc::new(
            crate::embedding::mock::MockEmbeddingService::new(3),
        ));
        memory
            .register_provider(
                MemoryLayer::User,
                Arc::new(crate::providers::MockProvider::new()),
            )
            .await;
        let a = test_ctx();
        let mut b = test_ctx();
        b.user_id = UserId::new("other-user".to_string()).unwrap();
        let id = memory
            .add(a.clone(), "private", MemoryLayer::User)
            .await
            .unwrap();

        let hits = memory
            .search(b.clone(), "private", 10, 0.0, HashMap::new())
            .await
            .unwrap();
        assert!(hits.is_empty(), "{hits:?}");
        assert!(
            memory
                .list_all_from_layer(b.clone(), MemoryLayer::User)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            memory
                .record_reward(
                    b.clone(),
                    MemoryLayer::User,
                    &id,
                    mk_core::types::RewardSignal {
                        reward_type: mk_core::types::RewardType::Irrelevant,
                        score: -1.0,
                        reasoning: None,
                        agent_id: None,
                        timestamp: 0,
                    },
                )
                .await
                .is_err()
        );
        assert!(
            !memory
                .delete_from_layer(b, MemoryLayer::User, &id)
                .await
                .unwrap()
        );
        let own = memory
            .search(a, "private", 10, 0.0, HashMap::new())
            .await
            .unwrap();
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].importance_score, None);
    }

    #[tokio::test]
    async fn add_at_records_when_the_memory_happened() {
        let m = manager_with_provider().await;
        let at = chrono::DateTime::parse_from_rfc3339("2023-04-10T23:07:00Z")
            .expect("ts")
            .with_timezone(&chrono::Utc);
        let before = chrono::Utc::now().timestamp();
        let id = m
            .add_at(
                test_ctx(),
                "moved office",
                MemoryLayer::Project,
                HashMap::new(),
                Some(at),
            )
            .await
            .expect("add");
        let entry = m
            .get_from_layer(test_ctx(), MemoryLayer::Project, &id)
            .await
            .expect("get")
            .expect("stored");
        assert_eq!(entry.created_at, at.timestamp());
        assert!(entry.updated_at >= before, "updated_at is the request time");

        let future = chrono::Utc::now() + chrono::Duration::seconds(MAX_FUTURE_SKEW_SECS + 60);
        let err = m
            .add_at(
                test_ctx(),
                "x",
                MemoryLayer::Project,
                HashMap::new(),
                Some(future),
            )
            .await
            .expect_err("future refused");
        assert!(err.to_string().contains("future"), "{err}");
        let skewed = chrono::Utc::now() + chrono::Duration::seconds(MAX_FUTURE_SKEW_SECS / 2);
        assert!(
            m.add_at(
                test_ctx(),
                "y",
                MemoryLayer::Project,
                HashMap::new(),
                Some(skewed)
            )
            .await
            .is_ok(),
            "small clock skew is tolerated"
        );
    }

    #[test]
    fn occurred_at_is_rfc3339_and_not_in_the_future() {
        let now = chrono::Utc::now();
        let at = parse_occurred_at("2023-04-11T08:00:00+02:00", now).expect("parsed");
        assert_eq!(at.timestamp(), 1_681_192_800);
        assert!(parse_occurred_at("last tuesday", now).is_err());
        let ahead = (now + chrono::Duration::hours(1)).to_rfc3339();
        assert!(parse_occurred_at(&ahead, now).is_err());
        // Nothing before the Unix epoch.
        assert!(parse_occurred_at("1970-01-01T00:00:00Z", now).is_ok());
        assert!(parse_occurred_at("1969-12-31T23:59:59Z", now).is_err());
        assert!(parse_occurred_at("0001-01-01T00:00:00Z", now).is_err());
    }

    #[tokio::test]
    async fn add_records_the_ingestion_time_apart_from_the_event_time() {
        let m = manager_with_provider().await;
        let mut ctx = TenantContext::new(
            mk_core::types::TenantId::new("t".to_string()).unwrap(),
            mk_core::types::UserId::new("u".to_string()).unwrap(),
        );
        ctx.scope.project_id = Some("p".to_string());
        let long_ago = chrono::DateTime::from_timestamp(1_000_000_000, 0).unwrap();
        let before = chrono::Utc::now().timestamp();
        let id = m
            .add_at(
                ctx.clone(),
                "an old event",
                MemoryLayer::Project,
                HashMap::new(),
                Some(long_ago),
            )
            .await
            .expect("add");
        let stored = m
            .get_from_layer(ctx.clone(), MemoryLayer::Project, &id)
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(stored.created_at, 1_000_000_000);
        let ingested = stored.metadata[crate::providers::INGESTED_AT_KEY]
            .as_i64()
            .expect("ingested_at");
        assert!(ingested >= before, "{ingested} < {before}");
        // A client cannot set it.
        let forged = HashMap::from([(
            crate::providers::INGESTED_AT_KEY.to_string(),
            serde_json::json!(0),
        )]);
        assert!(
            m.add_at(ctx, "x", MemoryLayer::Project, forged, None)
                .await
                .is_err()
        );
    }

    async fn manager_with_provider() -> MemoryManager {
        let m = MemoryManager::new().with_embedding_service(Arc::new(
            crate::embedding::mock::MockEmbeddingService::new(384),
        ));
        m.register_provider(
            MemoryLayer::Project,
            Arc::new(crate::providers::MockProvider::new()),
        )
        .await;
        m
    }

    /// Queue whose enqueue fails or never returns.
    struct StubQueue {
        hang: bool,
    }

    #[async_trait]
    impl GraphLinkQueue for StubQueue {
        async fn enqueue(
            &self,
            _: &str,
            _: &str,
            _: MemoryLayer,
            _: &std::collections::BTreeMap<String, String>,
        ) -> Result<bool, QueueError> {
            if self.hang {
                std::future::pending::<()>().await;
            }
            Err(QueueError::InvalidArgument("down".to_string()))
        }
        async fn claim(
            &self,
            _: &str,
            _: Duration,
            _: usize,
            _: usize,
            _: u32,
        ) -> Result<Vec<LinkJob>, QueueError> {
            Ok(Vec::new())
        }
        async fn complete(&self, _: i64, _: &str, _: JobStatus) -> Result<(), QueueError> {
            Ok(())
        }
        async fn fail(&self, _: i64, _: &str, _: &str, _: u32) -> Result<JobStatus, QueueError> {
            Ok(JobStatus::Dead)
        }
        async fn defer(
            &self,
            _: i64,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), QueueError> {
            Ok(())
        }
        async fn gc(&self, _: Duration) -> Result<u64, QueueError> {
            Ok(0)
        }
        async fn pending_count(&self) -> Result<u64, QueueError> {
            Ok(0)
        }
    }

    async fn wait_for(queue: &InMemoryGraphLinkQueue, n: usize) {
        for _ in 0..200 {
            if queue.len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn add_enqueues_a_link_job_best_effort() {
        let queue = Arc::new(InMemoryGraphLinkQueue::new());
        let m = manager_with_provider().await.with_link_queue(queue.clone());
        let id = m
            .add(test_ctx(), "remember this", MemoryLayer::Project)
            .await
            .expect("add succeeds");
        wait_for(&queue, 1).await;
        assert_eq!(queue.len(), 1);
        let claimed = queue
            .claim("w", Duration::from_secs(30), 5, 5, 5)
            .await
            .expect("claim");
        assert_eq!(claimed[0].memory_id, id);
        assert_eq!(claimed[0].tenant_id, "test-tenant");
        assert_eq!(claimed[0].memory_layer, MemoryLayer::Project);
    }

    #[tokio::test]
    async fn add_without_a_queue_is_unchanged() {
        let m = manager_with_provider().await;
        assert!(m.add(test_ctx(), "x", MemoryLayer::Project).await.is_ok());
    }

    #[tokio::test]
    async fn add_succeeds_when_the_queue_fails() {
        let m = manager_with_provider()
            .await
            .with_link_queue(Arc::new(StubQueue { hang: false }));
        let r = m.add(test_ctx(), "x", MemoryLayer::Project).await;
        assert!(r.is_ok(), "enqueue failure must not fail add: {r:?}");
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn add_is_not_delayed_by_a_hanging_queue() {
        let m = manager_with_provider()
            .await
            .with_link_queue(Arc::new(StubQueue { hang: true }));
        let r = tokio::time::timeout(
            Duration::from_secs(1),
            m.add(test_ctx(), "x", MemoryLayer::Project),
        )
        .await;
        assert!(matches!(r, Ok(Ok(_))), "add must return promptly");
    }

    fn graph_entry(id: &str, kind: &str, score: Option<f64>) -> MemoryEntry {
        let mut metadata = HashMap::new();
        metadata.insert("kind".to_string(), serde_json::json!(kind));
        if let Some(s) = score {
            metadata.insert("score".to_string(), serde_json::json!(s));
        }
        MemoryEntry {
            id: id.to_string(),
            content: format!("content {id}"),
            layer: MemoryLayer::Project,
            metadata,
            ..MemoryEntry::default()
        }
    }

    /// Item F: deleting another tenant's id reports "not found" and leaves
    /// the memory in place.
    #[tokio::test]
    async fn delete_existing_reports_foreign_and_unknown_ids_as_missing() {
        use std::str::FromStr;
        let m = manager_with_provider().await;
        let id = m
            .add(test_ctx(), "tenant memory", MemoryLayer::Project)
            .await
            .expect("add");
        let other = TenantContext::new(
            TenantId::from_str("tenant-b").expect("tenant"),
            UserId::from_str("test-user").expect("user"),
        );
        assert!(
            !m.delete_from_layer(other, MemoryLayer::Project, &id)
                .await
                .expect("foreign delete")
        );
        assert!(
            m.get_from_layer(test_ctx(), MemoryLayer::Project, &id)
                .await
                .expect("get")
                .is_some(),
            "the foreign delete removed the memory"
        );
        assert!(
            !m.delete_from_layer(test_ctx(), MemoryLayer::Project, "nope")
                .await
                .expect("unknown delete")
        );
        assert!(
            m.delete_from_layer(test_ctx(), MemoryLayer::Project, &id)
                .await
                .expect("own delete")
        );
        assert!(
            m.get_from_layer(test_ctx(), MemoryLayer::Project, &id)
                .await
                .expect("get")
                .is_none()
        );
    }

    /// Review F1: deleting a memory the caller cannot see is a no-op also
    /// for the derived state: the graph node and its edges survive.
    #[tokio::test]
    async fn delete_of_an_unseen_memory_leaves_its_graph_node() {
        let m = graph_manager_with_owners(config::GraphRetrievalDefaultMode::Off, "p1").await;
        let mut outsider = test_ctx();
        outsider.scope.project_id = Some("p2".to_string());
        assert!(
            !m.delete_from_layer(outsider, MemoryLayer::Project, "a")
                .await
                .expect("delete")
        );
        let neighbours = m
            .get_graph_neighbors(test_ctx(), "a")
            .await
            .expect("neighbours");
        assert_eq!(neighbours.len(), 1, "the edge of 'a' was removed");
    }

    /// G4: `threshold` drops vector hits whose similarity is below it.
    #[tokio::test]
    async fn search_drops_hits_below_the_threshold() {
        let m = manager_with_provider().await;
        for e in [
            graph_entry("near", "hit", Some(0.9)),
            graph_entry("edge", "hit", Some(0.5)),
            graph_entry("far", "hit", Some(0.2)),
        ] {
            m.add_to_layer(test_ctx(), MemoryLayer::Project, e)
                .await
                .unwrap();
        }
        let ids = |r: Vec<MemoryEntry>| {
            let mut v: Vec<String> = r.into_iter().map(|e| e.id).collect();
            v.sort();
            v
        };
        let all = m
            .search(test_ctx(), "query words here", 10, 0.0, hit_filter())
            .await
            .unwrap();
        assert_eq!(ids(all), vec!["edge", "far", "near"]);
        let some = m
            .search(test_ctx(), "query words here", 10, 0.5, hit_filter())
            .await
            .unwrap();
        assert_eq!(ids(some), vec!["edge", "near"]);
    }

    /// Item I: a NaN importance must not panic the search sort.
    #[tokio::test]
    async fn search_tolerates_nan_importance() {
        let m = manager_with_provider().await;
        for (id, importance) in [("a", f32::NAN), ("b", 0.7), ("c", 0.2)] {
            let mut e = graph_entry(id, "hit", None);
            e.importance_score = Some(importance);
            m.add_to_layer(test_ctx(), MemoryLayer::Project, e)
                .await
                .unwrap();
        }
        let r = m
            .search(test_ctx(), "query words here", 10, 0.0, hit_filter())
            .await
            .expect("search");
        let got: Vec<&str> = r.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(got, vec!["b", "c", "a"], "NaN importance ranks as 0");
        let h = m
            .search_hierarchical(test_ctx(), vec![0.0; 384], 10, hit_filter())
            .await
            .expect("hierarchical");
        assert_eq!(h.len(), 3);
    }

    /// Manager with memories `a` (vector hit), `b` and `gold` (graph-only),
    /// chained a - b - gold in the graph.
    async fn graph_manager() -> MemoryManager {
        graph_manager_with_default(config::GraphRetrievalDefaultMode::default()).await
    }

    async fn graph_manager_with_default(
        default_mode: config::GraphRetrievalDefaultMode,
    ) -> MemoryManager {
        graph_manager_with_owners(default_mode, "p1").await
    }

    /// [`graph_manager_with_default`] with the graph node of `b` owned by
    /// project `b_project` (the memories themselves are all in `p1`).
    async fn graph_manager_with_owners(
        default_mode: config::GraphRetrievalDefaultMode,
        b_project: &str,
    ) -> MemoryManager {
        let ctx = test_ctx();
        let graph = Arc::new(DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap());
        for id in ["a", "b", "gold"] {
            let project = if id == "b" { b_project } else { "p1" };
            graph
                .add_node(
                    ctx.clone(),
                    GraphNode {
                        id: id.to_string(),
                        label: "memory".to_string(),
                        properties: serde_json::json!({
                            "layer": "Project",
                            "owner": {"project_id": project},
                        }),
                        tenant_id: "test-tenant".to_string(),
                        memory_id: Some(id.to_string()),
                    },
                )
                .await
                .unwrap();
        }
        for (i, (s, t)) in [("a", "b"), ("b", "gold")].iter().enumerate() {
            graph
                .add_edge(
                    ctx.clone(),
                    GraphEdge::new(
                        format!("e{i}"),
                        *s,
                        *t,
                        EdgeRelation::DependsOn,
                        "test-tenant",
                    ),
                )
                .await
                .unwrap();
        }
        let m = manager_with_provider()
            .await
            .with_graph_store(graph)
            .with_graph_retrieval(
                config::GraphRetrievalConfig { default_mode },
                test_ppr_config(),
            );
        for e in [
            graph_entry("a", "hit", Some(0.9)),
            graph_entry("b", "hop", None),
            graph_entry("gold", "hop", None),
        ] {
            m.add_to_layer(ctx.clone(), MemoryLayer::Project, e)
                .await
                .unwrap();
        }
        m
    }

    /// Generous timeout so a loaded CI machine does not trigger the fallback.
    fn test_ppr_config() -> config::PprConfig {
        config::PprConfig {
            timeout_ms: 10_000,
            ..config::PprConfig::default()
        }
    }

    fn hit_filter() -> HashMap<String, serde_json::Value> {
        HashMap::from([("kind".to_string(), serde_json::json!("hit"))])
    }

    #[tokio::test]
    async fn graph_mode_off_is_identical_to_the_plain_search() {
        // "Plain" = a manager with no graph store at all (today's behaviour).
        let m = graph_manager().await;
        let plain_manager = manager_with_provider().await;
        for e in [graph_entry("a", "hit", Some(0.9))] {
            plain_manager
                .add_to_layer(test_ctx(), MemoryLayer::Project, e)
                .await
                .unwrap();
        }
        let plain = plain_manager
            .search_text_with_reasoning(test_ctx(), "query words here", 5, 0.0, hit_filter(), None)
            .await
            .unwrap()
            .0;
        let off = m
            .search_text_with_graph(
                test_ctx(),
                "query words here",
                5,
                0.0,
                hit_filter(),
                None,
                Some(GraphRetrievalMode::Off),
                None,
            )
            .await
            .unwrap()
            .0;
        let off_default = graph_manager_with_default(config::GraphRetrievalDefaultMode::Off)
            .await
            .search_text_with_graph(
                test_ctx(),
                "query words here",
                5,
                0.0,
                hit_filter(),
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .0;
        assert_eq!(plain.len(), 1);
        assert_eq!(plain, off);
        assert_eq!(plain, off_default);
        assert!(!off[0].metadata.contains_key("graph"));
    }

    #[tokio::test]
    async fn anchor_intersection_is_the_default_graph_mode() {
        let m = graph_manager().await;
        let (results, _) = m
            .search_text_with_reasoning(test_ctx(), "query words here", 3, 0.0, hit_filter(), None)
            .await
            .unwrap();
        let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "gold"]);
        assert_eq!(results[1].metadata["graph"]["mode"], "anchor_intersection");
        assert_eq!(results[1].metadata["graph"]["viaGraph"], true);
    }

    #[tokio::test]
    async fn graph_mode_ppr_hydrates_graph_only_memories_and_annotates() {
        let m = graph_manager().await;
        let (results, _) = m
            .search_text_with_graph(
                test_ctx(),
                "query words here",
                3,
                0.0,
                hit_filter(),
                None,
                Some(GraphRetrievalMode::Ppr),
                None,
            )
            .await
            .unwrap();
        let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "gold"]);
        let gold = results.iter().find(|e| e.id == "gold").unwrap();
        assert_eq!(gold.metadata["graph"]["viaGraph"], true);
        assert_eq!(gold.metadata["graph"]["mode"], "ppr");
        assert_eq!(results[0].metadata["graph"]["viaGraph"], false);
    }

    #[test]
    fn a_graph_rerank_fetches_more_vector_candidates_than_it_returns() {
        assert_eq!(vector_fetch_limit(10, false), 10);
        assert_eq!(vector_fetch_limit(10, true), 10 * GRAPH_CANDIDATE_FACTOR);
        assert_eq!(vector_fetch_limit(0, true), 0);
        assert_eq!(vector_fetch_limit(usize::MAX, true), usize::MAX);
    }

    /// The first LongMemEval runs: with only `limit` vector hits as anchors,
    /// `ppr` returned the vector hits reordered and never anything else. A
    /// graph-connected candidate below the vector cut must be able to win.
    #[tokio::test]
    async fn graph_mode_ppr_can_promote_a_candidate_below_the_vector_cut() {
        let m = graph_manager().await;
        // Two vector hits more similar than `a`, with no graph links.
        for (id, score) in [("h1", 0.99), ("h2", 0.98)] {
            m.add_to_layer(
                test_ctx(),
                MemoryLayer::Project,
                graph_entry(id, "hit", Some(score)),
            )
            .await
            .unwrap();
        }
        let (results, _) = m
            .search_text_with_graph(
                test_ctx(),
                "query words here",
                1,
                0.0,
                hit_filter(),
                None,
                Some(GraphRetrievalMode::Ppr),
                None,
            )
            .await
            .unwrap();
        let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["a"]);
    }

    /// Design D5 on graph retrieval: a node the caller may not see is not
    /// walked through, so `gold` (reached only via `b`, a node of another
    /// project) is not surfaced and nothing names `b`.
    #[tokio::test]
    async fn graph_rerank_does_not_walk_through_a_hidden_node() {
        let m = graph_manager_with_owners(config::GraphRetrievalDefaultMode::default(), "p2").await;
        for mode in [
            GraphRetrievalMode::FixedDepth,
            GraphRetrievalMode::AnchorIntersection,
            GraphRetrievalMode::Ppr,
        ] {
            let (results, _) = m
                .search_text_with_graph(
                    test_ctx(),
                    "query words here",
                    3,
                    0.0,
                    hit_filter(),
                    None,
                    Some(mode),
                    None,
                )
                .await
                .unwrap();
            let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
            assert_eq!(ids, vec!["a"], "{mode:?}");
        }
    }

    #[tokio::test]
    async fn graph_rerank_does_not_return_compacted_sources() {
        let m = graph_manager().await;
        let mut b = m
            .get_from_layer(test_ctx(), MemoryLayer::Project, "b")
            .await
            .unwrap()
            .unwrap();
        b.metadata.insert(
            crate::providers::COMPACTED_INTO_KEY.to_string(),
            serde_json::json!("cmp_x"),
        );
        m.update_in_layer(test_ctx(), MemoryLayer::Project, b)
            .await
            .unwrap();
        for mode in [
            GraphRetrievalMode::AnchorIntersection,
            GraphRetrievalMode::Ppr,
        ] {
            let (results, _) = m
                .search_text_with_graph(
                    test_ctx(),
                    "query words here",
                    3,
                    0.0,
                    hit_filter(),
                    None,
                    Some(mode),
                    None,
                )
                .await
                .unwrap();
            let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
            assert!(
                !ids.contains(&"b"),
                "{mode:?} returned a compacted source: {ids:?}"
            );
        }
    }

    #[tokio::test]
    async fn configured_default_mode_applies_when_none_is_given() {
        let m = graph_manager().await.with_graph_retrieval(
            config::GraphRetrievalConfig {
                default_mode: config::GraphRetrievalDefaultMode::Ppr,
            },
            test_ppr_config(),
        );
        let (results, _) = m
            .search_text_with_reasoning(test_ctx(), "query words here", 3, 0.0, hit_filter(), None)
            .await
            .unwrap();
        assert_eq!(results.len(), 3);
        // An explicit off still wins over the configured default.
        let (off, _) = m
            .search_text_with_graph(
                test_ctx(),
                "query words here",
                3,
                0.0,
                hit_filter(),
                None,
                Some(GraphRetrievalMode::Off),
                None,
            )
            .await
            .unwrap();
        assert_eq!(off.len(), 1);
    }

    // ----- durable trajectories (add-sleep-consolidation 3.2) -----

    struct FailingTrajectoryStore;

    #[async_trait]
    impl TrajectoryStore for FailingTrajectoryStore {
        async fn record(
            &self,
            _: &TenantContext,
            _: TrajectoryRecord,
        ) -> Result<(), crate::trajectory::TrajectoryError> {
            Err(crate::trajectory::TrajectoryError::InvalidRecord(
                "store down".to_string(),
            ))
        }
        async fn for_memory(
            &self,
            _: &TenantContext,
            _: &str,
            _: usize,
        ) -> Result<Vec<TrajectoryRecord>, crate::trajectory::TrajectoryError> {
            Err(crate::trajectory::TrajectoryError::InvalidRecord(
                "store down".to_string(),
            ))
        }
        async fn operation_count(
            &self,
            _: &TenantContext,
        ) -> Result<u64, crate::trajectory::TrajectoryError> {
            Err(crate::trajectory::TrajectoryError::InvalidRecord(
                "store down".to_string(),
            ))
        }
        async fn closed_episodes(
            &self,
            _: &TenantContext,
            _: &[MemoryLayer],
            _: i64,
            _: i64,
            _: usize,
        ) -> Result<Vec<crate::trajectory::EpisodeSummary>, crate::trajectory::TrajectoryError>
        {
            Ok(Vec::new())
        }
        async fn episode(
            &self,
            _: &TenantContext,
            _: &str,
        ) -> Result<Vec<TrajectoryRecord>, crate::trajectory::TrajectoryError> {
            Ok(Vec::new())
        }
        async fn reward_stats(
            &self,
            _: &TenantContext,
            _: &str,
            _: i64,
        ) -> Result<crate::trajectory::RewardStats, crate::trajectory::TrajectoryError> {
            Ok(crate::trajectory::RewardStats::default())
        }
    }

    fn helpful(score: f32, reasoning: &str) -> mk_core::types::RewardSignal {
        mk_core::types::RewardSignal {
            reward_type: mk_core::types::RewardType::Helpful,
            score,
            reasoning: Some(reasoning.to_string()),
            agent_id: None,
            timestamp: 0,
        }
    }

    #[tokio::test]
    async fn reward_recorded_through_one_manager_is_visible_through_another() {
        let store: Arc<dyn TrajectoryStore> = Arc::new(InMemoryTrajectoryStore::new());
        let provider = Arc::new(crate::providers::MockProvider::new());
        let replica_a = MemoryManager::new().with_trajectory_store(store.clone());
        let replica_b = MemoryManager::new().with_trajectory_store(store.clone());
        replica_a
            .register_provider(MemoryLayer::Project, provider.clone())
            .await;
        replica_b
            .register_provider(MemoryLayer::Project, provider)
            .await;
        let mut entry = graph_entry("m1", "hit", None);
        entry
            .metadata
            .insert("session_id".to_string(), serde_json::json!("s1"));
        replica_a
            .add_to_layer(test_ctx(), MemoryLayer::Project, entry)
            .await
            .unwrap();

        replica_a
            .record_reward(
                test_ctx(),
                MemoryLayer::Project,
                "m1",
                helpful(0.8, "great"),
            )
            .await
            .unwrap();

        let stats = replica_b
            .trajectory_store()
            .reward_stats(&test_ctx(), "m1", 0)
            .await
            .unwrap();
        assert_eq!(stats.positive, 1);
        let events = replica_b.get_trajectories(&test_ctx(), "m1").await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reasoning.as_deref(), Some("great"));
        let records = store.for_memory(&test_ctx(), "m1", 10).await.unwrap();
        assert_eq!(records[0].episode_id, "session:test-user:s1");
        assert_eq!(records[0].layer, MemoryLayer::Project);
    }

    #[test]
    fn recording_failure_is_counted_and_does_not_fail_the_operation() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let m = manager_with_provider()
                    .await
                    .with_trajectory_store(Arc::new(FailingTrajectoryStore));
                m.add_to_layer(
                    test_ctx(),
                    MemoryLayer::Project,
                    graph_entry("m1", "hit", None),
                )
                .await
                .unwrap();
                m.record_reward(test_ctx(), MemoryLayer::Project, "m1", helpful(1.0, "ok"))
                    .await
                    .expect("reward must succeed when the trajectory store is down");
                let stored = m
                    .get_from_layer(test_ctx(), MemoryLayer::Project, "m1")
                    .await
                    .unwrap()
                    .unwrap();
                assert!(stored.importance_score.unwrap() > 0.5);
                assert!(m.add(test_ctx(), "x", MemoryLayer::Project).await.is_ok());
            });
        });
        let failures: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, _, _, _)| k.key().name() == "memory_trajectory_record_failures_total")
            .map(|(_, _, _, v)| match v {
                DebugValue::Counter(c) => c,
                _ => 0,
            })
            .sum();
        assert_eq!(failures, 2);
    }

    /// Delegates to an in-memory store and counts `operation_count` calls.
    struct CountingTrajectoryStore {
        inner: crate::trajectory::InMemoryTrajectoryStore,
        counts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl TrajectoryStore for CountingTrajectoryStore {
        async fn record(
            &self,
            ctx: &TenantContext,
            r: TrajectoryRecord,
        ) -> Result<(), crate::trajectory::TrajectoryError> {
            self.inner.record(ctx, r).await
        }
        async fn for_memory(
            &self,
            ctx: &TenantContext,
            id: &str,
            limit: usize,
        ) -> Result<Vec<TrajectoryRecord>, crate::trajectory::TrajectoryError> {
            self.inner.for_memory(ctx, id, limit).await
        }
        async fn operation_count(
            &self,
            ctx: &TenantContext,
        ) -> Result<u64, crate::trajectory::TrajectoryError> {
            self.counts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.operation_count(ctx).await
        }
        async fn closed_episodes(
            &self,
            ctx: &TenantContext,
            layers: &[MemoryLayer],
            since: i64,
            closed_before: i64,
            limit: usize,
        ) -> Result<Vec<crate::trajectory::EpisodeSummary>, crate::trajectory::TrajectoryError>
        {
            self.inner
                .closed_episodes(ctx, layers, since, closed_before, limit)
                .await
        }
        async fn episode(
            &self,
            ctx: &TenantContext,
            id: &str,
        ) -> Result<Vec<TrajectoryRecord>, crate::trajectory::TrajectoryError> {
            self.inner.episode(ctx, id).await
        }
        async fn reward_stats(
            &self,
            ctx: &TenantContext,
            id: &str,
            since: i64,
        ) -> Result<crate::trajectory::RewardStats, crate::trajectory::TrajectoryError> {
            self.inner.reward_stats(ctx, id, since).await
        }
    }

    /// Review M4: `add` must not count the tenant's trajectory events.
    #[tokio::test]
    async fn add_does_not_count_trajectory_events() {
        let store = Arc::new(CountingTrajectoryStore {
            inner: crate::trajectory::InMemoryTrajectoryStore::new(),
            counts: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut m = manager_with_provider()
            .await
            .with_trajectory_store(store.clone());
        m.config.optimization_trigger_count = 1_000_000;
        for _ in 0..3 {
            m.add(test_ctx(), "remember", MemoryLayer::Project)
                .await
                .unwrap();
        }
        assert_eq!(store.counts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn optimization_sampling_fires_about_once_per_n() {
        assert!(!optimization_sampled(0));
        assert!((0..100).all(|_| optimization_sampled(1)));
        let fired = (0..20_000).filter(|_| optimization_sampled(100)).count();
        assert!((100..=320).contains(&fired), "fired {fired} times");
    }

    /// G3: caller metadata is stored with the memory, a `session_id` keys
    /// the trajectory episode, and reserved keys are refused.
    #[tokio::test]
    async fn add_with_metadata_keeps_caller_metadata_and_refuses_reserved_keys() {
        let m = manager_with_provider().await;
        let meta = HashMap::from([
            (
                crate::trajectory::SESSION_ID_KEY.to_string(),
                serde_json::json!("s-42"),
            ),
            ("source".to_string(), serde_json::json!("e2e")),
        ]);
        let id = m
            .add_with_metadata(test_ctx(), "remember", MemoryLayer::Project, meta)
            .await
            .expect("add");
        let stored = m
            .get_from_layer(test_ctx(), MemoryLayer::Project, &id)
            .await
            .expect("get")
            .expect("stored");
        assert_eq!(stored.metadata["session_id"], serde_json::json!("s-42"));
        assert_eq!(stored.metadata["source"], serde_json::json!("e2e"));
        let records = m
            .trajectory_store()
            .for_memory(&test_ctx(), &id, 10)
            .await
            .expect("trajectory");
        assert_eq!(records[0].episode_id, "session:test-user:s-42");

        for key in crate::providers::RESERVED_METADATA_KEYS {
            let meta = HashMap::from([(key.to_string(), serde_json::json!("x"))]);
            let err = m
                .add_with_metadata(test_ctx(), "forged", MemoryLayer::Project, meta)
                .await
                .expect_err(key);
            assert!(err.to_string().contains("reserved"), "{key}: {err}");
        }
    }

    #[test]
    fn reserved_metadata_keys_lists_the_offending_keys_sorted() {
        let meta = serde_json::json!({
            "tenant_id": "tenant-b", "kind": "summary", "source": "ok", "compacted_into": "x"
        });
        let map = meta.as_object().expect("object");
        assert_eq!(
            crate::providers::reserved_metadata_keys(map.keys()),
            vec!["compacted_into", "kind", "tenant_id"]
        );
        let ok = serde_json::json!({"session_id": "s", "source": "e2e"});
        assert!(
            crate::providers::reserved_metadata_keys(ok.as_object().expect("o").keys()).is_empty()
        );
    }

    #[tokio::test]
    async fn add_records_an_add_event_per_tenant() {
        let m = manager_with_provider().await;
        let id = m
            .add(test_ctx(), "remember", MemoryLayer::Project)
            .await
            .unwrap();
        let events = m.get_trajectories(&test_ctx(), &id).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation, mk_core::types::MemoryOperation::Add);
        // Review F1 audit: the events of a memory another owner cannot see
        // are not served to that owner.
        let mut outsider = test_ctx();
        outsider.scope.project_id = Some("p2".to_string());
        assert!(m.get_trajectories(&outsider, &id).await.is_empty());
        assert_eq!(
            m.trajectory_store()
                .operation_count(&test_ctx())
                .await
                .unwrap(),
            1
        );
    }
}
