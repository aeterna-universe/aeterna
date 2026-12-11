//! Lifecycle manager — coordinates all background day-2 tasks.
//!
//! Spawns periodic Tokio tasks for retention purge, job cleanup,
//! remediation expiry, and future reconciliation/quota/decay jobs.
//! Uses a `watch<bool>` channel (same pattern as the HTTP shutdown)
//! for graceful cancellation.

use std::sync::Arc;
use std::time::Duration;

use memory::consolidation::JobDeadline;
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

        // Sleep consolidation (hindsight replay, compaction, reward
        // proposals). They call LLMs and open PRs, so they are scheduled only
        // through the lock-required spawner: without Redis no job body runs.
        // Off unless AETERNA_CONSOLIDATION_ENABLED is set.
        let consolidation_config = memory::consolidation::ConsolidationConfig::from_env();
        if consolidation_config.enabled {
            let deps = super::consolidation_jobs::ConsolidationDeps::from_state(&state);
            let lock = state
                .redis_conn
                .clone()
                .map(|conn| Arc::new(RedisTaskLock { conn }) as Arc<dyn TaskLock>);
            task_count += super::consolidation_jobs::register(
                &self.shutdown_rx,
                lock,
                pod_id(),
                &deps,
                &consolidation_config,
            );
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
    ///
    /// The lock value is this pod's id (debugging aid) and each skipped tick
    /// increments `lifecycle_task_skipped_total`. For tasks that need a
    /// deadline see [`Self::spawn_task_with_required_lock_and_deadline`].
    fn spawn_task_with_required_lock<F, Fut>(
        name: &'static str,
        interval: Duration,
        shutdown_rx: watch::Receiver<bool>,
        redis_conn: Option<Arc<redis::aio::ConnectionManager>>,
        task_fn: F,
    ) -> bool
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        Self::spawn_task_with_required_lock_and_deadline(
            name,
            interval,
            1.0,
            shutdown_rx,
            redis_conn,
            move |_deadline| task_fn(),
        )
    }

    /// [`Self::spawn_task_with_required_lock`] for long-running jobs
    /// (design D1): the task receives a [`JobDeadline`] of
    /// `interval x deadline_fraction` and must stop taking new work when it
    /// expires. The lock TTL equals the interval, so a run never outlives
    /// its lock.
    pub(crate) fn spawn_task_with_required_lock_and_deadline<F, Fut>(
        name: &'static str,
        interval: Duration,
        deadline_fraction: f64,
        shutdown_rx: watch::Receiver<bool>,
        redis_conn: Option<Arc<redis::aio::ConnectionManager>>,
        task_fn: F,
    ) -> bool
    where
        F: Fn(JobDeadline) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let lock = redis_conn.map(|conn| Arc::new(RedisTaskLock { conn }) as Arc<dyn TaskLock>);
        spawn_required_lock_task(
            name,
            interval,
            deadline_fraction,
            shutdown_rx,
            lock,
            pod_id().to_string(),
            task_fn,
        )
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

/// Counter incremented on every tick a lock-required task does not run.
pub const SKIPPED_COUNTER: &str = "lifecycle_task_skipped_total";
/// Histogram of the wall time of a lock-required task body.
pub const DURATION_HISTOGRAM: &str = "lifecycle_task_duration_seconds";

/// Identifier of this process, used as the lock value and ledger owner.
pub(crate) fn pod_id() -> &'static str {
    static POD_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    POD_ID.get_or_init(super::graph_linker_worker::owner_id)
}

/// Result of one lock attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LockOutcome {
    Acquired,
    HeldElsewhere,
    /// The lock backend failed; treated as "not acquired".
    Unavailable(String),
}

/// A distributed lock with a TTL, keyed by task name. Production uses Redis
/// (`SET key holder NX EX ttl`); tests inject an in-process fake.
#[async_trait::async_trait]
pub(crate) trait TaskLock: Send + Sync {
    async fn try_acquire(&self, name: &str, holder: &str, ttl: Duration) -> LockOutcome;
}

/// Redis implementation of [`TaskLock`], same key as the plain variant.
struct RedisTaskLock {
    conn: Arc<redis::aio::ConnectionManager>,
}

#[async_trait::async_trait]
impl TaskLock for RedisTaskLock {
    async fn try_acquire(&self, name: &str, holder: &str, ttl: Duration) -> LockOutcome {
        let mut conn = (*self.conn).clone();
        let acquired: Result<Option<String>, redis::RedisError> = redis::cmd("SET")
            .arg(format!("aeterna:lifecycle:{name}"))
            .arg(holder)
            .arg("NX")
            .arg("EX")
            .arg(ttl.as_secs().max(1))
            .query_async(&mut conn)
            .await;
        match acquired {
            Ok(Some(_)) => LockOutcome::Acquired,
            Ok(None) => LockOutcome::HeldElsewhere,
            Err(e) => LockOutcome::Unavailable(e.to_string()),
        }
    }
}

/// What one tick of a lock-required task did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickOutcome {
    Ran,
    NoLock,
    HeldElsewhere,
    LockError,
}

fn count_skip(name: &str, reason: &'static str) {
    metrics::counter!(SKIPPED_COUNTER, "task" => name.to_string(), "reason" => reason).increment(1);
}

/// One tick of a lock-required task. Without a lock, or when the lock is held
/// elsewhere or unavailable, the body does **not** run and the skip is
/// counted; otherwise the body runs with a [`JobDeadline`] of
/// `interval x deadline_fraction`.
pub(crate) async fn run_required_lock_tick<F, Fut>(
    name: &str,
    holder: &str,
    interval: Duration,
    deadline_fraction: f64,
    lock: Option<&dyn TaskLock>,
    task_fn: &F,
) -> TickOutcome
where
    F: Fn(JobDeadline) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(lock) = lock else {
        count_skip(name, "no_lock");
        return TickOutcome::NoLock;
    };
    match lock.try_acquire(name, holder, interval).await {
        LockOutcome::Acquired => {}
        LockOutcome::HeldElsewhere => {
            tracing::debug!(
                task = name,
                "Lifecycle task skipped (another replica holds the lock)"
            );
            count_skip(name, "held_elsewhere");
            return TickOutcome::HeldElsewhere;
        }
        LockOutcome::Unavailable(error) => {
            tracing::warn!(task = name, %error, "Lifecycle task skipped (lock backend unavailable)");
            count_skip(name, "lock_error");
            return TickOutcome::LockError;
        }
    }
    tracing::debug!(task = name, "Lifecycle task running");
    let started = std::time::Instant::now();
    task_fn(JobDeadline::for_interval(interval, deadline_fraction)).await;
    metrics::histogram!(DURATION_HISTOGRAM, "task" => name.to_string())
        .record(started.elapsed().as_secs_f64());
    tracing::debug!(task = name, "Lifecycle task completed");
    TickOutcome::Ran
}

/// Warn once per process and task name.
fn warn_once_no_lock(name: &str) {
    static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Ok(mut warned) = WARNED.lock() else {
        return;
    };
    if !warned.iter().any(|w| w == name) {
        warned.push(name.to_string());
        tracing::warn!(
            task = name,
            "Lifecycle task will not run: it requires a Redis distributed lock and Redis is \
             unavailable (skips are counted in {SKIPPED_COUNTER})"
        );
    }
}

/// Spawn the loop of a lock-required task. Returns `true` when the task body
/// is scheduled and `false` when there is no lock: the loop then only counts
/// skipped ticks, so the body can never run unlocked.
pub(crate) fn spawn_required_lock_task<F, Fut>(
    name: &'static str,
    interval: Duration,
    deadline_fraction: f64,
    mut shutdown_rx: watch::Receiver<bool>,
    lock: Option<Arc<dyn TaskLock>>,
    holder: String,
    task_fn: F,
) -> bool
where
    F: Fn(JobDeadline) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let scheduled = lock.is_some();
    if !scheduled {
        warn_once_no_lock(name);
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        // Skip the first immediate tick so we don't run on startup.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    run_required_lock_tick(
                        name,
                        &holder,
                        interval,
                        deadline_fraction,
                        lock.as_deref(),
                        &task_fn,
                    )
                    .await;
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
    scheduled
}

impl Default for LifecycleManager {
    fn default() -> Self {
        Self::new()
    }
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

    // 6. Purge trajectory events past AETERNA_TRAJECTORY_RETENTION_DAYS
    //    (default 90). Recorded regardless of the consolidation switch, so
    //    purged regardless too.
    {
        let retention_days =
            memory::consolidation::ConsolidationConfig::from_env().trajectory_retention_days;
        let lister = super::consolidation_jobs::PgTenantLister::new(state.tenant_store.clone());
        let store = storage::trajectory_store::PgTrajectoryStore::new(state.postgres.clone());
        let deleted = purge_trajectory_events(
            &lister,
            &store,
            retention_days,
            chrono::Utc::now().timestamp(),
        )
        .await;
        if deleted > 0 {
            tracing::info!(
                count = deleted,
                days = retention_days,
                "Retention purge: removed old trajectory events"
            );
        }
    }

    tracing::info!("Retention purge cycle completed");
}

/// Delete trajectory events older than `retention_days` for every tenant.
/// A tenant that fails is logged and skipped. Returns the number of deleted
/// events. Pure over its inputs so it can run on in-memory stores.
async fn purge_trajectory_events(
    tenants: &dyn super::consolidation_jobs::TenantLister,
    store: &dyn storage::trajectory_store::TrajectoryRetention,
    retention_days: u32,
    now_epoch_secs: i64,
) -> u64 {
    let tenant_ids = match tenants.tenant_ids().await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "Retention purge: trajectory cleanup cannot list tenants");
            return 0;
        }
    };
    let cutoff = now_epoch_secs - i64::from(retention_days) * 86_400;
    let mut total = 0;
    for tenant_id in tenant_ids {
        let ctx = match memory::consolidation::system_context(&tenant_id) {
            Ok(ctx) => ctx,
            Err(e) => {
                tracing::warn!(error = %e, "Retention purge: skipping tenant with invalid id");
                continue;
            }
        };
        match store.purge_older_than(&ctx, cutoff).await {
            Ok(n) => total += n,
            Err(e) => tracing::warn!(
                tenant_id = %tenant_id,
                error = %e,
                "Retention purge: trajectory cleanup failed for tenant"
            ),
        }
    }
    total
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

    // ----- required-lock ticks (design D1) -----------------------------------

    use super::super::consolidation_jobs::TenantLister;
    use memory::consolidation::JobDeadline;
    use std::sync::Mutex as StdMutex;

    /// In-process lock for tests only: production uses Redis.
    #[derive(Default)]
    struct FakeLock {
        held: StdMutex<std::collections::HashMap<String, String>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl TaskLock for FakeLock {
        async fn try_acquire(&self, name: &str, holder: &str, _ttl: Duration) -> LockOutcome {
            if self.fail {
                return LockOutcome::Unavailable("redis down".to_string());
            }
            let mut held = self.held.lock().expect("lock map");
            if held.contains_key(name) {
                LockOutcome::HeldElsewhere
            } else {
                held.insert(name.to_string(), holder.to_string());
                LockOutcome::Acquired
            }
        }
    }

    fn skip_counter(
        snapshotter: &metrics_util::debugging::Snapshotter,
        task: &str,
        reason: &str,
    ) -> u64 {
        use metrics_util::debugging::DebugValue;
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| {
                key.key().name() == SKIPPED_COUNTER
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == "task" && l.value() == task)
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == reason)
            })
            .map(|(_, _, _, v)| match v {
                DebugValue::Counter(c) => c,
                _ => 0,
            })
            .sum()
    }

    fn counting_deadline_task(
        counter: Arc<std::sync::atomic::AtomicU32>,
        seen: Arc<StdMutex<Vec<Duration>>>,
    ) -> impl Fn(JobDeadline) -> std::future::Ready<()> + Send + 'static {
        move |deadline| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            seen.lock().expect("seen").push(deadline.remaining());
            std::future::ready(())
        }
    }

    #[tokio::test]
    async fn tick_without_redis_never_runs_body_and_counts_no_lock() {
        use metrics_util::debugging::DebuggingRecorder;
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let task = counting_deadline_task(counter.clone(), seen);
        let outcomes = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            let mut out = Vec::new();
            for _ in 0..2 {
                out.push(
                    run_required_lock_tick(
                        "t_no_lock",
                        "pod-a",
                        Duration::from_mins(1),
                        0.8,
                        None,
                        &task,
                    )
                    .await,
                );
            }
            out
        };
        assert_eq!(outcomes, vec![TickOutcome::NoLock, TickOutcome::NoLock]);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(skip_counter(&snapshotter, "t_no_lock", "no_lock"), 2);
    }

    #[tokio::test]
    async fn tick_with_lock_held_elsewhere_skips_body() {
        use metrics_util::debugging::DebuggingRecorder;
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let lock = FakeLock::default();
        lock.held
            .lock()
            .expect("lock map")
            .insert("t_held".to_string(), "other-pod".to_string());
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let task = counting_deadline_task(counter.clone(), Arc::new(StdMutex::new(Vec::new())));
        let outcome = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            run_required_lock_tick(
                "t_held",
                "pod-a",
                Duration::from_mins(1),
                0.8,
                Some(&lock),
                &task,
            )
            .await
        };
        assert_eq!(outcome, TickOutcome::HeldElsewhere);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(skip_counter(&snapshotter, "t_held", "held_elsewhere"), 1);
        // The other holder keeps the lock.
        assert_eq!(
            lock.held
                .lock()
                .expect("lock map")
                .get("t_held")
                .map(String::as_str),
            Some("other-pod")
        );
    }

    #[tokio::test]
    async fn tick_with_unavailable_lock_backend_skips_body() {
        let lock = FakeLock {
            fail: true,
            ..FakeLock::default()
        };
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let task = counting_deadline_task(counter.clone(), Arc::new(StdMutex::new(Vec::new())));
        let outcome = run_required_lock_tick(
            "t_err",
            "pod-a",
            Duration::from_mins(1),
            0.8,
            Some(&lock),
            &task,
        )
        .await;
        assert_eq!(outcome, TickOutcome::LockError);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tick_with_free_lock_runs_body_with_holder_and_deadline() {
        let lock = FakeLock::default();
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let task = counting_deadline_task(counter.clone(), seen.clone());
        let interval = Duration::from_secs(100);
        let outcome =
            run_required_lock_tick("t_free", "pod-a", interval, 0.8, Some(&lock), &task).await;
        assert_eq!(outcome, TickOutcome::Ran);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            lock.held
                .lock()
                .expect("lock map")
                .get("t_free")
                .map(String::as_str),
            Some("pod-a"),
            "the lock value names the holder"
        );
        let remaining = seen.lock().expect("seen")[0];
        assert!(
            remaining <= Duration::from_secs(80) && remaining > Duration::from_secs(70),
            "deadline is interval x 0.8, got {remaining:?}"
        );
        // A second pod's tick in the same interval is refused.
        let again =
            run_required_lock_tick("t_free", "pod-b", interval, 0.8, Some(&lock), &task).await;
        assert_eq!(again, TickOutcome::HeldElsewhere);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn spawned_required_lock_task_without_lock_never_runs_but_ticks_the_metric() {
        let (_tx, rx) = watch::channel(false);
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let scheduled = spawn_required_lock_task(
            "t_spawn_no_lock",
            Duration::from_millis(20),
            0.8,
            rx,
            None,
            "pod-a".to_string(),
            counting_deadline_task(counter.clone(), Arc::new(StdMutex::new(Vec::new()))),
        );
        assert!(!scheduled);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn spawned_required_lock_task_with_lock_runs_once_per_interval_across_pods() {
        // Two "pods" share one lock; with a long TTL only one body runs.
        let (_tx, rx) = watch::channel(false);
        let lock: Arc<dyn TaskLock> = Arc::new(FakeLock::default());
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        for pod in ["pod-a", "pod-b"] {
            assert!(spawn_required_lock_task(
                "t_two_pods",
                Duration::from_millis(30),
                0.8,
                rx.clone(),
                Some(lock.clone()),
                pod.to_string(),
                counting_deadline_task(counter.clone(), Arc::new(StdMutex::new(Vec::new()))),
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // ----- trajectory retention (task 4.5) -----------------------------------

    struct FixedTenantList(Vec<String>);

    #[async_trait::async_trait]
    impl TenantLister for FixedTenantList {
        async fn tenant_ids(&self) -> anyhow::Result<Vec<String>> {
            Ok(self.0.clone())
        }
    }

    struct BrokenTenantList;

    #[async_trait::async_trait]
    impl TenantLister for BrokenTenantList {
        async fn tenant_ids(&self) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("database unavailable")
        }
    }

    fn trajectory_at(tenant: &str, at: i64) -> storage::trajectory_store::TrajectoryRecord {
        storage::trajectory_store::TrajectoryRecord {
            tenant_id: tenant.to_string(),
            user_id: "u".to_string(),
            agent_id: None,
            episode_id: "e".to_string(),
            memory_id: "m".to_string(),
            layer: mk_core::types::MemoryLayer::Project,
            operation: mk_core::types::MemoryOperation::Retrieve,
            reward: None,
            query_text: None,
            reasoning: None,
            created_at: at,
        }
    }

    /// Store whose purge fails for one tenant.
    struct FlakyRetention {
        inner: storage::trajectory_store::InMemoryTrajectoryStore,
        failing_tenant: String,
    }

    #[async_trait::async_trait]
    impl storage::trajectory_store::TrajectoryRetention for FlakyRetention {
        async fn purge_older_than(
            &self,
            ctx: &mk_core::types::TenantContext,
            cutoff: i64,
        ) -> Result<u64, storage::trajectory_store::TrajectoryError> {
            if ctx.tenant_id.as_str() == self.failing_tenant {
                return Err(storage::trajectory_store::TrajectoryError::InvalidRecord(
                    "boom".to_string(),
                ));
            }
            self.inner.purge_older_than(ctx, cutoff).await
        }
    }

    #[tokio::test]
    async fn trajectory_purge_deletes_events_older_than_the_retention_window() {
        use storage::trajectory_store::{InMemoryTrajectoryStore, TrajectoryStore};
        let now = 1_800_000_000_i64;
        let day = 86_400_i64;
        let store = InMemoryTrajectoryStore::new();
        for tenant in ["t1", "t2"] {
            let ctx = memory::consolidation::system_context(tenant).expect("ctx");
            for age_days in [10, 89, 91, 200] {
                store
                    .record(&ctx, trajectory_at(tenant, now - age_days * day))
                    .await
                    .expect("record");
            }
        }
        let tenants = FixedTenantList(vec!["t1".to_string(), "t2".to_string()]);
        let deleted = purge_trajectory_events(&tenants, &store, 90, now).await;
        assert_eq!(deleted, 4, "the 91 and 200 day old events of both tenants");
        for tenant in ["t1", "t2"] {
            let ctx = memory::consolidation::system_context(tenant).expect("ctx");
            assert_eq!(store.operation_count(&ctx).await.expect("count"), 2);
        }
    }

    #[tokio::test]
    async fn trajectory_purge_continues_after_a_failing_tenant() {
        use storage::trajectory_store::TrajectoryStore;
        let now = 1_800_000_000_i64;
        let store = FlakyRetention {
            inner: storage::trajectory_store::InMemoryTrajectoryStore::new(),
            failing_tenant: "t-bad".to_string(),
        };
        for tenant in ["t-bad", "t-ok"] {
            let ctx = memory::consolidation::system_context(tenant).expect("ctx");
            store
                .inner
                .record(&ctx, trajectory_at(tenant, now - 200 * 86_400))
                .await
                .expect("record");
        }
        let tenants = FixedTenantList(vec!["t-bad".to_string(), "t-ok".to_string()]);
        assert_eq!(purge_trajectory_events(&tenants, &store, 90, now).await, 1);
    }

    #[tokio::test]
    async fn trajectory_purge_without_a_tenant_list_deletes_nothing() {
        let store = storage::trajectory_store::InMemoryTrajectoryStore::new();
        assert_eq!(
            purge_trajectory_events(&BrokenTenantList, &store, 90, 1_800_000_000).await,
            0
        );
    }
}
