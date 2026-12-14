//! Durable link-job queue and shared LLM call budget for the asynchronous
//! graph linker (design D9/D11 of `add-temporal-associative-graph`).
//!
//! * [`GraphLinkQueue`]: enqueue / claim (lease) / complete / fail / defer / gc.
//! * [`LlmJobBudget`]: per-tenant, per-hour counter for background LLM calls.
//! * [`PgGraphLinkQueue`]: Postgres implementation of both traits, safe for
//!   many replicas (`FOR UPDATE SKIP LOCKED`, lease expiry, owner-checked
//!   state transitions).
//! * [`InMemoryGraphLinkQueue`]: single-process implementation for tests and
//!   local development. It must never be used by a multi-replica deployment.
//!
//! Identifiers are plain strings (`tenant_id`, `memory_id`) so this module does
//! not depend on graph types.
//!
//! Semantics shared by both implementations:
//! * `complete` and `defer` only act on rows the caller still owns
//!   (`status = 'leased'` and `lease_owner = owner`); for a stale owner they are
//!   a silent no-op. `fail` returns [`QueueError::LeaseLost`] in that case,
//!   because it has no meaningful status to return.
//! * `claim` never leaves a tenant with more than `max_inflight_per_tenant`
//!   live leases, also within one call and across concurrent claimers (the
//!   Postgres claim is serialised; see `CLAIM_SQL`).
//! * Reclaiming an expired lease counts the lost attempt (`attempts += 1`); a
//!   job whose expired lease would reach `max_attempts` becomes `dead` instead
//!   of being leased again, so a job that crashes its worker cannot retry
//!   forever.
//! * `try_consume` with `limit_per_hour = 0` never grants a call. Budget
//!   windows are garbage-collected by `LlmJobBudget::gc_windows`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Timelike, Utc};
use mk_core::types::MemoryLayer;
use parking_lot::Mutex;
use sqlx::{PgPool, Row, postgres::PgRow};
use thiserror::Error;

/// Linker prompt/algorithm version stamped on every job.
pub const DEFAULT_LINKER_VERSION: &str = "v1";
/// Maximum stored length of `last_error`.
pub const MAX_ERROR_LEN: usize = 1_000;
/// Upper bound of the retry backoff.
pub const MAX_BACKOFF: Duration = Duration::from_hours(1);

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("job {job_id} is not leased by this owner (lease lost or expired)")]
    LeaseLost { job_id: i64 },
    #[error("invalid terminal status for complete(): {0}")]
    InvalidStatus(JobStatus),
    #[error("unknown memory layer in stored job: {0}")]
    InvalidLayer(String),
    #[error("unknown job status in stored job: {0}")]
    UnknownStatus(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobStatus {
    Pending,
    Leased,
    Done,
    Skipped,
    Dead,
}

impl JobStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Pending => "pending",
            JobStatus::Leased => "leased",
            JobStatus::Done => "done",
            JobStatus::Skipped => "skipped",
            JobStatus::Dead => "dead",
        }
    }

    fn parse(s: &str) -> Result<Self, QueueError> {
        match s {
            "pending" => Ok(JobStatus::Pending),
            "leased" => Ok(JobStatus::Leased),
            "done" => Ok(JobStatus::Done),
            "skipped" => Ok(JobStatus::Skipped),
            "dead" => Ok(JobStatus::Dead),
            other => Err(QueueError::UnknownStatus(other.to_string())),
        }
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Number of a tenant's link jobs in each status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct LinkStatusCounts {
    pub pending: u64,
    pub leased: u64,
    pub done: u64,
    pub skipped: u64,
    pub dead: u64,
}

impl LinkStatusCounts {
    /// Jobs not finished yet (`pending` + `leased`).
    #[must_use]
    pub fn open(&self) -> u64 {
        self.pending + self.leased
    }

    /// All jobs, finished or not.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.open() + self.done + self.skipped + self.dead
    }

    fn add(&mut self, status: JobStatus, n: u64) {
        match status {
            JobStatus::Pending => self.pending += n,
            JobStatus::Leased => self.leased += n,
            JobStatus::Done => self.done += n,
            JobStatus::Skipped => self.skipped += n,
            JobStatus::Dead => self.dead += n,
        }
    }
}

/// A claimed (or inspected) link job.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkJob {
    pub id: i64,
    pub tenant_id: String,
    pub memory_id: String,
    pub memory_layer: MemoryLayer,
    pub linker_version: String,
    pub status: JobStatus,
    pub attempts: u32,
    pub not_before: DateTime<Utc>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[async_trait]
pub trait GraphLinkQueue: Send + Sync {
    /// Enqueue a link job. `Ok(true)` = newly enqueued, `Ok(false)` = a job
    /// for `(tenant_id, memory_id, linker_version)` already exists.
    ///
    /// `owner` holds the memory's stamped owner identifiers, keyed by the
    /// owner keys of `mk_core::visibility` (`user_id`, `agent_id`,
    /// `session_id`, `project_id`, `team_id`, `org_id`; others are
    /// ignored), so job counts can apply the memory visibility rule.
    async fn enqueue(
        &self,
        tenant_id: &str,
        memory_id: &str,
        layer: MemoryLayer,
        owner: &std::collections::BTreeMap<String, String>,
    ) -> Result<bool, QueueError>;

    /// Lease up to `max` runnable jobs (pending and due, or leased with an
    /// expired lease) to `owner` for `lease`, in `(not_before, id)` order,
    /// never giving a tenant more than `max_inflight_per_tenant` live leases.
    /// Reclaiming an expired lease counts one attempt; a reclaimed job that
    /// reaches `max_attempts` becomes [`JobStatus::Dead`] and is not returned.
    async fn claim(
        &self,
        owner: &str,
        lease: Duration,
        max: usize,
        max_inflight_per_tenant: usize,
        max_attempts: u32,
    ) -> Result<Vec<LinkJob>, QueueError>;

    /// Finish a job as [`JobStatus::Done`] or [`JobStatus::Skipped`]. No-op if
    /// `owner` no longer holds the lease.
    async fn complete(&self, job_id: i64, owner: &str, status: JobStatus)
    -> Result<(), QueueError>;

    /// Record a failed attempt. Returns [`JobStatus::Dead`] when
    /// `attempts >= max_attempts`, otherwise [`JobStatus::Pending`] with
    /// exponential backoff. Errors with [`QueueError::LeaseLost`] if `owner`
    /// no longer holds the lease.
    async fn fail(
        &self,
        job_id: i64,
        owner: &str,
        error: &str,
        max_attempts: u32,
    ) -> Result<JobStatus, QueueError>;

    /// Return the job to `pending` at `until` without counting an attempt.
    /// No-op if `owner` no longer holds the lease.
    async fn defer(&self, job_id: i64, owner: &str, until: DateTime<Utc>)
    -> Result<(), QueueError>;

    /// Delete done/skipped/dead jobs last updated more than `older_than` ago.
    async fn gc(&self, older_than: Duration) -> Result<u64, QueueError>;

    /// Number of jobs in `pending` status (all tenants, due or not). Feeds the
    /// `graph_linker_queue_depth` gauge.
    async fn pending_count(&self) -> Result<u64, QueueError>;

    /// Job counts per status of the memories in `ctx`'s tenant that `ctx`
    /// can see (the owner given to [`Self::enqueue`] under the memory
    /// visibility rule, `mk_core::visibility`), every linker version. Done,
    /// skipped and dead jobs are counted until `gc` removes them.
    async fn visible_status_counts(
        &self,
        ctx: &mk_core::types::TenantContext,
    ) -> Result<LinkStatusCounts, QueueError> {
        let _ = ctx;
        Err(QueueError::InvalidArgument(
            "visible_status_counts is not supported by this queue".to_string(),
        ))
    }
}

#[async_trait]
pub trait LlmJobBudget: Send + Sync {
    /// `Ok(true)` = consumed one unit; `Ok(false)` = exhausted for this window.
    async fn try_consume(
        &self,
        tenant_id: &str,
        job_kind: &str,
        limit_per_hour: u32,
    ) -> Result<bool, QueueError>;

    /// End of the budget window that contains `now` (next full hour, UTC).
    fn window_end(&self, now: DateTime<Utc>) -> DateTime<Utc>;

    /// Delete budget windows that started more than `older_than` ago.
    /// Returns the number of windows removed.
    async fn gc_windows(&self, older_than: Duration) -> Result<u64, QueueError>;
}

/// Error recorded on a job whose expired lease used up its last attempt.
pub const LEASE_EXPIRED_ERROR: &str = "lease expired (worker lost) at max attempts";

/// Retry delay after the `attempts`-th failed attempt (1-based):
/// `min(2^attempts * 10s, 1h)`.
#[must_use]
pub fn backoff_delay(attempts: u32) -> Duration {
    let exp = attempts.min(20);
    let secs = (1u64 << exp).saturating_mul(10);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

fn hour_start(now: DateTime<Utc>) -> DateTime<Utc> {
    now.with_minute(0)
        .and_then(|t| t.with_second(0))
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(now)
}

fn window_end_of(now: DateTime<Utc>) -> DateTime<Utc> {
    hour_start(now) + chrono::Duration::hours(1)
}

fn truncate_error(error: &str) -> String {
    error.chars().take(MAX_ERROR_LEN).collect()
}

fn to_chrono(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).unwrap_or(chrono::Duration::days(365))
}

// ---------------------------------------------------------------------------
// In-memory implementation
// ---------------------------------------------------------------------------

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Default)]
struct InMemoryState {
    next_id: i64,
    jobs: Vec<LinkJob>,
    updated_at: HashMap<i64, DateTime<Utc>>,
    /// Owner identifiers given to `enqueue`, per job id.
    owners: HashMap<i64, std::collections::BTreeMap<String, String>>,
    budget: HashMap<(String, String, DateTime<Utc>), u32>,
}

/// Single-process queue and budget for tests and local development.
pub struct InMemoryGraphLinkQueue {
    state: Mutex<InMemoryState>,
    clock: Clock,
}

impl Default for InMemoryGraphLinkQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryGraphLinkQueue {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(Utc::now))
    }

    /// Use an injectable clock (deterministic tests).
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            state: Mutex::new(InMemoryState::default()),
            clock,
        }
    }

    /// Snapshot of a job by id (inspection in tests).
    #[must_use]
    pub fn get(&self, job_id: i64) -> Option<LinkJob> {
        self.state
            .lock()
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .cloned()
    }

    /// Number of stored jobs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state.lock().jobs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl GraphLinkQueue for InMemoryGraphLinkQueue {
    async fn enqueue(
        &self,
        tenant_id: &str,
        memory_id: &str,
        layer: MemoryLayer,
        owner: &std::collections::BTreeMap<String, String>,
    ) -> Result<bool, QueueError> {
        let now = (self.clock)();
        let mut st = self.state.lock();
        if st.jobs.iter().any(|j| {
            j.tenant_id == tenant_id
                && j.memory_id == memory_id
                && j.linker_version == DEFAULT_LINKER_VERSION
        }) {
            return Ok(false);
        }
        st.next_id += 1;
        let id = st.next_id;
        st.jobs.push(LinkJob {
            id,
            tenant_id: tenant_id.to_string(),
            memory_id: memory_id.to_string(),
            memory_layer: layer,
            linker_version: DEFAULT_LINKER_VERSION.to_string(),
            status: JobStatus::Pending,
            attempts: 0,
            not_before: now,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
        });
        st.updated_at.insert(id, now);
        st.owners.insert(id, owner.clone());
        Ok(true)
    }

    async fn claim(
        &self,
        owner: &str,
        lease: Duration,
        max: usize,
        max_inflight_per_tenant: usize,
        max_attempts: u32,
    ) -> Result<Vec<LinkJob>, QueueError> {
        let now = (self.clock)();
        let expires = now + to_chrono(lease);
        let mut st = self.state.lock();

        // Expired leases whose lost attempt exhausts the job become dead.
        let mut dead = Vec::new();
        for j in &mut st.jobs {
            if j.status == JobStatus::Leased
                && j.lease_expires_at.is_some_and(|e| e < now)
                && j.attempts + 1 >= max_attempts
            {
                j.attempts += 1;
                j.status = JobStatus::Dead;
                j.lease_owner = None;
                j.lease_expires_at = None;
                j.last_error = Some(LEASE_EXPIRED_ERROR.to_string());
                dead.push(j.id);
            }
        }
        for id in dead {
            st.updated_at.insert(id, now);
        }

        let mut live: HashMap<String, usize> = HashMap::new();
        for j in &st.jobs {
            if j.status == JobStatus::Leased && j.lease_expires_at.is_some_and(|e| e >= now) {
                *live.entry(j.tenant_id.clone()).or_default() += 1;
            }
        }

        let mut candidates: Vec<(DateTime<Utc>, i64, String)> = st
            .jobs
            .iter()
            .filter(|j| match j.status {
                JobStatus::Pending => j.not_before <= now,
                JobStatus::Leased => j.lease_expires_at.is_some_and(|e| e < now),
                _ => false,
            })
            .map(|j| (j.not_before, j.id, j.tenant_id.clone()))
            .collect();
        candidates.sort();

        // Per-tenant ranking: a candidate is taken only while its tenant's
        // live leases (existing plus taken in this call) stay under the cap.
        let mut claimed = Vec::new();
        for (_, id, tenant) in candidates {
            if claimed.len() >= max {
                break;
            }
            let n = live.entry(tenant).or_default();
            if *n >= max_inflight_per_tenant {
                continue;
            }
            if let Some(job) = st.jobs.iter_mut().find(|j| j.id == id) {
                if job.status == JobStatus::Leased {
                    job.attempts += 1;
                }
                job.status = JobStatus::Leased;
                job.lease_owner = Some(owner.to_string());
                job.lease_expires_at = Some(expires);
                claimed.push(job.clone());
                *n += 1;
            }
            st.updated_at.insert(id, now);
        }
        Ok(claimed)
    }

    async fn complete(
        &self,
        job_id: i64,
        owner: &str,
        status: JobStatus,
    ) -> Result<(), QueueError> {
        if !matches!(status, JobStatus::Done | JobStatus::Skipped) {
            return Err(QueueError::InvalidStatus(status));
        }
        let now = (self.clock)();
        let mut st = self.state.lock();
        if let Some(job) = st.jobs.iter_mut().find(|j| {
            j.id == job_id
                && j.status == JobStatus::Leased
                && j.lease_owner.as_deref() == Some(owner)
        }) {
            job.status = status;
            job.lease_owner = None;
            job.lease_expires_at = None;
            st.updated_at.insert(job_id, now);
        }
        Ok(())
    }

    async fn fail(
        &self,
        job_id: i64,
        owner: &str,
        error: &str,
        max_attempts: u32,
    ) -> Result<JobStatus, QueueError> {
        let now = (self.clock)();
        let mut st = self.state.lock();
        let job = st
            .jobs
            .iter_mut()
            .find(|j| {
                j.id == job_id
                    && j.status == JobStatus::Leased
                    && j.lease_owner.as_deref() == Some(owner)
            })
            .ok_or(QueueError::LeaseLost { job_id })?;
        job.attempts += 1;
        job.last_error = Some(truncate_error(error));
        job.lease_owner = None;
        job.lease_expires_at = None;
        if job.attempts >= max_attempts {
            job.status = JobStatus::Dead;
        } else {
            job.status = JobStatus::Pending;
            job.not_before = now + to_chrono(backoff_delay(job.attempts));
        }
        let status = job.status;
        st.updated_at.insert(job_id, now);
        Ok(status)
    }

    async fn defer(
        &self,
        job_id: i64,
        owner: &str,
        until: DateTime<Utc>,
    ) -> Result<(), QueueError> {
        let now = (self.clock)();
        let mut st = self.state.lock();
        if let Some(job) = st.jobs.iter_mut().find(|j| {
            j.id == job_id
                && j.status == JobStatus::Leased
                && j.lease_owner.as_deref() == Some(owner)
        }) {
            job.status = JobStatus::Pending;
            job.not_before = until;
            job.lease_owner = None;
            job.lease_expires_at = None;
            st.updated_at.insert(job_id, now);
        }
        Ok(())
    }

    async fn gc(&self, older_than: Duration) -> Result<u64, QueueError> {
        let cutoff = (self.clock)() - to_chrono(older_than);
        let mut st = self.state.lock();
        let doomed: Vec<i64> = st
            .jobs
            .iter()
            .filter(|j| {
                matches!(
                    j.status,
                    JobStatus::Done | JobStatus::Skipped | JobStatus::Dead
                ) && st.updated_at.get(&j.id).is_some_and(|u| *u < cutoff)
            })
            .map(|j| j.id)
            .collect();
        st.jobs.retain(|j| !doomed.contains(&j.id));
        for id in &doomed {
            st.updated_at.remove(id);
        }
        Ok(doomed.len() as u64)
    }

    async fn pending_count(&self) -> Result<u64, QueueError> {
        let st = self.state.lock();
        Ok(st
            .jobs
            .iter()
            .filter(|j| j.status == JobStatus::Pending)
            .count() as u64)
    }

    async fn visible_status_counts(
        &self,
        ctx: &mk_core::types::TenantContext,
    ) -> Result<LinkStatusCounts, QueueError> {
        let st = self.state.lock();
        let mut counts = LinkStatusCounts::default();
        let none = std::collections::BTreeMap::new();
        for job in st
            .jobs
            .iter()
            .filter(|j| j.tenant_id == ctx.tenant_id.as_str())
        {
            let owner = st.owners.get(&job.id).unwrap_or(&none);
            let visible = mk_core::visibility::owner_visible(job.memory_layer, ctx, |k| {
                owner.get(k).map(String::as_str).filter(|v| !v.is_empty())
            });
            if visible {
                counts.add(job.status, 1);
            }
        }
        Ok(counts)
    }
}

#[async_trait]
impl LlmJobBudget for InMemoryGraphLinkQueue {
    async fn try_consume(
        &self,
        tenant_id: &str,
        job_kind: &str,
        limit_per_hour: u32,
    ) -> Result<bool, QueueError> {
        if limit_per_hour == 0 {
            return Ok(false);
        }
        let window = hour_start((self.clock)());
        let mut st = self.state.lock();
        let calls = st
            .budget
            .entry((tenant_id.to_string(), job_kind.to_string(), window))
            .or_insert(0);
        if *calls < limit_per_hour {
            *calls += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn window_end(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        window_end_of(now)
    }

    async fn gc_windows(&self, older_than: Duration) -> Result<u64, QueueError> {
        let cutoff = (self.clock)() - to_chrono(older_than);
        let mut st = self.state.lock();
        let before = st.budget.len();
        st.budget.retain(|(_, _, window), _| *window >= cutoff);
        Ok((before - st.budget.len()) as u64)
    }
}

// ---------------------------------------------------------------------------
// Postgres implementation
// ---------------------------------------------------------------------------

/// Postgres-backed queue and budget (tables from migration 041).
#[derive(Clone)]
pub struct PgGraphLinkQueue {
    pool: PgPool,
}

/// Advisory lock key that serialises `claim` across all replicas
/// (`pg_advisory_xact_lock`, released at commit).
const CLAIM_LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('aeterna:graph_link_jobs:claim', 0))";

/// Expired leases whose lost attempt reaches `max_attempts` ($1) become dead.
const DEAD_ON_RECLAIM_SQL: &str = r"
UPDATE graph_link_jobs SET status = 'dead', attempts = attempts + 1,
       lease_owner = NULL, lease_expires_at = NULL, last_error = $2, updated_at = now()
WHERE status = 'leased' AND lease_expires_at < now() AND attempts + 1 >= $1";

/// Claim under `CLAIM_LOCK_SQL`, in the same transaction.
///
/// Why this is race-free (the Postgres integration test cannot run in every
/// environment, so the reasoning is recorded here):
/// * The per-tenant cap needs the number of live leases *including* those
///   taken by concurrent claimers. A `count(*)` sub-select only sees its own
///   statement snapshot, and `FOR UPDATE SKIP LOCKED` hides rows other
///   claimers are leasing, so two pods (or one call with `LIMIT 10`) could
///   lease past the cap. Claims therefore take one transaction-scoped
///   advisory lock first. Claimers run one at a time; under READ COMMITTED
///   each statement after the lock takes a fresh snapshot that includes every
///   claim committed before the lock was granted.
/// * Within one call, `row_number() OVER (PARTITION BY tenant_id ORDER BY
///   not_before, id)` ranks a tenant's runnable jobs; a job is picked only if
///   `live + rank <= cap`, so one call never takes more than the remaining
///   room of a tenant.
/// * `complete`/`fail`/`defer` do not take the lock; they only release
///   leases, which can only make the count smaller, so a concurrent release
///   never makes a claim exceed the cap. The final `UPDATE` re-checks that the
///   row is still runnable (READ COMMITTED re-evaluates the predicate on the
///   latest row version), so a job completed meanwhile is not re-leased.
/// * Serialising claims costs one short transaction per poll per pod (about
///   one per second per pod), which is negligible.
/// * A reclaimed expired lease counts the lost attempt.
const CLAIM_SQL: &str = r"
WITH live AS (
  SELECT tenant_id, count(*) AS n FROM graph_link_jobs
  WHERE status = 'leased' AND lease_expires_at >= now()
  GROUP BY tenant_id
), runnable AS (
  SELECT c.id, c.tenant_id, c.not_before FROM graph_link_jobs c
  WHERE (c.status = 'pending' AND c.not_before <= now())
     OR (c.status = 'leased'  AND c.lease_expires_at < now())
), ranked AS (
  SELECT r.id, r.not_before,
         row_number() OVER (PARTITION BY r.tenant_id ORDER BY r.not_before, r.id) AS rnk,
         COALESCE(l.n, 0) AS live
  FROM runnable r LEFT JOIN live l ON l.tenant_id = r.tenant_id
), picked AS (
  SELECT id FROM ranked WHERE live + rnk <= $4::bigint
  ORDER BY not_before, id LIMIT $3::bigint
)
UPDATE graph_link_jobs j SET status = 'leased', lease_owner = $1,
       attempts = CASE WHEN j.status = 'leased' THEN j.attempts + 1 ELSE j.attempts END,
       lease_expires_at = now() + make_interval(secs => $2), updated_at = now()
FROM picked
WHERE j.id = picked.id
  AND ((j.status = 'pending' AND j.not_before <= now())
    OR (j.status = 'leased' AND j.lease_expires_at < now()))
RETURNING j.id, j.tenant_id, j.memory_id, j.memory_layer, j.linker_version,
          j.status, j.attempts, j.not_before, j.lease_owner,
          j.lease_expires_at, j.last_error";

const FAIL_SQL: &str = r"
UPDATE graph_link_jobs SET
    attempts = attempts + 1,
    status = CASE WHEN attempts + 1 >= $4 THEN 'dead' ELSE 'pending' END,
    not_before = CASE WHEN attempts + 1 >= $4 THEN not_before
                      ELSE now() + make_interval(
                          secs => LEAST(power(2, LEAST(attempts + 1, 20)) * 10, 3600)::double precision)
                 END,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = $3, updated_at = now()
WHERE id = $1 AND lease_owner = $2 AND status = 'leased'
RETURNING status";

/// Consume one unit if `calls < $3`. The `WHERE $3 > 0` guard makes a zero
/// limit grant nothing (the plain `VALUES (..., 1)` insert of the first call
/// in a window would otherwise bypass the `calls < $3` check).
const BUDGET_SQL: &str = r"
INSERT INTO llm_job_budget (tenant_id, job_kind, window_start, calls)
SELECT $1, $2, date_trunc('hour', now()), 1 WHERE $3::integer > 0
ON CONFLICT (tenant_id, job_kind, window_start)
DO UPDATE SET calls = llm_job_budget.calls + 1 WHERE llm_job_budget.calls < $3
RETURNING calls";

impl PgGraphLinkQueue {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn row_to_job(row: &PgRow) -> Result<LinkJob, QueueError> {
        let layer: String = row.try_get("memory_layer")?;
        let status: String = row.try_get("status")?;
        let attempts: i32 = row.try_get("attempts")?;
        Ok(LinkJob {
            id: row.try_get("id")?,
            tenant_id: row.try_get("tenant_id")?,
            memory_id: row.try_get("memory_id")?,
            memory_layer: layer
                .parse::<MemoryLayer>()
                .map_err(|_| QueueError::InvalidLayer(layer.clone()))?,
            linker_version: row.try_get("linker_version")?,
            status: JobStatus::parse(&status)?,
            attempts: u32::try_from(attempts).unwrap_or(0),
            not_before: row.try_get("not_before")?,
            lease_owner: row.try_get("lease_owner")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

#[async_trait]
impl GraphLinkQueue for PgGraphLinkQueue {
    async fn enqueue(
        &self,
        tenant_id: &str,
        memory_id: &str,
        layer: MemoryLayer,
        owner: &std::collections::BTreeMap<String, String>,
    ) -> Result<bool, QueueError> {
        let id = |key: &str| owner.get(key).filter(|v| !v.is_empty()).cloned();
        let row = sqlx::query(
            "INSERT INTO graph_link_jobs (tenant_id, memory_id, memory_layer, linker_version, \
                 user_id, agent_id, session_id, project_id, team_id, org_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (tenant_id, memory_id, linker_version) DO NOTHING \
             RETURNING id",
        )
        .bind(tenant_id)
        .bind(memory_id)
        .bind(layer.to_string())
        .bind(DEFAULT_LINKER_VERSION)
        .bind(id("user_id"))
        .bind(id("agent_id"))
        .bind(id("session_id"))
        .bind(id("project_id"))
        .bind(id("team_id"))
        .bind(id("org_id"))
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    async fn claim(
        &self,
        owner: &str,
        lease: Duration,
        max: usize,
        max_inflight_per_tenant: usize,
        max_attempts: u32,
    ) -> Result<Vec<LinkJob>, QueueError> {
        let to_i64 = |v: usize| i64::try_from(v).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        sqlx::query(CLAIM_LOCK_SQL).execute(&mut *tx).await?;
        sqlx::query(DEAD_ON_RECLAIM_SQL)
            .bind(i32::try_from(max_attempts).unwrap_or(i32::MAX))
            .bind(LEASE_EXPIRED_ERROR)
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(CLAIM_SQL)
            .bind(owner)
            .bind(lease.as_secs_f64())
            .bind(to_i64(max))
            .bind(to_i64(max_inflight_per_tenant))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut jobs = rows
            .iter()
            .map(Self::row_to_job)
            .collect::<Result<Vec<_>, _>>()?;
        jobs.sort_by_key(|j| (j.not_before, j.id));
        Ok(jobs)
    }

    async fn complete(
        &self,
        job_id: i64,
        owner: &str,
        status: JobStatus,
    ) -> Result<(), QueueError> {
        if !matches!(status, JobStatus::Done | JobStatus::Skipped) {
            return Err(QueueError::InvalidStatus(status));
        }
        sqlx::query(
            "UPDATE graph_link_jobs SET status = $3, lease_owner = NULL, \
             lease_expires_at = NULL, updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND status = 'leased'",
        )
        .bind(job_id)
        .bind(owner)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn fail(
        &self,
        job_id: i64,
        owner: &str,
        error: &str,
        max_attempts: u32,
    ) -> Result<JobStatus, QueueError> {
        let row = sqlx::query(FAIL_SQL)
            .bind(job_id)
            .bind(owner)
            .bind(truncate_error(error))
            .bind(i32::try_from(max_attempts).unwrap_or(i32::MAX))
            .fetch_optional(&self.pool)
            .await?
            .ok_or(QueueError::LeaseLost { job_id })?;
        let status: String = row.try_get("status")?;
        JobStatus::parse(&status)
    }

    async fn defer(
        &self,
        job_id: i64,
        owner: &str,
        until: DateTime<Utc>,
    ) -> Result<(), QueueError> {
        sqlx::query(
            "UPDATE graph_link_jobs SET status = 'pending', not_before = $3, \
             lease_owner = NULL, lease_expires_at = NULL, updated_at = now() \
             WHERE id = $1 AND lease_owner = $2 AND status = 'leased'",
        )
        .bind(job_id)
        .bind(owner)
        .bind(until)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn gc(&self, older_than: Duration) -> Result<u64, QueueError> {
        let res = sqlx::query(
            "DELETE FROM graph_link_jobs \
             WHERE status IN ('done','skipped','dead') \
               AND updated_at < now() - make_interval(secs => $1)",
        )
        .bind(older_than.as_secs_f64())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    async fn pending_count(&self) -> Result<u64, QueueError> {
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM graph_link_jobs WHERE status = 'pending'")
                .fetch_one(&self.pool)
                .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn visible_status_counts(
        &self,
        ctx: &mk_core::types::TenantContext,
    ) -> Result<LinkStatusCounts, QueueError> {
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT status, count(*) AS n FROM graph_link_jobs WHERE tenant_id = ",
        );
        query.push_bind(ctx.tenant_id.as_str()).push(" AND ");
        crate::owner_sql::push_visible(&mut query, ctx, &mk_core::visibility::ALL_LAYERS);
        query.push(" GROUP BY status");
        let rows = query.build().fetch_all(&self.pool).await?;
        let mut counts = LinkStatusCounts::default();
        for row in rows {
            let status: String = row.try_get("status")?;
            let n: i64 = row.try_get("n")?;
            counts.add(JobStatus::parse(&status)?, u64::try_from(n).unwrap_or(0));
        }
        Ok(counts)
    }
}

#[async_trait]
impl LlmJobBudget for PgGraphLinkQueue {
    async fn try_consume(
        &self,
        tenant_id: &str,
        job_kind: &str,
        limit_per_hour: u32,
    ) -> Result<bool, QueueError> {
        if limit_per_hour == 0 {
            return Ok(false);
        }
        let row = sqlx::query(BUDGET_SQL)
            .bind(tenant_id)
            .bind(job_kind)
            .bind(i32::try_from(limit_per_hour).unwrap_or(i32::MAX))
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    fn window_end(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        window_end_of(now)
    }

    async fn gc_windows(&self, older_than: Duration) -> Result<u64, QueueError> {
        let res = sqlx::query(
            "DELETE FROM llm_job_budget WHERE window_start < now() - make_interval(secs => $1)",
        )
        .bind(older_than.as_secs_f64())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    struct TestClock(Arc<Mutex<DateTime<Utc>>>);
    impl TestClock {
        fn new() -> (Self, InMemoryGraphLinkQueue) {
            let t = Arc::new(Mutex::new(
                Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 0).unwrap(),
            ));
            let t2 = Arc::clone(&t);
            let q = InMemoryGraphLinkQueue::with_clock(Arc::new(move || *t2.lock()));
            (Self(t), q)
        }
        fn advance(&self, secs: i64) {
            *self.0.lock() += chrono::Duration::seconds(secs);
        }
    }

    const LEASE: Duration = Duration::from_mins(1);

    #[tokio::test]
    async fn status_counts_are_per_tenant_status_and_visibility() {
        use mk_core::types::{TenantContext, TenantId, UserId};
        let (_c, q) = TestClock::new();
        let px: std::collections::BTreeMap<String, String> =
            [("project_id".to_string(), "px".to_string())].into();
        let py: std::collections::BTreeMap<String, String> =
            [("project_id".to_string(), "py".to_string())].into();
        for m in ["m1", "m2", "m3"] {
            q.enqueue("t1", m, MemoryLayer::Project, &px).await.unwrap();
        }
        q.enqueue("t1", "m4", MemoryLayer::Project, &py)
            .await
            .unwrap();
        q.enqueue("t2", "m1", MemoryLayer::Project, &px)
            .await
            .unwrap();
        let leased = q.claim("w1", LEASE, 2, 10, 5).await.unwrap();
        q.complete(leased[0].id, "w1", JobStatus::Done)
            .await
            .unwrap();
        let member = |tenant: &str, project: &str| {
            let mut ctx = TenantContext::new(
                TenantId::new(tenant.to_string()).unwrap(),
                UserId::new("u".to_string()).unwrap(),
            );
            ctx.scope.project_id = Some(project.to_string());
            ctx
        };
        let t1 = q.visible_status_counts(&member("t1", "px")).await.unwrap();
        assert_eq!(
            t1,
            LinkStatusCounts {
                pending: 1,
                leased: 1,
                done: 1,
                skipped: 0,
                dead: 0
            }
        );
        assert_eq!(t1.open(), 2);
        assert_eq!(t1.total(), 3);
        assert_eq!(
            q.visible_status_counts(&member("t1", "py"))
                .await
                .unwrap()
                .total(),
            1
        );
        assert_eq!(
            q.visible_status_counts(&member("t2", "px"))
                .await
                .unwrap()
                .total(),
            1
        );
        // No project in scope: no Project-layer job is visible.
        let mut bare = member("t1", "px");
        bare.scope.project_id = None;
        assert_eq!(
            q.visible_status_counts(&bare).await.unwrap(),
            LinkStatusCounts::default()
        );
    }

    #[tokio::test]
    async fn enqueue_is_idempotent() {
        let (_c, q) = TestClock::new();
        assert!(
            q.enqueue(
                "t1",
                "m1",
                MemoryLayer::User,
                &std::collections::BTreeMap::new()
            )
            .await
            .unwrap()
        );
        assert!(
            !q.enqueue(
                "t1",
                "m1",
                MemoryLayer::User,
                &std::collections::BTreeMap::new()
            )
            .await
            .unwrap()
        );
        assert!(
            q.enqueue(
                "t2",
                "m1",
                MemoryLayer::User,
                &std::collections::BTreeMap::new()
            )
            .await
            .unwrap()
        );
        assert_eq!(q.len(), 2);
    }

    #[tokio::test]
    async fn claim_respects_leases_and_order() {
        let (_c, q) = TestClock::new();
        for i in 0..3 {
            q.enqueue(
                "t1",
                &format!("m{i}"),
                MemoryLayer::Project,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        let a = q.claim("w1", LEASE, 2, 10, 5).await.unwrap();
        assert_eq!(
            a.iter().map(|j| j.memory_id.as_str()).collect::<Vec<_>>(),
            ["m0", "m1"]
        );
        assert!(a.iter().all(|j| j.status == JobStatus::Leased));
        let b = q.claim("w2", LEASE, 10, 10, 5).await.unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].memory_id, "m2");
        assert!(q.claim("w3", LEASE, 10, 10, 5).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn expired_lease_is_reclaimed_and_stale_owner_is_noop() {
        let (c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let first = q.claim("w1", LEASE, 1, 10, 5).await.unwrap();
        let id = first[0].id;
        c.advance(61);
        let second = q.claim("w2", LEASE, 1, 10, 5).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].lease_owner.as_deref(), Some("w2"));

        q.complete(id, "w1", JobStatus::Done).await.unwrap();
        assert_eq!(q.get(id).unwrap().status, JobStatus::Leased);
        assert!(matches!(
            q.fail(id, "w1", "late", 5).await,
            Err(QueueError::LeaseLost { .. })
        ));
        q.complete(id, "w2", JobStatus::Done).await.unwrap();
        assert_eq!(q.get(id).unwrap().status, JobStatus::Done);
    }

    #[tokio::test]
    async fn per_tenant_inflight_cap_applies() {
        let (_c, q) = TestClock::new();
        for i in 0..4 {
            q.enqueue(
                "t1",
                &format!("m{i}"),
                MemoryLayer::User,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        q.enqueue(
            "t2",
            "x",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(q.claim("w", LEASE, 1, 2, 5).await.unwrap().len(), 1);
        assert_eq!(q.claim("w", LEASE, 1, 2, 5).await.unwrap().len(), 1);
        // t1 now has 2 live leases: the next claim must skip t1 and take t2.
        let third = q.claim("w", LEASE, 5, 2, 5).await.unwrap();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].tenant_id, "t2");
    }

    #[tokio::test]
    async fn single_claim_never_exceeds_per_tenant_cap() {
        let (_c, q) = TestClock::new();
        for i in 0..5 {
            q.enqueue(
                "t1",
                &format!("m{i}"),
                MemoryLayer::User,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        for i in 0..3 {
            q.enqueue(
                "t2",
                &format!("x{i}"),
                MemoryLayer::User,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        let got = q.claim("w", LEASE, 10, 2, 5).await.unwrap();
        let per = |t: &str| got.iter().filter(|j| j.tenant_id == t).count();
        assert_eq!((per("t1"), per("t2")), (2, 2));
        // Order is still (not_before, id) overall.
        let ids: Vec<i64> = got.iter().map(|j| j.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted);
    }

    #[tokio::test]
    async fn successive_claimers_share_the_per_tenant_cap() {
        let (_c, q) = TestClock::new();
        for i in 0..6 {
            q.enqueue(
                "t1",
                &format!("m{i}"),
                MemoryLayer::User,
                &std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        let a = q.claim("pod-a", LEASE, 1, 2, 5).await.unwrap();
        let b = q.claim("pod-b", LEASE, 5, 2, 5).await.unwrap();
        let c = q.claim("pod-c", LEASE, 5, 2, 5).await.unwrap();
        assert_eq!((a.len(), b.len(), c.len()), (1, 1, 0));
        // Completing one frees exactly one slot.
        q.complete(a[0].id, "pod-a", JobStatus::Done).await.unwrap();
        assert_eq!(q.claim("pod-c", LEASE, 5, 2, 5).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reclaimed_lease_counts_an_attempt_and_poison_job_dies() {
        let (c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "poison",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let mut leases = 0;
        loop {
            let got = q.claim("w", LEASE, 1, 2, 3).await.unwrap();
            if got.is_empty() {
                break;
            }
            assert_eq!(got[0].attempts, leases, "attempts on lease {leases}");
            leases += 1;
            assert!(leases <= 3, "poison job leased forever");
            // The worker crashes; the lease expires.
            c.advance(61);
        }
        assert_eq!(leases, 3);
        let job = q.get(1).unwrap();
        assert_eq!(job.status, JobStatus::Dead);
        assert_eq!(job.attempts, 3);
        assert_eq!(job.last_error.as_deref(), Some(LEASE_EXPIRED_ERROR));
    }

    #[tokio::test]
    async fn zero_budget_never_grants() {
        let (_c, q) = TestClock::new();
        assert!(!q.try_consume("t1", "graph_linker", 0).await.unwrap());
        assert!(!q.try_consume("t1", "graph_linker", 0).await.unwrap());
    }

    #[tokio::test]
    async fn budget_windows_are_garbage_collected() {
        let (c, q) = TestClock::new();
        assert!(q.try_consume("t1", "graph_linker", 5).await.unwrap());
        c.advance(3 * 3600);
        assert!(q.try_consume("t1", "graph_linker", 5).await.unwrap());
        assert_eq!(q.gc_windows(Duration::from_hours(2)).await.unwrap(), 1);
        assert_eq!(q.gc_windows(Duration::from_hours(2)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn backoff_schedule_then_dead() {
        let (c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let mut expected_wait = [20, 40, 80, 160];
        for wait in expected_wait.iter_mut() {
            let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
            let st = q.fail(job.id, "w", "boom", 5).await.unwrap();
            assert_eq!(st, JobStatus::Pending);
            // Not claimable just before the backoff elapses.
            c.advance(*wait - 1);
            assert!(q.claim("w", LEASE, 1, 10, 5).await.unwrap().is_empty());
            c.advance(1);
        }
        let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
        assert_eq!(job.attempts, 4);
        assert_eq!(
            q.fail(job.id, "w", "boom", 5).await.unwrap(),
            JobStatus::Dead
        );
        c.advance(100_000);
        assert!(q.claim("w", LEASE, 1, 10, 5).await.unwrap().is_empty());
    }

    #[test]
    fn backoff_is_capped_at_one_hour() {
        assert_eq!(backoff_delay(1), Duration::from_secs(20));
        assert_eq!(backoff_delay(2), Duration::from_secs(40));
        assert_eq!(backoff_delay(8), Duration::from_secs(2560));
        assert_eq!(backoff_delay(9), MAX_BACKOFF);
        assert_eq!(backoff_delay(1000), MAX_BACKOFF);
    }

    #[tokio::test]
    async fn fail_truncates_error() {
        let (_c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
        q.fail(job.id, "w", &"x".repeat(5_000), 5).await.unwrap();
        assert_eq!(
            q.get(job.id).unwrap().last_error.unwrap().len(),
            MAX_ERROR_LEN
        );
    }

    #[tokio::test]
    async fn defer_does_not_count_an_attempt() {
        let (c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
        let until = q.window_end((q.clock)());
        q.defer(job.id, "w", until).await.unwrap();
        let j = q.get(job.id).unwrap();
        assert_eq!((j.status, j.attempts), (JobStatus::Pending, 0));
        assert!(q.claim("w", LEASE, 1, 10, 5).await.unwrap().is_empty());
        c.advance(31 * 60);
        assert_eq!(q.claim("w", LEASE, 1, 10, 5).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn complete_rejects_non_terminal_status() {
        let (_c, q) = TestClock::new();
        assert!(matches!(
            q.complete(1, "w", JobStatus::Pending).await,
            Err(QueueError::InvalidStatus(JobStatus::Pending))
        ));
    }

    #[tokio::test]
    async fn gc_removes_only_old_finished_jobs() {
        let (c, q) = TestClock::new();
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        q.enqueue(
            "t1",
            "m2",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
        q.complete(job.id, "w", JobStatus::Done).await.unwrap();
        c.advance(8 * 24 * 3600);
        assert_eq!(q.gc(Duration::from_hours(168)).await.unwrap(), 1);
        assert_eq!(q.len(), 1);
    }

    #[tokio::test]
    async fn pending_count_counts_only_pending_jobs() {
        let (_c, q) = TestClock::new();
        assert_eq!(q.pending_count().await.unwrap(), 0);
        q.enqueue(
            "t1",
            "m1",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        q.enqueue(
            "t1",
            "m2",
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(q.pending_count().await.unwrap(), 2);
        let job = q.claim("w", LEASE, 1, 10, 5).await.unwrap().remove(0);
        assert_eq!(q.pending_count().await.unwrap(), 1, "leased is not pending");
        q.complete(job.id, "w", JobStatus::Done).await.unwrap();
        assert_eq!(q.pending_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn budget_allows_exactly_limit_per_window() {
        let (c, q) = TestClock::new();
        let mut ok = 0;
        for _ in 0..10 {
            if q.try_consume("t1", "graph_linker", 3).await.unwrap() {
                ok += 1;
            }
        }
        assert_eq!(ok, 3);
        // Other tenant and other kind are independent.
        assert!(q.try_consume("t2", "graph_linker", 3).await.unwrap());
        assert!(q.try_consume("t1", "compaction", 3).await.unwrap());
        // Next hour resets.
        c.advance(31 * 60);
        assert!(q.try_consume("t1", "graph_linker", 3).await.unwrap());
    }

    #[test]
    fn window_end_is_next_full_hour() {
        let (_c, q) = TestClock::new();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 15).unwrap();
        assert_eq!(
            q.window_end(now),
            Utc.with_ymd_and_hms(2026, 1, 1, 11, 0, 0).unwrap()
        );
        let on_hour = Utc.with_ymd_and_hms(2026, 1, 1, 11, 0, 0).unwrap();
        assert_eq!(
            q.window_end(on_hour),
            Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
        );
    }

    #[test]
    fn job_status_round_trips() {
        for s in [
            JobStatus::Pending,
            JobStatus::Leased,
            JobStatus::Done,
            JobStatus::Skipped,
            JobStatus::Dead,
        ] {
            assert_eq!(JobStatus::parse(s.as_str()).unwrap(), s);
        }
        assert!(JobStatus::parse("bogus").is_err());
    }
}
