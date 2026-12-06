//! `memory_compaction` job and zoom-in retrieval (design D4).
//!
//! **Selection.** Per tenant and layer (`Session`, `Agent`, `User`,
//! `Project`): memories older than `min_age_secs`, with importance below
//! `max_importance` (missing importance counts as 0.5), not hidden
//! (`compacted_into`), not summaries and with a stored embedding. Seeds are
//! taken in `(created_at, id)` order; each seed's unused candidates with
//! cosine similarity `>= similarity` join it (best first, at most
//! `max_cluster` members). Clusters below `min_cluster` are dropped. A memory
//! joins at most one cluster per run.
//!
//! **Steps per cluster** (`cluster_key` = first 32 hex chars of
//! `sha256(tenant 0 layer 0 sorted ids…)`, summary id = `cmp_<key>`):
//! 1. ledger `try_begin(compaction, key)`,
//! 2. resolve the tenant LLM; none → ledger `skipped`,
//! 3. if a member already belongs to *another* summary (a crashed run with a
//!    different cluster), repair that summary instead and release this claim,
//! 4. consume a budget unit; exhausted → release the claim, stop the tenant,
//! 5. build the summary ([`CompressionManager::compress`]) and embed it,
//! 6. record membership (`CompactionStore::add_members`, idempotent),
//! 7. store the summary under its deterministic id (`add` overwrites),
//! 8. mark each source with `compacted_into = <summary id>`,
//! 9. ledger `done` with `result_ref` = summary id.
//!
//! Membership is written *before* the summary (design D4 lists the summary
//! first) so that every crash point leaves a membership row from which the
//! next run can finish or undo the work; see [`CompactionJob`].

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mk_core::types::{MemoryEntry, MemoryLayer, TenantContext};
use sha2::{Digest, Sha256};
use storage::consolidation_store::{
    BeginOutcome, CompactionStore, ConsolidationLedger, JobKind, LedgerStatus,
};
use storage::graph_link_queue::LlmJobBudget;

use super::{
    Clock, CompactionJobConfig, ConsolidationConfig, ConsolidationError, ConsolidationJob,
    JobDeadline, MAX_ATTEMPTS, TenantLlmResolver, TenantReport, ZoomInConfig, count_item,
    default_owner, system_clock,
};
use crate::manager::MemoryManager;
use crate::providers::{COMPACTED_INTO_KEY, is_compacted};
use crate::pruning::{CompressionManager, SUMMARY_KIND};
use crate::trajectory::TrajectoryStore;

/// Budget key of this job in `llm_job_budget`.
pub const COMPACTION_BUDGET_KIND: &str = "compaction";
/// Prefix of every summary id.
pub const SUMMARY_ID_PREFIX: &str = "cmp_";
/// Length of [`cluster_key`] in hex characters.
pub const CLUSTER_KEY_LEN: usize = 32;
/// Metadata key set on a source returned by zoom-in.
pub const EXPANDED_FROM_KEY: &str = "expanded_from";
/// Layers the job compacts.
pub const COMPACTION_LAYERS: [MemoryLayer; 4] = [
    MemoryLayer::Session,
    MemoryLayer::Agent,
    MemoryLayer::User,
    MemoryLayer::Project,
];

/// Deterministic key of a cluster: the first [`CLUSTER_KEY_LEN`] hex chars
/// of `sha256(tenant 0x00 layer 0x00 id1 0x00 id2 …)` over the sorted ids.
#[must_use]
pub fn cluster_key(tenant_id: &str, layer: MemoryLayer, member_ids: &[String]) -> String {
    let mut ids: Vec<&str> = member_ids.iter().map(String::as_str).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut h = Sha256::new();
    h.update(tenant_id.as_bytes());
    h.update([0u8]);
    h.update(layer.to_string().as_bytes());
    for id in ids {
        h.update([0u8]);
        h.update(id.as_bytes());
    }
    let mut hex = hex::encode(h.finalize());
    hex.truncate(CLUSTER_KEY_LEN);
    hex
}

/// `cmp_<cluster_key>`.
#[must_use]
pub fn summary_id_for(cluster_key: &str) -> String {
    format!("{SUMMARY_ID_PREFIX}{cluster_key}")
}

/// The cluster key of a summary id, if it is one.
#[must_use]
pub fn cluster_key_of(summary_id: &str) -> Option<&str> {
    summary_id
        .strip_prefix(SUMMARY_ID_PREFIX)
        .filter(|k| !k.is_empty())
}

/// `true` for a compaction summary (`metadata.kind == "summary"`).
#[must_use]
pub fn is_summary(entry: &MemoryEntry) -> bool {
    entry
        .metadata
        .get("kind")
        .and_then(serde_json::Value::as_str)
        == Some(SUMMARY_KIND)
}

/// Cosine similarity, `None` for mismatched or zero vectors.
#[must_use]
pub fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let (mut dot, mut na, mut nb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b) {
        dot += f64::from(*x) * f64::from(*y);
        na += f64::from(*x) * f64::from(*x);
        nb += f64::from(*y) * f64::from(*y);
    }
    if na == 0.0 || nb == 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some((dot / (na.sqrt() * nb.sqrt())) as f32)
}

/// Greedy clustering (see the module docs). Members of each cluster are in
/// `(created_at, id)` order.
#[must_use]
pub fn greedy_clusters(
    candidates: &[MemoryEntry],
    similarity: f32,
    min_cluster: usize,
    max_cluster: usize,
) -> Vec<Vec<MemoryEntry>> {
    let mut order: Vec<&MemoryEntry> = candidates
        .iter()
        .filter(|e| e.embedding.as_ref().is_some_and(|v| !v.is_empty()))
        .collect();
    order.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut used: HashSet<String> = HashSet::new();
    let mut clusters = Vec::new();
    for (i, seed) in order.iter().enumerate() {
        if used.contains(seed.id.as_str()) {
            continue;
        }
        let Some(seed_vec) = seed.embedding.as_deref() else {
            continue;
        };
        let mut neighbours: Vec<(f32, &MemoryEntry)> = order
            .iter()
            .enumerate()
            .filter(|(j, e)| *j != i && !used.contains(e.id.as_str()))
            .filter_map(|(_, e)| {
                let sim = cosine(seed_vec, e.embedding.as_deref()?)?;
                (sim >= similarity).then_some((sim, *e))
            })
            .collect();
        neighbours.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        neighbours.truncate(max_cluster.saturating_sub(1));
        if neighbours.len() + 1 < min_cluster {
            continue;
        }
        let mut members: Vec<MemoryEntry> = std::iter::once((*seed).clone())
            .chain(neighbours.into_iter().map(|(_, e)| e.clone()))
            .collect();
        used.extend(members.iter().map(|m| m.id.clone()));
        members.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        clusters.push(members);
    }
    clusters
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClusterOutcome {
    Done,
    Skipped,
    Failed,
    BudgetExhausted,
}

/// The `memory_compaction` job.
///
/// Crash recovery, by the step the previous run stopped after:
/// * before membership (6): nothing visible changed; the next run redoes the
///   cluster.
/// * after membership, before the summary (7): with the same cluster, steps
///   6-9 are rerun (6 is a no-op). With a different cluster, step 3 finds
///   the stale membership, sees that the summary does not exist and deletes
///   the membership, freeing the sources.
/// * after the summary, before or during marking (8): with the same cluster
///   the run converges; with a different one, step 3 marks the remaining
///   sources of the old summary and finishes its ledger row.
pub struct CompactionJob {
    memory: Arc<MemoryManager>,
    trajectories: Arc<dyn TrajectoryStore>,
    ledger: Arc<dyn ConsolidationLedger>,
    store: Arc<dyn CompactionStore>,
    budget: Arc<dyn LlmJobBudget>,
    llm: Arc<dyn TenantLlmResolver>,
    config: CompactionJobConfig,
    lease: Duration,
    owner: String,
    clock: Clock,
}

impl CompactionJob {
    #[must_use]
    pub fn new(
        memory: Arc<MemoryManager>,
        trajectories: Arc<dyn TrajectoryStore>,
        ledger: Arc<dyn ConsolidationLedger>,
        store: Arc<dyn CompactionStore>,
        budget: Arc<dyn LlmJobBudget>,
        llm: Arc<dyn TenantLlmResolver>,
        config: &ConsolidationConfig,
    ) -> Self {
        Self {
            memory,
            trajectories,
            ledger,
            store,
            budget,
            llm,
            config: config.compaction.clone(),
            lease: config.lease,
            owner: default_owner(),
            clock: system_clock(),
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

    fn is_candidate(&self, e: &MemoryEntry, now: i64) -> bool {
        e.created_at < now - self.config.min_age_secs
            && e.importance_score.unwrap_or(0.5) < self.config.max_importance
            && !is_compacted(e)
            && !is_summary(e)
    }

    async fn candidates(
        &self,
        ctx: &TenantContext,
        layer: MemoryLayer,
    ) -> Result<Vec<MemoryEntry>, ConsolidationError> {
        let now = (self.clock)().timestamp();
        match self.memory.list_all_from_layer(ctx.clone(), layer).await {
            Ok(all) => Ok(all
                .into_iter()
                .filter(|e| e.layer == layer && self.is_candidate(e, now))
                .collect()),
            Err(e) if !self.memory.has_provider(layer).await => {
                tracing::debug!(layer = %layer, error = %e, "no provider; layer not compacted");
                Ok(Vec::new())
            }
            Err(e) => Err(ConsolidationError::memory(e)),
        }
    }

    async fn compact_cluster(
        &self,
        ctx: &TenantContext,
        layer: MemoryLayer,
        members: &[MemoryEntry],
    ) -> Result<ClusterOutcome, ConsolidationError> {
        let ids: Vec<String> = members.iter().map(|m| m.id.clone()).collect();
        let key = cluster_key(ctx.tenant_id.as_str(), layer, &ids);
        let summary_id = summary_id_for(&key);

        match self
            .ledger
            .try_begin(
                ctx,
                JobKind::Compaction,
                &key,
                &self.owner,
                self.lease,
                MAX_ATTEMPTS,
                Some(&summary_id),
            )
            .await?
        {
            BeginOutcome::Started { .. } => {}
            BeginOutcome::AlreadyHandled(_) => {
                count_item(JobKind::Compaction, "already_handled");
                return Ok(ClusterOutcome::Skipped);
            }
            BeginOutcome::LeasedElsewhere => return Ok(ClusterOutcome::Skipped),
        }

        let Some(llm) = self.llm.resolve_llm(&ctx.tenant_id).await else {
            self.finish(
                ctx,
                &key,
                LedgerStatus::Skipped,
                None,
                Some("llm_not_configured"),
            )
            .await?;
            count_item(JobKind::Compaction, "skipped");
            return Ok(ClusterOutcome::Skipped);
        };

        let mut stale = None;
        for m in members {
            match self.store.summary_of(ctx, &m.id).await {
                Ok(Some(other)) if other != summary_id => {
                    stale = Some(other);
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    self.abandon(ctx, &key).await?;
                    return Err(e.into());
                }
            }
        }
        if let Some(other) = stale {
            let repaired = self.repair(ctx, &other).await;
            self.abandon(ctx, &key).await?;
            repaired?;
            return Ok(ClusterOutcome::Skipped);
        }

        let granted = match self
            .budget
            .try_consume(
                ctx.tenant_id.as_str(),
                COMPACTION_BUDGET_KIND,
                self.config.llm_calls_per_hour,
            )
            .await
        {
            Ok(g) => g,
            Err(e) => {
                self.abandon(ctx, &key).await?;
                return Err(e.into());
            }
        };
        if !granted {
            self.abandon(ctx, &key).await?;
            return Ok(ClusterOutcome::BudgetExhausted);
        }

        match self.apply(ctx, layer, members, &summary_id, llm).await {
            Ok(()) => {
                self.finish(ctx, &key, LedgerStatus::Done, Some(&summary_id), None)
                    .await?;
                count_item(JobKind::Compaction, "done");
                Ok(ClusterOutcome::Done)
            }
            Err(e) => {
                tracing::warn!(summary_id = %summary_id, error = %e, "compaction failed");
                self.finish(ctx, &key, LedgerStatus::Failed, None, Some(&e.to_string()))
                    .await?;
                count_item(JobKind::Compaction, "failed");
                Ok(ClusterOutcome::Failed)
            }
        }
    }

    /// Steps 5-8.
    async fn apply(
        &self,
        ctx: &TenantContext,
        layer: MemoryLayer,
        members: &[MemoryEntry],
        summary_id: &str,
        llm: Arc<super::DynLlm>,
    ) -> Result<(), ConsolidationError> {
        let compression = CompressionManager::new(llm, self.trajectories.clone());
        let mut summary = compression
            .compress(ctx, members, summary_id)
            .await
            .map_err(|e| ConsolidationError::Llm(e.to_string()))?;
        if let Some(service) = self.memory.resolve_embedding_service(ctx).await {
            summary.embedding = Some(
                service
                    .embed(&summary.content)
                    .await
                    .map_err(ConsolidationError::memory)?,
            );
        }

        let membership: Vec<(String, MemoryLayer)> =
            members.iter().map(|m| (m.id.clone(), layer)).collect();
        self.store.add_members(ctx, summary_id, &membership).await?;
        self.memory
            .add_to_layer(ctx.clone(), layer, summary)
            .await
            .map_err(ConsolidationError::memory)?;
        for (id, _) in &membership {
            mark_compacted(&self.memory, ctx, layer, id, summary_id).await?;
        }
        Ok(())
    }

    /// Finish or undo the work of a summary left behind by a crashed run
    /// whose cluster no longer forms.
    async fn repair(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<(), ConsolidationError> {
        let Some(key) = cluster_key_of(summary_id) else {
            return Ok(());
        };
        let begin = self
            .ledger
            .try_begin(
                ctx,
                JobKind::Compaction,
                key,
                &self.owner,
                self.lease,
                MAX_ATTEMPTS,
                Some(summary_id),
            )
            .await?;
        if !matches!(begin, BeginOutcome::Started { .. }) {
            return Ok(());
        }
        let members = self.store.members(ctx, summary_id).await?;
        let Some((_, layer)) = members.first().cloned() else {
            self.abandon(ctx, key).await?;
            return Ok(());
        };
        let exists = self
            .memory
            .get_from_layer(ctx.clone(), layer, summary_id)
            .await
            .map_err(ConsolidationError::memory)?
            .is_some();
        if exists {
            for (id, l) in &members {
                mark_compacted(&self.memory, ctx, *l, id, summary_id).await?;
            }
            self.finish(ctx, key, LedgerStatus::Done, Some(summary_id), None)
                .await?;
            tracing::info!(summary_id, "repaired interrupted compaction");
        } else {
            self.store.remove_summary(ctx, summary_id).await?;
            self.abandon(ctx, key).await?;
            tracing::info!(summary_id, "released membership of interrupted compaction");
        }
        Ok(())
    }

    async fn finish(
        &self,
        ctx: &TenantContext,
        key: &str,
        status: LedgerStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), ConsolidationError> {
        self.ledger
            .finish(
                ctx,
                JobKind::Compaction,
                key,
                &self.owner,
                status,
                result_ref,
                None,
                error,
            )
            .await?;
        Ok(())
    }

    async fn abandon(&self, ctx: &TenantContext, key: &str) -> Result<(), ConsolidationError> {
        self.ledger
            .abandon(ctx, JobKind::Compaction, key, &self.owner)
            .await?;
        Ok(())
    }
}

/// Set `compacted_into = summary_id` on source `id` (no-op when already set
/// or when the source no longer exists).
pub(crate) async fn mark_compacted(
    memory: &MemoryManager,
    ctx: &TenantContext,
    layer: MemoryLayer,
    id: &str,
    summary_id: &str,
) -> Result<(), ConsolidationError> {
    let Some(mut entry) = memory
        .get_from_layer(ctx.clone(), layer, id)
        .await
        .map_err(ConsolidationError::memory)?
    else {
        return Ok(());
    };
    if entry
        .metadata
        .get(COMPACTED_INTO_KEY)
        .and_then(serde_json::Value::as_str)
        == Some(summary_id)
    {
        return Ok(());
    }
    entry.metadata.insert(
        COMPACTED_INTO_KEY.to_string(),
        serde_json::json!(summary_id),
    );
    memory
        .update_in_layer(ctx.clone(), layer, entry)
        .await
        .map_err(ConsolidationError::memory)?;
    metrics::counter!("memory_compaction_sources_hidden_total").increment(1);
    Ok(())
}

/// Remove `compacted_into` from source `id` when it points at `summary_id`
/// (no-op otherwise or when the source no longer exists).
pub(crate) async fn unmark_compacted(
    memory: &MemoryManager,
    ctx: &TenantContext,
    layer: MemoryLayer,
    id: &str,
    summary_id: &str,
) -> Result<(), ConsolidationError> {
    let Some(mut entry) = memory
        .get_from_layer(ctx.clone(), layer, id)
        .await
        .map_err(ConsolidationError::memory)?
    else {
        return Ok(());
    };
    if entry
        .metadata
        .get(COMPACTED_INTO_KEY)
        .and_then(serde_json::Value::as_str)
        != Some(summary_id)
    {
        return Ok(());
    }
    entry.metadata.remove(COMPACTED_INTO_KEY);
    memory
        .update_in_layer(ctx.clone(), layer, entry)
        .await
        .map_err(ConsolidationError::memory)
}

#[async_trait]
impl ConsolidationJob for CompactionJob {
    fn kind(&self) -> JobKind {
        JobKind::Compaction
    }

    async fn run_for_tenant(
        &self,
        ctx: &TenantContext,
        deadline: &JobDeadline,
    ) -> Result<TenantReport, ConsolidationError> {
        let mut report = TenantReport::default();
        let mut processed = 0_usize;
        'layers: for layer in COMPACTION_LAYERS {
            let candidates = self.candidates(ctx, layer).await?;
            let clusters = greedy_clusters(
                &candidates,
                self.config.similarity,
                self.config.min_cluster,
                self.config.max_cluster,
            );
            for cluster in clusters {
                if processed >= self.config.max_clusters_per_tenant {
                    break 'layers;
                }
                if deadline.expired() {
                    report.deadline_hit = true;
                    break 'layers;
                }
                processed += 1;
                match self.compact_cluster(ctx, layer, &cluster).await? {
                    ClusterOutcome::Done => report.items_done += 1,
                    ClusterOutcome::Skipped => report.items_skipped += 1,
                    ClusterOutcome::Failed => report.items_failed += 1,
                    ClusterOutcome::BudgetExhausted => {
                        report.budget_exhausted = true;
                        break 'layers;
                    }
                }
            }
        }
        Ok(report)
    }
}

// ---------------------------------------------------------------------------
// Zoom-in
// ---------------------------------------------------------------------------

/// What zoom-in did with one summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomOutcome {
    Expanded,
    KeptSummary,
    Timeout,
    Error,
}

impl ZoomOutcome {
    fn as_str(self) -> &'static str {
        match self {
            ZoomOutcome::Expanded => "expanded",
            ZoomOutcome::KeptSummary => "kept_summary",
            ZoomOutcome::Timeout => "timeout",
            ZoomOutcome::Error => "error",
        }
    }
}

/// Score of a search hit: `metadata.score`, else importance, else 0,
/// clamped to `[0, 1]`.
fn hit_score(e: &MemoryEntry) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    let s = e
        .metadata
        .get("score")
        .and_then(serde_json::Value::as_f64)
        .map(|v| v as f32)
        .or(e.importance_score)
        .filter(|s| s.is_finite())
        .unwrap_or(0.0);
    s.clamp(0.0, 1.0)
}

/// Query-time expansion of weak compaction summaries into their sources
/// (design D4, "Zoom-in retrieval"). Reads membership from the shared
/// [`CompactionStore`] and sources from the layer providers, so it behaves
/// the same on every replica.
pub struct ZoomIn {
    store: Arc<dyn CompactionStore>,
    config: ZoomInConfig,
}

impl ZoomIn {
    #[must_use]
    pub fn new(store: Arc<dyn CompactionStore>, config: ZoomInConfig) -> Self {
        Self { store, config }
    }

    /// Replace each summary in `results` whose score is below the threshold
    /// (or every summary when `force`) by its sources that score at least
    /// as well against `query_vector`, best first, tagged `expanded_from`.
    /// The summary stays when no source beats it, on error and on timeout.
    pub async fn expand(
        &self,
        memory: &MemoryManager,
        ctx: &TenantContext,
        results: Vec<MemoryEntry>,
        query_vector: &[f32],
        force: bool,
    ) -> Vec<MemoryEntry> {
        let mut seen: HashSet<String> = results.iter().map(|e| e.id.clone()).collect();
        let mut out = Vec::with_capacity(results.len());
        for entry in results {
            let score = hit_score(&entry);
            if !is_summary(&entry) || !(force || score < self.config.threshold) {
                out.push(entry);
                continue;
            }
            let started = Instant::now();
            let result = tokio::time::timeout(
                self.config.timeout,
                self.better_sources(memory, ctx, &entry.id, score, query_vector),
            )
            .await;
            let (outcome, sources) = match result {
                Err(_) => (ZoomOutcome::Timeout, Vec::new()),
                Ok(Err(e)) => {
                    tracing::warn!(summary_id = %entry.id, error = %e, "zoom-in failed");
                    (ZoomOutcome::Error, Vec::new())
                }
                Ok(Ok(s)) if s.is_empty() => (ZoomOutcome::KeptSummary, s),
                Ok(Ok(s)) => (ZoomOutcome::Expanded, s),
            };
            metrics::counter!("memory_zoom_in_total", "outcome" => outcome.as_str()).increment(1);
            metrics::histogram!("memory_zoom_in_latency_ms")
                .record(started.elapsed().as_secs_f64() * 1_000.0);
            if outcome == ZoomOutcome::Expanded {
                for s in sources {
                    if seen.insert(s.id.clone()) {
                        out.push(s);
                    }
                }
            } else {
                out.push(entry);
            }
        }
        out
    }

    async fn better_sources(
        &self,
        memory: &MemoryManager,
        ctx: &TenantContext,
        summary_id: &str,
        summary_score: f32,
        query_vector: &[f32],
    ) -> Result<Vec<MemoryEntry>, ConsolidationError> {
        let members = self.store.members(ctx, summary_id).await?;
        let fetches = members
            .iter()
            .take(self.config.max_sources)
            .map(|(id, layer)| memory.get_from_layer(ctx.clone(), *layer, id));
        let fetched = futures_util::future::join_all(fetches).await;
        let mut scored: Vec<(f32, MemoryEntry)> = Vec::new();
        for f in fetched {
            let Some(mut source) = f.map_err(ConsolidationError::memory)? else {
                continue;
            };
            let vector = match source.embedding.clone() {
                Some(v) => v,
                None => match memory.resolve_embedding_service(ctx).await {
                    Some(service) => service
                        .embed(&source.content)
                        .await
                        .map_err(ConsolidationError::memory)?,
                    None => continue,
                },
            };
            let Some(sim) = cosine(query_vector, &vector) else {
                continue;
            };
            let sim = sim.clamp(0.0, 1.0);
            if sim >= summary_score {
                source
                    .metadata
                    .insert(EXPANDED_FROM_KEY.to_string(), serde_json::json!(summary_id));
                source
                    .metadata
                    .insert("score".to_string(), serde_json::json!(sim));
                scored.push((sim, source));
            }
        }
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        Ok(scored.into_iter().map(|(_, e)| e).collect())
    }
}

/// Shared compaction services of a [`MemoryManager`]: membership, ledger and
/// zoom-in.
pub struct CompactionSupport {
    pub store: Arc<dyn CompactionStore>,
    pub ledger: Arc<dyn ConsolidationLedger>,
    pub zoom_in: ZoomIn,
}

impl CompactionSupport {
    #[must_use]
    pub fn new(
        store: Arc<dyn CompactionStore>,
        ledger: Arc<dyn ConsolidationLedger>,
        zoom: ZoomInConfig,
    ) -> Self {
        Self {
            zoom_in: ZoomIn::new(store.clone(), zoom),
            store,
            ledger,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{INCLUDE_COMPACTED_FILTER, MockProvider};
    use chrono::{TimeZone, Utc};
    use mk_core::traits::LlmService;
    use mk_core::types::{Policy, TenantId, ValidationResult};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI64, AtomicU32, Ordering as AtomicOrdering};
    use storage::consolidation_store::{
        InMemoryCompactionStore, InMemoryConsolidationLedger, LedgerError,
    };
    use storage::graph_link_queue::InMemoryGraphLinkQueue;

    const NOW: i64 = 1_800_000_000;
    const OLD: i64 = NOW - 8 * 86_400;

    fn ctx() -> TenantContext {
        super::super::system_context("t1").expect("ctx")
    }

    struct CountingLlm(AtomicU32);

    #[async_trait]
    impl LlmService for CountingLlm {
        type Error = Box<dyn std::error::Error + Send + Sync>;
        async fn generate(&self, _: &str) -> Result<String, Self::Error> {
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
            Ok("summary of the cluster".to_string())
        }
        async fn analyze_drift(
            &self,
            _: &str,
            _: &[Policy],
        ) -> Result<ValidationResult, Self::Error> {
            Err("unused".into())
        }
    }

    struct Resolver(Arc<CountingLlm>);

    #[async_trait]
    impl TenantLlmResolver for Resolver {
        async fn resolve_llm(&self, _: &TenantId) -> Option<Arc<super::super::DynLlm>> {
            Some(self.0.clone() as Arc<super::super::DynLlm>)
        }
    }

    struct Fixture {
        memory: Arc<MemoryManager>,
        ledger: Arc<InMemoryConsolidationLedger>,
        store: Arc<InMemoryCompactionStore>,
        budget: Arc<InMemoryGraphLinkQueue>,
        llm: Arc<CountingLlm>,
        time: Arc<AtomicI64>,
    }

    fn entry(id: &str, emb: [f32; 3]) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            content: format!("content of {id}"),
            embedding: Some(emb.to_vec()),
            layer: MemoryLayer::Project,
            importance_score: Some(0.2),
            created_at: OLD,
            updated_at: OLD,
            ..MemoryEntry::default()
        }
    }

    const SIMILAR: [[f32; 3]; 4] = [
        [1.0, 0.0, 0.0],
        [0.99, 0.1, 0.0],
        [0.98, 0.05, 0.05],
        [0.97, 0.0, 0.1],
    ];

    impl Fixture {
        async fn new() -> Self {
            let time = Arc::new(AtomicI64::new(NOW));
            let t = time.clone();
            let clock: Clock = Arc::new(move || {
                Utc.timestamp_opt(t.load(AtomicOrdering::SeqCst), 0)
                    .single()
                    .expect("time")
            });
            let ledger = Arc::new(InMemoryConsolidationLedger::with_clock(clock.clone()));
            let store = Arc::new(InMemoryCompactionStore::new());
            let memory = MemoryManager::new().with_compaction(
                store.clone(),
                ledger.clone(),
                ZoomInConfig::default(),
            );
            memory
                .register_provider(MemoryLayer::Project, Arc::new(MockProvider::new()))
                .await;
            Self {
                memory: Arc::new(memory),
                ledger,
                store,
                budget: Arc::new(InMemoryGraphLinkQueue::with_clock(clock)),
                llm: Arc::new(CountingLlm(AtomicU32::new(0))),
                time,
            }
        }

        fn job_with(&self, config: &ConsolidationConfig, owner: &str) -> CompactionJob {
            let t = self.time.clone();
            CompactionJob::new(
                self.memory.clone(),
                Arc::new(crate::trajectory::InMemoryTrajectoryStore::new()),
                self.ledger.clone(),
                self.store.clone(),
                self.budget.clone(),
                Arc::new(Resolver(self.llm.clone())),
                config,
            )
            .with_owner(owner)
            .with_clock(Arc::new(move || {
                Utc.timestamp_opt(t.load(AtomicOrdering::SeqCst), 0)
                    .single()
                    .expect("time")
            }))
        }

        fn job(&self) -> CompactionJob {
            self.job_with(&ConsolidationConfig::default(), "pod-a")
        }

        async fn seed(&self, n: usize) -> Vec<String> {
            let mut ids = Vec::new();
            for (i, emb) in SIMILAR.iter().take(n).enumerate() {
                let id = format!("s{}", i + 1);
                self.memory
                    .add_to_layer(ctx(), MemoryLayer::Project, entry(&id, *emb))
                    .await
                    .expect("add");
                ids.push(id);
            }
            self.memory
                .add_to_layer(ctx(), MemoryLayer::Project, entry("d1", [0.0, 1.0, 0.0]))
                .await
                .expect("add");
            ids
        }

        async fn visible(&self, include_compacted: bool) -> Vec<String> {
            let filters = if include_compacted {
                HashMap::from([(
                    INCLUDE_COMPACTED_FILTER.to_string(),
                    serde_json::json!(true),
                )])
            } else {
                HashMap::new()
            };
            let mut ids: Vec<String> = self
                .memory
                .search_hierarchical(ctx(), vec![1.0, 0.0, 0.0], 100, filters)
                .await
                .expect("search")
                .into_iter()
                .map(|e| e.id)
                .collect();
            ids.sort();
            ids
        }

        async fn get(&self, id: &str) -> Option<MemoryEntry> {
            self.memory
                .get_from_layer(ctx(), MemoryLayer::Project, id)
                .await
                .expect("get")
        }

        fn llm_calls(&self) -> u32 {
            self.llm.0.load(AtomicOrdering::SeqCst)
        }
    }

    fn deadline() -> JobDeadline {
        JobDeadline::after(Duration::from_secs(30))
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    fn expected_summary(members: &[String]) -> String {
        summary_id_for(&cluster_key("t1", MemoryLayer::Project, members))
    }

    #[test]
    fn cluster_key_is_order_independent_and_layer_sensitive() {
        let a = cluster_key("t1", MemoryLayer::Project, &ids(&["b", "a", "c"]));
        let b = cluster_key("t1", MemoryLayer::Project, &ids(&["c", "b", "a"]));
        assert_eq!(a, b);
        assert_eq!(a.len(), CLUSTER_KEY_LEN);
        assert_ne!(
            a,
            cluster_key("t1", MemoryLayer::User, &ids(&["a", "b", "c"]))
        );
        assert_ne!(
            a,
            cluster_key("t2", MemoryLayer::Project, &ids(&["a", "b", "c"]))
        );
        assert_eq!(cluster_key_of(&summary_id_for(&a)), Some(a.as_str()));
    }

    #[test]
    fn greedy_clusters_respect_similarity_and_size_bounds() {
        let mut c: Vec<MemoryEntry> = SIMILAR
            .iter()
            .enumerate()
            .map(|(i, e)| entry(&format!("s{i}"), *e))
            .collect();
        c.push(entry("far", [0.0, 0.0, 1.0]));
        let clusters = greedy_clusters(&c, 0.85, 3, 3);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].len(), 3);
        assert!(clusters[0].iter().all(|m| m.id != "far"));
        assert!(greedy_clusters(&c[..2], 0.85, 3, 20).is_empty());
    }

    #[tokio::test]
    async fn a_cluster_below_min_cluster_is_ignored() {
        let f = Fixture::new().await;
        f.seed(2).await;
        let report = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report, TenantReport::default());
        assert!(f.ledger.is_empty());
        assert_eq!(f.llm_calls(), 0);
        assert_eq!(f.visible(false).await, ids(&["d1", "s1", "s2"]));
    }

    #[tokio::test]
    async fn compaction_writes_cmp_summary_and_hides_sources() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        let summary_id = expected_summary(&members);

        let report = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 1);

        let summary = f.get(&summary_id).await.expect("summary stored");
        assert_eq!(summary.metadata["kind"], "summary");
        assert_eq!(
            summary.metadata["compressed_from"],
            serde_json::json!(members)
        );
        for m in &members {
            let src = f.get(m).await.expect("source kept");
            assert_eq!(
                src.metadata[COMPACTED_INTO_KEY],
                serde_json::json!(summary_id)
            );
            assert_eq!(src.content, format!("content of {m}"));
        }
        let mut default = ids(&["d1"]);
        default.push(summary_id.clone());
        default.sort();
        assert_eq!(f.visible(false).await, default);
        assert_eq!(f.visible(true).await.len(), 5);
        assert_eq!(
            f.store
                .members(&ctx(), &summary_id)
                .await
                .expect("members")
                .len(),
            3
        );
        let row = f
            .ledger
            .get(
                &ctx(),
                JobKind::Compaction,
                cluster_key_of(&summary_id).expect("key"),
            )
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Done);
        assert_eq!(row.result_ref.as_deref(), Some(summary_id.as_str()));
    }

    #[tokio::test]
    async fn a_second_run_does_not_compact_again() {
        let f = Fixture::new().await;
        f.seed(3).await;
        f.job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 1");
        let second = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 2");
        assert_eq!(second, TenantReport::default());
        assert_eq!(f.llm_calls(), 1);
    }

    #[tokio::test]
    async fn two_replicas_at_once_write_one_summary() {
        let f = Fixture::new().await;
        f.seed(3).await;
        let a = f.job();
        let b = f.job_with(&ConsolidationConfig::default(), "pod-b");
        let (tenant, until) = (ctx(), deadline());
        let (ra, rb) = tokio::join!(
            a.run_for_tenant(&tenant, &until),
            b.run_for_tenant(&tenant, &until)
        );
        assert_eq!(ra.expect("a").items_done + rb.expect("b").items_done, 1);
        assert_eq!(f.llm_calls(), 1);
        assert_eq!(f.visible(false).await.len(), 2);
    }

    #[tokio::test]
    async fn budget_exhaustion_releases_the_claim() {
        let f = Fixture::new().await;
        f.seed(3).await;
        let mut config = ConsolidationConfig::default();
        config.compaction.llm_calls_per_hour = 0;
        let report = f
            .job_with(&config, "pod-a")
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert!(report.budget_exhausted);
        assert!(f.ledger.is_empty());
        assert_eq!(f.llm_calls(), 0);
    }

    /// Simulate a run that died after recording membership and storing the
    /// summary (D4 steps 3-4) but before marking the sources (step 5).
    async fn crash_before_marking(f: &Fixture, members: &[String]) -> String {
        let key = cluster_key("t1", MemoryLayer::Project, members);
        let summary_id = summary_id_for(&key);
        f.ledger
            .try_begin(
                &ctx(),
                JobKind::Compaction,
                &key,
                "dead-pod",
                Duration::from_mins(10),
                MAX_ATTEMPTS,
                Some(&summary_id),
            )
            .await
            .expect("claim");
        let membership: Vec<(String, MemoryLayer)> = members
            .iter()
            .map(|m| (m.clone(), MemoryLayer::Project))
            .collect();
        f.store
            .add_members(&ctx(), &summary_id, &membership)
            .await
            .expect("members");
        let mut summary = entry(&summary_id, [1.0, 0.0, 0.0]);
        summary
            .metadata
            .insert("kind".to_string(), serde_json::json!("summary"));
        f.memory
            .add_to_layer(ctx(), MemoryLayer::Project, summary)
            .await
            .expect("summary");
        summary_id
    }

    #[tokio::test]
    async fn rerun_after_a_crash_between_membership_and_marking_converges() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        let summary_id = crash_before_marking(&f, &members).await;

        // Lease still live: nothing happens.
        let r = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_skipped, 1);

        f.time.store(NOW + 601, AtomicOrdering::SeqCst);
        let r = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_done, 1);
        let r = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r, TenantReport::default());

        let mut expected = ids(&["d1"]);
        expected.push(summary_id.clone());
        expected.sort();
        assert_eq!(f.visible(false).await, expected, "exactly one summary");
        for m in &members {
            assert_eq!(
                f.get(m).await.expect("source").metadata[COMPACTED_INTO_KEY],
                serde_json::json!(summary_id)
            );
        }
        let row = f
            .ledger
            .get(
                &ctx(),
                JobKind::Compaction,
                cluster_key_of(&summary_id).expect("key"),
            )
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!((row.status, row.attempts), (LedgerStatus::Done, 2));
    }

    #[tokio::test]
    async fn a_crashed_summary_whose_cluster_changed_is_repaired() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        let old_summary = crash_before_marking(&f, &members).await;
        // A fourth similar memory changes the cluster (and its key).
        f.memory
            .add_to_layer(ctx(), MemoryLayer::Project, entry("s4", SIMILAR[3]))
            .await
            .expect("add");
        f.time.store(NOW + 601, AtomicOrdering::SeqCst);

        let r = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_skipped, 1);
        for m in &members {
            assert_eq!(
                f.get(m).await.expect("source").metadata[COMPACTED_INTO_KEY],
                serde_json::json!(old_summary)
            );
        }
        let row = f
            .ledger
            .get(
                &ctx(),
                JobKind::Compaction,
                cluster_key_of(&old_summary).expect("key"),
            )
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Done);
        // The new cluster's claim was released, not left running.
        let new_key = cluster_key("t1", MemoryLayer::Project, &ids(&["s1", "s2", "s3", "s4"]));
        assert!(
            f.ledger
                .get(&ctx(), JobKind::Compaction, &new_key)
                .await
                .expect("ledger")
                .is_none()
        );
        assert_eq!(f.llm_calls(), 0);
    }

    // ----- zoom-in (3.8) -----

    fn summary_hit(id: &str, score: f64) -> MemoryEntry {
        let mut e = entry(id, [0.5, 0.5, 0.0]);
        e.metadata
            .insert("kind".to_string(), serde_json::json!("summary"));
        e.metadata
            .insert("score".to_string(), serde_json::json!(score));
        e
    }

    async fn zoom_fixture() -> (Fixture, String) {
        let f = Fixture::new().await;
        f.memory
            .add_to_layer(ctx(), MemoryLayer::Project, entry("near", [1.0, 0.0, 0.0]))
            .await
            .expect("add");
        f.memory
            .add_to_layer(ctx(), MemoryLayer::Project, entry("far", [0.0, 1.0, 0.0]))
            .await
            .expect("add");
        let summary_id = "cmp_zoom".to_string();
        f.store
            .add_members(
                &ctx(),
                &summary_id,
                &[
                    ("near".to_string(), MemoryLayer::Project),
                    ("far".to_string(), MemoryLayer::Project),
                ],
            )
            .await
            .expect("members");
        (f, summary_id)
    }

    #[tokio::test]
    async fn a_low_score_summary_is_replaced_by_better_sources() {
        let (f, summary_id) = zoom_fixture().await;
        let zoom = ZoomIn::new(f.store.clone(), ZoomInConfig::default());
        let other = entry("other", [0.0, 0.0, 1.0]);
        let out = zoom
            .expand(
                &f.memory,
                &ctx(),
                vec![summary_hit(&summary_id, 0.4), other],
                &[1.0, 0.0, 0.0],
                false,
            )
            .await;
        let got: Vec<&str> = out.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(got, vec!["near", "other"]);
        assert_eq!(
            out[0].metadata[EXPANDED_FROM_KEY],
            serde_json::json!(summary_id)
        );
        assert!((out[0].metadata["score"].as_f64().expect("score") - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn a_high_score_summary_stays_unless_forced() {
        let (f, summary_id) = zoom_fixture().await;
        let zoom = ZoomIn::new(f.store.clone(), ZoomInConfig::default());
        let out = zoom
            .expand(
                &f.memory,
                &ctx(),
                vec![summary_hit(&summary_id, 0.9)],
                &[1.0, 0.0, 0.0],
                false,
            )
            .await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, summary_id);

        let forced = zoom
            .expand(
                &f.memory,
                &ctx(),
                vec![summary_hit(&summary_id, 0.9)],
                &[1.0, 0.0, 0.0],
                true,
            )
            .await;
        assert_eq!(forced[0].id, "near");

        // No source beats the summary: it stays.
        let kept = zoom
            .expand(
                &f.memory,
                &ctx(),
                vec![summary_hit(&summary_id, 0.5)],
                &[0.0, 0.0, 1.0],
                true,
            )
            .await;
        assert_eq!(kept[0].id, summary_id);
    }

    /// Store whose `members` never answers in time.
    struct SlowStore(InMemoryCompactionStore);

    #[async_trait]
    impl CompactionStore for SlowStore {
        async fn add_members(
            &self,
            c: &TenantContext,
            s: &str,
            m: &[(String, MemoryLayer)],
        ) -> Result<(), LedgerError> {
            self.0.add_members(c, s, m).await
        }
        async fn members(
            &self,
            c: &TenantContext,
            s: &str,
        ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.0.members(c, s).await
        }
        async fn summary_of(
            &self,
            c: &TenantContext,
            s: &str,
        ) -> Result<Option<String>, LedgerError> {
            self.0.summary_of(c, s).await
        }
        async fn remove_summary(
            &self,
            c: &TenantContext,
            s: &str,
        ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
            self.0.remove_summary(c, s).await
        }
    }

    #[test]
    fn zoom_in_timeout_keeps_the_summary_and_counts_it() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let (f, summary_id) = zoom_fixture().await;
                let zoom = ZoomIn::new(
                    Arc::new(SlowStore(InMemoryCompactionStore::new())),
                    ZoomInConfig {
                        timeout: Duration::from_millis(20),
                        ..ZoomInConfig::default()
                    },
                );
                let out = zoom
                    .expand(
                        &f.memory,
                        &ctx(),
                        vec![summary_hit(&summary_id, 0.1)],
                        &[1.0, 0.0, 0.0],
                        false,
                    )
                    .await;
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].id, summary_id);
            });
        });
        let timeouts: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, _, _, _)| {
                k.key().name() == "memory_zoom_in_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == "timeout")
            })
            .map(|(_, _, _, v)| match v {
                DebugValue::Counter(c) => c,
                _ => 0,
            })
            .sum();
        assert_eq!(timeouts, 1);
    }

    struct AxisEmbedding;

    #[async_trait]
    impl mk_core::traits::EmbeddingService for AxisEmbedding {
        type Error = Box<dyn std::error::Error + Send + Sync>;
        async fn embed(&self, _: &str) -> Result<Vec<f32>, Self::Error> {
            Ok(vec![1.0, 0.0, 0.0])
        }
        fn dimension(&self) -> usize {
            3
        }
    }

    #[tokio::test]
    async fn manager_search_expands_compacted_on_request() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        f.job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("compact");
        let memory = MemoryManager::new()
            .with_embedding_service(Arc::new(AxisEmbedding))
            .with_compaction(
                f.store.clone(),
                f.ledger.clone(),
                // The summary's score (its importance, 0.2) is above this
                // threshold, so only an explicit request expands it.
                ZoomInConfig {
                    threshold: 0.1,
                    ..ZoomInConfig::default()
                },
            );
        // Share the populated provider.
        let provider = Arc::new(MockProvider::new());
        for e in f
            .memory
            .search_hierarchical(
                ctx(),
                vec![],
                100,
                HashMap::from([(
                    INCLUDE_COMPACTED_FILTER.to_string(),
                    serde_json::json!(true),
                )]),
            )
            .await
            .expect("all")
        {
            mk_core::traits::MemoryProviderAdapter::add(provider.as_ref(), ctx(), e)
                .await
                .expect("copy");
        }
        memory
            .register_provider(MemoryLayer::Project, provider)
            .await;

        let plain = memory
            .search_text_with_options(
                ctx(),
                "query words here",
                10,
                0.0,
                HashMap::new(),
                None,
                crate::manager::SearchOptions {
                    graph_mode: Some(crate::graph_retrieval::GraphRetrievalMode::Off),
                    ..Default::default()
                },
            )
            .await
            .expect("search")
            .0;
        assert!(plain.iter().all(|e| !members.contains(&e.id)));

        let expanded = memory
            .search_text_with_options(
                ctx(),
                "query words here",
                10,
                0.0,
                HashMap::new(),
                None,
                crate::manager::SearchOptions {
                    graph_mode: Some(crate::graph_retrieval::GraphRetrievalMode::Off),
                    expand_compacted: true,
                    ..Default::default()
                },
            )
            .await
            .expect("search")
            .0;
        let from_summary: Vec<&MemoryEntry> = expanded
            .iter()
            .filter(|e| e.metadata.contains_key(EXPANDED_FROM_KEY))
            .collect();
        assert!(!from_summary.is_empty(), "sources expanded: {expanded:?}");
        assert!(from_summary.iter().all(|e| members.contains(&e.id)));
    }

    // ----- uncompact and source deletion (3.9) -----

    #[tokio::test]
    async fn uncompact_restores_sources_and_marks_the_ledger_reverted() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        let summary_id = expected_summary(&members);
        f.job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("compact");

        assert!(
            f.memory
                .uncompact(&ctx(), &summary_id)
                .await
                .expect("uncompact")
        );
        assert_eq!(f.visible(false).await, ids(&["d1", "s1", "s2", "s3"]));
        assert!(f.get(&summary_id).await.is_none());
        assert!(
            f.store
                .members(&ctx(), &summary_id)
                .await
                .expect("members")
                .is_empty()
        );
        let row = f
            .ledger
            .get(
                &ctx(),
                JobKind::Compaction,
                cluster_key_of(&summary_id).expect("key"),
            )
            .await
            .expect("ledger")
            .expect("row");
        assert_eq!(row.status, LedgerStatus::Reverted);

        // Never compacted again, and a second uncompact is a not-found.
        let r = f
            .job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_done, 0);
        assert_eq!(f.visible(false).await, ids(&["d1", "s1", "s2", "s3"]));
        assert!(
            !f.memory
                .uncompact(&ctx(), &summary_id)
                .await
                .expect("again")
        );
        assert!(
            !f.memory
                .uncompact(&ctx(), "cmp_unknown")
                .await
                .expect("unknown")
        );
    }

    struct RecordingAuth {
        allow: bool,
        checked: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl mk_core::traits::AuthorizationService for RecordingAuth {
        type Error = Box<dyn std::error::Error + Send + Sync>;
        async fn check_permission(
            &self,
            _: &TenantContext,
            action: &str,
            resource: &str,
        ) -> Result<bool, Self::Error> {
            self.checked
                .lock()
                .expect("checked")
                .push((action.to_string(), resource.to_string()));
            Ok(self.allow)
        }
        async fn get_user_roles(
            &self,
            _: &TenantContext,
        ) -> Result<Vec<mk_core::types::RoleIdentifier>, Self::Error> {
            Ok(Vec::new())
        }
        async fn assign_role(
            &self,
            _: &TenantContext,
            _: &mk_core::types::UserId,
            _: mk_core::types::RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn remove_role(
            &self,
            _: &TenantContext,
            _: &mk_core::types::UserId,
            _: mk_core::types::RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn uncompact_requires_memory_add_permission_on_the_summary_layer() {
        let store = Arc::new(InMemoryCompactionStore::new());
        let ledger = Arc::new(InMemoryConsolidationLedger::new());
        store
            .add_members(
                &ctx(),
                "cmp_abc",
                &[("s1".to_string(), MemoryLayer::Project)],
            )
            .await
            .expect("members");
        let deny = Arc::new(RecordingAuth {
            allow: false,
            checked: std::sync::Mutex::new(Vec::new()),
        });
        let memory = MemoryManager::new()
            .with_compaction(store.clone(), ledger, ZoomInConfig::default())
            .with_auth_service(deny.clone());

        let err = memory
            .uncompact(&ctx(), "cmp_abc")
            .await
            .expect_err("denied");
        assert!(err.to_string().contains("Permission denied"), "{err}");
        assert_eq!(
            deny.checked.lock().expect("checked").clone(),
            vec![("memory:add".to_string(), MemoryLayer::Project.to_string())]
        );
        // Nothing was touched.
        assert_eq!(
            store
                .members(&ctx(), "cmp_abc")
                .await
                .expect("members")
                .len(),
            1
        );
        // An unknown summary is a plain "not found", with no permission check.
        assert!(!memory.uncompact(&ctx(), "cmp_none").await.expect("unknown"));
        assert_eq!(deny.checked.lock().expect("checked").len(), 1);
    }

    #[tokio::test]
    async fn deleting_a_source_deletes_the_summary_and_unhides_the_rest() {
        let f = Fixture::new().await;
        let members = f.seed(3).await;
        let summary_id = expected_summary(&members);
        f.job()
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("compact");

        f.memory
            .delete_from_layer(ctx(), MemoryLayer::Project, "s1")
            .await
            .expect("delete");

        assert!(f.get(&summary_id).await.is_none());
        assert_eq!(f.visible(false).await, ids(&["d1", "s2", "s3"]));
        for m in ["s2", "s3"] {
            assert!(
                !f.get(m)
                    .await
                    .expect("source")
                    .metadata
                    .contains_key(COMPACTED_INTO_KEY)
            );
        }
        assert_eq!(
            f.store.summary_of(&ctx(), "s2").await.expect("summary_of"),
            None
        );
    }
}
