//! `reward_proposal_drafting` job (design D5): team and org memories with
//! sustained positive rewards become governance pull requests. Human review
//! of the PR is the approval; the job never merges.
//!
//! Per candidate (from [`ProposalCandidateSource`]):
//! 1. eligibility: `reward_stats(since = now − lookback)` has at least
//!    `min_positive` positive and no negative rewards,
//! 2. the tenant's [`ProposalSink`] is resolved once per run; without one
//!    nothing is claimed (no ledger row is left behind) and
//!    `consolidation_proposals_total{outcome="no_provider"}` is counted,
//! 3. ledger `try_begin(reward_proposal, memory_id)` stores the branch name
//!    decided now (`governance/propose-memory-<id>-<yyyymmdd>`); a takeover
//!    or retry reads the stored name back, so every attempt uses the same
//!    branch whatever the date,
//! 4. a deterministic markdown draft (no LLM, no timestamps) is committed to
//!    that branch with `propose_on_branch` (reuses the branch, skips an
//!    identical commit),
//! 5. `submit_once` returns the open PR of the branch or opens one,
//! 6. ledger `proposed` with the PR number. A memory is proposed at most
//!    once, ever.
//!
//! A git error sets the row to `failed`; later runs retry on the same branch
//! until the ledger marks it `dead`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use knowledge::git_provider::GitProvider;
use knowledge::pr_proposal_storage::{PrProposalStorage, ProposalInfo};
use knowledge::tenant_repo_resolver::TenantRepositoryResolver;
use mk_core::types::{MemoryLayer, TenantContext, TenantId};
use storage::consolidation_store::{BeginOutcome, ConsolidationLedger, JobKind, LedgerStatus};
use storage::postgres::PostgresBackend;

use super::{
    Clock, ConsolidationConfig, ConsolidationError, ConsolidationJob, JobDeadline, MAX_ATTEMPTS,
    ProposalJobConfig, TenantReport, count_item, default_owner, parse_layer, system_clock,
};
use crate::trajectory::TrajectoryStore;

/// Directory of drafts inside the tenant's knowledge layer.
pub const PROPOSAL_DIR: &str = "memory-proposals";
/// Reward reasonings quoted in a draft.
pub const MAX_EVIDENCE: usize = 5;
/// Length cap of one quoted reasoning.
pub const MAX_EVIDENCE_CHARS: usize = 300;

/// A memory that may be proposed.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalCandidate {
    pub memory_id: String,
    pub content: String,
    pub layer: MemoryLayer,
    pub importance: f32,
}

/// Source of proposal candidates: team and org memories with importance
/// `>= min_importance`, best first, at most `limit`.
#[async_trait]
pub trait ProposalCandidateSource: Send + Sync {
    async fn candidates(
        &self,
        ctx: &TenantContext,
        min_importance: f32,
        limit: usize,
    ) -> Result<Vec<ProposalCandidate>, ConsolidationError>;
}

/// Candidates read from `memory_entries` (design D5 SQL) under
/// [`PostgresBackend::with_tenant_context`].
pub struct PgProposalCandidateSource {
    backend: Arc<PostgresBackend>,
}

impl PgProposalCandidateSource {
    #[must_use]
    pub fn new(backend: Arc<PostgresBackend>) -> Self {
        Self { backend }
    }
}

const CANDIDATES_SQL: &str = "SELECT id, content, memory_layer, importance_score \
     FROM memory_entries \
     WHERE tenant_id = $1 AND lower(memory_layer) IN ('team', 'org') AND deleted_at IS NULL \
       AND importance_score >= $2 \
     ORDER BY importance_score DESC, id LIMIT $3";

#[async_trait]
impl ProposalCandidateSource for PgProposalCandidateSource {
    async fn candidates(
        &self,
        ctx: &TenantContext,
        min_importance: f32,
        limit: usize,
    ) -> Result<Vec<ProposalCandidate>, ConsolidationError> {
        use sqlx::Row;
        let tenant = ctx.tenant_id.to_string();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = self
            .backend
            .with_tenant_context(ctx, move |tx| {
                Box::pin(async move {
                    Ok(sqlx::query(CANDIDATES_SQL)
                        .bind(&tenant)
                        .bind(min_importance)
                        .bind(limit)
                        .fetch_all(&mut **tx)
                        .await?)
                })
            })
            .await
            .map_err(|e| ConsolidationError::Proposal(e.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let layer: String = row
                .try_get("memory_layer")
                .map_err(|e| ConsolidationError::Proposal(e.to_string()))?;
            let Some(layer) = parse_layer(&layer) else {
                continue;
            };
            out.push(ProposalCandidate {
                memory_id: row
                    .try_get("id")
                    .map_err(|e| ConsolidationError::Proposal(e.to_string()))?,
                content: row
                    .try_get("content")
                    .map_err(|e| ConsolidationError::Proposal(e.to_string()))?,
                layer,
                importance: row
                    .try_get::<Option<f32>, _>("importance_score")
                    .map_err(|e| ConsolidationError::Proposal(e.to_string()))?
                    .unwrap_or(0.0),
            });
        }
        Ok(out)
    }
}

/// Candidates read from the memory layer providers (`Team`, `Org`), whose
/// `importance_score` is the one `MemoryManager::record_reward` updates.
///
/// [`PgProposalCandidateSource`] reads `memory_entries.importance_score`,
/// which rewards never change (only device sync, backup import and decay
/// write it), so with it the job finds no reward-driven candidate. Hidden
/// compaction sources and summaries are skipped. Each layer is read page by
/// page up to [`super::compaction::MAX_SCANNED`] entries.
pub struct ProviderProposalCandidateSource {
    memory: Arc<crate::manager::MemoryManager>,
}

impl ProviderProposalCandidateSource {
    #[must_use]
    pub fn new(memory: Arc<crate::manager::MemoryManager>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl ProposalCandidateSource for ProviderProposalCandidateSource {
    async fn candidates(
        &self,
        ctx: &TenantContext,
        min_importance: f32,
        limit: usize,
    ) -> Result<Vec<ProposalCandidate>, ConsolidationError> {
        use super::compaction::{LIST_PAGE_SIZE, MAX_SCANNED, is_summary};
        let mut out: Vec<ProposalCandidate> = Vec::new();
        for layer in [MemoryLayer::Team, MemoryLayer::Org] {
            if !self.memory.has_provider(layer).await {
                continue;
            }
            let (mut cursor, mut scanned) = (None, 0_usize);
            loop {
                let (page, next) = self
                    .memory
                    .list_page_from_layer(ctx.clone(), layer, LIST_PAGE_SIZE, cursor)
                    .await
                    .map_err(ConsolidationError::memory)?;
                scanned += page.len();
                out.extend(page.into_iter().filter_map(|e| {
                    let importance = e.importance_score.filter(|v| v.is_finite())?;
                    let eligible = e.layer == layer
                        && importance >= min_importance
                        && !crate::providers::is_compacted(&e)
                        && !is_summary(&e);
                    eligible.then_some(ProposalCandidate {
                        memory_id: e.id,
                        content: e.content,
                        layer,
                        importance,
                    })
                }));
                match next {
                    Some(c) if !c.is_empty() && scanned < MAX_SCANNED => cursor = Some(c),
                    _ => break,
                }
            }
        }
        out.sort_by(|a, b| {
            b.importance
                .total_cmp(&a.importance)
                .then_with(|| a.memory_id.cmp(&b.memory_id))
        });
        out.truncate(limit);
        Ok(out)
    }
}

/// Where drafts go: a branch plus at most one open PR per branch. Both
/// calls must be idempotent for the same branch.
#[async_trait]
pub trait ProposalSink: Send + Sync {
    async fn propose_on_branch(
        &self,
        branch: &str,
        tenant_id: &str,
        layer: &str,
        path: &str,
        content: &str,
        message: &str,
    ) -> Result<ProposalInfo, ConsolidationError>;

    /// The open PR of `proposal.branch_name`, or a new one. Returns the PR
    /// number.
    async fn submit_once(
        &self,
        proposal: &ProposalInfo,
        title: &str,
        description: &str,
    ) -> Result<u64, ConsolidationError>;
}

#[async_trait]
impl ProposalSink for PrProposalStorage {
    async fn propose_on_branch(
        &self,
        branch: &str,
        tenant_id: &str,
        layer: &str,
        path: &str,
        content: &str,
        message: &str,
    ) -> Result<ProposalInfo, ConsolidationError> {
        PrProposalStorage::propose_on_branch(self, branch, tenant_id, layer, path, content, message)
            .await
            .map_err(|e| ConsolidationError::Proposal(e.to_string()))
    }

    async fn submit_once(
        &self,
        proposal: &ProposalInfo,
        title: &str,
        description: &str,
    ) -> Result<u64, ConsolidationError> {
        PrProposalStorage::submit_once(self, proposal, title, Some(description))
            .await
            .map(|pr| pr.number)
            .map_err(|e| ConsolidationError::Proposal(e.to_string()))
    }
}

/// Resolves the proposal sink of a tenant; `Ok(None)` when the tenant has no
/// git provider with API access.
#[async_trait]
pub trait ProposalSinkResolver: Send + Sync {
    async fn resolve(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Arc<dyn ProposalSink>>, ConsolidationError>;
}

/// [`ProposalSinkResolver`] over the tenant repository bindings: a
/// [`PrProposalStorage`] on the binding's git provider, opening PRs against
/// `base_branch`.
pub struct GitProposalSinkResolver {
    resolver: Arc<TenantRepositoryResolver>,
    base_branch: String,
}

impl GitProposalSinkResolver {
    #[must_use]
    pub fn new(resolver: Arc<TenantRepositoryResolver>, base_branch: impl Into<String>) -> Self {
        Self {
            resolver,
            base_branch: base_branch.into(),
        }
    }
}

#[async_trait]
impl ProposalSinkResolver for GitProposalSinkResolver {
    async fn resolve(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Arc<dyn ProposalSink>>, ConsolidationError> {
        let provider: Option<Arc<dyn GitProvider>> = self
            .resolver
            .resolve_git_provider(tenant_id)
            .await
            .map_err(|e| ConsolidationError::Proposal(e.to_string()))?;
        Ok(provider.map(|p| {
            Arc::new(PrProposalStorage::new(p, self.base_branch.clone())) as Arc<dyn ProposalSink>
        }))
    }
}

/// `memory_id` reduced to `[a-z0-9-]` (other characters become `-`, runs
/// collapsed, at most 64 chars). Used in branch names and file paths.
#[must_use]
pub fn sanitize_id(memory_id: &str) -> String {
    let mut out = String::with_capacity(memory_id.len());
    for c in memory_id.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    let trimmed: String = out.trim_matches('-').chars().take(64).collect();
    if trimmed.is_empty() {
        "memory".to_string()
    } else {
        trimmed
    }
}

/// `governance/propose-memory-<sanitised id>-<yyyymmdd>`.
#[must_use]
pub fn proposal_branch(memory_id: &str, date: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "governance/propose-memory-{}-{}",
        sanitize_id(memory_id),
        date.format("%Y%m%d")
    )
}

/// Knowledge layer name of a memory layer (`team` or `org`).
fn knowledge_layer(layer: MemoryLayer) -> &'static str {
    match layer {
        MemoryLayer::Org | MemoryLayer::Tenant => "org",
        _ => "team",
    }
}

/// Deterministic markdown draft of a candidate.
#[must_use]
pub fn render_draft(
    c: &ProposalCandidate,
    positive: u32,
    negative: u32,
    reasonings: &[String],
) -> String {
    let first_line = c.content.lines().next().unwrap_or("").trim();
    let title: String = first_line.chars().take(80).collect();
    let mut md = format!(
        "---\ntype: pattern\nstatus: proposed\nlayer: {}\nsource_memory_id: {}\n---\n\n# {}\n\n",
        knowledge_layer(c.layer),
        c.memory_id,
        if title.is_empty() {
            "Memory proposal"
        } else {
            &title
        }
    );
    md.push_str(&c.content);
    md.push_str("\n\n## Evidence\n\n");
    md.push_str(&format!(
        "- Memory layer: {}\n- Importance: {:.2}\n- Positive rewards: {positive}\n- Negative rewards: {negative}\n",
        knowledge_layer(c.layer),
        c.importance
    ));
    if !reasonings.is_empty() {
        md.push_str("\n### Recent reward feedback\n\n");
        for r in reasonings {
            md.push_str("- ");
            md.push_str(
                &r.chars()
                    .take(MAX_EVIDENCE_CHARS)
                    .collect::<String>()
                    .replace('\n', " "),
            );
            md.push('\n');
        }
    }
    md
}

/// The `reward_proposal_drafting` job.
pub struct RewardProposalJob {
    candidates: Arc<dyn ProposalCandidateSource>,
    trajectories: Arc<dyn TrajectoryStore>,
    ledger: Arc<dyn ConsolidationLedger>,
    sinks: Arc<dyn ProposalSinkResolver>,
    config: ProposalJobConfig,
    lease: Duration,
    owner: String,
    clock: Clock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposalOutcome {
    Proposed,
    Skipped,
    Failed,
}

impl RewardProposalJob {
    #[must_use]
    pub fn new(
        candidates: Arc<dyn ProposalCandidateSource>,
        trajectories: Arc<dyn TrajectoryStore>,
        ledger: Arc<dyn ConsolidationLedger>,
        sinks: Arc<dyn ProposalSinkResolver>,
        config: &ConsolidationConfig,
    ) -> Self {
        Self {
            candidates,
            trajectories,
            ledger,
            sinks,
            config: config.proposal.clone(),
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

    async fn propose(
        &self,
        ctx: &TenantContext,
        sink: &dyn ProposalSink,
        c: &ProposalCandidate,
        positive: u32,
        negative: u32,
    ) -> Result<ProposalOutcome, ConsolidationError> {
        let fresh_branch = proposal_branch(&c.memory_id, (self.clock)());
        match self
            .ledger
            .try_begin(
                ctx,
                JobKind::RewardProposal,
                &c.memory_id,
                &self.owner,
                self.lease,
                MAX_ATTEMPTS,
                Some(&fresh_branch),
            )
            .await?
        {
            BeginOutcome::Started { .. } => {}
            BeginOutcome::AlreadyHandled(_) => {
                count_item(JobKind::RewardProposal, "already_handled");
                return Ok(ProposalOutcome::Skipped);
            }
            BeginOutcome::LeasedElsewhere => return Ok(ProposalOutcome::Skipped),
        }
        // A takeover keeps the branch decided by the first attempt.
        let branch = self
            .ledger
            .get(ctx, JobKind::RewardProposal, &c.memory_id)
            .await?
            .and_then(|row| row.result_ref)
            .unwrap_or(fresh_branch);

        match self
            .publish(ctx, sink, c, &branch, positive, negative)
            .await
        {
            Ok(pr_number) => {
                self.ledger
                    .finish(
                        ctx,
                        JobKind::RewardProposal,
                        &c.memory_id,
                        &self.owner,
                        LedgerStatus::Proposed,
                        Some(&branch),
                        Some(i64::try_from(pr_number).unwrap_or(i64::MAX)),
                        None,
                    )
                    .await?;
                metrics::counter!("consolidation_proposals_total", "outcome" => "proposed")
                    .increment(1);
                count_item(JobKind::RewardProposal, "done");
                Ok(ProposalOutcome::Proposed)
            }
            Err(e) => {
                tracing::warn!(memory_id = %c.memory_id, error = %e, "memory proposal failed");
                self.ledger
                    .finish(
                        ctx,
                        JobKind::RewardProposal,
                        &c.memory_id,
                        &self.owner,
                        LedgerStatus::Failed,
                        None,
                        None,
                        Some(&e.to_string()),
                    )
                    .await?;
                metrics::counter!("consolidation_proposals_total", "outcome" => "provider_error")
                    .increment(1);
                count_item(JobKind::RewardProposal, "failed");
                Ok(ProposalOutcome::Failed)
            }
        }
    }

    async fn publish(
        &self,
        ctx: &TenantContext,
        sink: &dyn ProposalSink,
        c: &ProposalCandidate,
        branch: &str,
        positive: u32,
        negative: u32,
    ) -> Result<u64, ConsolidationError> {
        let history = self.trajectories.for_memory(ctx, &c.memory_id, 200).await?;
        let reasonings: Vec<String> = history
            .iter()
            .rev()
            .filter(|r| r.reward.as_ref().is_some_and(|w| w.score > 0.0))
            .filter_map(|r| r.reasoning.clone().filter(|s| !s.trim().is_empty()))
            .take(MAX_EVIDENCE)
            .collect();
        let content = render_draft(c, positive, negative, &reasonings);
        let path = format!("{PROPOSAL_DIR}/{}.md", sanitize_id(&c.memory_id));
        let message = format!(
            "Propose memory {} as {} knowledge",
            c.memory_id,
            knowledge_layer(c.layer)
        );
        let info = sink
            .propose_on_branch(
                branch,
                ctx.tenant_id.as_str(),
                knowledge_layer(c.layer),
                &path,
                &content,
                &message,
            )
            .await?;
        let title = format!("Proposal: promote memory {}", c.memory_id);
        let description = format!(
            "Drafted automatically from memory `{}` ({positive} positive rewards, \
             none negative). Review and merge to accept; close to reject.",
            c.memory_id
        );
        sink.submit_once(&info, &title, &description).await
    }
}

#[async_trait]
impl ConsolidationJob for RewardProposalJob {
    fn kind(&self) -> JobKind {
        JobKind::RewardProposal
    }

    async fn run_for_tenant(
        &self,
        ctx: &TenantContext,
        deadline: &JobDeadline,
    ) -> Result<TenantReport, ConsolidationError> {
        let mut report = TenantReport::default();
        let candidates = self
            .candidates
            .candidates(ctx, self.config.min_importance, self.config.max_per_tenant)
            .await?;
        let since = (self.clock)().timestamp() - self.config.lookback_secs;
        let mut sink: Option<Arc<dyn ProposalSink>> = None;
        for c in candidates {
            if deadline.expired() {
                report.deadline_hit = true;
                break;
            }
            let stats = self
                .trajectories
                .reward_stats(ctx, &c.memory_id, since)
                .await?;
            if stats.positive < self.config.min_positive || stats.negative > 0 {
                continue;
            }
            if self
                .ledger
                .get(ctx, JobKind::RewardProposal, &c.memory_id)
                .await?
                .is_some_and(|row| row.status.is_terminal())
            {
                report.items_skipped += 1;
                continue;
            }
            let sink = match &sink {
                Some(s) => s.clone(),
                None => match self.sinks.resolve(&ctx.tenant_id).await? {
                    Some(s) => {
                        sink = Some(s.clone());
                        s
                    }
                    None => {
                        metrics::counter!("consolidation_proposals_total", "outcome" => "no_provider")
                            .increment(1);
                        report.items_skipped += 1;
                        break;
                    }
                },
            };
            match self
                .propose(ctx, sink.as_ref(), &c, stats.positive, stats.negative)
                .await?
            {
                ProposalOutcome::Proposed => report.items_done += 1,
                ProposalOutcome::Skipped => report.items_skipped += 1,
                ProposalOutcome::Failed => report.items_failed += 1,
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trajectory::{InMemoryTrajectoryStore, TrajectoryRecord};
    use chrono::{TimeZone, Utc};
    use mk_core::types::{MemoryOperation, RewardSignal, RewardType};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use storage::consolidation_store::InMemoryConsolidationLedger;

    const NOW: i64 = 1_800_000_000;

    fn ctx() -> TenantContext {
        super::super::system_context("t1").expect("ctx")
    }

    /// Review L6: a reward recorded through the manager makes a memory a
    /// candidate of the provider-backed source.
    #[tokio::test]
    async fn provider_candidates_follow_rewards() {
        use crate::providers::MockProvider;
        let memory = Arc::new(crate::manager::MemoryManager::new());
        memory
            .register_provider(MemoryLayer::Team, Arc::new(MockProvider::new()))
            .await;
        for (id, importance) in [("low", 0.7), ("high", 0.95), ("none", f32::NAN)] {
            let e = mk_core::types::MemoryEntry {
                id: id.to_string(),
                content: format!("content {id}"),
                layer: MemoryLayer::Team,
                importance_score: importance.is_finite().then_some(importance),
                ..mk_core::types::MemoryEntry::default()
            };
            let mut writer = mk_core::types::TenantContext::new(
                mk_core::types::TenantId::new("t1".to_string()).expect("tenant"),
                mk_core::types::UserId::new("u1".to_string()).expect("user"),
            );
            writer.scope.team_id = Some("team-1".to_string());
            memory
                .add_to_layer(writer, MemoryLayer::Team, e)
                .await
                .expect("add");
        }
        let source = ProviderProposalCandidateSource::new(memory.clone());
        let ids =
            |v: Vec<ProposalCandidate>| v.into_iter().map(|c| c.memory_id).collect::<Vec<_>>();
        assert_eq!(
            ids(source.candidates(&ctx(), 0.85, 10).await.expect("c")),
            vec!["high"]
        );

        memory
            .record_reward(
                ctx(),
                MemoryLayer::Team,
                "low",
                RewardSignal {
                    reward_type: RewardType::Helpful,
                    score: 1.0,
                    reasoning: None,
                    agent_id: None,
                    timestamp: NOW,
                },
            )
            .await
            .expect("reward");
        assert_eq!(
            ids(source.candidates(&ctx(), 0.85, 10).await.expect("c")),
            vec!["high", "low"]
        );
        assert_eq!(
            ids(source.candidates(&ctx(), 0.85, 1).await.expect("c")),
            vec!["high"]
        );
    }

    struct FixedCandidates(Vec<ProposalCandidate>);

    #[async_trait]
    impl ProposalCandidateSource for FixedCandidates {
        async fn candidates(
            &self,
            _: &TenantContext,
            min: f32,
            limit: usize,
        ) -> Result<Vec<ProposalCandidate>, ConsolidationError> {
            Ok(self
                .0
                .iter()
                .filter(|c| c.importance >= min)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    /// Git double: branches with their files, PRs by head branch.
    #[derive(Default)]
    struct MockSink {
        branches: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
        commits: Mutex<u32>,
        prs: Mutex<BTreeMap<String, u64>>,
        fail_submit: AtomicBool,
    }

    #[async_trait]
    impl ProposalSink for MockSink {
        async fn propose_on_branch(
            &self,
            branch: &str,
            tenant_id: &str,
            layer: &str,
            path: &str,
            content: &str,
            _message: &str,
        ) -> Result<ProposalInfo, ConsolidationError> {
            let file_path = format!("{tenant_id}/{layer}/{path}");
            let mut branches = self.branches.lock().unwrap();
            let files = branches.entry(branch.to_string()).or_default();
            if files.get(&file_path).map(String::as_str) != Some(content) {
                files.insert(file_path.clone(), content.to_string());
                *self.commits.lock().unwrap() += 1;
            }
            Ok(ProposalInfo {
                branch_name: branch.to_string(),
                file_path,
            })
        }

        async fn submit_once(
            &self,
            proposal: &ProposalInfo,
            _: &str,
            _: &str,
        ) -> Result<u64, ConsolidationError> {
            if self.fail_submit.load(Ordering::SeqCst) {
                return Err(ConsolidationError::Proposal(
                    "git provider down".to_string(),
                ));
            }
            let mut prs = self.prs.lock().unwrap();
            let next = prs.len() as u64 + 1;
            Ok(*prs.entry(proposal.branch_name.clone()).or_insert(next))
        }
    }

    struct Sinks(Option<Arc<MockSink>>);

    #[async_trait]
    impl ProposalSinkResolver for Sinks {
        async fn resolve(
            &self,
            _: &TenantId,
        ) -> Result<Option<Arc<dyn ProposalSink>>, ConsolidationError> {
            Ok(self.0.clone().map(|s| s as Arc<dyn ProposalSink>))
        }
    }

    struct Fixture {
        trajectories: Arc<InMemoryTrajectoryStore>,
        ledger: Arc<InMemoryConsolidationLedger>,
        sink: Arc<MockSink>,
        time: Arc<AtomicI64>,
    }

    fn candidate(id: &str) -> ProposalCandidate {
        ProposalCandidate {
            memory_id: id.to_string(),
            content: format!("Always pin the toolchain ({id})"),
            layer: MemoryLayer::Team,
            importance: 0.9,
        }
    }

    impl Fixture {
        fn new() -> Self {
            let time = Arc::new(AtomicI64::new(NOW));
            let t = time.clone();
            let clock: Clock = Arc::new(move || {
                Utc.timestamp_opt(t.load(Ordering::SeqCst), 0)
                    .single()
                    .expect("t")
            });
            Self {
                trajectories: Arc::new(InMemoryTrajectoryStore::new()),
                ledger: Arc::new(InMemoryConsolidationLedger::with_clock(clock)),
                sink: Arc::new(MockSink::default()),
                time,
            }
        }

        fn job(
            &self,
            candidates: Vec<ProposalCandidate>,
            with_provider: bool,
        ) -> RewardProposalJob {
            let t = self.time.clone();
            RewardProposalJob::new(
                Arc::new(FixedCandidates(candidates)),
                self.trajectories.clone(),
                self.ledger.clone(),
                Arc::new(Sinks(with_provider.then(|| self.sink.clone()))),
                &ConsolidationConfig::default(),
            )
            .with_owner("pod-a")
            .with_clock(Arc::new(move || {
                Utc.timestamp_opt(t.load(Ordering::SeqCst), 0)
                    .single()
                    .expect("t")
            }))
        }

        async fn reward(&self, memory: &str, score: f32, n: usize) {
            let c = ctx();
            for i in 0..n {
                self.trajectories
                    .record(
                        &c,
                        TrajectoryRecord {
                            tenant_id: "t1".to_string(),
                            user_id: "u1".to_string(),
                            agent_id: None,
                            episode_id: "user:u1:0".to_string(),
                            memory_id: memory.to_string(),
                            layer: MemoryLayer::Team,
                            operation: MemoryOperation::Retrieve,
                            reward: Some(RewardSignal {
                                reward_type: RewardType::Helpful,
                                score,
                                reasoning: None,
                                agent_id: None,
                                timestamp: NOW - 100,
                            }),
                            query_text: None,
                            reasoning: Some(format!("useful #{i}")),
                            created_at: NOW - 100 + i as i64,
                        },
                    )
                    .await
                    .expect("record");
            }
        }

        async fn row(&self, memory: &str) -> Option<storage::consolidation_store::LedgerRow> {
            self.ledger
                .get(&ctx(), JobKind::RewardProposal, memory)
                .await
                .expect("ledger")
        }

        fn pr_count(&self) -> usize {
            self.sink.prs.lock().unwrap().len()
        }
    }

    fn deadline() -> JobDeadline {
        JobDeadline::after(Duration::from_secs(30))
    }

    #[test]
    fn branch_names_are_sanitised_and_dated() {
        let at = Utc.timestamp_opt(NOW, 0).single().expect("t");
        assert_eq!(
            proposal_branch("Mem/ID_42..x", at),
            format!(
                "governance/propose-memory-mem-id-42-x-{}",
                at.format("%Y%m%d")
            )
        );
        assert_eq!(sanitize_id("///"), "memory");
    }

    #[test]
    fn the_draft_is_deterministic() {
        let c = candidate("m1");
        let a = render_draft(&c, 3, 0, &["good".to_string()]);
        assert_eq!(a, render_draft(&c, 3, 0, &["good".to_string()]));
        assert!(a.contains("status: proposed"));
        assert!(a.contains("type: pattern"));
        assert!(a.contains("Positive rewards: 3"));
    }

    #[tokio::test]
    async fn two_positive_rewards_are_not_enough() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 2).await;
        let report = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report, TenantReport::default());
        assert!(f.ledger.is_empty());
        assert_eq!(f.pr_count(), 0);
    }

    #[tokio::test]
    async fn a_negative_reward_disqualifies() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 5).await;
        f.reward("m1", -0.2, 1).await;
        let report = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 0);
        assert_eq!(f.pr_count(), 0);
    }

    #[tokio::test]
    async fn an_eligible_candidate_gets_one_pr_and_a_proposed_row() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 3).await;
        let report = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 1);
        assert_eq!(f.pr_count(), 1);
        let row = f.row("m1").await.expect("row");
        assert_eq!(row.status, LedgerStatus::Proposed);
        assert_eq!(row.pr_number, Some(1));
        let branch = row.result_ref.expect("branch");
        assert!(branch.starts_with("governance/propose-memory-m1-"));
        let files = f.sink.branches.lock().unwrap()[&branch].clone();
        let draft = &files["t1/team/memory-proposals/m1.md"];
        assert!(draft.contains("useful #2"));
    }

    #[tokio::test]
    async fn a_second_run_opens_no_new_pr() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 3).await;
        let job = f.job(vec![candidate("m1")], true);
        job.run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 1");
        let commits = *f.sink.commits.lock().unwrap();
        let second = job
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run 2");
        assert_eq!(second.items_done, 0);
        assert_eq!(second.items_skipped, 1);
        assert_eq!(f.pr_count(), 1);
        assert_eq!(*f.sink.commits.lock().unwrap(), commits);
    }

    #[tokio::test]
    async fn a_retry_after_a_crash_reuses_the_branch_and_the_pr() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 3).await;
        // First attempt: the branch and commit are created, then the pod dies
        // before the ledger is finished (simulated: the row stays running).
        let first_branch = proposal_branch("m1", Utc.timestamp_opt(NOW, 0).single().expect("t"));
        f.ledger
            .try_begin(
                &ctx(),
                JobKind::RewardProposal,
                "m1",
                "dead-pod",
                Duration::from_mins(10),
                MAX_ATTEMPTS,
                Some(&first_branch),
            )
            .await
            .expect("claim");
        f.sink
            .propose_on_branch(
                &first_branch,
                "t1",
                "team",
                "memory-proposals/m1.md",
                "old draft",
                "msg",
            )
            .await
            .expect("branch");

        // Two days later the lease is long expired.
        f.time.store(NOW + 2 * 86_400, Ordering::SeqCst);
        let report = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 1);
        assert_eq!(
            f.sink
                .branches
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first_branch.clone()]),
            "no second branch"
        );
        assert_eq!(f.pr_count(), 1);
        let row = f.row("m1").await.expect("row");
        assert_eq!(row.result_ref.as_deref(), Some(first_branch.as_str()));
        assert_eq!((row.status, row.attempts), (LedgerStatus::Proposed, 2));
    }

    #[tokio::test]
    async fn a_git_error_fails_then_retries_on_the_same_branch() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 3).await;
        f.sink.fail_submit.store(true, Ordering::SeqCst);
        let r = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_failed, 1);
        assert_eq!(f.row("m1").await.expect("row").status, LedgerStatus::Failed);

        f.sink.fail_submit.store(false, Ordering::SeqCst);
        f.time.store(NOW + 86_400, Ordering::SeqCst);
        let r = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(r.items_done, 1);
        assert_eq!(f.sink.branches.lock().unwrap().len(), 1);
        assert_eq!(f.pr_count(), 1);
    }

    #[tokio::test]
    async fn no_provider_leaves_no_ledger_row() {
        let f = Fixture::new();
        f.reward("m1", 0.9, 3).await;
        f.reward("m2", 0.9, 3).await;
        let report = f
            .job(vec![candidate("m1"), candidate("m2")], false)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 0);
        assert!(f.ledger.is_empty());
        assert_eq!(f.pr_count(), 0);

        // Once a provider exists the memory is proposed.
        let report = f
            .job(vec![candidate("m1")], true)
            .run_for_tenant(&ctx(), &deadline())
            .await
            .expect("run");
        assert_eq!(report.items_done, 1);
    }
}
