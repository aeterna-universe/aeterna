//! Lifecycle manager — coordinates all background day-2 tasks.
//!
//! Spawns periodic Tokio tasks for retention purge, job cleanup,
//! remediation expiry, and future reconciliation/quota/decay jobs.
//! Uses a `watch<bool>` channel (same pattern as the HTTP shutdown)
//! for graceful cancellation.

use std::sync::Arc;
use std::time::Duration;

use memory::decay::DecayConfig;
use storage::graph_link_queue::{GraphLinkQueue, LlmJobBudget, PgGraphLinkQueue};
use tokio::sync::watch;

use super::AppState;
use super::backup_api;

const RETENTION_PURGE_INTERVAL_SECS: u64 = 86400;
const JOB_CLEANUP_INTERVAL_SECS: u64 = 3600;
const REMEDIATION_EXPIRY_INTERVAL_SECS: u64 = 86400;
const WEBHOOK_SYNC_RECOVERY_INTERVAL_SECS: u64 = 60;
const DLQ_CLEANUP_INTERVAL_SECS: u64 = 86400;
const IMPORTANCE_DECAY_INTERVAL_SECS: u64 = 3600;
const GRAPH_CONSISTENCY_INTERVAL_SECS: u64 = 3600;
const GRAPH_LINK_JOBS_GC_INTERVAL_SECS: u64 = 86400;
const GRAPH_LINKER_QUEUE_DEPTH_INTERVAL_SECS: u64 = 30;
/// Finished (done/skipped/dead) link jobs are kept this long for inspection.
const GRAPH_LINK_JOBS_RETENTION: Duration = Duration::from_hours(7 * 24);
/// Budget windows are hourly; two days of history is plenty.
const GRAPH_LINK_BUDGET_RETENTION: Duration = Duration::from_hours(48);
/// Gauge sampled by `sample_graph_linker_queue_depth`.
pub const GRAPH_LINKER_QUEUE_DEPTH_GAUGE: &str = "graph_linker_queue_depth";
const RETENTION_AGE_7_DAYS_SECS: u64 = 7 * 86400;
const RETENTION_AGE_30_DAYS_SECS: u64 = 30 * 86400;

/// Coordinates all periodic background lifecycle tasks.
pub struct LifecycleManager {
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

impl LifecycleManager {
    /// Create a new lifecycle manager with its own shutdown channel.
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            shutdown_tx: tx,
            shutdown_rx: rx,
        }
    }

    /// Spawn all lifecycle tasks. Returns immediately.
    ///
    /// When `state.redis_conn` is present, each task acquires a distributed
    /// lock so that only one replica in the Kubernetes ReplicaSet runs it.
    pub fn start(&self, state: Arc<AppState>) {
        let rc = state.redis_conn.clone();

        // Retention purge — daily
        Self::spawn_task_with_lock(
            "retention_purge",
            Duration::from_secs(RETENTION_PURGE_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc.clone(),
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move { run_retention_purge(&state).await }
                }
            },
        );

        // Job cleanup — hourly (consolidates the task previously in serve.rs)
        Self::spawn_task_with_lock(
            "job_cleanup",
            Duration::from_secs(JOB_CLEANUP_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc.clone(),
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        backup_api::cleanup_expired_jobs(state.postgres.pool()).await;
                        backup_api::cleanup_temp_files().await;
                    }
                }
            },
        );

        // Webhook org syncs left pending by a replica that restarted. Runs
        // on every replica: the claim is atomic in Postgres, so no lock.
        Self::spawn_task(
            "webhook_org_sync_recovery",
            Duration::from_secs(WEBHOOK_SYNC_RECOVERY_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move { super::webhooks::recover_orphaned_org_syncs(&state).await }
                }
            },
        );

        // Remediation auto-expiry — daily
        Self::spawn_task_with_lock(
            "remediation_expiry",
            Duration::from_secs(REMEDIATION_EXPIRY_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc.clone(),
            {
                move || async move {
                    let store = storage::remediation_store::shared();
                    match store.expire_stale(RETENTION_AGE_7_DAYS_SECS as i64).await {
                        Ok(0) => {}
                        Ok(expired) => {
                            tracing::info!(count = expired, "Expired stale remediation requests");
                        }
                        Err(err) => tracing::error!(error = %err, "remediation expiry failed"),
                    }
                    match store.cleanup_old(RETENTION_AGE_30_DAYS_SECS as i64).await {
                        Ok(0) => {}
                        Ok(cleaned) => {
                            tracing::info!(count = cleaned, "Cleaned old remediation records");
                        }
                        Err(err) => tracing::error!(error = %err, "remediation cleanup failed"),
                    }
                }
            },
        );

        // Dead-letter cleanup — daily (remove discarded items older than 30 days)
        Self::spawn_task_with_lock(
            "dead_letter_cleanup",
            Duration::from_secs(DLQ_CLEANUP_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc.clone(),
            {
                move || async move {
                    let dlq = storage::dead_letter::shared();
                    match dlq
                        .cleanup_discarded(RETENTION_AGE_30_DAYS_SECS as i64)
                        .await
                    {
                        Ok(0) => {}
                        Ok(cleaned) => {
                            tracing::info!(count = cleaned, "Cleaned old dead-letter items");
                        }
                        Err(err) => tracing::error!(error = %err, "dead-letter cleanup failed"),
                    }
                    match dlq.active_count().await {
                        Ok(0) => {}
                        Ok(active) => {
                            tracing::info!(count = active, "Dead-letter queue has active items");
                        }
                        Err(err) => tracing::error!(error = %err, "dead-letter count failed"),
                    }
                }
            },
        );

        // Importance decay — hourly
        Self::spawn_task_with_lock(
            "importance_decay",
            Duration::from_secs(IMPORTANCE_DECAY_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc.clone(),
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        run_importance_decay(&state).await;
                    }
                }
            },
        );

        Self::spawn_task_with_lock(
            "verify_graph_consistency",
            Duration::from_secs(GRAPH_CONSISTENCY_INTERVAL_SECS),
            self.shutdown_rx.clone(),
            rc,
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        run_verify_graph_consistency(&state).await;
                    }
                }
            },
        );

        // Backup job recovery — every half lease, on every replica: takes
        // over export and import jobs whose replica died (the claim is
        // atomic, so each job is resumed by exactly one replica).
        Self::spawn_task(
            "backup_job_recovery",
            backup_api::job_recovery_interval(),
            self.shutdown_rx.clone(),
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        backup_api::recover_abandoned_jobs(&state).await;
                    }
                }
            },
        );

        let mut task_count = 7;

        // Backup archive retention — daily, on one replica: deletes export
        // and import archives older than AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS
        // (default 30; 0 keeps them).
        if backup_api::archive_retention().is_some() {
            let scheduled = Self::spawn_task_with_required_lock(
                "backup_archive_retention",
                backup_api::archive_sweep_interval(),
                self.shutdown_rx.clone(),
                state.redis_conn.clone(),
                {
                    let state = state.clone();
                    move || {
                        let state = state.clone();
                        async move {
                            backup_api::sweep_expired_archives(&state).await;
                        }
                    }
                },
            );
            task_count += usize::from(scheduled);
        }

        // Graph linker queue maintenance. Both tasks REQUIRE the distributed
        // lock: without Redis they are not scheduled at all rather than
        // running on every replica (the gauge would be sampled N times and
        // the daily GC would race itself).
        if state.config.providers.graph.linker.enabled {
            let queue = Arc::new(PgGraphLinkQueue::new(state.postgres.pool().clone()));
            let scheduled_gc = Self::spawn_task_with_required_lock(
                "graph_link_jobs_gc",
                Duration::from_secs(GRAPH_LINK_JOBS_GC_INTERVAL_SECS),
                self.shutdown_rx.clone(),
                state.redis_conn.clone(),
                {
                    let queue = queue.clone();
                    move || {
                        let queue = queue.clone();
                        async move {
                            run_graph_link_jobs_gc(queue.as_ref()).await;
                        }
                    }
                },
            );
            let scheduled_depth = Self::spawn_task_with_required_lock(
                "graph_linker_queue_depth",
                Duration::from_secs(GRAPH_LINKER_QUEUE_DEPTH_INTERVAL_SECS),
                self.shutdown_rx.clone(),
                state.redis_conn.clone(),
                move || {
                    let queue = queue.clone();
                    async move {
                        if let Err(e) = sample_graph_linker_queue_depth(queue.as_ref()).await {
                            tracing::warn!(error = %e, "graph linker queue depth sampling failed");
                        }
                    }
                },
            );
            task_count += usize::from(scheduled_gc) + usize::from(scheduled_depth);
        }

        tracing::info!("Lifecycle manager started ({task_count} tasks)");
    }

    /// Signal all spawned tasks to shut down.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        tracing::info!("Lifecycle manager shutdown signal sent");
    }

    /// Spawn a single periodic task that runs at `interval`, respecting the
    /// shutdown signal.
    ///
    /// When `redis_conn` is provided, a distributed lock is acquired before
    /// each execution so that only one replica in the Kubernetes ReplicaSet
    /// runs the task per cycle.
    fn spawn_task<F, Fut>(
        name: &'static str,
        interval: Duration,
        shutdown_rx: watch::Receiver<bool>,
        task_fn: F,
    ) where
        F: Fn() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        Self::spawn_task_with_lock(name, interval, shutdown_rx, None, task_fn);
    }

    /// Like [`Self::spawn_task_with_lock`], but the task is **never** run
    /// without the distributed lock: when no Redis connection is available it
    /// is not scheduled, a warning is logged, and `false` is returned.
    ///
    /// Use it for tasks that are not safe or not useful to run on every
    /// replica (singleton samplers, non-idempotent maintenance). The plain
    /// variant runs tasks unlocked on every replica when Redis is absent,
    /// which is only acceptable for idempotent tasks.
    fn spawn_task_with_required_lock<F, Fut>(
        name: &'static str,
        interval: Duration,
        shutdown_rx: watch::Receiver<bool>,
        redis_conn: Option<Arc<redis::aio::ConnectionManager>>,
        task_fn: F,
    ) -> bool
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        if redis_conn.is_none() {
            tracing::warn!(
                task = name,
                "Lifecycle task not scheduled: it requires a Redis distributed lock and Redis is \
                 unavailable"
            );
            return false;
        }
        Self::spawn_task_with_lock(name, interval, shutdown_rx, redis_conn, task_fn);
        true
    }

    /// Spawn a periodic task with optional distributed locking via Redis.
    fn spawn_task_with_lock<F, Fut>(
        name: &'static str,
        interval: Duration,
        mut shutdown_rx: watch::Receiver<bool>,
        redis_conn: Option<Arc<redis::aio::ConnectionManager>>,
        task_fn: F,
    ) where
        F: Fn() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // Skip the first immediate tick so we don't run on startup.
            ticker.tick().await;

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        // Try to acquire a distributed lock if Redis is available.
                        if let Some(ref conn) = redis_conn {
                            let lock_key = format!("aeterna:lifecycle:{name}");
                            let lock_ttl = interval.as_secs();
                            let mut lock_conn = (**conn).clone();
                            let acquired: Option<String> = redis::cmd("SET")
                                .arg(&lock_key)
                                .arg("1")
                                .arg("NX")
                                .arg("EX")
                                .arg(lock_ttl)
                                .query_async(&mut lock_conn)
                                .await
                                .unwrap_or(None);
                            if acquired.is_none() {
                                tracing::debug!(
                                    task = name,
                                    "Lifecycle task skipped (another replica holds the lock)"
                                );
                                continue;
                            }
                        }

                        tracing::debug!(task = name, "Lifecycle task running");
                        (task_fn)().await;
                        tracing::debug!(task = name, "Lifecycle task completed");
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            tracing::info!(task = name, "Lifecycle task shutting down");
                            break;
                        }
                    }
                }
            }
        });
    }
}

impl Default for LifecycleManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Identifier of this process, used as the lock value and ledger owner.
pub(crate) fn pod_id() -> &'static str {
    static POD_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    POD_ID.get_or_init(super::graph_linker_worker::owner_id)
}

/// Delete finished link jobs and stale budget windows. Returns
/// `(jobs_deleted, windows_deleted)`; failures are logged and counted as 0.
async fn run_graph_link_jobs_gc<Q>(queue: &Q) -> (u64, u64)
where
    Q: GraphLinkQueue + LlmJobBudget + ?Sized,
{
    let jobs = match queue.gc(GRAPH_LINK_JOBS_RETENTION).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(error = %e, "graph link job GC failed");
            0
        }
    };
    let windows = match queue.gc_windows(GRAPH_LINK_BUDGET_RETENTION).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(error = %e, "graph link budget window GC failed");
            0
        }
    };
    if jobs > 0 || windows > 0 {
        tracing::info!(jobs, windows, "Garbage-collected graph link jobs");
    }
    (jobs, windows)
}

/// Read the pending-job count and publish it as `graph_linker_queue_depth`.
///
/// # Errors
/// The queue failure; the gauge keeps its previous value.
async fn sample_graph_linker_queue_depth<Q>(
    queue: &Q,
) -> Result<u64, storage::graph_link_queue::QueueError>
where
    Q: GraphLinkQueue + ?Sized,
{
    let depth = queue.pending_count().await?;
    #[allow(clippy::cast_precision_loss)]
    metrics::gauge!(GRAPH_LINKER_QUEUE_DEPTH_GAUGE).set(depth as f64);
    Ok(depth)
}

/// Run the daily retention purge cycle.
///
/// Cleans up old remediation records and — when storage backends are
/// available — expired soft-deleted graph nodes and rejected promotions.
async fn run_retention_purge(state: &AppState) {
    let config = storage::retention::RetentionConfig::from_env();

    // 1. Remediation request cleanup (30 days for terminal records)
    match storage::remediation_store::shared()
        .cleanup_old(RETENTION_AGE_30_DAYS_SECS as i64)
        .await
    {
        Ok(0) => {}
        Ok(cleaned) => tracing::info!(
            count = cleaned,
            "Retention purge: removed old remediation records"
        ),
        Err(err) => tracing::error!(error = %err, "retention purge of remediations failed"),
    }

    // 2. Export/import job cleanup is handled by the separate job_cleanup task.

    // 3. Hard-delete soft-deleted graph nodes past retention (default 7 days)
    if let Some(ref graph) = state.graph_store {
        let cutoff =
            chrono::Utc::now() - chrono::Duration::days(i64::from(config.soft_delete_days));
        match graph.cleanup_deleted(cutoff).await {
            Ok(count) => {
                if count > 0 {
                    tracing::info!(
                        count,
                        days = config.soft_delete_days,
                        "Retention purge: hard-deleted expired graph nodes"
                    );
                }
            }
            Err(e) => tracing::warn!(error = %e, "Retention purge: graph hard-delete failed"),
        }
    }

    // 4. Purge old governance events past retention (default 180 days)
    let cutoff_secs = i64::from(config.governance_event_days) * 86400;
    let cutoff = chrono::Utc::now().timestamp() - cutoff_secs;
    match sqlx::query("DELETE FROM governance_events WHERE created_at < to_timestamp($1)")
        .bind(cutoff)
        .execute(state.postgres.pool())
        .await
    {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                tracing::info!(
                    count,
                    days = config.governance_event_days,
                    "Retention purge: removed old governance events"
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "Retention purge: governance events cleanup failed"),
    }

    // 5. Purge old drift results past retention (default 30 days)
    let cutoff_secs = i64::from(config.drift_result_days) * 86400;
    let cutoff = chrono::Utc::now().timestamp() - cutoff_secs;
    match sqlx::query("DELETE FROM drift_results WHERE timestamp < $1")
        .bind(cutoff)
        .execute(state.postgres.pool())
        .await
    {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                tracing::info!(
                    count,
                    days = config.drift_result_days,
                    "Retention purge: removed old drift results"
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "Retention purge: drift results cleanup failed"),
    }

    tracing::info!("Retention purge cycle completed");
}

/// Run importance decay on all memory layers.
///
/// For each configured layer, applies exponential decay to entries that have
/// not been accessed (or updated) within the last day. The decay formula
/// matches `memory::decay::calculate_decay`:
///
/// `new_score = importance_score * (1 - rate) ^ days_since_last_access`
///
/// Timestamps in `memory_entries` are stored as Unix epoch seconds (BIGINT),
/// so the day-delta is computed as `(now_epoch - coalesce(last_accessed_at, updated_at)) / 86400`.
async fn run_importance_decay(state: &AppState) {
    let config = DecayConfig::from_env();
    let pool = state.postgres.pool();
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Only consider entries not accessed in the last 24 hours.
    let one_day_ago = now_epoch - 86400;

    for (layer_name, decay_rate) in &config.rates {
        let result = sqlx::query(
            "UPDATE memory_entries \
             SET importance_score = importance_score \
                 * POWER(1.0 - $1, \
                     ($4 - COALESCE(last_accessed_at, updated_at))::DOUBLE PRECISION / 86400.0) \
             WHERE memory_layer = $2 \
             AND importance_score > $3 \
             AND deleted_at IS NULL \
             AND COALESCE(last_accessed_at, updated_at) < $5 \
             RETURNING id",
        )
        .bind(*decay_rate)
        .bind(layer_name.as_str())
        .bind(config.archival_threshold)
        .bind(now_epoch)
        .bind(one_day_ago)
        .fetch_all(pool)
        .await;

        match result {
            Ok(rows) => {
                if !rows.is_empty() {
                    tracing::info!(
                        layer = layer_name.as_str(),
                        entries_decayed = rows.len(),
                        "Importance decay applied"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    layer = layer_name.as_str(),
                    error = %e,
                    "Importance decay failed"
                );
            }
        }
    }
}

async fn run_verify_graph_consistency(state: &AppState) {
    let Some(ref graph_store) = state.graph_store else {
        tracing::debug!("verify_graph_consistency: graph store not configured, skipping");
        return;
    };

    let tenants = match state.tenant_store.list_tenants(false).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "verify_graph_consistency: failed to list tenants");
            return;
        }
    };

    let mut checked = 0u64;
    let mut divergences = 0u64;

    for tenant in &tenants {
        let tenant_id = tenant.id.as_str();
        let conn = graph_store.db_handle();
        let conn = conn.lock();
        match storage::graph_verify::compute_digest_hex(&conn, tenant_id) {
            Ok(digest) => {
                tracing::debug!(
                    tenant_id,
                    digest = %digest,
                    "verify_graph_consistency: computed digest"
                );
                checked += 1;
            }
            Err(e) => {
                tracing::warn!(
                    tenant_id,
                    error = %e,
                    "verify_graph_consistency: digest computation failed"
                );
                divergences += 1;
            }
        }
    }

    if divergences > 0 {
        tracing::error!(
            divergences,
            checked,
            "verify_graph_consistency: digest failures detected"
        );
        metrics::counter!("graph_consistency_divergences_total").increment(divergences);
    }

    tracing::info!(
        checked,
        total_tenants = tenants.len(),
        "verify_graph_consistency cycle completed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::PluginAuthState;
    use crate::server::plugin_auth::{RefreshTokenStore, RefreshTokenStoreBackend};
    use agent_a2a::config::TrustedIdentityConfig;
    use async_trait::async_trait;
    use knowledge::api::GovernanceDashboardApi;
    use knowledge::governance::GovernanceEngine;
    use knowledge::manager::KnowledgeManager;
    use knowledge::repository::{GitRepository, RepositoryError};
    use knowledge::tenant_repo_resolver::TenantRepositoryResolver;
    use memory::manager::MemoryManager;
    use mk_core::traits::{AuthorizationService, KnowledgeRepository};
    use mk_core::types::{
        KnowledgeEntry, KnowledgeLayer, ReasoningStrategy, ReasoningTrace, Role, RoleIdentifier,
        TenantContext, UserId,
    };
    use std::collections::HashMap;
    use storage::postgres::PostgresBackend;
    use storage::secret_provider::LocalSecretProvider;
    use storage::tenant_config_provider::KubernetesTenantConfigProvider;
    use storage::tenant_store::{TenantRepositoryBindingStore, TenantStore};
    use sync::bridge::SyncManager;
    use sync::state_persister::FilePersister;
    use sync::websocket::{AuthToken, TokenValidator, WsResult, WsServer};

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
            Ok("mock-delete".to_string())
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
    impl memory::reasoning::ReflectiveReasoner for TestNoopReasoner {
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

    async fn app_state() -> Arc<AppState> {
        let tempdir = tempfile::tempdir().unwrap();
        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://postgres:postgres@localhost:5432/aeterna")
            .unwrap();
        let postgres = Arc::new(PostgresBackend::from_pool(lazy_pool));
        let governance_engine = Arc::new(GovernanceEngine::new());
        let git_repo = Arc::new(GitRepository::new(tempdir.path()).unwrap());
        let knowledge_manager = Arc::new(KnowledgeManager::new(
            git_repo.clone(),
            governance_engine.clone(),
        ));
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
        let governance_dashboard = Arc::new(GovernanceDashboardApi::new(
            governance_engine.clone(),
            postgres.clone(),
            config::config::DeploymentConfig::default(),
        ));
        let mcp_server = Arc::new(tools::server::McpServer::new(
            memory_manager.clone(),
            sync_manager.clone(),
            knowledge_manager.clone(),
            git_repo.clone(),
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
        let git_provider_connection_registry = Arc::new(
            storage::git_provider_connection_store::InMemoryGitProviderConnectionStore::new(),
        );
        let tenant_repo_resolver = Arc::new(
            TenantRepositoryResolver::new(
                tenant_repository_binding_store.clone(),
                std::env::temp_dir(),
                Arc::new(LocalSecretProvider::new(HashMap::new())),
            )
            .with_connection_registry(git_provider_connection_registry.clone()),
        );

        Arc::new(AppState {
            config: Arc::new(config::Config::default()),
            postgres: postgres.clone(),
            memory_manager,
            knowledge_manager,
            knowledge_repository: Arc::new(MockRepo),
            governance_engine,
            governance_dashboard,
            auth_service,
            mcp_server,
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
        })
    }

    #[test]
    fn lifecycle_manager_creates_without_panic() {
        let _mgr = LifecycleManager::new();
    }

    #[test]
    fn lifecycle_manager_default_creates_without_panic() {
        let _mgr = LifecycleManager::default();
    }

    #[tokio::test]
    async fn shutdown_sends_signal() {
        let mgr = LifecycleManager::new();
        let mut rx = mgr.shutdown_rx.clone();
        assert!(!*rx.borrow());

        mgr.shutdown();
        // The receiver should see the change
        rx.changed().await.unwrap();
        assert!(*rx.borrow());
    }

    #[tokio::test]
    async fn spawn_task_respects_shutdown() {
        let (tx, rx) = watch::channel(false);
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter_clone = counter.clone();

        LifecycleManager::spawn_task("test_task", Duration::from_millis(50), rx, move || {
            let c = counter_clone.clone();
            async move {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        // Let at least one tick happen
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Signal shutdown
        let _ = tx.send(true);
        // Give time for the task to exit
        tokio::time::sleep(Duration::from_millis(100)).await;

        let count = counter.load(std::sync::atomic::Ordering::SeqCst);
        // Should have run at least once but stopped after shutdown
        assert!(
            count >= 1,
            "Task should have run at least once, ran {count} times"
        );
    }

    fn counting_task(
        counter: Arc<std::sync::atomic::AtomicU32>,
    ) -> impl Fn() -> std::future::Ready<()> + Send + 'static {
        move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(())
        }
    }

    #[tokio::test]
    async fn plain_lock_variant_runs_unlocked_without_redis() {
        // Documents the behaviour the required-lock variant exists to avoid.
        let (_tx, rx) = watch::channel(false);
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        LifecycleManager::spawn_task_with_lock(
            "plain_task",
            Duration::from_millis(20),
            rx,
            None,
            counting_task(counter.clone()),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(counter.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn required_lock_variant_refuses_to_run_without_redis() {
        let (_tx, rx) = watch::channel(false);
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let scheduled = LifecycleManager::spawn_task_with_required_lock(
            "required_task",
            Duration::from_millis(20),
            rx,
            None,
            counting_task(counter.clone()),
        );
        assert!(!scheduled, "must report that nothing was scheduled");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a lock-required task must never run without a lock"
        );
    }

    #[tokio::test]
    async fn graph_link_gc_removes_old_finished_jobs_and_budget_windows() {
        use storage::graph_link_queue::{InMemoryGraphLinkQueue, JobStatus};

        let now = Arc::new(std::sync::Mutex::new(chrono::Utc::now()));
        let clock_now = now.clone();
        let queue =
            InMemoryGraphLinkQueue::with_clock(Arc::new(move || *clock_now.lock().expect("clock")));
        queue
            .enqueue(
                "t1",
                "m1",
                mk_core::types::MemoryLayer::User,
                &std::collections::BTreeMap::new(),
            )
            .await
            .expect("enqueue");
        let job = queue
            .claim("w", Duration::from_mins(1), 1, 10, 5)
            .await
            .expect("claim")
            .remove(0);
        queue
            .complete(job.id, "w", JobStatus::Done)
            .await
            .expect("complete");
        queue.try_consume("t1", "link", 10).await.expect("budget");

        // Fresh data survives.
        assert_eq!(run_graph_link_jobs_gc(&queue).await, (0, 0));

        *now.lock().expect("clock") += chrono::Duration::days(10);
        assert_eq!(run_graph_link_jobs_gc(&queue).await, (1, 1));
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn queue_depth_sampler_reports_pending_jobs() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use storage::graph_link_queue::InMemoryGraphLinkQueue;

        let queue = InMemoryGraphLinkQueue::new();
        for id in ["m1", "m2", "m3"] {
            queue
                .enqueue(
                    "t1",
                    id,
                    mk_core::types::MemoryLayer::User,
                    &std::collections::BTreeMap::new(),
                )
                .await
                .expect("enqueue");
        }
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let depth = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            sample_graph_linker_queue_depth(&queue)
                .await
                .expect("sample")
        };
        assert_eq!(depth, 3);
        let gauge = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, _, _, _)| key.key().name() == GRAPH_LINKER_QUEUE_DEPTH_GAUGE)
            .map(|(_, _, _, value)| value)
            .expect("gauge recorded");
        match gauge {
            DebugValue::Gauge(v) => assert_eq!(v.into_inner(), 3.0),
            other => panic!("expected a gauge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn run_retention_purge_completes() {
        // Smoke test — just ensure it doesn't panic with an empty store.
        let state = app_state().await;
        run_retention_purge(&state).await;
    }
}
