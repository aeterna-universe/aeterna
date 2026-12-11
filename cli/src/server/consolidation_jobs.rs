//! Scheduling of the sleep-consolidation jobs (change `add-sleep-consolidation`,
//! design D1 and D7).
//!
//! The three jobs (hindsight replay, compaction, reward proposals) call LLMs
//! and open pull requests, so they are **only** scheduled through the
//! lock-required lifecycle spawner: without the Redis lock a job body never
//! runs (the skip is logged and counted). The tenant cursor has no lease of
//! its own and relies on that lock to have a single writer.
//!
//! Everything that touches a service is injected through [`ConsolidationDeps`]
//! so the wiring is testable with in-memory stores; [`ConsolidationDeps::from_state`]
//! builds the Postgres-backed set.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use memory::consolidation::compaction::CompactionJob;
use memory::consolidation::proposals::{
    GitProposalSinkResolver, ProposalCandidateSource, ProposalSinkResolver,
    ProviderProposalCandidateSource, RewardProposalJob,
};
use memory::consolidation::replay::{HindsightNoteSink, HindsightReplayJob, PgHindsightNoteSink};
use memory::consolidation::{
    ConsolidationConfig, ConsolidationJob, JobDeadline, JobReport, TenantLlmResolver, run_job,
};
use memory::manager::MemoryManager;
use storage::consolidation_store::{
    CompactionStore, ConsolidationCursor, ConsolidationLedger, PgCompactionStore,
    PgConsolidationCursor, PgConsolidationLedger,
};
use storage::graph_link_queue::{LlmJobBudget, PgGraphLinkQueue};
use storage::tenant_store::TenantStore;
use storage::trajectory_store::{PgTrajectoryStore, TrajectoryStore};
use tokio::sync::watch;

use super::AppState;
use super::lifecycle::{TaskLock, spawn_required_lock_task};

/// Lock and metric name of the hindsight replay task.
pub const HINDSIGHT_REPLAY_TASK: &str = "hindsight_replay";
/// Lock and metric name of the compaction task.
pub const COMPACTION_TASK: &str = "memory_compaction";
/// Lock and metric name of the reward proposal task.
pub const REWARD_PROPOSAL_TASK: &str = "reward_proposal_drafting";
/// Counter of runs that stopped because their deadline passed.
pub const DEADLINE_HIT_COUNTER: &str = "lifecycle_task_deadline_hit_total";

/// Branch the reward proposal pull requests target unless
/// `AETERNA_REWARD_PROPOSAL_BASE_BRANCH` says otherwise.
const DEFAULT_PROPOSAL_BASE_BRANCH: &str = "main";

/// Lists the tenants a job runs for.
#[async_trait]
pub trait TenantLister: Send + Sync {
    async fn tenant_ids(&self) -> anyhow::Result<Vec<String>>;
}

/// Active tenants from the tenant store.
pub struct PgTenantLister {
    store: Arc<TenantStore>,
}

impl PgTenantLister {
    #[must_use]
    pub fn new(store: Arc<TenantStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TenantLister for PgTenantLister {
    async fn tenant_ids(&self) -> anyhow::Result<Vec<String>> {
        use anyhow::Context as _;
        let tenants = self
            .store
            .list_tenants(false)
            .await
            .context("failed to list tenants")?;
        Ok(tenants
            .into_iter()
            .map(|t| t.id.as_str().to_string())
            .collect())
    }
}

/// Every service the three jobs need.
#[derive(Clone)]
pub struct ConsolidationDeps {
    pub memory: Arc<MemoryManager>,
    pub trajectories: Arc<dyn TrajectoryStore>,
    pub ledger: Arc<dyn ConsolidationLedger>,
    pub compaction_store: Arc<dyn CompactionStore>,
    pub cursor: Arc<dyn ConsolidationCursor>,
    pub budget: Arc<dyn LlmJobBudget>,
    pub llm: Arc<dyn TenantLlmResolver>,
    pub note_sink: Arc<dyn HindsightNoteSink>,
    pub candidates: Arc<dyn ProposalCandidateSource>,
    pub proposal_sinks: Arc<dyn ProposalSinkResolver>,
    pub tenants: Arc<dyn TenantLister>,
}

impl ConsolidationDeps {
    /// The Postgres-backed set, shared by every replica.
    #[must_use]
    pub fn from_state(state: &AppState) -> Self {
        let base_branch = std::env::var("AETERNA_REWARD_PROPOSAL_BASE_BRANCH")
            .ok()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| DEFAULT_PROPOSAL_BASE_BRANCH.to_string());
        Self {
            memory: state.memory_manager.clone(),
            trajectories: Arc::new(PgTrajectoryStore::new(state.postgres.clone())),
            ledger: Arc::new(PgConsolidationLedger::new(state.postgres.clone())),
            compaction_store: Arc::new(PgCompactionStore::new(state.postgres.clone())),
            cursor: Arc::new(PgConsolidationCursor::new(state.postgres.pool().clone())),
            budget: Arc::new(PgGraphLinkQueue::new(state.postgres.pool().clone())),
            llm: state.provider_registry.clone(),
            note_sink: Arc::new(PgHindsightNoteSink::new(state.postgres.clone())),
            // Provider-backed: rewards update the provider's importance, not
            // `memory_entries.importance_score`.
            candidates: Arc::new(ProviderProposalCandidateSource::new(
                state.memory_manager.clone(),
            )),
            proposal_sinks: Arc::new(GitProposalSinkResolver::new(
                state.tenant_repo_resolver.clone(),
                base_branch,
            )),
            tenants: Arc::new(PgTenantLister::new(state.tenant_store.clone())),
        }
    }
}

/// A job together with its schedule.
#[derive(Clone)]
pub struct ScheduledJob {
    /// Lock name and metric label.
    pub name: &'static str,
    pub interval: Duration,
    pub job: Arc<dyn ConsolidationJob>,
}

/// Names of the tasks enabled by `config`: the master switch
/// (`AETERNA_CONSOLIDATION_ENABLED`) and the per-job flags.
#[must_use]
pub fn enabled_task_names(config: &ConsolidationConfig) -> Vec<&'static str> {
    if !config.enabled {
        return Vec::new();
    }
    let mut names = Vec::new();
    if config.replay.enabled {
        names.push(HINDSIGHT_REPLAY_TASK);
    }
    if config.compaction.enabled {
        names.push(COMPACTION_TASK);
    }
    if config.proposal.enabled {
        names.push(REWARD_PROPOSAL_TASK);
    }
    names
}

/// Build the enabled jobs. `owner` is the ledger lease owner (the pod id).
#[must_use]
pub fn build_jobs(
    deps: &ConsolidationDeps,
    config: &ConsolidationConfig,
    owner: &str,
) -> Vec<ScheduledJob> {
    let mut jobs = Vec::new();
    for name in enabled_task_names(config) {
        let scheduled = match name {
            HINDSIGHT_REPLAY_TASK => ScheduledJob {
                name,
                interval: config.replay.interval,
                job: Arc::new(
                    HindsightReplayJob::new(
                        deps.memory.clone(),
                        deps.trajectories.clone(),
                        deps.ledger.clone(),
                        deps.budget.clone(),
                        deps.note_sink.clone(),
                        deps.llm.clone(),
                        config,
                    )
                    .with_owner(owner),
                ),
            },
            COMPACTION_TASK => ScheduledJob {
                name,
                interval: config.compaction.interval,
                job: Arc::new(
                    CompactionJob::new(
                        deps.memory.clone(),
                        deps.trajectories.clone(),
                        deps.ledger.clone(),
                        deps.compaction_store.clone(),
                        deps.budget.clone(),
                        deps.llm.clone(),
                        config,
                    )
                    .with_owner(owner),
                ),
            },
            _ => ScheduledJob {
                name,
                interval: config.proposal.interval,
                job: Arc::new(
                    RewardProposalJob::new(
                        deps.candidates.clone(),
                        deps.trajectories.clone(),
                        deps.ledger.clone(),
                        deps.proposal_sinks.clone(),
                        config,
                    )
                    .with_owner(owner),
                ),
            },
        };
        jobs.push(scheduled);
    }
    jobs
}

/// One scheduled run: list the tenants, then drive the job across them in
/// cursor order until `deadline`. A tenant that fails is counted and skipped
/// by [`run_job`]; it never stops the others. Returns `None` when the tenant
/// list could not be read.
pub async fn run_scheduled_job(
    scheduled: &ScheduledJob,
    tenants: &dyn TenantLister,
    cursor: &dyn ConsolidationCursor,
    deadline: JobDeadline,
) -> Option<JobReport> {
    let tenant_ids = match tenants.tenant_ids().await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(task = scheduled.name, error = %e, "consolidation run aborted: cannot list tenants");
            return None;
        }
    };
    let report = run_job(scheduled.job.as_ref(), tenant_ids, cursor, deadline).await;
    if report.deadline_hit {
        metrics::counter!(DEADLINE_HIT_COUNTER, "task" => scheduled.name).increment(1);
    }
    tracing::info!(
        task = scheduled.name,
        tenants_visited = report.tenants_visited,
        tenants_failed = report.tenants_failed,
        items_done = report.items_done,
        items_skipped = report.items_skipped,
        items_failed = report.items_failed,
        budget_exhausted_tenants = report.budget_exhausted_tenants,
        deadline_hit = report.deadline_hit,
        "consolidation run finished"
    );
    Some(report)
}

/// Register the enabled jobs with the lock-required spawner. Returns how many
/// job bodies are scheduled; with `lock = None` (no Redis) that is always 0:
/// the tasks only count skipped ticks and never run.
pub(crate) fn register(
    shutdown_rx: &watch::Receiver<bool>,
    lock: Option<Arc<dyn TaskLock>>,
    holder: &str,
    deps: &ConsolidationDeps,
    config: &ConsolidationConfig,
) -> usize {
    let mut scheduled_count = 0;
    for scheduled in build_jobs(deps, config, holder) {
        let tenants = deps.tenants.clone();
        let cursor = deps.cursor.clone();
        let name = scheduled.name;
        let interval = scheduled.interval;
        let scheduled = Arc::new(scheduled);
        let scheduled_here = spawn_required_lock_task(
            name,
            interval,
            config.deadline_fraction,
            shutdown_rx.clone(),
            lock.clone(),
            holder.to_string(),
            move |deadline| {
                let scheduled = scheduled.clone();
                let tenants = tenants.clone();
                let cursor = cursor.clone();
                async move {
                    run_scheduled_job(&scheduled, tenants.as_ref(), cursor.as_ref(), deadline)
                        .await;
                }
            },
        );
        scheduled_count += usize::from(scheduled_here);
    }
    scheduled_count
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory::consolidation::proposals::{ProposalCandidate, ProposalSink};
    use memory::consolidation::{ConsolidationError, DynLlm};
    use mk_core::types::{
        MemoryLayer, MemoryOperation, RewardSignal, RewardType, TenantContext, TenantId,
    };
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use storage::consolidation_store::{
        InMemoryCompactionStore, InMemoryConsolidationCursor, InMemoryConsolidationLedger, JobKind,
    };
    use storage::graph_link_queue::InMemoryGraphLinkQueue;
    use storage::trajectory_store::{InMemoryTrajectoryStore, TrajectoryRecord};

    const NOW: i64 = 1_800_000_000;

    struct NoLlm;

    #[async_trait]
    impl TenantLlmResolver for NoLlm {
        async fn resolve_llm(&self, _tenant_id: &TenantId) -> Option<Arc<DynLlm>> {
            None
        }
    }

    struct NoNotes;

    #[async_trait]
    impl HindsightNoteSink for NoNotes {
        async fn upsert_signature(
            &self,
            _: &TenantContext,
            _: &str,
            _: &mk_core::types::ErrorSignature,
        ) -> Result<(), ConsolidationError> {
            Ok(())
        }
        async fn upsert_note(
            &self,
            _: &TenantContext,
            _: &str,
            _: &mk_core::types::HindsightNote,
        ) -> Result<(), ConsolidationError> {
            Ok(())
        }
    }

    /// Candidate source that fails for tenants listed in `failing` and offers
    /// one candidate to every other tenant. Records the tenants it saw.
    struct Candidates {
        failing: BTreeSet<String>,
        seen: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ProposalCandidateSource for Candidates {
        async fn candidates(
            &self,
            ctx: &TenantContext,
            _min_importance: f32,
            _limit: usize,
        ) -> Result<Vec<ProposalCandidate>, ConsolidationError> {
            let tenant = ctx.tenant_id.as_str().to_string();
            self.seen.lock().expect("seen").push(tenant.clone());
            if self.failing.contains(&tenant) {
                return Err(ConsolidationError::Memory("boom".to_string()));
            }
            Ok(vec![ProposalCandidate {
                memory_id: "mem-1".to_string(),
                content: "always run the linter".to_string(),
                layer: MemoryLayer::Team,
                importance: 0.95,
                owner: std::collections::BTreeMap::from([(
                    "team_id".to_string(),
                    "team-1".to_string(),
                )]),
            }])
        }
    }

    struct RecordingSink {
        proposed_for: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ProposalSink for RecordingSink {
        async fn propose_on_branch(
            &self,
            branch: &str,
            tenant_id: &str,
            _layer: &str,
            path: &str,
            _content: &str,
            _message: &str,
        ) -> Result<knowledge::pr_proposal_storage::ProposalInfo, ConsolidationError> {
            self.proposed_for
                .lock()
                .expect("proposed")
                .push(tenant_id.to_string());
            Ok(knowledge::pr_proposal_storage::ProposalInfo {
                branch_name: branch.to_string(),
                file_path: path.to_string(),
            })
        }
        async fn submit_once(
            &self,
            _proposal: &knowledge::pr_proposal_storage::ProposalInfo,
            _title: &str,
            _description: &str,
        ) -> Result<u64, ConsolidationError> {
            Ok(7)
        }
    }

    struct Sinks(Arc<RecordingSink>);

    #[async_trait]
    impl ProposalSinkResolver for Sinks {
        async fn resolve(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Option<Arc<dyn ProposalSink>>, ConsolidationError> {
            Ok(Some(self.0.clone() as Arc<dyn ProposalSink>))
        }
    }

    struct FixedTenants(Vec<String>);

    #[async_trait]
    impl TenantLister for FixedTenants {
        async fn tenant_ids(&self) -> anyhow::Result<Vec<String>> {
            Ok(self.0.clone())
        }
    }

    struct FailingTenants;

    #[async_trait]
    impl TenantLister for FailingTenants {
        async fn tenant_ids(&self) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("database unavailable")
        }
    }

    struct TestDeps {
        deps: ConsolidationDeps,
        candidates: Arc<Candidates>,
        sink: Arc<RecordingSink>,
        cursor: Arc<InMemoryConsolidationCursor>,
    }

    async fn test_deps(tenants: &[&str], failing: &[&str]) -> TestDeps {
        let trajectories = Arc::new(InMemoryTrajectoryStore::new());
        for tenant in tenants {
            let ctx = memory::consolidation::system_context(tenant).expect("ctx");
            for i in 0..3 {
                trajectories
                    .record(
                        &ctx,
                        TrajectoryRecord {
                            tenant_id: (*tenant).to_string(),
                            user_id: "u".to_string(),
                            agent_id: None,
                            episode_id: format!("e{i}"),
                            memory_id: "mem-1".to_string(),
                            layer: MemoryLayer::Team,
                            operation: MemoryOperation::Retrieve,
                            reward: Some(RewardSignal {
                                reward_type: RewardType::Helpful,
                                score: 0.9,
                                reasoning: Some("worked".to_string()),
                                agent_id: None,
                                timestamp: NOW - 100,
                            }),
                            query_text: None,
                            reasoning: Some("worked".to_string()),
                            created_at: chrono::Utc::now().timestamp() - 100,
                        },
                    )
                    .await
                    .expect("record");
            }
        }
        let candidates = Arc::new(Candidates {
            failing: failing.iter().map(|s| (*s).to_string()).collect(),
            seen: Mutex::new(Vec::new()),
        });
        let sink = Arc::new(RecordingSink {
            proposed_for: Mutex::new(Vec::new()),
        });
        let cursor = Arc::new(InMemoryConsolidationCursor::new());
        let deps = ConsolidationDeps {
            memory: Arc::new(MemoryManager::new()),
            trajectories,
            ledger: Arc::new(InMemoryConsolidationLedger::new()),
            compaction_store: Arc::new(InMemoryCompactionStore::new()),
            cursor: cursor.clone(),
            budget: Arc::new(InMemoryGraphLinkQueue::new()),
            llm: Arc::new(NoLlm),
            note_sink: Arc::new(NoNotes),
            candidates: candidates.clone(),
            proposal_sinks: Arc::new(Sinks(sink.clone())),
            tenants: Arc::new(FixedTenants(
                tenants.iter().map(|s| (*s).to_string()).collect(),
            )),
        };
        TestDeps {
            deps,
            candidates,
            sink,
            cursor,
        }
    }

    fn config(master: bool, replay: bool, compaction: bool, proposal: bool) -> ConsolidationConfig {
        let mut c = ConsolidationConfig::default();
        c.enabled = master;
        c.replay.enabled = replay;
        c.compaction.enabled = compaction;
        c.proposal.enabled = proposal;
        c
    }

    fn job_of(jobs: &[ScheduledJob], name: &str) -> ScheduledJob {
        jobs.iter()
            .find(|j| j.name == name)
            .expect("job built")
            .clone()
    }

    // ----- 4.2 ---------------------------------------------------------------

    #[tokio::test]
    async fn one_failing_tenant_does_not_stop_the_others() {
        let t = test_deps(&["t-a", "t-bad", "t-c"], &["t-bad"]).await;
        let jobs = build_jobs(&t.deps, &config(true, true, true, true), "pod-test");
        let proposal = job_of(&jobs, REWARD_PROPOSAL_TASK);

        let report = run_scheduled_job(
            &proposal,
            t.deps.tenants.as_ref(),
            t.deps.cursor.as_ref(),
            JobDeadline::after(Duration::from_mins(1)),
        )
        .await
        .expect("report");

        assert_eq!(report.tenants_visited, 3);
        assert_eq!(report.tenants_failed, 1);
        assert_eq!(report.items_done, 2, "both healthy tenants got a proposal");
        let seen: BTreeSet<_> = t
            .candidates
            .seen
            .lock()
            .expect("seen")
            .iter()
            .cloned()
            .collect();
        assert_eq!(seen.len(), 3, "the tenant after the failing one still ran");
        let mut proposed = t.sink.proposed_for.lock().expect("proposed").clone();
        proposed.sort();
        assert_eq!(proposed, vec!["t-a".to_string(), "t-c".to_string()]);
        assert_eq!(
            t.cursor.last_tenant(JobKind::RewardProposal).as_deref(),
            Some("t-c"),
            "the cursor moved past the failed tenant"
        );
    }

    #[tokio::test]
    async fn unreadable_tenant_list_aborts_the_run_without_touching_the_cursor() {
        let t = test_deps(&["t-a"], &[]).await;
        let jobs = build_jobs(&t.deps, &config(true, true, true, true), "pod-test");
        let proposal = job_of(&jobs, REWARD_PROPOSAL_TASK);
        let report = run_scheduled_job(
            &proposal,
            &FailingTenants,
            t.deps.cursor.as_ref(),
            JobDeadline::after(Duration::from_mins(1)),
        )
        .await;
        assert!(report.is_none());
        assert!(t.cursor.last_tenant(JobKind::RewardProposal).is_none());
    }

    #[tokio::test]
    async fn expired_deadline_stops_before_the_first_tenant_and_counts() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let t = test_deps(&["t-a", "t-b"], &[]).await;
        let jobs = build_jobs(&t.deps, &config(true, true, true, true), "pod-test");
        let proposal = job_of(&jobs, REWARD_PROPOSAL_TASK);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let report = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            run_scheduled_job(
                &proposal,
                t.deps.tenants.as_ref(),
                t.deps.cursor.as_ref(),
                JobDeadline::at(std::time::Instant::now()),
            )
            .await
            .expect("report")
        };
        assert!(report.deadline_hit);
        assert_eq!(report.tenants_visited, 0);
        let hits: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, _, _, _)| k.key().name() == DEADLINE_HIT_COUNTER)
            .map(|(_, _, _, v)| match v {
                DebugValue::Counter(c) => c,
                _ => 0,
            })
            .sum();
        assert_eq!(hits, 1);
    }

    // ----- 4.3 ---------------------------------------------------------------

    #[test]
    fn task_names_follow_the_master_switch_and_per_job_flags() {
        assert!(enabled_task_names(&config(false, true, true, true)).is_empty());
        assert_eq!(
            enabled_task_names(&config(true, true, true, true)),
            vec![HINDSIGHT_REPLAY_TASK, COMPACTION_TASK, REWARD_PROPOSAL_TASK]
        );
        assert_eq!(
            enabled_task_names(&config(true, false, true, false)),
            vec![COMPACTION_TASK]
        );
        assert!(enabled_task_names(&config(true, false, false, false)).is_empty());
    }

    #[test]
    fn default_environment_schedules_nothing() {
        // AETERNA_CONSOLIDATION_ENABLED defaults to false.
        let defaults = ConsolidationConfig::from_lookup(&|_| None);
        assert!(!defaults.enabled);
        assert!(enabled_task_names(&defaults).is_empty());
        let on = ConsolidationConfig::from_lookup(&|k| {
            (k == "AETERNA_CONSOLIDATION_ENABLED").then(|| "true".to_string())
        });
        assert_eq!(enabled_task_names(&on).len(), 3);
    }

    #[tokio::test]
    async fn build_jobs_builds_only_enabled_jobs_with_their_intervals() {
        let t = test_deps(&[], &[]).await;
        let mut cfg = config(true, true, false, true);
        cfg.replay.interval = Duration::from_secs(111);
        cfg.proposal.interval = Duration::from_secs(333);
        let jobs = build_jobs(&t.deps, &cfg, "pod-test");
        let names: Vec<_> = jobs.iter().map(|j| j.name).collect();
        assert_eq!(names, vec![HINDSIGHT_REPLAY_TASK, REWARD_PROPOSAL_TASK]);
        assert_eq!(jobs[0].interval, Duration::from_secs(111));
        assert_eq!(jobs[1].interval, Duration::from_secs(333));
        assert_eq!(jobs[0].job.kind(), JobKind::HindsightReplay);
        assert_eq!(jobs[1].job.kind(), JobKind::RewardProposal);
    }

    struct AlwaysFreeLock;

    #[async_trait]
    impl TaskLock for AlwaysFreeLock {
        async fn try_acquire(
            &self,
            _name: &str,
            _holder: &str,
            _ttl: Duration,
        ) -> super::super::lifecycle::LockOutcome {
            super::super::lifecycle::LockOutcome::Acquired
        }
    }

    #[tokio::test]
    async fn registration_count_follows_the_flags() {
        let t = test_deps(&[], &[]).await;
        let (_tx, rx) = watch::channel(false);
        let lock: Arc<dyn TaskLock> = Arc::new(AlwaysFreeLock);
        for (cfg, expected) in [
            (config(false, true, true, true), 0),
            (config(true, true, true, true), 3),
            (config(true, true, false, true), 2),
            (config(true, false, false, true), 1),
            (config(true, false, false, false), 0),
        ] {
            let n = register(&rx, Some(lock.clone()), "pod-test", &t.deps, &cfg);
            assert_eq!(n, expected);
        }
    }

    #[tokio::test]
    async fn registration_without_a_lock_schedules_nothing() {
        let t = test_deps(&["t-a"], &[]).await;
        let (_tx, rx) = watch::channel(false);
        let mut cfg = config(true, true, true, true);
        cfg.proposal.interval = Duration::from_millis(20);
        let n = register(&rx, None, "pod-test", &t.deps, &cfg);
        assert_eq!(n, 0);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            t.candidates.seen.lock().expect("seen").is_empty(),
            "no job body may run without the Redis lock"
        );
    }

    #[tokio::test]
    async fn registered_job_runs_through_the_lock_and_proposes() {
        let t = test_deps(&["t-a"], &[]).await;
        let (_tx, rx) = watch::channel(false);
        let lock: Arc<dyn TaskLock> = Arc::new(AlwaysFreeLock);
        let mut cfg = config(true, false, false, true);
        cfg.proposal.interval = Duration::from_millis(30);
        assert_eq!(register(&rx, Some(lock), "pod-test", &t.deps, &cfg), 1);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!t.sink.proposed_for.lock().expect("proposed").is_empty());
    }
}
