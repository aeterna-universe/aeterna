//! Sleep consolidation: periodic, replica-safe background jobs over memory
//! (change `add-sleep-consolidation`, design D3-D8).
//!
//! * [`replay::HindsightReplayJob`]: failed episodes become hindsight notes
//!   and corrective memories.
//! * [`compaction::CompactionJob`]: clusters of old, low-value, similar
//!   memories become one summary; sources are hidden, never deleted.
//!   [`compaction::ZoomIn`] expands a weak summary back into its sources at
//!   query time.
//! * [`proposals::RewardProposalJob`]: memories with sustained positive
//!   rewards become governance pull requests (human approval required).
//!
//! Every job claims each subject through the shared
//! [`ConsolidationLedger`](storage::consolidation_store::ConsolidationLedger)
//! before any side effect, derives every id deterministically and consumes
//! the tenant's background LLM budget before an LLM call, so a job is safe to
//! run twice and safe when several replicas run it at once. Scheduling (the
//! required Redis lock) is the CLI's job; [`run_job`] drives one job across
//! tenants until its [`JobDeadline`].

pub mod compaction;
pub mod proposals;
pub mod replay;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mk_core::types::{MemoryLayer, TenantContext, TenantId, UserId};
use storage::consolidation_store::{ConsolidationCursor, JobKind, LedgerError};
use storage::graph_link_queue::QueueError;
use thiserror::Error;

use crate::provider_registry::TenantProviderRegistry;
use crate::trajectory::TrajectoryError;

/// User id of the system context every job runs under.
pub const SYSTEM_USER_ID: &str = "system:consolidation";
/// Attempts before a ledger subject becomes `dead`.
pub const MAX_ATTEMPTS: u32 = 3;

/// Injectable wall clock.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The real clock.
#[must_use]
pub fn system_clock() -> Clock {
    Arc::new(Utc::now)
}

/// A unique ledger owner for this process, used when the caller does not
/// pass one (the server passes its pod id).
#[must_use]
pub fn default_owner() -> String {
    format!("consolidation:{}", uuid::Uuid::new_v4())
}

/// Type-erased LLM service used by the jobs.
pub type DynLlm = knowledge::context_architect::DynLlmService;

/// Resolves the LLM of a tenant; `None` when the tenant has none.
#[async_trait]
pub trait TenantLlmResolver: Send + Sync {
    async fn resolve_llm(&self, tenant_id: &TenantId) -> Option<Arc<DynLlm>>;
}

#[async_trait]
impl TenantLlmResolver for TenantProviderRegistry {
    async fn resolve_llm(&self, tenant_id: &TenantId) -> Option<Arc<DynLlm>> {
        let service = TenantProviderRegistry::resolve_llm(self, tenant_id).await?;
        Some(service)
    }
}

/// Errors of the consolidation jobs.
#[derive(Debug, Error)]
pub enum ConsolidationError {
    #[error("trajectory store: {0}")]
    Trajectory(#[from] TrajectoryError),
    #[error("consolidation ledger: {0}")]
    Ledger(#[from] LedgerError),
    #[error("llm budget: {0}")]
    Budget(#[from] QueueError),
    #[error("memory provider: {0}")]
    Memory(String),
    #[error("llm: {0}")]
    Llm(String),
    #[error("hindsight note sink: {0}")]
    Sink(String),
    #[error("proposal: {0}")]
    Proposal(String),
    #[error("invalid tenant id: {0}")]
    InvalidTenant(String),
    #[error("not configured: {0}")]
    NotConfigured(String),
}

impl ConsolidationError {
    pub(crate) fn memory(e: impl std::fmt::Display) -> Self {
        Self::Memory(e.to_string())
    }
}

/// The system context of `tenant_id` (user [`SYSTEM_USER_ID`]).
///
/// It reads the memories of every owner in the tenant
/// ([`mk_core::types::MemoryScope::all_owners`]) and cannot write one: the
/// jobs partition their work by owner and write through the owner's context
/// (`crate::scope::owner_context`).
pub fn system_context(tenant_id: &str) -> Result<TenantContext, ConsolidationError> {
    let tenant = TenantId::new(tenant_id.to_string())
        .ok_or_else(|| ConsolidationError::InvalidTenant(tenant_id.to_string()))?;
    let user = UserId::new(SYSTEM_USER_ID.to_string())
        .ok_or_else(|| ConsolidationError::InvalidTenant(SYSTEM_USER_ID.to_string()))?;
    let mut ctx = TenantContext::new(tenant, user);
    ctx.scope = mk_core::types::MemoryScope::all_owners();
    Ok(ctx)
}

/// Point in time after which a job stops taking new work.
#[derive(Debug, Clone, Copy)]
pub struct JobDeadline(Instant);

impl JobDeadline {
    #[must_use]
    pub fn at(instant: Instant) -> Self {
        Self(instant)
    }

    /// `now + d`.
    #[must_use]
    pub fn after(d: Duration) -> Self {
        Self(Instant::now() + d)
    }

    /// `now + interval × fraction` (fraction clamped to `[0, 1]`).
    #[must_use]
    pub fn for_interval(interval: Duration, fraction: f64) -> Self {
        Self::after(interval.mul_f64(fraction.clamp(0.0, 1.0)))
    }

    #[must_use]
    pub fn expired(&self) -> bool {
        Instant::now() >= self.0
    }

    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
}

/// Outcome of one job for one tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TenantReport {
    pub items_done: u32,
    pub items_skipped: u32,
    pub items_failed: u32,
    pub budget_exhausted: bool,
    /// The tenant was not finished because the deadline passed.
    pub deadline_hit: bool,
}

/// Outcome of one [`run_job`] call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobReport {
    pub tenants_visited: u32,
    pub tenants_failed: u32,
    pub items_done: u32,
    pub items_skipped: u32,
    pub items_failed: u32,
    pub budget_exhausted_tenants: u32,
    pub deadline_hit: bool,
}

/// One consolidation job, run tenant by tenant.
#[async_trait]
pub trait ConsolidationJob: Send + Sync {
    fn kind(&self) -> JobKind;

    /// Process one tenant. Implementations check `deadline` between items
    /// and return with `deadline_hit = true` when it passes.
    async fn run_for_tenant(
        &self,
        ctx: &TenantContext,
        deadline: &JobDeadline,
    ) -> Result<TenantReport, ConsolidationError>;
}

pub(crate) fn count_item(kind: JobKind, outcome: &'static str) {
    metrics::counter!("consolidation_items_total", "job" => kind.as_str(), "outcome" => outcome)
        .increment(1);
}

/// Drive `job` across `tenants` in cursor order until `deadline`.
///
/// Each tenant runs under [`system_context`]. A tenant that finishes (with
/// or without per-item failures, or with an error) advances the cursor, so
/// the next run starts after it; a tenant interrupted by the deadline does
/// not, so the next run starts with it again. A failing tenant is logged and
/// counted and never stops the others.
pub async fn run_job(
    job: &dyn ConsolidationJob,
    tenants: Vec<String>,
    cursor: &dyn ConsolidationCursor,
    deadline: JobDeadline,
) -> JobReport {
    let kind = job.kind();
    let ordered = match cursor.tenants_from_cursor(kind, &tenants).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(job = %kind, error = %e, "consolidation cursor unavailable; starting from the first tenant");
            let mut t = tenants;
            t.sort();
            t.dedup();
            t
        }
    };

    let mut report = JobReport::default();
    for tenant in ordered {
        if deadline.expired() {
            report.deadline_hit = true;
            break;
        }
        report.tenants_visited += 1;
        let result = match system_context(&tenant) {
            Ok(ctx) => job.run_for_tenant(&ctx, &deadline).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(t) => {
                report.items_done += t.items_done;
                report.items_skipped += t.items_skipped;
                report.items_failed += t.items_failed;
                if t.budget_exhausted {
                    report.budget_exhausted_tenants += 1;
                    metrics::counter!("consolidation_budget_exhausted_total", "job" => kind.as_str())
                        .increment(1);
                }
                if t.deadline_hit {
                    report.deadline_hit = true;
                    break;
                }
            }
            Err(e) => {
                report.tenants_failed += 1;
                tracing::warn!(job = %kind, tenant_id = %tenant, error = %e, "consolidation job failed for tenant");
            }
        }
        if let Err(e) = cursor.advance(kind, &tenant).await {
            tracing::warn!(job = %kind, tenant_id = %tenant, error = %e, "consolidation cursor advance failed");
        }
    }
    // One per run. `complete="true"`: every listed tenant was visited before
    // the deadline, so a client that saw this counter rise twice after its
    // writes knows a full pass started after them has finished.
    metrics::counter!(
        "consolidation_runs_total",
        "job" => kind.as_str(),
        "complete" => if report.deadline_hit { "false" } else { "true" }
    )
    .increment(1);
    report
}

// ---------------------------------------------------------------------------
// Configuration (design D8)
// ---------------------------------------------------------------------------

/// `hindsight_replay` settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub episode_idle_secs: i64,
    pub lookback_secs: i64,
    pub min_negative: u32,
    pub max_reward_sum: f32,
    pub llm_calls_per_hour: u32,
    pub target_layer: MemoryLayer,
    /// Episodes examined per tenant per run.
    pub max_episodes: usize,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_hours(1),
            episode_idle_secs: 1_800,
            lookback_secs: 604_800,
            min_negative: 2,
            max_reward_sum: -0.5,
            llm_calls_per_hour: 20,
            target_layer: MemoryLayer::Project,
            max_episodes: 50,
        }
    }
}

/// `memory_compaction` settings.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionJobConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub min_age_secs: i64,
    pub max_importance: f32,
    pub similarity: f32,
    pub min_cluster: usize,
    pub max_cluster: usize,
    pub max_clusters_per_tenant: usize,
    pub llm_calls_per_hour: u32,
}

impl Default for CompactionJobConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_hours(24),
            min_age_secs: 604_800,
            max_importance: 0.5,
            similarity: 0.85,
            min_cluster: 3,
            max_cluster: 20,
            max_clusters_per_tenant: 50,
            llm_calls_per_hour: 30,
        }
    }
}

/// Zoom-in retrieval settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ZoomInConfig {
    pub threshold: f32,
    pub max_sources: usize,
    pub timeout: Duration,
}

impl Default for ZoomInConfig {
    fn default() -> Self {
        Self {
            threshold: 0.6,
            max_sources: 10,
            timeout: Duration::from_millis(50),
        }
    }
}

/// `reward_proposal_drafting` settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalJobConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub min_importance: f32,
    pub min_positive: u32,
    pub lookback_secs: i64,
    pub max_per_tenant: usize,
}

impl Default for ProposalJobConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_hours(6),
            min_importance: 0.85,
            min_positive: 3,
            lookback_secs: 2_592_000,
            max_per_tenant: 20,
        }
    }
}

/// All consolidation settings (design D8).
#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationConfig {
    /// Master switch (`AETERNA_CONSOLIDATION_ENABLED`, default `false`).
    pub enabled: bool,
    pub deadline_fraction: f64,
    pub lease: Duration,
    pub trajectory_episode_window_secs: i64,
    pub trajectory_retention_days: u32,
    pub replay: ReplayConfig,
    pub compaction: CompactionJobConfig,
    pub zoom_in: ZoomInConfig,
    pub proposal: ProposalJobConfig,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            deadline_fraction: 0.8,
            lease: Duration::from_mins(10),
            trajectory_episode_window_secs: 3_600,
            trajectory_retention_days: 90,
            replay: ReplayConfig::default(),
            compaction: CompactionJobConfig::default(),
            zoom_in: ZoomInConfig::default(),
            proposal: ProposalJobConfig::default(),
        }
    }
}

/// Parse a lower-case layer name (`project`, `team`, ...). Case-insensitive.
#[must_use]
pub fn parse_layer(s: &str) -> Option<MemoryLayer> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "agent" => MemoryLayer::Agent,
        "user" => MemoryLayer::User,
        "session" => MemoryLayer::Session,
        "project" => MemoryLayer::Project,
        "team" => MemoryLayer::Team,
        "org" => MemoryLayer::Org,
        "tenant" => MemoryLayer::Tenant,
        _ => return None,
    })
}

struct Env<'a>(&'a dyn Fn(&str) -> Option<String>);

impl Env<'_> {
    fn parsed<T: std::str::FromStr>(&self, key: &str, valid: impl Fn(&T) -> bool) -> Option<T> {
        let raw = (self.0)(key)?;
        match raw.trim().parse::<T>() {
            Ok(v) if valid(&v) => Some(v),
            _ => {
                tracing::warn!(key, value = %raw, "invalid consolidation setting ignored");
                None
            }
        }
    }

    fn bool(&self, key: &str, default: bool) -> bool {
        match (self.0)(key).map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => true,
            Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => false,
            _ => default,
        }
    }

    fn secs(&self, key: &str, default: Duration) -> Duration {
        self.parsed::<u64>(key, |v| *v > 0)
            .map_or(default, Duration::from_secs)
    }

    fn i64_pos(&self, key: &str, default: i64) -> i64 {
        self.parsed::<i64>(key, |v| *v > 0).unwrap_or(default)
    }

    fn u32(&self, key: &str, default: u32) -> u32 {
        self.parsed::<u32>(key, |_| true).unwrap_or(default)
    }

    fn usize_pos(&self, key: &str, default: usize) -> usize {
        self.parsed::<usize>(key, |v| *v > 0).unwrap_or(default)
    }

    fn unit_f32(&self, key: &str, default: f32) -> f32 {
        self.parsed::<f32>(key, |v| (0.0..=1.0).contains(v))
            .unwrap_or(default)
    }
}

impl ConsolidationConfig {
    /// Read the configuration from the process environment. Absent or
    /// invalid values fall back to the defaults (invalid ones are logged).
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Like [`Self::from_env`] with an explicit lookup (tests).
    #[must_use]
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let env = Env(lookup);
        let d = Self::default();

        let replay = ReplayConfig {
            enabled: env.bool("AETERNA_HINDSIGHT_REPLAY_ENABLED", d.replay.enabled),
            interval: env.secs("AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS", d.replay.interval),
            episode_idle_secs: env.i64_pos(
                "AETERNA_HINDSIGHT_REPLAY_EPISODE_IDLE_SECS",
                d.replay.episode_idle_secs,
            ),
            lookback_secs: env.i64_pos(
                "AETERNA_HINDSIGHT_REPLAY_LOOKBACK_SECS",
                d.replay.lookback_secs,
            ),
            min_negative: env.u32(
                "AETERNA_HINDSIGHT_REPLAY_MIN_NEGATIVE",
                d.replay.min_negative,
            ),
            max_reward_sum: env
                .parsed::<f32>("AETERNA_HINDSIGHT_REPLAY_MAX_REWARD_SUM", |v| v.is_finite())
                .unwrap_or(d.replay.max_reward_sum),
            llm_calls_per_hour: env.u32(
                "AETERNA_HINDSIGHT_REPLAY_LLM_CALLS_PER_HOUR",
                d.replay.llm_calls_per_hour,
            ),
            target_layer: (lookup)("AETERNA_HINDSIGHT_REPLAY_TARGET_LAYER")
                .and_then(|v| parse_layer(&v))
                .unwrap_or(d.replay.target_layer),
            max_episodes: d.replay.max_episodes,
        };

        let min_cluster = env
            .parsed::<usize>("AETERNA_COMPACTION_MIN_CLUSTER", |v| *v >= 2)
            .unwrap_or(d.compaction.min_cluster);
        let max_cluster = env
            .parsed::<usize>("AETERNA_COMPACTION_MAX_CLUSTER", |v| *v >= 2)
            .unwrap_or(d.compaction.max_cluster)
            .max(min_cluster);
        let compaction = CompactionJobConfig {
            enabled: env.bool("AETERNA_COMPACTION_ENABLED", d.compaction.enabled),
            interval: env.secs("AETERNA_COMPACTION_INTERVAL_SECS", d.compaction.interval),
            min_age_secs: env.i64_pos("AETERNA_COMPACTION_MIN_AGE_SECS", d.compaction.min_age_secs),
            max_importance: env.unit_f32(
                "AETERNA_COMPACTION_MAX_IMPORTANCE",
                d.compaction.max_importance,
            ),
            similarity: env.unit_f32("AETERNA_COMPACTION_SIMILARITY", d.compaction.similarity),
            min_cluster,
            max_cluster,
            max_clusters_per_tenant: env.usize_pos(
                "AETERNA_COMPACTION_MAX_CLUSTERS_PER_TENANT",
                d.compaction.max_clusters_per_tenant,
            ),
            llm_calls_per_hour: env.u32(
                "AETERNA_COMPACTION_LLM_CALLS_PER_HOUR",
                d.compaction.llm_calls_per_hour,
            ),
        };

        let zoom_in = ZoomInConfig {
            threshold: env.unit_f32("AETERNA_ZOOM_IN_THRESHOLD", d.zoom_in.threshold),
            max_sources: env.usize_pos("AETERNA_ZOOM_IN_MAX_SOURCES", d.zoom_in.max_sources),
            timeout: env
                .parsed::<u64>("AETERNA_ZOOM_IN_TIMEOUT_MS", |v| *v > 0)
                .map_or(d.zoom_in.timeout, Duration::from_millis),
        };

        let proposal = ProposalJobConfig {
            enabled: env.bool("AETERNA_REWARD_PROPOSAL_ENABLED", d.proposal.enabled),
            interval: env.secs("AETERNA_REWARD_PROPOSAL_INTERVAL_SECS", d.proposal.interval),
            min_importance: env.unit_f32(
                "AETERNA_REWARD_PROPOSAL_MIN_IMPORTANCE",
                d.proposal.min_importance,
            ),
            min_positive: env.u32(
                "AETERNA_REWARD_PROPOSAL_MIN_POSITIVE",
                d.proposal.min_positive,
            ),
            lookback_secs: env.i64_pos(
                "AETERNA_REWARD_PROPOSAL_LOOKBACK_SECS",
                d.proposal.lookback_secs,
            ),
            max_per_tenant: env.usize_pos(
                "AETERNA_REWARD_PROPOSAL_MAX_PER_TENANT",
                d.proposal.max_per_tenant,
            ),
        };

        Self {
            enabled: env.bool("AETERNA_CONSOLIDATION_ENABLED", d.enabled),
            deadline_fraction: env
                .parsed::<f64>("AETERNA_CONSOLIDATION_DEADLINE_FRACTION", |v| {
                    *v > 0.0 && *v <= 1.0
                })
                .unwrap_or(d.deadline_fraction),
            lease: env.secs("AETERNA_CONSOLIDATION_LEASE_SECS", d.lease),
            trajectory_episode_window_secs: env.i64_pos(
                "AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS",
                d.trajectory_episode_window_secs,
            ),
            trajectory_retention_days: env
                .parsed::<u32>("AETERNA_TRAJECTORY_RETENTION_DAYS", |v| *v > 0)
                .unwrap_or(d.trajectory_retention_days),
            replay,
            compaction,
            zoom_in,
            proposal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use storage::consolidation_store::InMemoryConsolidationCursor;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn defaults_match_the_design_table() {
        let c = ConsolidationConfig::from_lookup(&|_| None);
        assert_eq!(c, ConsolidationConfig::default());
        assert!(!c.enabled);
        assert!((c.deadline_fraction - 0.8).abs() < f64::EPSILON);
        assert_eq!(c.lease, Duration::from_mins(10));
        assert_eq!(c.trajectory_episode_window_secs, 3_600);
        assert_eq!(c.trajectory_retention_days, 90);
        assert!(c.replay.enabled);
        assert_eq!(c.replay.interval, Duration::from_hours(1));
        assert_eq!(c.replay.episode_idle_secs, 1_800);
        assert_eq!(c.replay.lookback_secs, 604_800);
        assert_eq!(c.replay.min_negative, 2);
        assert!((c.replay.max_reward_sum + 0.5).abs() < f32::EPSILON);
        assert_eq!(c.replay.llm_calls_per_hour, 20);
        assert_eq!(c.replay.target_layer, MemoryLayer::Project);
        assert_eq!(c.compaction.interval, Duration::from_hours(24));
        assert_eq!(c.compaction.min_age_secs, 604_800);
        assert!((c.compaction.max_importance - 0.5).abs() < f32::EPSILON);
        assert!((c.compaction.similarity - 0.85).abs() < f32::EPSILON);
        assert_eq!(
            (c.compaction.min_cluster, c.compaction.max_cluster),
            (3, 20)
        );
        assert_eq!(c.compaction.max_clusters_per_tenant, 50);
        assert_eq!(c.compaction.llm_calls_per_hour, 30);
        assert!((c.zoom_in.threshold - 0.6).abs() < f32::EPSILON);
        assert_eq!(c.zoom_in.max_sources, 10);
        assert_eq!(c.zoom_in.timeout, Duration::from_millis(50));
        assert_eq!(c.proposal.interval, Duration::from_hours(6));
        assert!((c.proposal.min_importance - 0.85).abs() < f32::EPSILON);
        assert_eq!(c.proposal.min_positive, 3);
        assert_eq!(c.proposal.lookback_secs, 2_592_000);
        assert_eq!(c.proposal.max_per_tenant, 20);
    }

    #[test]
    fn env_values_override_defaults() {
        let c = ConsolidationConfig::from_lookup(&lookup(&[
            ("AETERNA_CONSOLIDATION_ENABLED", "true"),
            ("AETERNA_HINDSIGHT_REPLAY_ENABLED", "false"),
            ("AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS", "120"),
            ("AETERNA_HINDSIGHT_REPLAY_MAX_REWARD_SUM", "-1.5"),
            ("AETERNA_HINDSIGHT_REPLAY_TARGET_LAYER", "Team"),
            ("AETERNA_COMPACTION_MIN_CLUSTER", "4"),
            ("AETERNA_COMPACTION_MAX_CLUSTER", "8"),
            ("AETERNA_COMPACTION_SIMILARITY", "0.9"),
            ("AETERNA_ZOOM_IN_TIMEOUT_MS", "250"),
            ("AETERNA_REWARD_PROPOSAL_MIN_POSITIVE", "5"),
            ("AETERNA_CONSOLIDATION_DEADLINE_FRACTION", "0.5"),
            ("AETERNA_CONSOLIDATION_LEASE_SECS", "60"),
            ("AETERNA_TRAJECTORY_RETENTION_DAYS", "30"),
        ]));
        assert!(c.enabled);
        assert!(!c.replay.enabled);
        assert_eq!(c.replay.interval, Duration::from_mins(2));
        assert!((c.replay.max_reward_sum + 1.5).abs() < f32::EPSILON);
        assert_eq!(c.replay.target_layer, MemoryLayer::Team);
        assert_eq!((c.compaction.min_cluster, c.compaction.max_cluster), (4, 8));
        assert!((c.compaction.similarity - 0.9).abs() < f32::EPSILON);
        assert_eq!(c.zoom_in.timeout, Duration::from_millis(250));
        assert_eq!(c.proposal.min_positive, 5);
        assert!((c.deadline_fraction - 0.5).abs() < f64::EPSILON);
        assert_eq!(c.lease, Duration::from_mins(1));
        assert_eq!(c.trajectory_retention_days, 30);
    }

    #[test]
    fn invalid_values_fall_back_to_defaults() {
        let c = ConsolidationConfig::from_lookup(&lookup(&[
            ("AETERNA_CONSOLIDATION_ENABLED", "maybe"),
            ("AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS", "0"),
            ("AETERNA_HINDSIGHT_REPLAY_TARGET_LAYER", "nowhere"),
            ("AETERNA_COMPACTION_SIMILARITY", "1.5"),
            ("AETERNA_COMPACTION_MIN_CLUSTER", "1"),
            ("AETERNA_ZOOM_IN_MAX_SOURCES", "-3"),
            ("AETERNA_CONSOLIDATION_DEADLINE_FRACTION", "2"),
        ]));
        let d = ConsolidationConfig::default();
        assert_eq!(c, d);
    }

    #[test]
    fn max_cluster_is_never_below_min_cluster() {
        let c = ConsolidationConfig::from_lookup(&lookup(&[
            ("AETERNA_COMPACTION_MIN_CLUSTER", "6"),
            ("AETERNA_COMPACTION_MAX_CLUSTER", "4"),
        ]));
        assert_eq!((c.compaction.min_cluster, c.compaction.max_cluster), (6, 6));
    }

    #[test]
    fn system_context_validates_the_tenant() {
        let ctx = system_context("acme").expect("ctx");
        assert_eq!(ctx.tenant_id.as_str(), "acme");
        assert_eq!(ctx.user_id.as_str(), SYSTEM_USER_ID);
        assert!(system_context("").is_err());
    }

    /// Job that sleeps per tenant and can fail one tenant.
    struct ScriptedJob {
        sleep: Duration,
        fail_tenant: Option<&'static str>,
        calls: AtomicU32,
        visited: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ConsolidationJob for ScriptedJob {
        fn kind(&self) -> JobKind {
            JobKind::Compaction
        }

        async fn run_for_tenant(
            &self,
            ctx: &TenantContext,
            _deadline: &JobDeadline,
        ) -> Result<TenantReport, ConsolidationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.visited.lock().unwrap().push(ctx.tenant_id.to_string());
            tokio::time::sleep(self.sleep).await;
            if self.fail_tenant == Some(ctx.tenant_id.as_str()) {
                return Err(ConsolidationError::Memory("boom".to_string()));
            }
            Ok(TenantReport {
                items_done: 1,
                ..TenantReport::default()
            })
        }
    }

    fn tenants() -> Vec<String> {
        ["t3", "t1", "t2", "t4"]
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[tokio::test]
    async fn run_job_stops_at_the_deadline_and_resumes_from_the_cursor() {
        let cursor = InMemoryConsolidationCursor::new();
        let job = ScriptedJob {
            sleep: Duration::from_millis(60),
            fail_tenant: None,
            calls: AtomicU32::new(0),
            visited: std::sync::Mutex::new(Vec::new()),
        };

        let first = run_job(
            &job,
            tenants(),
            &cursor,
            JobDeadline::after(Duration::from_millis(100)),
        )
        .await;
        assert!(first.deadline_hit);
        assert_eq!(first.tenants_visited, 2);
        assert_eq!(first.items_done, 2);
        assert_eq!(
            cursor.last_tenant(JobKind::Compaction).as_deref(),
            Some("t2")
        );

        let second = run_job(
            &job,
            tenants(),
            &cursor,
            JobDeadline::after(Duration::from_secs(10)),
        )
        .await;
        assert!(!second.deadline_hit);
        assert_eq!(second.tenants_visited, 4);
        assert_eq!(
            *job.visited.lock().unwrap(),
            vec!["t1", "t2", "t3", "t4", "t1", "t2"]
        );
    }

    #[test]
    fn each_run_is_counted_with_its_completeness() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let cursor = InMemoryConsolidationCursor::new();
                let job = ScriptedJob {
                    sleep: Duration::ZERO,
                    fail_tenant: None,
                    calls: AtomicU32::new(0),
                    visited: std::sync::Mutex::new(Vec::new()),
                };
                let deadline = || JobDeadline::after(Duration::from_secs(10));
                run_job(&job, tenants(), &cursor, deadline()).await;
                run_job(&job, tenants(), &cursor, deadline()).await;
                run_job(&job, tenants(), &cursor, JobDeadline::after(Duration::ZERO)).await;
            });
        });
        // A snapshot drains the counters: take one and read both labels.
        let snapshot = snapshotter.snapshot().into_vec();
        let count = |complete: &str| {
            snapshot
                .iter()
                .find(|(key, ..)| {
                    key.key().name() == "consolidation_runs_total"
                        && key
                            .key()
                            .labels()
                            .any(|l| l.key() == "complete" && l.value() == complete)
                })
                .map(|(_, _, _, v)| v.clone())
        };
        assert!(matches!(count("true"), Some(DebugValue::Counter(2))));
        assert!(matches!(count("false"), Some(DebugValue::Counter(1))));
    }

    #[tokio::test]
    async fn an_expired_deadline_visits_no_tenant() {
        let cursor = InMemoryConsolidationCursor::new();
        let job = ScriptedJob {
            sleep: Duration::ZERO,
            fail_tenant: None,
            calls: AtomicU32::new(0),
            visited: std::sync::Mutex::new(Vec::new()),
        };
        let report = run_job(&job, tenants(), &cursor, JobDeadline::after(Duration::ZERO)).await;
        assert!(report.deadline_hit);
        assert_eq!(job.calls.load(Ordering::SeqCst), 0);
        assert_eq!(cursor.last_tenant(JobKind::Compaction), None);
    }

    #[tokio::test]
    async fn a_failing_tenant_does_not_stop_the_others() {
        let cursor = InMemoryConsolidationCursor::new();
        let job = ScriptedJob {
            sleep: Duration::ZERO,
            fail_tenant: Some("t2"),
            calls: AtomicU32::new(0),
            visited: std::sync::Mutex::new(Vec::new()),
        };
        let report = run_job(
            &job,
            tenants(),
            &cursor,
            JobDeadline::after(Duration::from_secs(10)),
        )
        .await;
        assert_eq!(report.tenants_visited, 4);
        assert_eq!(report.tenants_failed, 1);
        assert_eq!(report.items_done, 3);
        assert_eq!(
            cursor.last_tenant(JobKind::Compaction).as_deref(),
            Some("t4")
        );
    }

    #[tokio::test]
    async fn a_tenant_interrupted_by_the_deadline_is_resumed_next_run() {
        struct Interrupting;
        #[async_trait]
        impl ConsolidationJob for Interrupting {
            fn kind(&self) -> JobKind {
                JobKind::HindsightReplay
            }
            async fn run_for_tenant(
                &self,
                ctx: &TenantContext,
                _: &JobDeadline,
            ) -> Result<TenantReport, ConsolidationError> {
                Ok(TenantReport {
                    deadline_hit: ctx.tenant_id.as_str() == "t2",
                    ..TenantReport::default()
                })
            }
        }
        let cursor = InMemoryConsolidationCursor::new();
        let report = run_job(
            &Interrupting,
            tenants(),
            &cursor,
            JobDeadline::after(Duration::from_secs(10)),
        )
        .await;
        assert!(report.deadline_hit);
        assert_eq!(report.tenants_visited, 2);
        assert_eq!(
            cursor.last_tenant(JobKind::HindsightReplay).as_deref(),
            Some("t1")
        );
    }
}
