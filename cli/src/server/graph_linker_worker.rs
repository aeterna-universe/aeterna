//! Asynchronous graph linker worker (OpenSpec `add-temporal-associative-graph`,
//! design D9/D10).
//!
//! The worker runs on **every** replica (it is not a singleton). Correctness
//! with N replicas comes from the queue (`FOR UPDATE SKIP LOCKED`-style
//! leases, per-tenant in-flight cap) and from routing every graph write
//! through the event log, so the worker refuses to start without event
//! sourcing unless the operator explicitly opts out
//! (`providers.graph.linker.require_event_sourcing = false`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use config::LinkerConfig;
use futures_util::future::join_all;
use memory::graph_linker::{
    GraphLinker, LinkerError, LlmLinkProposer, ManagerNeighbourSource, NoopBarrier,
    ProjectorBarrier, TenantLlmResolver,
};
use memory::manager::MemoryManager;
use mk_core::types::TenantContext;
use storage::graph_duckdb::DuckDbGraphStore;
use storage::graph_event_log::GraphEventStore;
use storage::graph_link_queue::{GraphLinkQueue, LlmJobBudget};
use storage::graph_projector::GraphProjector;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Gauge: `1` while this pod runs the worker, `0` when it refused to start.
pub const WORKER_ENABLED_GAUGE: &str = "graph_linker_worker_enabled";

/// How often the real barrier re-checks the projector position.
const BARRIER_POLL: Duration = Duration::from_millis(25);

/// Build the lease owner id `<hostname>:<pid>:<uuid>`. The uuid makes it
/// unique per process start, so a restarted pod never inherits its previous
/// incarnation's leases by accident.
#[must_use]
pub fn owner_id() -> String {
    format!(
        "{}:{}:{}",
        hostname(),
        std::process::id(),
        uuid::Uuid::new_v4()
    )
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
        })
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// Outcome of the refuse-to-start rule (design D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    /// Start with the event-log/projector barrier.
    RunWithBarrier,
    /// Start without a barrier (event sourcing off and explicitly not
    /// required: single-replica deployments only).
    RunWithoutBarrier,
    /// Do not start.
    Refuse,
}

/// Decide whether the worker may start.
///
/// Event sourcing on: always run, with the barrier. Off: refuse when the
/// config requires it (the default), otherwise run without a barrier.
#[must_use]
pub fn decide_start(config: &LinkerConfig, event_sourcing_enabled: bool) -> StartDecision {
    if event_sourcing_enabled {
        StartDecision::RunWithBarrier
    } else if config.require_event_sourcing {
        StartDecision::Refuse
    } else {
        StartDecision::RunWithoutBarrier
    }
}

/// [`ProjectorBarrier`] backed by the Postgres event log: waits until this
/// pod's projector has applied everything up to the log head read at call
/// time (design D10).
pub struct EventLogProjectorBarrier {
    event_log: Arc<dyn GraphEventStore>,
    projector: Arc<GraphProjector>,
}

impl EventLogProjectorBarrier {
    #[must_use]
    pub fn new(event_log: Arc<dyn GraphEventStore>, projector: Arc<GraphProjector>) -> Self {
        Self {
            event_log,
            projector,
        }
    }
}

#[async_trait]
impl ProjectorBarrier for EventLogProjectorBarrier {
    async fn wait_caught_up(
        &self,
        ctx: &TenantContext,
        timeout: Duration,
    ) -> Result<bool, LinkerError> {
        let tenant = ctx.tenant_id.as_str();
        // Idempotent: makes sure this pod projects the tenant at all, so a
        // tenant first seen through a link job is not stuck at "not running".
        self.projector.start_tenant(tenant.to_string());
        let head = self
            .event_log
            .head_seq(tenant)
            .await
            .map_err(|e| LinkerError::Graph(e.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let applied = self
                .projector
                .last_applied_seq(tenant)
                .map_err(|e| LinkerError::Graph(e.to_string()))?;
            if applied >= head {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(BARRIER_POLL).await;
        }
    }
}

/// Poll loop: claim, process with bounded concurrency, repeat.
pub struct GraphLinkerWorker {
    linker: Arc<GraphLinker>,
    queue: Arc<dyn GraphLinkQueue>,
    config: LinkerConfig,
    owner: String,
}

impl GraphLinkerWorker {
    #[must_use]
    pub fn new(
        linker: Arc<GraphLinker>,
        queue: Arc<dyn GraphLinkQueue>,
        config: LinkerConfig,
        owner: String,
    ) -> Self {
        Self {
            linker,
            queue,
            config,
            owner,
        }
    }

    /// Lease owner this worker claims with.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Run until `shutdown` turns `true` (or its sender is dropped). Jobs
    /// already claimed finish first; an unfinished lease would simply expire
    /// and be reclaimed by another replica.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let poll = Duration::from_millis(self.config.poll_interval_ms.max(1));
        let lease = Duration::from_secs(self.config.lease_secs);
        let concurrency = self.config.concurrency_per_pod.max(1) as usize;
        tracing::info!(owner = %self.owner, concurrency, "graph linker worker started");

        loop {
            if *shutdown.borrow() {
                break;
            }
            let claimed = self
                .queue
                .claim(
                    &self.owner,
                    lease,
                    concurrency,
                    self.config.max_inflight_per_tenant as usize,
                    self.config.max_attempts,
                )
                .await;
            let jobs = match claimed {
                Ok(jobs) => jobs,
                Err(e) => {
                    tracing::warn!(error = %e, "graph link claim failed");
                    Vec::new()
                }
            };

            if jobs.is_empty() {
                tokio::select! {
                    () = tokio::time::sleep(poll) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
                continue;
            }

            join_all(jobs.iter().map(|job| async {
                if let Err(e) = self
                    .linker
                    .run_job(self.queue.as_ref(), &self.owner, job)
                    .await
                {
                    // Queue failure while settling: the lease expires and the
                    // job is reclaimed (idempotent, design D10).
                    tracing::warn!(job_id = job.id, error = %e, "graph link job settle failed");
                }
            }))
            .await;
        }
        tracing::info!(owner = %self.owner, "graph linker worker stopped");
    }
}

/// Start the worker on this pod if the refuse-to-start rule allows it.
///
/// `event_sourcing` carries the event log and projector when
/// `providers.graph.event_sourcing_enabled` is on. Returns `None` (after
/// logging an error and setting the gauge to 0) when the worker refuses to
/// start.
pub fn spawn_graph_linker_worker<Q>(
    config: &LinkerConfig,
    event_sourcing: Option<(Arc<dyn GraphEventStore>, Arc<GraphProjector>)>,
    memory_manager: Arc<MemoryManager>,
    graph: Arc<DuckDbGraphStore>,
    queue: Arc<Q>,
    shutdown: watch::Receiver<bool>,
) -> Option<JoinHandle<()>>
where
    Q: GraphLinkQueue + LlmJobBudget + 'static,
{
    let barrier: Arc<dyn ProjectorBarrier> = match (
        decide_start(config, event_sourcing.is_some()),
        event_sourcing,
    ) {
        (StartDecision::Refuse, _) => {
            metrics::gauge!(WORKER_ENABLED_GAUGE).set(0.0);
            tracing::error!(
                "graph linker worker refuses to start: providers.graph.event_sourcing_enabled \
                     is false and providers.graph.linker.require_event_sourcing is true \
                     (graph writes would not converge across replicas)"
            );
            return None;
        }
        (StartDecision::RunWithBarrier, Some((log, projector))) => {
            Arc::new(EventLogProjectorBarrier::new(log, projector))
        }
        (StartDecision::RunWithBarrier, None) | (StartDecision::RunWithoutBarrier, _) => {
            tracing::warn!(
                "graph linker worker running without event sourcing; this is only safe with \
                     a single replica"
            );
            Arc::new(NoopBarrier)
        }
    };

    let resolver: Arc<dyn TenantLlmResolver> = memory_manager.clone();
    let linker = Arc::new(GraphLinker::new(
        Arc::new(LlmLinkProposer::new(resolver)),
        Arc::new(ManagerNeighbourSource::new(memory_manager)),
        graph,
        queue.clone(),
        barrier,
        config.clone(),
    ));
    metrics::gauge!(WORKER_ENABLED_GAUGE).set(1.0);
    let worker = GraphLinkerWorker::new(linker, queue, config.clone(), owner_id());
    Some(tokio::spawn(worker.run(shutdown)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory::graph_linker::{
        LinkCandidate, LinkDirection, MockLinkProposer, MockNeighbourSource, ProposedLink,
        StaticBarrier,
    };
    use mk_core::types::{MemoryLayer, TenantId, UserId};
    use storage::graph::EdgeRelation;
    use storage::graph_duckdb::DuckDbGraphConfig;
    use storage::graph_event_log::InMemoryGraphEventLog;
    use storage::graph_link_queue::{InMemoryGraphLinkQueue, JobStatus};
    use storage::graph_projector::ProjectorConfig;

    const TENANT: &str = "tenant-a";

    fn cand(id: &str, similarity: f32) -> LinkCandidate {
        LinkCandidate {
            memory_id: id.to_string(),
            layer: MemoryLayer::Project,
            content: format!("content of {id}"),
            similarity,
            created_at: 1_700_000_000,
            owner: [("project_id".to_string(), "p1".to_string())].into(),
        }
    }

    fn fast_config() -> LinkerConfig {
        LinkerConfig {
            enabled: true,
            poll_interval_ms: 10,
            concurrency_per_pod: 2,
            ..LinkerConfig::default()
        }
    }

    fn worker_with(queue: Arc<InMemoryGraphLinkQueue>, config: LinkerConfig) -> GraphLinkerWorker {
        let neighbours = MockNeighbourSource::new()
            .with_subject(cand("a", 1.0), vec![1.0])
            .with_neighbours("a", vec![cand("b", 0.9)]);
        let proposer = MockLinkProposer::new().with_link(
            "a",
            ProposedLink {
                target_id: "b".to_string(),
                relation: EdgeRelation::RelatedTo,
                direction: LinkDirection::SubjectToTarget,
                confidence: 0.9,
                rationale: "same topic".to_string(),
            },
        );
        let graph = Arc::new(DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store"));
        let linker = Arc::new(GraphLinker::new(
            Arc::new(proposer),
            Arc::new(neighbours),
            graph,
            queue.clone(),
            Arc::new(StaticBarrier(true)),
            config.clone(),
        ));
        GraphLinkerWorker::new(linker, queue, config, "test-owner".to_string())
    }

    async fn wait_until<F: Fn() -> bool>(cond: F) {
        for _ in 0..400 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached within 4s");
    }

    #[test]
    fn owner_id_has_host_pid_uuid_shape_and_is_unique() {
        let a = owner_id();
        let b = owner_id();
        assert_ne!(a, b);
        let pid = std::process::id().to_string();
        let parts: Vec<&str> = a.rsplitn(3, ':').collect();
        assert_eq!(parts.len(), 3, "owner id: {a}");
        assert!(uuid::Uuid::parse_str(parts[0]).is_ok(), "uuid part: {a}");
        assert_eq!(parts[1], pid);
        assert!(!parts[2].is_empty());
    }

    #[test]
    fn decide_start_follows_design_d10() {
        let mut cfg = LinkerConfig::default();
        assert!(
            cfg.require_event_sourcing,
            "default requires event sourcing"
        );
        assert_eq!(decide_start(&cfg, true), StartDecision::RunWithBarrier);
        assert_eq!(decide_start(&cfg, false), StartDecision::Refuse);
        cfg.require_event_sourcing = false;
        assert_eq!(decide_start(&cfg, false), StartDecision::RunWithoutBarrier);
        assert_eq!(decide_start(&cfg, true), StartDecision::RunWithBarrier);
    }

    #[tokio::test]
    async fn refuses_to_start_when_event_sourcing_is_off_and_required() {
        let (_tx, rx) = watch::channel(false);
        let handle = spawn_graph_linker_worker(
            &LinkerConfig::default(),
            None,
            Arc::new(MemoryManager::new()),
            Arc::new(DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store")),
            Arc::new(InMemoryGraphLinkQueue::new()),
            rx,
        );
        assert!(handle.is_none(), "worker must not start");
    }

    #[tokio::test]
    async fn starts_without_event_sourcing_only_when_not_required() {
        let (tx, rx) = watch::channel(false);
        let cfg = LinkerConfig {
            require_event_sourcing: false,
            ..fast_config()
        };
        let handle = spawn_graph_linker_worker(
            &cfg,
            None,
            Arc::new(MemoryManager::new()),
            Arc::new(DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store")),
            Arc::new(InMemoryGraphLinkQueue::new()),
            rx,
        )
        .expect("worker starts when event sourcing is not required");
        tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("stops")
            .expect("join");
    }

    #[tokio::test]
    async fn worker_processes_queued_jobs_and_settles_them() {
        let queue = Arc::new(InMemoryGraphLinkQueue::new());
        for id in ["a", "missing-1", "missing-2"] {
            queue
                .enqueue(
                    TENANT,
                    id,
                    MemoryLayer::Project,
                    &std::collections::BTreeMap::new(),
                )
                .await
                .expect("enqueue");
        }
        let worker = worker_with(queue.clone(), fast_config());
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(worker.run(rx));

        wait_until(|| {
            (1..=3).all(|id| {
                queue.get(id).is_some_and(|j| {
                    j.status != JobStatus::Pending && j.status != JobStatus::Leased
                })
            })
        })
        .await;

        let status = |id| queue.get(id).expect("job").status;
        assert_eq!(status(1), JobStatus::Done, "linked memory is done");
        assert_eq!(status(2), JobStatus::Skipped, "missing memory is skipped");
        assert_eq!(status(3), JobStatus::Skipped);

        tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("stops")
            .expect("join");
    }

    #[tokio::test]
    async fn worker_stops_promptly_on_shutdown_even_with_a_long_poll_interval() {
        let queue = Arc::new(InMemoryGraphLinkQueue::new());
        let cfg = LinkerConfig {
            poll_interval_ms: 60_000,
            ..fast_config()
        };
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(worker_with(queue, cfg).run(rx));
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("worker must stop without waiting for the poll interval")
            .expect("join");
    }

    #[tokio::test]
    async fn worker_does_not_start_when_already_shut_down() {
        let queue = Arc::new(InMemoryGraphLinkQueue::new());
        queue
            .enqueue(
                TENANT,
                "a",
                MemoryLayer::Project,
                &std::collections::BTreeMap::new(),
            )
            .await
            .expect("enqueue");
        let (_tx, rx) = watch::channel(true);
        worker_with(queue.clone(), fast_config()).run(rx).await;
        assert_eq!(
            queue.get(1).expect("job").status,
            JobStatus::Pending,
            "no job may be claimed after shutdown"
        );
    }

    fn tenant_ctx() -> TenantContext {
        TenantContext::new(
            TenantId::new(TENANT.to_string()).expect("tenant"),
            UserId::new("system:graph-linker".to_string()).expect("user"),
        )
    }

    fn projector_for(log: Arc<InMemoryGraphEventLog>, poll: Duration) -> Arc<GraphProjector> {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store");
        Arc::new(
            GraphProjector::new(
                log,
                store.db_handle(),
                ProjectorConfig {
                    poll_interval: poll,
                    ..ProjectorConfig::default()
                },
            )
            .expect("projector"),
        )
    }

    #[tokio::test]
    async fn barrier_is_immediately_true_for_an_empty_log() {
        let log = Arc::new(InMemoryGraphEventLog::new());
        let barrier = EventLogProjectorBarrier::new(
            log.clone(),
            projector_for(log, Duration::from_millis(10)),
        );
        assert!(
            barrier
                .wait_caught_up(&tenant_ctx(), Duration::from_millis(200))
                .await
                .expect("barrier")
        );
    }

    #[tokio::test]
    async fn barrier_waits_for_the_projector_to_apply_the_log_head() {
        let log = Arc::new(InMemoryGraphEventLog::new());
        log.append(TENANT, "unknown_kind", serde_json::json!({}))
            .await
            .expect("append");
        let barrier = EventLogProjectorBarrier::new(
            log.clone(),
            projector_for(log, Duration::from_millis(10)),
        );
        let started = Instant::now();
        assert!(
            barrier
                .wait_caught_up(&tenant_ctx(), Duration::from_secs(5))
                .await
                .expect("barrier"),
            "projector applies the event, so the barrier releases"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn barrier_times_out_when_the_projector_lags() {
        let log = Arc::new(InMemoryGraphEventLog::new());
        log.append(TENANT, "unknown_kind", serde_json::json!({}))
            .await
            .expect("append");
        // The projector tails once at start, then sleeps a full hour
        // before its next poll. Let it apply the first event, then append
        // a second one it will not see in time.
        let projector = projector_for(log.clone(), Duration::from_hours(1));
        projector.start_tenant(TENANT.to_string());
        let started = Instant::now();
        while projector.last_applied_seq(TENANT).expect("seq") < 1 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "first tail did not run"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        log.append(TENANT, "unknown_kind", serde_json::json!({}))
            .await
            .expect("append");
        let barrier = EventLogProjectorBarrier::new(log.clone(), projector);
        assert!(
            !barrier
                .wait_caught_up(&tenant_ctx(), Duration::from_millis(100))
                .await
                .expect("barrier"),
            "a lagging projector must time out, not report caught up"
        );
    }
}
