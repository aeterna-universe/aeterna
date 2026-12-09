//! Ledger, compaction membership and round-robin cursor of the sleep
//! consolidation jobs (design D4/D6 of `add-sleep-consolidation`).
//!
//! * [`ConsolidationLedger`]: one row per `(tenant, job kind, subject)` with a
//!   lease. [`ConsolidationLedger::try_begin`] is the only way a job claims a
//!   subject, so at most one replica handles it and terminal rows are never
//!   redone.
//! * [`CompactionStore`]: which source memories a compaction summary stands
//!   for (`memory_compaction_members`).
//! * [`ConsolidationCursor`]: where the previous run of a job stopped, so a run
//!   that hit its deadline resumes after the last finished tenant.
//!
//! Implementations: `Pg*` (Postgres, safe for many replicas; ledger and
//! membership go through [`PostgresBackend::with_tenant_context`]) and
//! `InMemory*` (single process, tests and local development only).
//!
//! # `try_begin` state machine
//!
//! `attempts` counts the attempts *started*, including a running one.
//!
//! | existing row                                   | outcome                              |
//! | ---------------------------------------------- | ------------------------------------ |
//! | none                                           | insert `running`, `Started{1}`       |
//! | `running`, lease live                          | `LeasedElsewhere`                    |
//! | `running`, lease expired, `attempts < max`     | take over, `Started{attempts + 1}`   |
//! | `failed`, `attempts < max`                     | retry, `Started{attempts + 1}`       |
//! | `running` (expired) or `failed`, `attempts >= max` | becomes `dead`, `AlreadyHandled(Dead)` |
//! | `done` `skipped` `dead` `proposed` `rejected` `reverted` | `AlreadyHandled(status)`    |
//!
//! A takeover keeps the stored `result_ref` (for proposals: the branch name
//! decided by the first attempt). A subject can only be abandoned
//! (`abandon`) while its row is `running` and owned by the caller.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mk_core::types::{MemoryLayer, TenantContext};
use parking_lot::Mutex;
use sqlx::{PgPool, Row, postgres::PgRow};
use thiserror::Error;

use crate::postgres::{PostgresBackend, PostgresError};

/// Maximum stored length of `last_error`.
pub const MAX_LEDGER_ERROR_LEN: usize = 1_000;

/// Errors returned by the consolidation stores.
#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("postgres error: {0}")]
    Postgres(#[from] PostgresError),
    #[error("ledger row {kind}/{subject} is not running under this owner (lease lost)")]
    LeaseLost { kind: JobKind, subject: String },
    #[error("source memory {0} already belongs to another compaction summary")]
    SourceAlreadyCompacted(String),
    #[error("unknown job kind in stored row: {0}")]
    UnknownKind(String),
    #[error("unknown ledger status in stored row: {0}")]
    UnknownStatus(String),
    #[error("unknown memory layer in stored row: {0}")]
    UnknownLayer(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

/// Which consolidation job a ledger row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum JobKind {
    HindsightReplay,
    Compaction,
    RewardProposal,
}

impl JobKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::HindsightReplay => "hindsight_replay",
            JobKind::Compaction => "compaction",
            JobKind::RewardProposal => "reward_proposal",
        }
    }

    pub fn parse(s: &str) -> Result<Self, LedgerError> {
        match s {
            "hindsight_replay" => Ok(JobKind::HindsightReplay),
            "compaction" => Ok(JobKind::Compaction),
            "reward_proposal" => Ok(JobKind::RewardProposal),
            other => Err(LedgerError::UnknownKind(other.to_string())),
        }
    }
}

impl std::fmt::Display for JobKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// State of a ledger row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LedgerStatus {
    Running,
    Done,
    Skipped,
    Failed,
    Dead,
    Proposed,
    Rejected,
    Reverted,
}

impl LedgerStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LedgerStatus::Running => "running",
            LedgerStatus::Done => "done",
            LedgerStatus::Skipped => "skipped",
            LedgerStatus::Failed => "failed",
            LedgerStatus::Dead => "dead",
            LedgerStatus::Proposed => "proposed",
            LedgerStatus::Rejected => "rejected",
            LedgerStatus::Reverted => "reverted",
        }
    }

    pub fn parse(s: &str) -> Result<Self, LedgerError> {
        match s {
            "running" => Ok(LedgerStatus::Running),
            "done" => Ok(LedgerStatus::Done),
            "skipped" => Ok(LedgerStatus::Skipped),
            "failed" => Ok(LedgerStatus::Failed),
            "dead" => Ok(LedgerStatus::Dead),
            "proposed" => Ok(LedgerStatus::Proposed),
            "rejected" => Ok(LedgerStatus::Rejected),
            "reverted" => Ok(LedgerStatus::Reverted),
            other => Err(LedgerError::UnknownStatus(other.to_string())),
        }
    }

    /// `true` for every status except `running` and `failed`: the subject is
    /// never handled again.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !matches!(self, LedgerStatus::Running | LedgerStatus::Failed)
    }
}

impl std::fmt::Display for LedgerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of [`ConsolidationLedger::try_begin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginOutcome {
    /// The caller owns the subject now; `attempt` is 1-based.
    Started { attempt: u32 },
    /// The subject reached a state that is never redone.
    AlreadyHandled(LedgerStatus),
    /// Another owner holds a live lease.
    LeasedElsewhere,
}

/// One ledger row.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub tenant_id: String,
    pub job_kind: JobKind,
    pub subject_key: String,
    pub status: LedgerStatus,
    pub attempts: u32,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Corrective memory id | summary id | branch name.
    pub result_ref: Option<String>,
    pub pr_number: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[async_trait]
pub trait ConsolidationLedger: Send + Sync {
    /// Claim `subject` for `owner` for `lease`, per the state machine in the
    /// module docs. `result_ref` is stored on insert and kept on takeover.
    async fn try_begin(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        lease: Duration,
        max_attempts: u32,
        result_ref: Option<&str>,
    ) -> Result<BeginOutcome, LedgerError>;

    /// Move a row owned by `owner` out of `running` into `status` (not
    /// `Running`). `result_ref` and `pr_number` keep their stored value when
    /// `None`. Errors with [`LedgerError::LeaseLost`] when the row is not
    /// `running` under `owner`.
    async fn finish(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        status: LedgerStatus,
        result_ref: Option<&str>,
        pr_number: Option<i64>,
        error: Option<&str>,
    ) -> Result<(), LedgerError>;

    /// Delete a `running` row owned by `owner`. No-op otherwise.
    async fn abandon(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
    ) -> Result<(), LedgerError>;

    async fn get(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
    ) -> Result<Option<LedgerRow>, LedgerError>;

    /// Set `Rejected` (a proposal PR was closed unmerged) or `Reverted` (a
    /// compaction was undone) on a row that is not `running`, whoever owns
    /// it. Returns `false` when there is no such row. Any other status is an
    /// [`LedgerError::InvalidArgument`].
    async fn override_status(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        status: LedgerStatus,
    ) -> Result<bool, LedgerError>;
}

#[async_trait]
pub trait CompactionStore: Send + Sync {
    /// Record `members` (source id, source layer) of `summary_id`, in order.
    /// Idempotent for members already recorded under the same summary.
    /// A source that belongs to a different summary fails the whole call with
    /// [`LedgerError::SourceAlreadyCompacted`] and records nothing.
    async fn add_members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
        members: &[(String, MemoryLayer)],
    ) -> Result<(), LedgerError>;

    /// Members of `summary_id` in insertion order.
    async fn members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError>;

    /// The summary that `source_id` was compacted into, if any.
    async fn summary_of(
        &self,
        ctx: &TenantContext,
        source_id: &str,
    ) -> Result<Option<String>, LedgerError>;

    /// Delete every membership row of `summary_id` and return the removed
    /// members in insertion order.
    async fn remove_summary(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError>;
}

#[async_trait]
pub trait ConsolidationCursor: Send + Sync {
    /// `all` sorted ascending and de-duplicated, rotated so that tenants after
    /// the job's last finished tenant come first and the rest follow.
    async fn tenants_from_cursor(
        &self,
        kind: JobKind,
        all: &[String],
    ) -> Result<Vec<String>, LedgerError>;

    /// Remember that `tenant_id` is the last tenant `kind` finished.
    async fn advance(&self, kind: JobKind, tenant_id: &str) -> Result<(), LedgerError>;
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

fn truncate_error(error: &str) -> String {
    error.chars().take(MAX_LEDGER_ERROR_LEN).collect()
}

fn to_chrono(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).unwrap_or(chrono::Duration::days(365))
}

fn check_finish_status(status: LedgerStatus) -> Result<(), LedgerError> {
    if status == LedgerStatus::Running {
        return Err(LedgerError::InvalidArgument(
            "finish() cannot set status running".to_string(),
        ));
    }
    Ok(())
}

fn check_override_status(status: LedgerStatus) -> Result<(), LedgerError> {
    if !matches!(status, LedgerStatus::Rejected | LedgerStatus::Reverted) {
        return Err(LedgerError::InvalidArgument(format!(
            "override_status() only sets rejected or reverted, not {status}"
        )));
    }
    Ok(())
}

/// Rotate `all` (sorted, de-duplicated) after `last`.
fn rotate_after(all: &[String], last: Option<&str>) -> Vec<String> {
    let mut sorted: Vec<String> = all.to_vec();
    sorted.sort();
    sorted.dedup();
    let Some(last) = last else { return sorted };
    let split = sorted.partition_point(|t| t.as_str() <= last);
    let mut out = sorted.split_off(split);
    out.extend(sorted);
    out
}

fn unique_violation(err: &PostgresError) -> bool {
    matches!(
        err,
        PostgresError::Database(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505")
    )
}

// ---------------------------------------------------------------------------
// In-memory implementations
// ---------------------------------------------------------------------------

type LedgerKey = (String, JobKind, String);

/// Single-process ledger for tests and local development.
pub struct InMemoryConsolidationLedger {
    rows: Mutex<HashMap<LedgerKey, LedgerRow>>,
    clock: Clock,
}

impl Default for InMemoryConsolidationLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryConsolidationLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(Utc::now))
    }

    /// Use an injectable clock (deterministic tests).
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            rows: Mutex::new(HashMap::new()),
            clock,
        }
    }

    /// Number of stored rows (inspection in tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn key(ctx: &TenantContext, kind: JobKind, subject: &str) -> LedgerKey {
        (ctx.tenant_id.to_string(), kind, subject.to_string())
    }
}

#[async_trait]
impl ConsolidationLedger for InMemoryConsolidationLedger {
    async fn try_begin(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        lease: Duration,
        max_attempts: u32,
        result_ref: Option<&str>,
    ) -> Result<BeginOutcome, LedgerError> {
        let now = (self.clock)();
        let expires = now + to_chrono(lease);
        let mut rows = self.rows.lock();
        let key = Self::key(ctx, kind, subject);
        let Some(row) = rows.get_mut(&key) else {
            rows.insert(
                key,
                LedgerRow {
                    tenant_id: ctx.tenant_id.to_string(),
                    job_kind: kind,
                    subject_key: subject.to_string(),
                    status: LedgerStatus::Running,
                    attempts: 1,
                    lease_owner: Some(owner.to_string()),
                    lease_expires_at: Some(expires),
                    result_ref: result_ref.map(ToString::to_string),
                    pr_number: None,
                    last_error: None,
                    created_at: now,
                    updated_at: now,
                },
            );
            return Ok(BeginOutcome::Started { attempt: 1 });
        };

        let live = row.lease_expires_at.is_some_and(|e| e >= now);
        match row.status {
            LedgerStatus::Running if live => return Ok(BeginOutcome::LeasedElsewhere),
            LedgerStatus::Running | LedgerStatus::Failed => {}
            other => return Ok(BeginOutcome::AlreadyHandled(other)),
        }
        if row.attempts >= max_attempts {
            row.status = LedgerStatus::Dead;
            row.lease_owner = None;
            row.lease_expires_at = None;
            row.updated_at = now;
            return Ok(BeginOutcome::AlreadyHandled(LedgerStatus::Dead));
        }
        row.status = LedgerStatus::Running;
        row.attempts += 1;
        row.lease_owner = Some(owner.to_string());
        row.lease_expires_at = Some(expires);
        if row.result_ref.is_none() {
            row.result_ref = result_ref.map(ToString::to_string);
        }
        row.updated_at = now;
        Ok(BeginOutcome::Started {
            attempt: row.attempts,
        })
    }

    async fn finish(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        status: LedgerStatus,
        result_ref: Option<&str>,
        pr_number: Option<i64>,
        error: Option<&str>,
    ) -> Result<(), LedgerError> {
        check_finish_status(status)?;
        let now = (self.clock)();
        let mut rows = self.rows.lock();
        let row = rows
            .get_mut(&Self::key(ctx, kind, subject))
            .filter(|r| {
                r.status == LedgerStatus::Running && r.lease_owner.as_deref() == Some(owner)
            })
            .ok_or_else(|| LedgerError::LeaseLost {
                kind,
                subject: subject.to_string(),
            })?;
        row.status = status;
        if let Some(r) = result_ref {
            row.result_ref = Some(r.to_string());
        }
        if let Some(p) = pr_number {
            row.pr_number = Some(p);
        }
        row.last_error = error.map(truncate_error);
        row.lease_owner = None;
        row.lease_expires_at = None;
        row.updated_at = now;
        Ok(())
    }

    async fn abandon(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
    ) -> Result<(), LedgerError> {
        let mut rows = self.rows.lock();
        let key = Self::key(ctx, kind, subject);
        if rows.get(&key).is_some_and(|r| {
            r.status == LedgerStatus::Running && r.lease_owner.as_deref() == Some(owner)
        }) {
            rows.remove(&key);
        }
        Ok(())
    }

    async fn get(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
    ) -> Result<Option<LedgerRow>, LedgerError> {
        Ok(self
            .rows
            .lock()
            .get(&Self::key(ctx, kind, subject))
            .cloned())
    }

    async fn override_status(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        status: LedgerStatus,
    ) -> Result<bool, LedgerError> {
        check_override_status(status)?;
        let now = (self.clock)();
        let mut rows = self.rows.lock();
        match rows.get_mut(&Self::key(ctx, kind, subject)) {
            Some(row) if row.status != LedgerStatus::Running => {
                row.status = status;
                row.updated_at = now;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[derive(Default)]
struct MembershipState {
    /// (tenant, summary) -> members in insertion order.
    by_summary: HashMap<(String, String), Vec<(String, MemoryLayer)>>,
    /// (tenant, source) -> summary.
    by_source: HashMap<(String, String), String>,
}

/// Single-process compaction membership store for tests and local
/// development.
#[derive(Default)]
pub struct InMemoryCompactionStore {
    state: Mutex<MembershipState>,
}

impl InMemoryCompactionStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CompactionStore for InMemoryCompactionStore {
    async fn add_members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
        members: &[(String, MemoryLayer)],
    ) -> Result<(), LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let mut st = self.state.lock();
        for (source, _) in members {
            if st
                .by_source
                .get(&(tenant.clone(), source.clone()))
                .is_some_and(|s| s != summary_id)
            {
                return Err(LedgerError::SourceAlreadyCompacted(source.clone()));
            }
        }
        for (source, layer) in members {
            let key = (tenant.clone(), source.clone());
            if st.by_source.contains_key(&key) {
                continue;
            }
            st.by_source.insert(key, summary_id.to_string());
            st.by_summary
                .entry((tenant.clone(), summary_id.to_string()))
                .or_default()
                .push((source.clone(), *layer));
        }
        Ok(())
    }

    async fn members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
        Ok(self
            .state
            .lock()
            .by_summary
            .get(&(ctx.tenant_id.to_string(), summary_id.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn summary_of(
        &self,
        ctx: &TenantContext,
        source_id: &str,
    ) -> Result<Option<String>, LedgerError> {
        Ok(self
            .state
            .lock()
            .by_source
            .get(&(ctx.tenant_id.to_string(), source_id.to_string()))
            .cloned())
    }

    async fn remove_summary(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let mut st = self.state.lock();
        let removed = st
            .by_summary
            .remove(&(tenant.clone(), summary_id.to_string()))
            .unwrap_or_default();
        for (source, _) in &removed {
            st.by_source.remove(&(tenant.clone(), source.clone()));
        }
        Ok(removed)
    }
}

/// Single-process cursor for tests and local development.
#[derive(Default)]
pub struct InMemoryConsolidationCursor {
    last: Mutex<BTreeMap<JobKind, String>>,
}

impl InMemoryConsolidationCursor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current cursor of `kind` (inspection in tests).
    #[must_use]
    pub fn last_tenant(&self, kind: JobKind) -> Option<String> {
        self.last.lock().get(&kind).cloned()
    }
}

#[async_trait]
impl ConsolidationCursor for InMemoryConsolidationCursor {
    async fn tenants_from_cursor(
        &self,
        kind: JobKind,
        all: &[String],
    ) -> Result<Vec<String>, LedgerError> {
        let last = self.last.lock().get(&kind).cloned();
        Ok(rotate_after(all, last.as_deref()))
    }

    async fn advance(&self, kind: JobKind, tenant_id: &str) -> Result<(), LedgerError> {
        self.last.lock().insert(kind, tenant_id.to_string());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Postgres implementations
// ---------------------------------------------------------------------------

/// Takes the row when it is absent, or when it is `running` with an expired
/// lease or `failed`, and attempts are left. Returns nothing otherwise
/// (conflict with a row that must not be taken over).
const BEGIN_SQL: &str = r"
INSERT INTO consolidation_ledger
    (tenant_id, job_kind, subject_key, status, attempts, lease_owner, lease_expires_at, result_ref)
VALUES ($1, $2, $3, 'running', 1, $4, now() + make_interval(secs => $5), $6)
ON CONFLICT (tenant_id, job_kind, subject_key) DO UPDATE SET
    status = 'running',
    attempts = consolidation_ledger.attempts + 1,
    lease_owner = $4,
    lease_expires_at = now() + make_interval(secs => $5),
    result_ref = COALESCE(consolidation_ledger.result_ref, $6),
    updated_at = now()
WHERE consolidation_ledger.attempts < $7
  AND (consolidation_ledger.status = 'failed'
       OR (consolidation_ledger.status = 'running' AND consolidation_ledger.lease_expires_at < now()))
RETURNING attempts";

/// A `failed` or lease-expired `running` row that used its last attempt
/// becomes `dead`.
const MARK_DEAD_SQL: &str = r"
UPDATE consolidation_ledger
SET status = 'dead', lease_owner = NULL, lease_expires_at = NULL, updated_at = now()
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3 AND attempts >= $4
  AND (status = 'failed' OR (status = 'running' AND lease_expires_at < now()))";

const STATE_SQL: &str = r"
SELECT status, (lease_expires_at IS NOT NULL AND lease_expires_at >= now()) AS lease_live
FROM consolidation_ledger
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3";

const FINISH_SQL: &str = r"
UPDATE consolidation_ledger SET
    status = $5,
    result_ref = COALESCE($6, result_ref),
    pr_number = COALESCE($7, pr_number),
    last_error = $8,
    lease_owner = NULL, lease_expires_at = NULL, updated_at = now()
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3
  AND status = 'running' AND lease_owner = $4";

const ABANDON_SQL: &str = r"
DELETE FROM consolidation_ledger
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3
  AND status = 'running' AND lease_owner = $4";

const GET_SQL: &str = r"
SELECT tenant_id, job_kind, subject_key, status, attempts, lease_owner, lease_expires_at,
       result_ref, pr_number, last_error, created_at, updated_at
FROM consolidation_ledger
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3";

const OVERRIDE_SQL: &str = r"
UPDATE consolidation_ledger SET status = $4, updated_at = now()
WHERE tenant_id = $1 AND job_kind = $2 AND subject_key = $3 AND status <> 'running'";

/// Postgres ledger, tenant-scoped through `with_tenant_context`.
pub struct PgConsolidationLedger {
    backend: Arc<PostgresBackend>,
}

impl PgConsolidationLedger {
    #[must_use]
    pub fn new(backend: Arc<PostgresBackend>) -> Self {
        Self { backend }
    }

    fn row_to_ledger(row: &PgRow) -> Result<LedgerRow, LedgerError> {
        let kind: String = row.try_get("job_kind")?;
        let status: String = row.try_get("status")?;
        let attempts: i32 = row.try_get("attempts")?;
        Ok(LedgerRow {
            tenant_id: row.try_get("tenant_id")?,
            job_kind: JobKind::parse(&kind)?,
            subject_key: row.try_get("subject_key")?,
            status: LedgerStatus::parse(&status)?,
            attempts: u32::try_from(attempts).unwrap_or(0),
            lease_owner: row.try_get("lease_owner")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            result_ref: row.try_get("result_ref")?,
            pr_number: row.try_get("pr_number")?,
            last_error: row.try_get("last_error")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[async_trait]
impl ConsolidationLedger for PgConsolidationLedger {
    async fn try_begin(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        lease: Duration,
        max_attempts: u32,
        result_ref: Option<&str>,
    ) -> Result<BeginOutcome, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let subject = subject.to_string();
        let owner = owner.to_string();
        let result_ref = result_ref.map(ToString::to_string);
        let lease_secs = lease.as_secs_f64();
        let max = i32::try_from(max_attempts).unwrap_or(i32::MAX);
        let (started, state) = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let taken = sqlx::query(BEGIN_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .bind(&owner)
                        .bind(lease_secs)
                        .bind(&result_ref)
                        .bind(max)
                        .fetch_optional(&mut **tx)
                        .await?;
                    if let Some(row) = taken {
                        let attempts: i32 = row.try_get("attempts")?;
                        return Ok((Some(attempts), None));
                    }
                    sqlx::query(MARK_DEAD_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .bind(max)
                        .execute(&mut **tx)
                        .await?;
                    let row = sqlx::query(STATE_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .fetch_optional(&mut **tx)
                        .await?;
                    let state = match row {
                        Some(r) => Some((
                            r.try_get::<String, _>("status")?,
                            r.try_get::<bool, _>("lease_live")?,
                        )),
                        None => None,
                    };
                    Ok((None, state))
                })
            })
            .await?;
        if let Some(attempts) = started {
            return Ok(BeginOutcome::Started {
                attempt: u32::try_from(attempts).unwrap_or(1),
            });
        }
        match state {
            Some((status, live)) => {
                let status = LedgerStatus::parse(&status)?;
                if status == LedgerStatus::Running && live {
                    Ok(BeginOutcome::LeasedElsewhere)
                } else if status == LedgerStatus::Running {
                    // Lease expired between the two statements; the next run
                    // takes it over. Treat as busy now.
                    Ok(BeginOutcome::LeasedElsewhere)
                } else {
                    Ok(BeginOutcome::AlreadyHandled(status))
                }
            }
            // Deleted by `abandon` between the statements.
            None => Ok(BeginOutcome::LeasedElsewhere),
        }
    }

    async fn finish(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
        status: LedgerStatus,
        result_ref: Option<&str>,
        pr_number: Option<i64>,
        error: Option<&str>,
    ) -> Result<(), LedgerError> {
        check_finish_status(status)?;
        let tenant = ctx.tenant_id.to_string();
        let subject_s = subject.to_string();
        let owner = owner.to_string();
        let result_ref = result_ref.map(ToString::to_string);
        let error = error.map(truncate_error);
        let affected = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let res = sqlx::query(FINISH_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject_s)
                        .bind(&owner)
                        .bind(status.as_str())
                        .bind(&result_ref)
                        .bind(pr_number)
                        .bind(&error)
                        .execute(&mut **tx)
                        .await?;
                    Ok(res.rows_affected())
                })
            })
            .await?;
        if affected == 0 {
            return Err(LedgerError::LeaseLost {
                kind,
                subject: subject.to_string(),
            });
        }
        Ok(())
    }

    async fn abandon(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        owner: &str,
    ) -> Result<(), LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let subject = subject.to_string();
        let owner = owner.to_string();
        self.backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    sqlx::query(ABANDON_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .bind(&owner)
                        .execute(&mut **tx)
                        .await?;
                    Ok(())
                })
            })
            .await?;
        Ok(())
    }

    async fn get(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
    ) -> Result<Option<LedgerRow>, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let subject = subject.to_string();
        let row = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let row = sqlx::query(GET_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .fetch_optional(&mut **tx)
                        .await?;
                    Ok(row)
                })
            })
            .await?;
        row.as_ref().map(Self::row_to_ledger).transpose()
    }

    async fn override_status(
        &self,
        ctx: &TenantContext,
        kind: JobKind,
        subject: &str,
        status: LedgerStatus,
    ) -> Result<bool, LedgerError> {
        check_override_status(status)?;
        let tenant = ctx.tenant_id.to_string();
        let subject = subject.to_string();
        let affected = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let res = sqlx::query(OVERRIDE_SQL)
                        .bind(&tenant)
                        .bind(kind.as_str())
                        .bind(&subject)
                        .bind(status.as_str())
                        .execute(&mut **tx)
                        .await?;
                    Ok(res.rows_affected())
                })
            })
            .await?;
        Ok(affected > 0)
    }
}

/// Postgres compaction membership store, tenant-scoped through
/// `with_tenant_context`.
pub struct PgCompactionStore {
    backend: Arc<PostgresBackend>,
}

impl PgCompactionStore {
    #[must_use]
    pub fn new(backend: Arc<PostgresBackend>) -> Self {
        Self { backend }
    }

    fn parse_members(rows: &[PgRow]) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
        rows.iter()
            .map(|r| {
                let layer: String = r.try_get("source_layer")?;
                Ok((
                    r.try_get::<String, _>("source_id")?,
                    layer
                        .parse::<MemoryLayer>()
                        .map_err(|_| LedgerError::UnknownLayer(layer.clone()))?,
                ))
            })
            .collect()
    }
}

#[async_trait]
impl CompactionStore for PgCompactionStore {
    async fn add_members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
        members: &[(String, MemoryLayer)],
    ) -> Result<(), LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let summary = summary_id.to_string();
        let members: Vec<(String, MemoryLayer)> = members.to_vec();
        let now = Utc::now().timestamp();
        let conflict = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    // Pre-check so the common conflict does not abort the
                    // transaction; the UNIQUE constraint still guards races.
                    let ids: Vec<String> = members.iter().map(|(s, _)| s.clone()).collect();
                    let taken = sqlx::query(
                        "SELECT source_id FROM memory_compaction_members \
                         WHERE tenant_id = $1 AND source_id = ANY($2) AND summary_id <> $3 \
                         LIMIT 1",
                    )
                    .bind(&tenant)
                    .bind(&ids)
                    .bind(&summary)
                    .fetch_optional(&mut **tx)
                    .await?;
                    if let Some(row) = taken {
                        return Ok(Some(row.try_get::<String, _>("source_id")?));
                    }
                    for (pos, (source, layer)) in members.iter().enumerate() {
                        sqlx::query(
                            "INSERT INTO memory_compaction_members \
                             (tenant_id, summary_id, source_id, source_layer, position, created_at) \
                             VALUES ($1, $2, $3, $4, $5, $6) \
                             ON CONFLICT (tenant_id, summary_id, source_id) DO NOTHING",
                        )
                        .bind(&tenant)
                        .bind(&summary)
                        .bind(source)
                        .bind(layer.to_string())
                        .bind(i32::try_from(pos).unwrap_or(i32::MAX))
                        .bind(now)
                        .execute(&mut **tx)
                        .await?;
                    }
                    Ok(None)
                })
            })
            .await
            .map_err(|e| {
                if unique_violation(&e) {
                    LedgerError::SourceAlreadyCompacted("(concurrent insert)".to_string())
                } else {
                    LedgerError::Postgres(e)
                }
            })?;
        match conflict {
            Some(source) => Err(LedgerError::SourceAlreadyCompacted(source)),
            None => Ok(()),
        }
    }

    async fn members(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let summary = summary_id.to_string();
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(
                        "SELECT source_id, source_layer FROM memory_compaction_members \
                         WHERE tenant_id = $1 AND summary_id = $2 ORDER BY position, source_id",
                    )
                    .bind(&tenant)
                    .bind(&summary)
                    .fetch_all(&mut **tx)
                    .await?;
                    Ok(rows)
                })
            })
            .await?;
        Self::parse_members(&rows)
    }

    async fn summary_of(
        &self,
        ctx: &TenantContext,
        source_id: &str,
    ) -> Result<Option<String>, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let source = source_id.to_string();
        let row = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let row = sqlx::query(
                        "SELECT summary_id FROM memory_compaction_members \
                         WHERE tenant_id = $1 AND source_id = $2",
                    )
                    .bind(&tenant)
                    .bind(&source)
                    .fetch_optional(&mut **tx)
                    .await?;
                    Ok(row)
                })
            })
            .await?;
        Ok(row
            .map(|r| r.try_get::<String, _>("summary_id"))
            .transpose()?)
    }

    async fn remove_summary(
        &self,
        ctx: &TenantContext,
        summary_id: &str,
    ) -> Result<Vec<(String, MemoryLayer)>, LedgerError> {
        let tenant = ctx.tenant_id.to_string();
        let summary = summary_id.to_string();
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(
                        "DELETE FROM memory_compaction_members \
                         WHERE tenant_id = $1 AND summary_id = $2 \
                         RETURNING source_id, source_layer, position",
                    )
                    .bind(&tenant)
                    .bind(&summary)
                    .fetch_all(&mut **tx)
                    .await?;
                    Ok(rows)
                })
            })
            .await?;
        let mut keyed: Vec<(i32, String, MemoryLayer)> = Vec::with_capacity(rows.len());
        for (row, (id, layer)) in rows.iter().zip(Self::parse_members(&rows)?) {
            keyed.push((row.try_get("position")?, id, layer));
        }
        keyed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Ok(keyed.into_iter().map(|(_, id, l)| (id, l)).collect())
    }
}

/// Postgres cursor (control plane, no RLS).
pub struct PgConsolidationCursor {
    pool: PgPool,
}

impl PgConsolidationCursor {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ConsolidationCursor for PgConsolidationCursor {
    async fn tenants_from_cursor(
        &self,
        kind: JobKind,
        all: &[String],
    ) -> Result<Vec<String>, LedgerError> {
        let row =
            sqlx::query("SELECT last_tenant_id FROM consolidation_cursor WHERE job_kind = $1")
                .bind(kind.as_str())
                .fetch_optional(&self.pool)
                .await?;
        let last: Option<String> = match row {
            Some(r) => r.try_get("last_tenant_id")?,
            None => None,
        };
        Ok(rotate_after(all, last.as_deref()))
    }

    async fn advance(&self, kind: JobKind, tenant_id: &str) -> Result<(), LedgerError> {
        sqlx::query(
            "INSERT INTO consolidation_cursor (job_kind, last_tenant_id, updated_at) \
             VALUES ($1, $2, now()) \
             ON CONFLICT (job_kind) DO UPDATE SET last_tenant_id = $2, updated_at = now()",
        )
        .bind(kind.as_str())
        .bind(tenant_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};
    use std::sync::atomic::{AtomicI64, Ordering};

    const LEASE: Duration = Duration::from_mins(10);

    fn ctx(tenant: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new(tenant.to_string()).unwrap(),
            UserId::new("system:consolidation".to_string()).unwrap(),
        )
    }

    /// Ledger on a manually advanced clock.
    fn ledger() -> (InMemoryConsolidationLedger, Arc<AtomicI64>) {
        let secs = Arc::new(AtomicI64::new(1_700_000_000));
        let c = Arc::clone(&secs);
        let clock: Clock = Arc::new(move || {
            DateTime::from_timestamp(c.load(Ordering::SeqCst), 0).expect("valid timestamp")
        });
        (InMemoryConsolidationLedger::with_clock(clock), secs)
    }

    async fn begin(l: &InMemoryConsolidationLedger, owner: &str, max: u32) -> BeginOutcome {
        l.try_begin(
            &ctx("t1"),
            JobKind::HindsightReplay,
            "ep-1",
            owner,
            LEASE,
            max,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn fresh_subject_starts_with_attempt_one() {
        let (l, _) = ledger();
        assert_eq!(
            begin(&l, "a", 3).await,
            BeginOutcome::Started { attempt: 1 }
        );
        let row = l
            .get(&ctx("t1"), JobKind::HindsightReplay, "ep-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, LedgerStatus::Running);
        assert_eq!(row.lease_owner.as_deref(), Some("a"));
        assert_eq!(row.attempts, 1);
    }

    #[tokio::test]
    async fn running_with_live_lease_is_leased_elsewhere() {
        let (l, clock) = ledger();
        begin(&l, "a", 3).await;
        clock.fetch_add(599, Ordering::SeqCst);
        assert_eq!(begin(&l, "b", 3).await, BeginOutcome::LeasedElsewhere);
        // The owner is not special: its own live lease also blocks.
        assert_eq!(begin(&l, "a", 3).await, BeginOutcome::LeasedElsewhere);
    }

    #[tokio::test]
    async fn running_with_expired_lease_is_taken_over() {
        let (l, clock) = ledger();
        begin(&l, "a", 3).await;
        clock.fetch_add(601, Ordering::SeqCst);
        assert_eq!(
            begin(&l, "b", 3).await,
            BeginOutcome::Started { attempt: 2 }
        );
        let row = l
            .get(&ctx("t1"), JobKind::HindsightReplay, "ep-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.lease_owner.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn expired_running_row_at_max_attempts_becomes_dead() {
        let (l, clock) = ledger();
        begin(&l, "a", 1).await;
        clock.fetch_add(601, Ordering::SeqCst);
        assert_eq!(
            begin(&l, "b", 1).await,
            BeginOutcome::AlreadyHandled(LedgerStatus::Dead)
        );
        assert_eq!(
            begin(&l, "c", 1).await,
            BeginOutcome::AlreadyHandled(LedgerStatus::Dead)
        );
    }

    #[tokio::test]
    async fn failed_below_max_restarts_with_incremented_attempt() {
        let (l, _) = ledger();
        begin(&l, "a", 3).await;
        l.finish(
            &ctx("t1"),
            JobKind::HindsightReplay,
            "ep-1",
            "a",
            LedgerStatus::Failed,
            None,
            None,
            Some("llm error"),
        )
        .await
        .unwrap();
        assert_eq!(
            begin(&l, "b", 3).await,
            BeginOutcome::Started { attempt: 2 }
        );
        l.finish(
            &ctx("t1"),
            JobKind::HindsightReplay,
            "ep-1",
            "b",
            LedgerStatus::Failed,
            None,
            None,
            Some("llm error"),
        )
        .await
        .unwrap();
        assert_eq!(
            begin(&l, "c", 3).await,
            BeginOutcome::Started { attempt: 3 }
        );
    }

    #[tokio::test]
    async fn failed_at_max_attempts_becomes_dead() {
        let (l, _) = ledger();
        for attempt in 1..=2 {
            assert_eq!(begin(&l, "a", 2).await, BeginOutcome::Started { attempt });
            l.finish(
                &ctx("t1"),
                JobKind::HindsightReplay,
                "ep-1",
                "a",
                LedgerStatus::Failed,
                None,
                None,
                Some("boom"),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            begin(&l, "a", 2).await,
            BeginOutcome::AlreadyHandled(LedgerStatus::Dead)
        );
        let row = l
            .get(&ctx("t1"), JobKind::HindsightReplay, "ep-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, LedgerStatus::Dead);
        assert_eq!(row.last_error.as_deref(), Some("boom"));
    }

    #[tokio::test]
    async fn terminal_statuses_are_already_handled() {
        for status in [
            LedgerStatus::Done,
            LedgerStatus::Skipped,
            LedgerStatus::Dead,
            LedgerStatus::Proposed,
        ] {
            let (l, _) = ledger();
            begin(&l, "a", 3).await;
            l.finish(
                &ctx("t1"),
                JobKind::HindsightReplay,
                "ep-1",
                "a",
                status,
                Some("ref"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                begin(&l, "b", 3).await,
                BeginOutcome::AlreadyHandled(status),
                "{status}"
            );
            assert!(status.is_terminal());
        }
        assert!(!LedgerStatus::Running.is_terminal());
        assert!(!LedgerStatus::Failed.is_terminal());
    }

    #[tokio::test]
    async fn rejected_and_reverted_are_set_by_override_and_stay_terminal() {
        let (l, _) = ledger();
        let c = ctx("t1");
        let k = JobKind::RewardProposal;
        // No row yet.
        assert!(
            !l.override_status(&c, k, "m1", LedgerStatus::Rejected)
                .await
                .unwrap()
        );
        l.try_begin(&c, k, "m1", "a", LEASE, 3, Some("branch"))
            .await
            .unwrap();
        // Running rows cannot be overridden.
        assert!(
            !l.override_status(&c, k, "m1", LedgerStatus::Rejected)
                .await
                .unwrap()
        );
        l.finish(
            &c,
            k,
            "m1",
            "a",
            LedgerStatus::Proposed,
            None,
            Some(7),
            None,
        )
        .await
        .unwrap();
        assert!(
            l.override_status(&c, k, "m1", LedgerStatus::Rejected)
                .await
                .unwrap()
        );
        assert_eq!(
            l.try_begin(&c, k, "m1", "b", LEASE, 3, None).await.unwrap(),
            BeginOutcome::AlreadyHandled(LedgerStatus::Rejected)
        );
        assert!(matches!(
            l.override_status(&c, k, "m1", LedgerStatus::Done).await,
            Err(LedgerError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn takeover_keeps_stored_result_ref_and_finish_keeps_unset_fields() {
        let (l, clock) = ledger();
        let c = ctx("t1");
        let k = JobKind::RewardProposal;
        l.try_begin(
            &c,
            k,
            "m1",
            "a",
            LEASE,
            3,
            Some("governance/propose-m1-20260101"),
        )
        .await
        .unwrap();
        clock.fetch_add(601, Ordering::SeqCst);
        l.try_begin(&c, k, "m1", "b", LEASE, 3, Some("governance/other"))
            .await
            .unwrap();
        l.finish(
            &c,
            k,
            "m1",
            "b",
            LedgerStatus::Proposed,
            None,
            Some(42),
            None,
        )
        .await
        .unwrap();
        let row = l.get(&c, k, "m1").await.unwrap().unwrap();
        assert_eq!(
            row.result_ref.as_deref(),
            Some("governance/propose-m1-20260101")
        );
        assert_eq!(row.pr_number, Some(42));
        assert_eq!(row.status, LedgerStatus::Proposed);
        assert!(row.lease_owner.is_none() && row.lease_expires_at.is_none());
    }

    #[tokio::test]
    async fn finish_requires_the_current_owner() {
        let (l, clock) = ledger();
        let c = ctx("t1");
        let k = JobKind::HindsightReplay;
        l.try_begin(&c, k, "ep", "a", LEASE, 3, None).await.unwrap();
        let err = l
            .finish(&c, k, "ep", "b", LedgerStatus::Done, None, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, LedgerError::LeaseLost { .. }));
        // A takeover also invalidates the previous owner.
        clock.fetch_add(601, Ordering::SeqCst);
        l.try_begin(&c, k, "ep", "b", LEASE, 3, None).await.unwrap();
        assert!(matches!(
            l.finish(&c, k, "ep", "a", LedgerStatus::Done, None, None, None)
                .await,
            Err(LedgerError::LeaseLost { .. })
        ));
        assert!(matches!(
            l.finish(&c, k, "missing", "a", LedgerStatus::Done, None, None, None)
                .await,
            Err(LedgerError::LeaseLost { .. })
        ));
        assert!(matches!(
            l.finish(&c, k, "ep", "b", LedgerStatus::Running, None, None, None)
                .await,
            Err(LedgerError::InvalidArgument(_))
        ));
        l.finish(
            &c,
            k,
            "ep",
            "b",
            LedgerStatus::Done,
            Some("mem"),
            None,
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn abandon_deletes_only_a_running_row_of_the_owner() {
        let (l, _) = ledger();
        let c = ctx("t1");
        let k = JobKind::HindsightReplay;
        l.try_begin(&c, k, "ep", "a", LEASE, 3, None).await.unwrap();
        l.abandon(&c, k, "ep", "b").await.unwrap();
        assert!(l.get(&c, k, "ep").await.unwrap().is_some(), "not the owner");
        l.abandon(&c, k, "ep", "a").await.unwrap();
        assert!(l.get(&c, k, "ep").await.unwrap().is_none());
        // The subject can be begun again from scratch.
        assert_eq!(
            l.try_begin(&c, k, "ep", "b", LEASE, 3, None).await.unwrap(),
            BeginOutcome::Started { attempt: 1 }
        );
        // A done row is never deleted by abandon.
        l.finish(&c, k, "ep", "b", LedgerStatus::Done, None, None, None)
            .await
            .unwrap();
        l.abandon(&c, k, "ep", "b").await.unwrap();
        assert_eq!(
            l.get(&c, k, "ep").await.unwrap().unwrap().status,
            LedgerStatus::Done
        );
    }

    #[tokio::test]
    async fn ledger_is_scoped_by_tenant_and_kind() {
        let (l, _) = ledger();
        let (a, b) = (ctx("t1"), ctx("t2"));
        let k = JobKind::Compaction;
        l.try_begin(&a, k, "x", "o", LEASE, 3, None).await.unwrap();
        assert_eq!(
            l.try_begin(&b, k, "x", "o", LEASE, 3, None).await.unwrap(),
            BeginOutcome::Started { attempt: 1 }
        );
        assert_eq!(
            l.try_begin(&a, JobKind::HindsightReplay, "x", "o", LEASE, 3, None)
                .await
                .unwrap(),
            BeginOutcome::Started { attempt: 1 }
        );
        assert!(l.get(&ctx("t3"), k, "x").await.unwrap().is_none());
        assert_eq!(l.len(), 3);
    }

    #[test]
    fn job_kind_and_status_text_round_trip() {
        for k in [
            JobKind::HindsightReplay,
            JobKind::Compaction,
            JobKind::RewardProposal,
        ] {
            assert_eq!(JobKind::parse(k.as_str()).unwrap(), k);
        }
        for s in [
            LedgerStatus::Running,
            LedgerStatus::Done,
            LedgerStatus::Skipped,
            LedgerStatus::Failed,
            LedgerStatus::Dead,
            LedgerStatus::Proposed,
            LedgerStatus::Rejected,
            LedgerStatus::Reverted,
        ] {
            assert_eq!(LedgerStatus::parse(s.as_str()).unwrap(), s);
        }
        assert!(JobKind::parse("nope").is_err());
        assert!(LedgerStatus::parse("nope").is_err());
    }

    fn members(ids: &[&str]) -> Vec<(String, MemoryLayer)> {
        ids.iter()
            .map(|i| ((*i).to_string(), MemoryLayer::Session))
            .collect()
    }

    #[tokio::test]
    async fn compaction_members_round_trip_in_order() {
        let s = InMemoryCompactionStore::new();
        let c = ctx("t1");
        s.add_members(&c, "cmp_a", &members(&["m3", "m1", "m2"]))
            .await
            .unwrap();
        let got = s.members(&c, "cmp_a").await.unwrap();
        let ids: Vec<_> = got.iter().map(|(i, _)| i.as_str()).collect();
        assert_eq!(ids, vec!["m3", "m1", "m2"]);
        assert_eq!(
            s.summary_of(&c, "m1").await.unwrap().as_deref(),
            Some("cmp_a")
        );
        assert_eq!(s.summary_of(&c, "zzz").await.unwrap(), None);
    }

    #[tokio::test]
    async fn add_members_is_idempotent_for_the_same_summary() {
        let s = InMemoryCompactionStore::new();
        let c = ctx("t1");
        s.add_members(&c, "cmp_a", &members(&["m1", "m2"]))
            .await
            .unwrap();
        s.add_members(&c, "cmp_a", &members(&["m1", "m2", "m3"]))
            .await
            .unwrap();
        assert_eq!(s.members(&c, "cmp_a").await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_source_cannot_join_a_second_summary() {
        let s = InMemoryCompactionStore::new();
        let c = ctx("t1");
        s.add_members(&c, "cmp_a", &members(&["m1", "m2"]))
            .await
            .unwrap();
        let err = s
            .add_members(&c, "cmp_b", &members(&["m3", "m2"]))
            .await
            .unwrap_err();
        assert!(matches!(err, LedgerError::SourceAlreadyCompacted(ref id) if id == "m2"));
        // All-or-nothing: m3 was not recorded either.
        assert!(s.members(&c, "cmp_b").await.unwrap().is_empty());
        assert_eq!(s.summary_of(&c, "m3").await.unwrap(), None);
    }

    #[tokio::test]
    async fn remove_summary_returns_members_and_frees_them() {
        let s = InMemoryCompactionStore::new();
        let c = ctx("t1");
        s.add_members(&c, "cmp_a", &members(&["m1", "m2"]))
            .await
            .unwrap();
        let removed = s.remove_summary(&c, "cmp_a").await.unwrap();
        assert_eq!(removed.len(), 2);
        assert!(s.members(&c, "cmp_a").await.unwrap().is_empty());
        assert_eq!(s.summary_of(&c, "m1").await.unwrap(), None);
        s.add_members(&c, "cmp_b", &members(&["m1"])).await.unwrap();
        assert!(s.remove_summary(&c, "unknown").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn compaction_store_is_tenant_scoped() {
        let s = InMemoryCompactionStore::new();
        s.add_members(&ctx("t1"), "cmp_a", &members(&["m1"]))
            .await
            .unwrap();
        assert!(s.members(&ctx("t2"), "cmp_a").await.unwrap().is_empty());
        assert_eq!(s.summary_of(&ctx("t2"), "m1").await.unwrap(), None);
        // The same source id in another tenant is a different source.
        s.add_members(&ctx("t2"), "cmp_z", &members(&["m1"]))
            .await
            .unwrap();
        assert!(
            s.remove_summary(&ctx("t2"), "cmp_a")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.members(&ctx("t1"), "cmp_a").await.unwrap().len(), 1);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn cursor_starts_from_the_first_tenant_then_rotates_after_the_last() {
        let cur = InMemoryConsolidationCursor::new();
        let k = JobKind::Compaction;
        let all = names(&["t3", "t1", "t2", "t2"]);
        assert_eq!(
            cur.tenants_from_cursor(k, &all).await.unwrap(),
            names(&["t1", "t2", "t3"])
        );
        cur.advance(k, "t1").await.unwrap();
        assert_eq!(
            cur.tenants_from_cursor(k, &all).await.unwrap(),
            names(&["t2", "t3", "t1"])
        );
        cur.advance(k, "t3").await.unwrap();
        // After the last tenant the cursor wraps to the start.
        assert_eq!(
            cur.tenants_from_cursor(k, &all).await.unwrap(),
            names(&["t1", "t2", "t3"])
        );
    }

    #[tokio::test]
    async fn cursor_survives_a_deleted_tenant_and_is_per_kind() {
        let cur = InMemoryConsolidationCursor::new();
        cur.advance(JobKind::Compaction, "t2").await.unwrap();
        // t2 no longer exists: resume at the next greater id.
        assert_eq!(
            cur.tenants_from_cursor(JobKind::Compaction, &names(&["t1", "t3"]))
                .await
                .unwrap(),
            names(&["t3", "t1"])
        );
        assert_eq!(
            cur.tenants_from_cursor(JobKind::HindsightReplay, &names(&["t1", "t3"]))
                .await
                .unwrap(),
            names(&["t1", "t3"])
        );
        assert!(
            cur.tenants_from_cursor(JobKind::Compaction, &[])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(cur.last_tenant(JobKind::Compaction).as_deref(), Some("t2"));
    }
}
