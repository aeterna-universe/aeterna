//! `hindsight_replay` job (design D3): failed, closed episodes become a
//! hindsight note (with its error signature) and one corrective memory.
//!
//! Per episode, in this order:
//! 1. claim it in the ledger (`try_begin`); terminal or leased subjects are
//!    skipped,
//! 2. resolve the tenant's LLM; none → ledger `skipped`
//!    (`llm_not_configured`), never retried,
//! 3. build the request ([`request_from_episode`]); no negative reward →
//!    ledger `skipped`,
//! 4. consume one budget unit; exhausted → the ledger row is deleted
//!    (`abandon`) and the tenant stops for this run, so the episode stays
//!    eligible,
//! 5. generate the note; upsert the signature and the note under
//!    deterministic ids; write the corrective memory under a deterministic id
//!    (the provider overwrites on retry),
//! 6. ledger `done` with `result_ref` = corrective memory id.
//!
//! An error in step 5 sets the row to `failed`; later runs retry it until the
//! ledger marks it `dead` after [`super::MAX_ATTEMPTS`]. A crash leaves the
//! row `running`; once its lease expires the next run redoes the episode and
//! every write converges on the same ids.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use knowledge::context_architect::LlmServiceClient;
use knowledge::hindsight::{
    HindsightNoteGenerator, HindsightNoteGeneratorConfig, corrective_memory_id, replay_note_id,
    replay_signature_id, request_from_episode,
};
use mk_core::types::{ErrorSignature, HindsightNote, MemoryEntry, MemoryLayer, TenantContext};
use storage::consolidation_store::{BeginOutcome, ConsolidationLedger, JobKind, LedgerStatus};
use storage::graph_link_queue::LlmJobBudget;
use storage::postgres::PostgresBackend;

use super::{
    Clock, ConsolidationConfig, ConsolidationError, ConsolidationJob, JobDeadline, MAX_ATTEMPTS,
    ReplayConfig, TenantLlmResolver, TenantReport, count_item, default_owner, system_clock,
};
use crate::manager::MemoryManager;
use crate::trajectory::{FailedEpisodeQuery, TrajectoryRecord, TrajectoryStore};

/// Budget key of this job in `llm_job_budget`.
pub const REPLAY_BUDGET_KIND: &str = "hindsight_replay";
/// `metadata.kind` of a corrective memory.
pub const CORRECTIVE_KIND: &str = "corrective";
/// Importance of a new corrective memory.
pub const CORRECTIVE_IMPORTANCE: f32 = 0.6;
/// Ledger error of an episode skipped because the tenant has no LLM.
pub const LLM_NOT_CONFIGURED: &str = "llm_not_configured";

/// Destination of replay notes. Both writes must be idempotent for the same
/// id: a retry after a crash calls them again. `ctx` is the episode's
/// owner: the derived text is stamped with its user, so a data-subject
/// erasure finds it.
#[async_trait]
pub trait HindsightNoteSink: Send + Sync {
    /// Insert or update the error signature `signature_id`.
    async fn upsert_signature(
        &self,
        ctx: &TenantContext,
        signature_id: &str,
        signature: &ErrorSignature,
    ) -> Result<(), ConsolidationError>;

    /// Insert or update `note` (its id is deterministic), linked to
    /// `signature_id`.
    async fn upsert_note(
        &self,
        ctx: &TenantContext,
        signature_id: &str,
        note: &HindsightNote,
    ) -> Result<(), ConsolidationError>;
}

/// [`HindsightNoteSink`] over the `error_signatures` and `hindsight_notes`
/// tables, inside [`PostgresBackend::with_tenant_context`].
///
/// It does not call `PostgresBackend::create_error_signature` /
/// `create_hindsight_note`: those insert a random signature id, store the
/// error *type* as `error_signature_id` and fail on a second insert of the
/// same note id, so a retry would duplicate or fail. This sink upserts by
/// the deterministic ids instead (`ON CONFLICT (id) DO UPDATE`), scoped to
/// the tenant.
pub struct PgHindsightNoteSink {
    backend: Arc<PostgresBackend>,
}

impl PgHindsightNoteSink {
    #[must_use]
    pub fn new(backend: Arc<PostgresBackend>) -> Self {
        Self { backend }
    }
}

const UPSERT_SIGNATURE_SQL: &str = "INSERT INTO error_signatures (id, tenant_id, error_type, \
     message_pattern, stack_patterns, context_patterns, embedding, occurrence_count, \
     first_seen_at, last_seen_at, created_at, updated_at, user_id) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $8, $8, $8, $9) \
     ON CONFLICT (id) DO UPDATE SET message_pattern = EXCLUDED.message_pattern, \
     stack_patterns = EXCLUDED.stack_patterns, context_patterns = EXCLUDED.context_patterns, \
     last_seen_at = EXCLUDED.last_seen_at, updated_at = EXCLUDED.updated_at \
     WHERE error_signatures.tenant_id = EXCLUDED.tenant_id";

const UPSERT_NOTE_SQL: &str = "INSERT INTO hindsight_notes (id, tenant_id, error_signature_id, \
     content, tags, resolution_ids, created_at, updated_at, user_id) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8) \
     ON CONFLICT (id) DO UPDATE SET content = EXCLUDED.content, tags = EXCLUDED.tags, \
     resolution_ids = EXCLUDED.resolution_ids, updated_at = EXCLUDED.updated_at \
     WHERE hindsight_notes.tenant_id = EXCLUDED.tenant_id";

#[async_trait]
impl HindsightNoteSink for PgHindsightNoteSink {
    async fn upsert_signature(
        &self,
        ctx: &TenantContext,
        signature_id: &str,
        signature: &ErrorSignature,
    ) -> Result<(), ConsolidationError> {
        let tenant = ctx.tenant_id.to_string();
        let owner = ctx.user_id.to_string();
        let id = signature_id.to_string();
        let sig = signature.clone();
        let now = chrono::Utc::now().timestamp();
        self.backend
            .with_tenant_context(ctx, move |tx| {
                Box::pin(async move {
                    sqlx::query(UPSERT_SIGNATURE_SQL)
                        .bind(&id)
                        .bind(&tenant)
                        .bind(&sig.error_type)
                        .bind(&sig.message_pattern)
                        .bind(serde_json::to_value(&sig.stack_patterns)?)
                        .bind(serde_json::to_value(&sig.context_patterns)?)
                        .bind(serde_json::to_value(&sig.embedding)?)
                        .bind(now)
                        .bind(&owner)
                        .execute(&mut **tx)
                        .await?;
                    Ok(())
                })
            })
            .await
            .map_err(|e| ConsolidationError::Sink(e.to_string()))
    }

    async fn upsert_note(
        &self,
        ctx: &TenantContext,
        signature_id: &str,
        note: &HindsightNote,
    ) -> Result<(), ConsolidationError> {
        let tenant = ctx.tenant_id.to_string();
        let owner = ctx.user_id.to_string();
        let sig_id = signature_id.to_string();
        let note = note.clone();
        self.backend
            .with_tenant_context(ctx, move |tx| {
                Box::pin(async move {
                    let resolution_ids: Vec<&str> =
                        note.resolutions.iter().map(|r| r.id.as_str()).collect();
                    sqlx::query(UPSERT_NOTE_SQL)
                        .bind(&note.id)
                        .bind(&tenant)
                        .bind(&sig_id)
                        .bind(&note.content)
                        .bind(serde_json::to_value(&note.tags)?)
                        .bind(serde_json::to_value(&resolution_ids)?)
                        .bind(note.updated_at)
                        .bind(&owner)
                        .execute(&mut **tx)
                        .await?;
                    Ok(())
                })
            })
            .await
            .map_err(|e| ConsolidationError::Sink(e.to_string()))
    }
}

/// What happened to one episode.
/// Pages of failed episodes read per tenant and run (each page holds
/// `max_episodes`); the LLM budget usually stops a run first.
const MAX_EPISODE_PAGES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpisodeOutcome {
    Done,
    Skipped,
    Failed,
    BudgetExhausted,
}

/// The `hindsight_replay` job.
pub struct HindsightReplayJob {
    memory: Arc<MemoryManager>,
    trajectories: Arc<dyn TrajectoryStore>,
    ledger: Arc<dyn ConsolidationLedger>,
    budget: Arc<dyn LlmJobBudget>,
    sink: Arc<dyn HindsightNoteSink>,
    llm: Arc<dyn TenantLlmResolver>,
    config: ReplayConfig,
    lease: Duration,
    owner: String,
    clock: Clock,
    generator_config: HindsightNoteGeneratorConfig,
}

impl HindsightReplayJob {
    /// Build the job. `memory` loads episode memories and stores the
    /// corrective memory (it needs a provider for the target layer).
    #[must_use]
    pub fn new(
        memory: Arc<MemoryManager>,
        trajectories: Arc<dyn TrajectoryStore>,
        ledger: Arc<dyn ConsolidationLedger>,
        budget: Arc<dyn LlmJobBudget>,
        sink: Arc<dyn HindsightNoteSink>,
        llm: Arc<dyn TenantLlmResolver>,
        config: &ConsolidationConfig,
    ) -> Self {
        Self {
            memory,
            trajectories,
            ledger,
            budget,
            sink,
            llm,
            config: config.replay.clone(),
            lease: config.lease,
            owner: default_owner(),
            clock: system_clock(),
            generator_config: HindsightNoteGeneratorConfig {
                max_retries: 1,
                ..HindsightNoteGeneratorConfig::default()
            },
        }
    }

    /// Ledger lease owner (the server passes its pod id).
    #[must_use]
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub fn with_generator_config(mut self, config: HindsightNoteGeneratorConfig) -> Self {
        self.generator_config = config;
        self
    }

    fn is_failed(&self, negative: u32, reward_sum: f32) -> bool {
        negative >= self.config.min_negative || reward_sum <= self.config.max_reward_sum
    }

    async fn load_memories(
        &self,
        ctx: &TenantContext,
        records: &[TrajectoryRecord],
    ) -> HashMap<String, MemoryEntry> {
        let mut out = HashMap::new();
        for r in records {
            let (id, layer) = (r.memory_id.clone(), r.layer);
            if out.contains_key(&id) {
                continue;
            }
            match self.memory.get_from_layer(ctx.clone(), layer, &id).await {
                Ok(Some(entry)) => {
                    out.insert(id, entry);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(memory_id = %id, error = %e, "episode memory unavailable")
                }
            }
        }
        out
    }

    async fn finish(
        &self,
        ctx: &TenantContext,
        episode: &str,
        status: LedgerStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), ConsolidationError> {
        self.ledger
            .finish(
                ctx,
                JobKind::HindsightReplay,
                episode,
                &self.owner,
                status,
                result_ref,
                None,
                error,
            )
            .await?;
        Ok(())
    }

    async fn replay_episode(
        &self,
        ctx: &TenantContext,
        episode: &str,
    ) -> Result<EpisodeOutcome, ConsolidationError> {
        let begin = self
            .ledger
            .try_begin(
                ctx,
                JobKind::HindsightReplay,
                episode,
                &self.owner,
                self.lease,
                MAX_ATTEMPTS,
                None,
            )
            .await?;
        match begin {
            BeginOutcome::Started { .. } => {}
            BeginOutcome::AlreadyHandled(_) => {
                count_item(JobKind::HindsightReplay, "already_handled");
                return Ok(EpisodeOutcome::Skipped);
            }
            BeginOutcome::LeasedElsewhere => return Ok(EpisodeOutcome::Skipped),
        }

        let Some(llm) = self.llm.resolve_llm(&ctx.tenant_id).await else {
            self.finish(
                ctx,
                episode,
                LedgerStatus::Skipped,
                None,
                Some(LLM_NOT_CONFIGURED),
            )
            .await?;
            count_item(JobKind::HindsightReplay, "skipped");
            return Ok(EpisodeOutcome::Skipped);
        };

        let records = match self.trajectories.episode(ctx, episode).await {
            Ok(r) => r,
            Err(e) => {
                self.ledger
                    .abandon(ctx, JobKind::HindsightReplay, episode, &self.owner)
                    .await?;
                return Err(e.into());
            }
        };
        let memories = self.load_memories(ctx, &records).await;
        // One owner per replay (`crate::scope`): the prompt holds only that
        // user's events and the memories that user can see, and the
        // corrective memory is written as that user.
        let (owner, records, memories) = episode_owner(ctx, records, memories);
        let Some(request) = request_from_episode(&records, &memories) else {
            self.finish(
                ctx,
                episode,
                LedgerStatus::Skipped,
                None,
                Some("no_negative_reward"),
            )
            .await?;
            count_item(JobKind::HindsightReplay, "skipped");
            return Ok(EpisodeOutcome::Skipped);
        };

        let granted = match self
            .budget
            .try_consume(
                ctx.tenant_id.as_str(),
                REPLAY_BUDGET_KIND,
                self.config.llm_calls_per_hour,
            )
            .await
        {
            Ok(g) => g,
            Err(e) => {
                self.ledger
                    .abandon(ctx, JobKind::HindsightReplay, episode, &self.owner)
                    .await?;
                return Err(e.into());
            }
        };
        if !granted {
            self.ledger
                .abandon(ctx, JobKind::HindsightReplay, episode, &self.owner)
                .await?;
            return Ok(EpisodeOutcome::BudgetExhausted);
        }

        let Some(owner) = owner else {
            // `request_from_episode` needs a negative reward, which names
            // the owner; unreachable, but never write without an owner.
            self.ledger
                .abandon(ctx, JobKind::HindsightReplay, episode, &self.owner)
                .await?;
            return Ok(EpisodeOutcome::Skipped);
        };
        match self
            .write_results(ctx, &owner, episode, llm, &records, &request)
            .await
        {
            Ok(corrective_id) => {
                self.finish(ctx, episode, LedgerStatus::Done, Some(&corrective_id), None)
                    .await?;
                count_item(JobKind::HindsightReplay, "done");
                Ok(EpisodeOutcome::Done)
            }
            Err(e) => {
                tracing::warn!(episode_id = %episode, error = %e, "hindsight replay failed");
                self.finish(
                    ctx,
                    episode,
                    LedgerStatus::Failed,
                    None,
                    Some(&e.to_string()),
                )
                .await?;
                count_item(JobKind::HindsightReplay, "failed");
                Ok(EpisodeOutcome::Failed)
            }
        }
    }

    /// Steps after the budget was granted; returns the corrective memory id.
    async fn write_results(
        &self,
        ctx: &TenantContext,
        owner: &TenantContext,
        episode: &str,
        llm: Arc<super::DynLlm>,
        records: &[TrajectoryRecord],
        request: &knowledge::hindsight::HindsightNoteRequest,
    ) -> Result<String, ConsolidationError> {
        let tenant = ctx.tenant_id.as_str();
        let generator = HindsightNoteGenerator::new(
            Arc::new(LlmServiceClient::new(llm)),
            self.generator_config.clone(),
        );
        let mut note = generator
            .generate_note(request)
            .await
            .map_err(|e| ConsolidationError::Llm(e.to_string()))?
            .note;
        note.id = replay_note_id(tenant, episode);

        let signature_id = replay_signature_id(tenant, episode);
        self.sink
            .upsert_signature(owner, &signature_id, &request.error_signature)
            .await?;
        self.sink.upsert_note(owner, &signature_id, &note).await?;

        let failed: BTreeSet<&str> = records
            .iter()
            .filter(|r| r.reward.as_ref().is_some_and(|w| w.score < 0.0))
            .map(|r| r.memory_id.as_str())
            .collect();
        let corrective_id = corrective_memory_id(tenant, episode);
        let now = (self.clock)().timestamp();
        let mut metadata = HashMap::new();
        metadata.insert("kind".to_string(), serde_json::json!(CORRECTIVE_KIND));
        metadata.insert("source_episode".to_string(), serde_json::json!(episode));
        metadata.insert("hindsight_note_id".to_string(), serde_json::json!(note.id));
        metadata.insert("failed_memory_ids".to_string(), serde_json::json!(failed));
        let embedding = match self.memory.resolve_embedding_service(ctx).await {
            Some(service) => Some(
                service
                    .embed(&note.content)
                    .await
                    .map_err(ConsolidationError::memory)?,
            ),
            None => None,
        };
        // The failing principal's own private layer: a user's User layer,
        // a service principal's Agent layer (`episode_owner`).
        let layer = if owner.scope.service_principal {
            MemoryLayer::Agent
        } else {
            MemoryLayer::User
        };
        let entry = MemoryEntry {
            id: corrective_id.clone(),
            content: note.content.clone(),
            embedding,
            layer,
            importance_score: Some(CORRECTIVE_IMPORTANCE),
            metadata,
            created_at: now,
            updated_at: now,
            ..MemoryEntry::default()
        };
        self.memory
            .add_to_layer(owner.clone(), layer, entry)
            .await
            .map_err(ConsolidationError::memory)?;
        Ok(corrective_id)
    }
}

/// The owner of a failed episode and what of it that owner may put into a
/// prompt.
///
/// The owner is the principal (user, and agent) of the earliest negative
/// reward, with no project, team or org: its scope is never taken
/// from a memory it rated, which another user may have written in a scope
/// the owner has no role on (review F2). Episode ids name their principal
/// (`crate::trajectory::episode_id_for`); events of any other principal
/// are dropped all the same. Only the memories visible to the owner so
/// scoped (`crate::scope::is_visible`, i.e. its own private-layer memories
/// and the Tenant layer) go into the prompt. A service principal
/// (`mk_core::visibility::is_service_user_id`) keeps that flag, so it sees
/// only its Agent layer and the Tenant layer. `None` (and everything
/// dropped) when no event carries a negative reward.
fn episode_owner(
    ctx: &TenantContext,
    mut records: Vec<TrajectoryRecord>,
    mut memories: HashMap<String, MemoryEntry>,
) -> (
    Option<TenantContext>,
    Vec<TrajectoryRecord>,
    HashMap<String, MemoryEntry>,
) {
    records.sort_by(|a, b| (a.created_at, &a.memory_id).cmp(&(b.created_at, &b.memory_id)));
    let failed = records
        .iter()
        .find(|r| r.reward.as_ref().is_some_and(|w| w.score < 0.0));
    let Some(failed) = failed else {
        return (None, Vec::new(), HashMap::new());
    };
    let Some(user) = mk_core::types::UserId::new(failed.user_id.clone()) else {
        return (None, Vec::new(), HashMap::new());
    };
    let mut owner = TenantContext::new(ctx.tenant_id.clone(), user);
    owner.agent_id.clone_from(&failed.agent_id);
    // A session is private to its user (Session visibility needs the same
    // user), so the rated memory's session can widen nothing.
    owner.scope.session_id = memories
        .get(&failed.memory_id)
        .and_then(|m| m.metadata.get(crate::scope::SESSION_KEY))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    owner.scope.service_principal = mk_core::visibility::is_service_user_id(owner.user_id.as_str());
    records.retain(|r| r.user_id == owner.user_id.as_str() && r.agent_id == owner.agent_id);
    memories.retain(|_, m| crate::scope::is_visible(m, &owner));
    (Some(owner), records, memories)
}

#[async_trait]
impl ConsolidationJob for HindsightReplayJob {
    fn kind(&self) -> JobKind {
        JobKind::HindsightReplay
    }

    async fn run_for_tenant(
        &self,
        ctx: &TenantContext,
        deadline: &JobDeadline,
    ) -> Result<TenantReport, ConsolidationError> {
        let now = (self.clock)().timestamp();
        // Failed episodes only, filtered by the store before its LIMIT, and
        // paged with a keyset cursor (review M2): the oldest page no longer
        // hides newer failures. The Postgres store also leaves out episodes
        // whose replay is already finished.
        let mut query = FailedEpisodeQuery {
            layers: vec![MemoryLayer::Session, MemoryLayer::Agent],
            since: now - self.config.lookback_secs,
            closed_before: now - self.config.episode_idle_secs,
            min_negative: self.config.min_negative,
            max_reward_sum: self.config.max_reward_sum,
            after: None,
            skip_finished_replays: true,
            limit: self.config.max_episodes.max(1),
        };

        let mut report = TenantReport::default();
        'pages: for _ in 0..MAX_EPISODE_PAGES {
            let episodes = self
                .trajectories
                .failed_closed_episodes(ctx, &query)
                .await?;
            let full = episodes.len() >= query.limit;
            query.after = episodes
                .last()
                .map(|e| (e.last_event_at, e.episode_id.clone()));
            for ep in episodes {
                if !self.is_failed(ep.negative_rewards, ep.reward_sum) {
                    continue;
                }
                if deadline.expired() {
                    report.deadline_hit = true;
                    break 'pages;
                }
                match self.replay_episode(ctx, &ep.episode_id).await? {
                    EpisodeOutcome::Done => report.items_done += 1,
                    EpisodeOutcome::Skipped => report.items_skipped += 1,
                    EpisodeOutcome::Failed => report.items_failed += 1,
                    EpisodeOutcome::BudgetExhausted => {
                        report.budget_exhausted = true;
                        break 'pages;
                    }
                }
            }
            if !full {
                break;
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::MockProvider;
    use chrono::{TimeZone, Utc};
    use mk_core::traits::LlmService;
    use mk_core::types::{
        MemoryOperation, Policy, RewardSignal, RewardType, TenantId, ValidationResult,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use storage::consolidation_store::InMemoryConsolidationLedger;
    use storage::graph_link_queue::InMemoryGraphLinkQueue;

    const NOW: i64 = 1_800_000_000;

    fn clock() -> Clock {
        Arc::new(|| Utc.timestamp_opt(NOW, 0).single().expect("time"))
    }

    fn ctx() -> TenantContext {
        super::super::system_context("t1").expect("ctx")
    }

    /// The user whose session the failed episode belongs to.
    fn writer() -> TenantContext {
        let mut c = TenantContext::new(
            TenantId::new("t1".to_string()).expect("tenant"),
            mk_core::types::UserId::new("u1".to_string()).expect("user"),
        );
        c.scope.session_id = Some("s1".to_string());
        c.scope.project_id = Some("p1".to_string());
        c
    }

    struct CountingLlm {
        calls: AtomicU32,
        fail: bool,
    }

    #[async_trait]
    impl LlmService for CountingLlm {
        type Error = Box<dyn std::error::Error + Send + Sync>;
        async fn generate(&self, _prompt: &str) -> Result<String, Self::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err("llm down".into());
            }
            Ok("Check the cache key before trusting stale results.".to_string())
        }
        async fn analyze_drift(
            &self,
            _: &str,
            _: &[Policy],
        ) -> Result<ValidationResult, Self::Error> {
            Err("unused".into())
        }
    }

    struct FixedResolver(Option<Arc<CountingLlm>>);

    #[async_trait]
    impl TenantLlmResolver for FixedResolver {
        async fn resolve_llm(&self, _: &TenantId) -> Option<Arc<super::super::DynLlm>> {
            self.0.clone().map(|l| l as Arc<super::super::DynLlm>)
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        signatures: Mutex<HashMap<String, ErrorSignature>>,
        notes: Mutex<HashMap<String, (String, HindsightNote)>>,
        /// The user each write was stamped with.
        owners: Mutex<Vec<String>>,
        calls: AtomicU32,
    }

    #[async_trait]
    impl HindsightNoteSink for RecordingSink {
        async fn upsert_signature(
            &self,
            owner: &TenantContext,
            id: &str,
            sig: &ErrorSignature,
        ) -> Result<(), ConsolidationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.owners.lock().unwrap().push(owner.user_id.to_string());
            self.signatures
                .lock()
                .unwrap()
                .insert(id.to_string(), sig.clone());
            Ok(())
        }
        async fn upsert_note(
            &self,
            owner: &TenantContext,
            sig: &str,
            note: &HindsightNote,
        ) -> Result<(), ConsolidationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.owners.lock().unwrap().push(owner.user_id.to_string());
            self.notes
                .lock()
                .unwrap()
                .insert(note.id.clone(), (sig.to_string(), note.clone()));
            Ok(())
        }
    }

    struct Fixture {
        memory: Arc<MemoryManager>,
        trajectories: Arc<crate::trajectory::InMemoryTrajectoryStore>,
        ledger: Arc<InMemoryConsolidationLedger>,
        budget: Arc<InMemoryGraphLinkQueue>,
        sink: Arc<RecordingSink>,
        llm: Option<Arc<CountingLlm>>,
        /// The User layer, where corrective memories go.
        user: Arc<MockProvider>,
    }

    impl Fixture {
        async fn new(llm: Option<Arc<CountingLlm>>) -> Self {
            let trajectories = Arc::new(crate::trajectory::InMemoryTrajectoryStore::new());
            let memory = MemoryManager::new().with_trajectory_store(trajectories.clone());
            let user = Arc::new(MockProvider::new());
            memory
                .register_provider(MemoryLayer::Session, Arc::new(MockProvider::new()))
                .await;
            memory
                .register_provider(MemoryLayer::Project, Arc::new(MockProvider::new()))
                .await;
            memory
                .register_provider(MemoryLayer::User, user.clone())
                .await;
            Self {
                memory: Arc::new(memory),
                trajectories,
                ledger: Arc::new(InMemoryConsolidationLedger::with_clock(clock())),
                budget: Arc::new(InMemoryGraphLinkQueue::with_clock(clock())),
                sink: Arc::new(RecordingSink::default()),
                llm,
                user,
            }
        }

        fn job(&self, config: &ConsolidationConfig) -> HindsightReplayJob {
            HindsightReplayJob::new(
                self.memory.clone(),
                self.trajectories.clone(),
                self.ledger.clone(),
                self.budget.clone(),
                self.sink.clone(),
                Arc::new(FixedResolver(self.llm.clone())),
                config,
            )
            .with_owner("pod-a")
            .with_clock(clock())
            .with_generator_config(HindsightNoteGeneratorConfig {
                max_retries: 0,
                retry_delay_ms: 0,
                ..HindsightNoteGeneratorConfig::default()
            })
        }

        async fn event(&self, episode: &str, memory: &str, at: i64, score: Option<f32>) {
            let c = ctx();
            self.trajectories
                .record(
                    &c,
                    TrajectoryRecord {
                        tenant_id: "t1".to_string(),
                        user_id: "u1".to_string(),
                        agent_id: None,
                        episode_id: episode.to_string(),
                        memory_id: memory.to_string(),
                        layer: MemoryLayer::Session,
                        operation: MemoryOperation::Retrieve,
                        reward: score.map(|s| RewardSignal {
                            reward_type: if s < 0.0 {
                                RewardType::Irrelevant
                            } else {
                                RewardType::Helpful
                            },
                            score: s,
                            reasoning: Some(format!("feedback {s}")),
                            agent_id: None,
                            timestamp: at,
                        }),
                        query_text: Some("why is the cache stale".to_string()),
                        reasoning: None,
                        created_at: at,
                    },
                )
                .await
                .expect("record");
        }

        /// Closed failed episode `session:s1`: three negative rewards, then a
        /// positive one on `fix`.
        async fn failed_episode(&self) {
            let at = NOW - 7_200;
            for (i, m) in ["m1", "m2", "m3"].iter().enumerate() {
                self.event("session:s1", m, at + i as i64, Some(-0.6)).await;
            }
            for (id, content) in [
                ("m1", "Trust the cached result"),
                ("fix", "Invalidate the cache on deploy"),
            ] {
                self.memory
                    .add_to_layer(
                        writer(),
                        MemoryLayer::Session,
                        MemoryEntry {
                            id: id.to_string(),
                            content: content.to_string(),
                            layer: MemoryLayer::Session,
                            ..MemoryEntry::default()
                        },
                    )
                    .await
                    .expect("add");
            }
            self.event("session:s1", "fix", at + 10, Some(0.9)).await;
        }

        fn llm_calls(&self) -> u32 {
            self.llm
                .as_ref()
                .map_or(0, |l| l.calls.load(Ordering::SeqCst))
        }
    }

    fn record(user: &str, memory: &str, at: i64, score: f32) -> TrajectoryRecord {
        TrajectoryRecord {
            tenant_id: "t1".to_string(),
            user_id: user.to_string(),
            agent_id: None,
            episode_id: "session:shared".to_string(),
            memory_id: memory.to_string(),
            layer: MemoryLayer::Session,
            operation: MemoryOperation::Retrieve,
            reward: Some(RewardSignal {
                reward_type: RewardType::Irrelevant,
                score,
                reasoning: None,
                agent_id: None,
                timestamp: at,
            }),
            query_text: None,
            reasoning: None,
            created_at: at,
        }
    }

    /// Two users whose clients reuse one session id share an episode; the
    /// replay belongs to the first user to fail and sees nothing of the other.
    #[test]
    fn a_shared_episode_is_replayed_for_one_owner_only() {
        let mut other = writer();
        other.user_id = mk_core::types::UserId::new("u2".to_string()).expect("user");
        let mut own = MemoryEntry {
            id: "m1".to_string(),
            layer: MemoryLayer::Session,
            ..MemoryEntry::default()
        };
        crate::scope::stamp(&mut own, &writer());
        let mut foreign = MemoryEntry {
            id: "secret".to_string(),
            layer: MemoryLayer::Session,
            ..MemoryEntry::default()
        };
        crate::scope::stamp(&mut foreign, &other);
        let memories = HashMap::from([("m1".to_string(), own), ("secret".to_string(), foreign)]);
        let records = vec![
            record("u2", "secret", NOW - 10, -0.5),
            record("u1", "m1", NOW - 20, -0.5),
        ];

        let (owner, records, memories) = episode_owner(&ctx(), records, memories);

        let owner = owner.expect("owner");
        assert_eq!(owner.user_id.as_str(), "u1");
        assert!(!owner.scope.all_owners);
        assert_eq!(owner.scope.session_id.as_deref(), Some("s1"));
        // The rated memory's project is not the owner's (review F2).
        assert_eq!(owner.scope.project_id, None);
        assert!(!owner.scope.service_principal);
        assert!(records.iter().all(|r| r.user_id == "u1"));
        assert_eq!(records.len(), 1);
        assert!(memories.contains_key("m1"));
        assert!(!memories.contains_key("secret"));
    }

    /// A service principal's episode is owned by that principal, which
    /// keeps its service flag (its corrective memory goes to its Agent
    /// layer).
    #[test]
    fn a_service_principals_episode_stays_a_service_principals() {
        let mut r = record("agent:a1", "m1", NOW - 10, -0.5);
        r.agent_id = Some("a1".to_string());
        let (owner, _, _) = episode_owner(&ctx(), vec![r], HashMap::new());
        let owner = owner.expect("owner");
        assert!(owner.scope.service_principal);
        assert_eq!(owner.agent_id.as_deref(), Some("a1"));
        assert_eq!(owner.scope.project_id, None);
    }

    fn llm(fail: bool) -> Option<Arc<CountingLlm>> {
        Some(Arc::new(CountingLlm {
            calls: AtomicU32::new(0),
            fail,
        }))
    }

    fn deadline() -> JobDeadline {
        JobDeadline::after(Duration::from_secs(30))
    }

    /// Review M2: a failed episode newer than the 50 oldest closed episodes
    /// is still replayed.
    #[tokio::test]
    async fn a_failed_episode_behind_many_healthy_ones_is_replayed() {
        let f = Fixture::new(llm(false)).await;
        for i in 0..60_i64 {
            f.event(
                &format!("session:ok{i:02}"),
                "m0",
                NOW - 86_400 + i,
                Some(0.5),
            )
            .await;
        }
        f.failed_episode().await;
        let report = f
            .job(&ConsolidationConfig::default())
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 1);
        assert_eq!(f.llm_calls(), 1);
    }

    #[tokio::test]
    async fn failed_episode_produces_one_note_and_one_corrective_memory() {
        let f = Fixture::new(llm(false)).await;
        f.failed_episode().await;
        let job = f.job(&ConsolidationConfig::default());

        let report = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(report.items_done, 1);

        let sig_id = replay_signature_id("t1", "session:s1");
        let note_id = replay_note_id("t1", "session:s1");
        let corrective = corrective_memory_id("t1", "session:s1");
        let notes = f.sink.notes.lock().unwrap().clone();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[&note_id].0, sig_id);
        assert!(f.sink.signatures.lock().unwrap().contains_key(&sig_id));
        assert_eq!(notes[&note_id].1.resolutions.len(), 1);
        // The derived text is stamped with the episode's user, so erasing
        // that user finds it.
        assert_eq!(
            *f.sink.owners.lock().unwrap(),
            vec!["u1".to_string(), "u1".to_string()]
        );

        let stored = f
            .memory
            .get_from_layer(ctx(), MemoryLayer::User, &corrective)
            .await
            .expect("get")
            .expect("corrective memory");
        assert_eq!(stored.metadata["kind"], "corrective");
        // The failing user's own memory, without the project of the
        // memories it rated (review F2).
        assert_eq!(stored.metadata["user_id"], "u1");
        assert!(!stored.metadata.contains_key("project_id"), "{stored:?}");
        assert_eq!(stored.metadata["source_episode"], "session:s1");
        assert_eq!(
            stored.metadata["hindsight_note_id"],
            serde_json::json!(note_id)
        );
        assert_eq!(
            stored.metadata["failed_memory_ids"],
            serde_json::json!(["m1", "m2", "m3"])
        );
        assert_eq!(stored.importance_score, Some(CORRECTIVE_IMPORTANCE));
        let (all, _) = mk_core::traits::MemoryProviderAdapter::list(
            f.user.as_ref(),
            ctx(),
            MemoryLayer::User,
            100,
            None,
        )
        .await
        .expect("list");
        assert_eq!(all.len(), 1);

        let row = f
            .ledger
            .get(&ctx(), JobKind::HindsightReplay, "session:s1")
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Done);
        assert_eq!(row.result_ref.as_deref(), Some(corrective.as_str()));
    }

    #[tokio::test]
    async fn a_second_run_is_already_handled() {
        let f = Fixture::new(llm(false)).await;
        f.failed_episode().await;
        let job = f.job(&ConsolidationConfig::default());
        job.run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 1");
        let calls = f.llm_calls();
        let sink_calls = f.sink.calls.load(Ordering::SeqCst);

        let second = job
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 2");
        assert_eq!(second.items_done, 0);
        assert_eq!(second.items_skipped, 1);
        assert_eq!(f.llm_calls(), calls);
        assert_eq!(f.sink.calls.load(Ordering::SeqCst), sink_calls);
        assert_eq!(f.sink.notes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn two_replicas_at_once_produce_one_note() {
        let f = Fixture::new(llm(false)).await;
        f.failed_episode().await;
        let a = f.job(&ConsolidationConfig::default());
        let b = f.job(&ConsolidationConfig::default()).with_owner("pod-b");
        let (tenant, until) = (ctx(), deadline());
        let (ra, rb) = tokio::join!(
            a.run_for_tenant(&tenant, &until),
            b.run_for_tenant(&tenant, &until)
        );
        let done = ra.expect("a").items_done + rb.expect("b").items_done;
        assert_eq!(done, 1);
        assert_eq!(f.llm_calls(), 1);
        assert_eq!(f.sink.notes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn budget_exhaustion_releases_the_ledger_row() {
        let f = Fixture::new(llm(false)).await;
        f.failed_episode().await;
        let mut config = ConsolidationConfig::default();
        config.replay.llm_calls_per_hour = 0;
        let job = f.job(&config);

        let report = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert!(report.budget_exhausted);
        assert_eq!(f.llm_calls(), 0);
        assert!(
            f.ledger
                .get(&ctx(), JobKind::HindsightReplay, "session:s1")
                .await
                .expect("ledger")
                .is_none()
        );

        // Budget available again: the episode is still eligible.
        let job = f.job(&ConsolidationConfig::default());
        let report = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(report.items_done, 1);
    }

    #[tokio::test]
    async fn no_llm_marks_the_episode_skipped_for_good() {
        let f = Fixture::new(None).await;
        f.failed_episode().await;
        let job = f.job(&ConsolidationConfig::default());

        let report = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(report.items_skipped, 1);
        let row = f
            .ledger
            .get(&ctx(), JobKind::HindsightReplay, "session:s1")
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Skipped);
        assert_eq!(row.last_error.as_deref(), Some(LLM_NOT_CONFIGURED));
        assert!(f.sink.notes.lock().unwrap().is_empty());
        // Not retried: the budget is untouched and the row stays skipped.
        assert!(
            f.budget
                .try_consume("t1", REPLAY_BUDGET_KIND, 1)
                .await
                .expect("budget")
        );
    }

    #[tokio::test]
    async fn llm_errors_fail_then_die_after_max_attempts() {
        let f = Fixture::new(llm(true)).await;
        f.failed_episode().await;
        let job = f.job(&ConsolidationConfig::default());
        for _ in 0..MAX_ATTEMPTS {
            let r = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
            assert_eq!(r.items_failed, 1);
        }
        let r = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(r.items_skipped, 1);
        let row = f
            .ledger
            .get(&ctx(), JobKind::HindsightReplay, "session:s1")
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Dead);
        assert_eq!(f.llm_calls(), MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn active_and_successful_episodes_are_ignored() {
        let f = Fixture::new(llm(false)).await;
        // Active: last event 10 minutes ago (idle period is 30 minutes).
        for i in 0..3 {
            f.event("session:active", "m1", NOW - 600 + i, Some(-0.9))
                .await;
        }
        // Closed but successful.
        f.event("session:ok", "m2", NOW - 7_200, Some(0.9)).await;
        let job = f.job(&ConsolidationConfig::default());
        let report = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(report, TenantReport::default());
        assert_eq!(f.llm_calls(), 0);
        assert!(f.ledger.is_empty());
    }

    #[tokio::test]
    async fn a_crashed_claim_is_taken_over_after_its_lease_and_converges() {
        use std::sync::atomic::AtomicI64;
        let f = Fixture::new(llm(false)).await;
        f.failed_episode().await;
        let t = Arc::new(AtomicI64::new(NOW));
        let tc = t.clone();
        let moving: Clock = Arc::new(move || {
            Utc.timestamp_opt(tc.load(Ordering::SeqCst), 0)
                .single()
                .expect("t")
        });
        let ledger = Arc::new(InMemoryConsolidationLedger::with_clock(moving));
        // A previous attempt claimed the episode and its pod died.
        ledger
            .try_begin(
                &ctx(),
                JobKind::HindsightReplay,
                "session:s1",
                "dead-pod",
                Duration::from_mins(10),
                MAX_ATTEMPTS,
                None,
            )
            .await
            .expect("claim");
        let job = HindsightReplayJob::new(
            f.memory.clone(),
            f.trajectories.clone(),
            ledger.clone(),
            f.budget.clone(),
            f.sink.clone(),
            Arc::new(FixedResolver(f.llm.clone())),
            &ConsolidationConfig::default(),
        )
        .with_owner("pod-a")
        .with_clock(clock());

        // Lease still live: left alone.
        let r = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!((r.items_done, r.items_skipped), (0, 1));
        assert_eq!(f.llm_calls(), 0);

        // Lease expired: taken over, written once, then already handled.
        t.store(NOW + 601, Ordering::SeqCst);
        let r = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!(r.items_done, 1);
        let r = job.run_for_tenant(&ctx(), &deadline()).await.expect("run");
        assert_eq!((r.items_done, r.items_skipped), (0, 1));
        let row = ledger
            .get(&ctx(), JobKind::HindsightReplay, "session:s1")
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!((row.status, row.attempts), (LedgerStatus::Done, 2));
        assert_eq!(f.sink.notes.lock().unwrap().len(), 1);
    }
}
