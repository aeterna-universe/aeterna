//! Export/import API for the Aeterna backup-restore system.
//!
//! Provides endpoints for initiating, polling, downloading, cancelling,
//! and listing export jobs. Exports run as background Tokio tasks that
//! query PostgreSQL, write NDJSON files into a tar.gz archive via the
//! `aeterna-backup` crate, and optionally upload to S3.

use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::Arc;

use aeterna_backup::archive::{ArchiveReader, ArchiveWriter};
use aeterna_backup::destination::ExportDestination;
use aeterna_backup::manifest::{BackupManifest, EntityCounts, ExportScope};
use aeterna_backup::s3;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use mk_core::authz::Caller;
use mk_core::traits::TenantConfigProvider;
use mk_core::types::{RestoreMode, TenantContext};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::backup_tables::{self, ImportTarget};
use super::{AppState, authenticated_tenant_context};

const TEMP_FILE_MAX_AGE_SECS: u64 = 7200;

// ---------------------------------------------------------------------------
// Job model
// ---------------------------------------------------------------------------

/// Status of an export job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Entity counts returned in the API response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityCountsResponse {
    /// Rows of `memory_entries` (the sync store).
    pub memories: u64,
    pub knowledge_items: u64,
    pub policies: u64,
    pub org_units: u64,
    pub role_assignments: u64,
    pub governance_events: u64,
    /// Memories of the vector store (every layer with a provider).
    #[serde(default)]
    pub vector_memories: u64,
}

/// A single export job, kept in the `backup_jobs` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportJob {
    pub job_id: String,
    /// Tenant that started the job; only its TenantAdmins (and
    /// PlatformAdmins) may see or act on the job.
    pub tenant_id: String,
    pub status: JobStatus,
    pub scope: String,
    pub target: String,
    pub progress_pct: u8,
    pub entity_counts: EntityCountsResponse,
    /// Bucket holding the archive once the job completed.
    pub archive_bucket: Option<String>,
    /// Object key of the archive in `archive_bucket`, under
    /// `{prefix}/{tenant_id}/exports/`.
    pub archive_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    /// Whether the export includes the governance audit log.
    #[serde(default)]
    pub include_audit: bool,
    /// Start of an incremental export (RFC 3339), if any.
    #[serde(default)]
    pub since: Option<String>,
}

// ---------------------------------------------------------------------------
// Import job model
// ---------------------------------------------------------------------------

/// A single import job, kept in the `backup_jobs` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportJob {
    pub job_id: String,
    /// Tenant that started the job; only its TenantAdmins (and
    /// PlatformAdmins) may see or act on the job.
    pub tenant_id: String,
    pub status: JobStatus,
    /// Import mode: `"merge"`, `"replace"`, or `"skip_existing"`.
    pub mode: String,
    pub dry_run: bool,
    /// Object key of the archive in the tenant's backup bucket (an upload
    /// is stored under `{prefix}/{tenant_id}/imports/`). A confirmation
    /// of a dry run imports the same archive.
    #[serde(default)]
    pub archive_path: Option<String>,
    pub progress_pct: u8,
    pub entity_counts: EntityCountsResponse,
    pub conflicts: Vec<ImportConflict>,
    pub error: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    /// The job was started by a PlatformAdmin (see [`ImportRun`]); kept so
    /// that a replica resuming the job runs it with the same rights.
    #[serde(default)]
    pub platform_admin: bool,
    /// A PlatformAdmin vouched for a signed archive of another tenant (see
    /// [`archive_is_trusted`]).
    #[serde(default)]
    pub trust_foreign_archive: bool,
}

/// A conflict detected during import (dry-run or real).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportConflict {
    pub entity_type: String,
    pub entity_id: String,
    pub reason: String,
    /// Resolution applied: `"kept_newer"`, `"overwritten"`, or `"skipped"`.
    pub resolution: String,
}

// ---------------------------------------------------------------------------
// Job store (Postgres, shared by every replica)
// ---------------------------------------------------------------------------

/// A job document kept in the `backup_jobs` table (migration 049).
trait BackupJob: Serialize + serde::de::DeserializeOwned + Send + Sync + Unpin + 'static {
    /// The table's `kind` column.
    const KIND: &'static str;
    fn job_id(&self) -> &str;
    fn tenant_id(&self) -> &str;
    fn set_progress(&mut self, pct: u8);
    /// Mark the job failed with `error`, unless it was cancelled.
    fn mark_failed(&mut self, error: String);
}

macro_rules! job_progress_and_failure {
    () => {
        fn set_progress(&mut self, pct: u8) {
            self.progress_pct = pct;
        }
        fn mark_failed(&mut self, error: String) {
            if self.status != JobStatus::Cancelled {
                self.status = JobStatus::Failed;
                self.error = Some(error);
                self.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
        }
    };
}

impl BackupJob for ExportJob {
    const KIND: &'static str = "export";
    fn job_id(&self) -> &str {
        &self.job_id
    }
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
    job_progress_and_failure!();
}

impl BackupJob for ImportJob {
    const KIND: &'static str = "import";
    fn job_id(&self) -> &str {
        &self.job_id
    }
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
    job_progress_and_failure!();
}

/// Export or import jobs in Postgres, so that a job started on one replica
/// is seen, polled, cancelled and downloaded on every other.
struct JobStore<'a, T> {
    pool: &'a PgPool,
    /// When set, the claim (see [`JobLease`]) the caller runs the job
    /// under: changes are written only while the job still holds it, so a
    /// replica whose job was taken over cannot overwrite the new run.
    claim: Option<&'a str>,
    kind: PhantomData<fn() -> T>,
}

fn exports(pool: &PgPool) -> JobStore<'_, ExportJob> {
    JobStore {
        pool,
        claim: None,
        kind: PhantomData,
    }
}

fn imports(pool: &PgPool) -> JobStore<'_, ImportJob> {
    JobStore {
        pool,
        claim: None,
        kind: PhantomData,
    }
}

/// Jobs returned by one listing, newest first.
const LIST_LIMIT: i64 = 200;

impl<'a, T: BackupJob> JobStore<'a, T> {
    /// The same store, writing only while the job holds `claim`.
    fn claimed(&self, claim: &'a str) -> Self {
        Self {
            pool: self.pool,
            claim: Some(claim),
            kind: PhantomData,
        }
    }

    /// Insert `job`, claimed by this replica under a fresh lease (its first
    /// attempt); returns the claim.
    async fn insert_claimed(&self, job: &T) -> Result<String, sqlx::Error> {
        let claim = new_claim();
        sqlx::query(
            "INSERT INTO backup_jobs (job_id, kind, tenant_id, job, claimed_by, lease_expires_at, attempts)
             VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6), 1)",
        )
        .bind(job.job_id())
        .bind(T::KIND)
        .bind(job.tenant_id())
        .bind(sqlx::types::Json(job))
        .bind(&claim)
        .bind(job_lease().as_secs_f64())
        .execute(self.pool)
        .await?;
        Ok(claim)
    }

    async fn get(&self, job_id: &str) -> Result<Option<T>, sqlx::Error> {
        let row: Option<(sqlx::types::Json<T>,)> =
            sqlx::query_as("SELECT job FROM backup_jobs WHERE job_id = $1 AND kind = $2")
                .bind(job_id)
                .bind(T::KIND)
                .fetch_optional(self.pool)
                .await?;
        Ok(row.map(|(job,)| job.0))
    }

    /// The jobs of `tenant_id`, newest first.
    async fn list_tenant(&self, tenant_id: &str) -> Result<Vec<T>, sqlx::Error> {
        let rows: Vec<(sqlx::types::Json<T>,)> = sqlx::query_as(
            "SELECT job FROM backup_jobs WHERE kind = $1 AND tenant_id = $2
             ORDER BY created_at DESC LIMIT $3",
        )
        .bind(T::KIND)
        .bind(tenant_id)
        .bind(LIST_LIMIT)
        .fetch_all(self.pool)
        .await?;
        Ok(rows.into_iter().map(|(job,)| job.0).collect())
    }

    /// Apply `change` to the job under a row lock (a cancel on one replica
    /// and the progress of the running job on another touch the same row).
    /// Returns whether the job exists (and, for a claimed store, still
    /// holds the claim).
    async fn update(
        &self,
        job_id: &str,
        change: impl FnOnce(&mut T) + Send,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(sqlx::types::Json<T>,)> = sqlx::query_as(
            "SELECT job FROM backup_jobs WHERE job_id = $1 AND kind = $2
               AND ($3::text IS NULL OR claimed_by = $3)
             FOR UPDATE",
        )
        .bind(job_id)
        .bind(T::KIND)
        .bind(self.claim)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((sqlx::types::Json(mut job),)) = row else {
            return Ok(false);
        };
        change(&mut job);
        sqlx::query(
            "UPDATE backup_jobs SET job = $3, updated_at = now() WHERE job_id = $1 AND kind = $2",
        )
        .bind(job_id)
        .bind(T::KIND)
        .bind(sqlx::types::Json(&job))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Record `pct` as the job's progress; an error when the job no longer
    /// holds the caller's claim (taken over by another replica), so that
    /// the run stops before writing more.
    async fn checkpoint(&self, job_id: &str, pct: u8) -> anyhow::Result<()> {
        let held = self.update(job_id, |j| j.set_progress(pct)).await?;
        anyhow::ensure!(held, "the job's lease was lost: another replica runs it");
        Ok(())
    }

    async fn fail(&self, job_id: &str, error: String) {
        self.record(job_id, "failure", |j| j.mark_failed(error))
            .await;
    }

    /// Like [`Self::update`] for progress reporting from a running job:
    /// a failure is logged, not returned.
    async fn record(&self, job_id: &str, what: &str, change: impl FnOnce(&mut T) + Send) {
        if let Err(e) = self.update(job_id, change).await {
            tracing::error!(job_id, kind = T::KIND, error = %e, "recording {what} failed");
        }
    }

    /// Delete cancelled jobs, and completed or failed jobs last changed
    /// more than `max_age` ago. Returns the number of jobs deleted.
    async fn remove_expired(&self, max_age: std::time::Duration) -> Result<u64, sqlx::Error> {
        let secs = i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX);
        sqlx::query(
            "DELETE FROM backup_jobs WHERE kind = $1 AND (
                 job->>'status' = 'cancelled'
                 OR (job->>'status' IN ('completed', 'failed')
                     AND updated_at < now() - make_interval(secs => $2::double precision)))",
        )
        .bind(T::KIND)
        .bind(secs)
        .execute(self.pool)
        .await
        .map(|r| r.rows_affected())
    }
}

impl JobStore<'_, ExportJob> {
    async fn update_status(&self, job_id: &str, status: JobStatus) {
        self.record(job_id, "status", move |j| {
            if j.status != JobStatus::Cancelled {
                j.status = status;
            }
        })
        .await;
    }

    async fn update_progress(&self, job_id: &str, pct: u8) {
        self.record(job_id, "progress", |j| j.progress_pct = pct)
            .await;
    }

    async fn update_counts(&self, job_id: &str, counts: EntityCountsResponse) {
        self.record(job_id, "counts", |j| j.entity_counts = counts)
            .await;
    }

    async fn complete(&self, job_id: &str, bucket: String, key: String) {
        self.record(job_id, "completion", |j| {
            if j.status != JobStatus::Cancelled {
                j.status = JobStatus::Completed;
                j.progress_pct = 100;
                j.archive_bucket = Some(bucket);
                j.archive_path = Some(key);
                j.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
        })
        .await;
    }

    async fn is_cancelled(&self, job_id: &str) -> bool {
        matches!(self.get(job_id).await, Ok(Some(j)) if j.status == JobStatus::Cancelled)
    }
}

impl JobStore<'_, ImportJob> {
    async fn update_status(&self, job_id: &str, status: JobStatus) {
        self.record(job_id, "status", move |j| {
            if j.status != JobStatus::Cancelled {
                j.status = status;
            }
        })
        .await;
    }

    async fn update_progress(&self, job_id: &str, pct: u8) {
        self.record(job_id, "progress", |j| j.progress_pct = pct)
            .await;
    }

    async fn update_counts(&self, job_id: &str, counts: EntityCountsResponse) {
        self.record(job_id, "counts", |j| j.entity_counts = counts)
            .await;
    }

    async fn set_conflicts(&self, job_id: &str, conflicts: Vec<ImportConflict>) {
        self.record(job_id, "conflicts", |j| j.conflicts = conflicts)
            .await;
    }

    async fn complete(&self, job_id: &str) {
        self.record(job_id, "completion", |j| {
            if j.status != JobStatus::Cancelled {
                j.status = JobStatus::Completed;
                j.progress_pct = 100;
                j.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// Leases: a job outlives the replica that started it
// ---------------------------------------------------------------------------

/// Default of [`job_lease`].
const DEFAULT_JOB_LEASE_SECS: u64 = 60;

/// Claims of one job after which a job that keeps losing its replica is
/// failed instead of being run again.
const MAX_JOB_ATTEMPTS: i32 = 3;

/// Jobs one recovery pass takes over at most.
const RECOVERY_BATCH: i64 = 16;

/// How long a replica's claim on a running job lasts without renewal:
/// `AETERNA_BACKUP_JOB_LEASE_SECS` (default 60, at least 1). The running
/// replica renews it every third of the lease; once it lapses (the replica
/// died or lost the database) any replica takes the job over, so a job is
/// resumed within about 1.5 leases of its replica's death.
pub fn job_lease() -> std::time::Duration {
    let secs = std::env::var("AETERNA_BACKUP_JOB_LEASE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_JOB_LEASE_SECS);
    std::time::Duration::from_secs(secs)
}

/// How often every replica looks for jobs whose lease lapsed: half a lease.
pub fn job_recovery_interval() -> std::time::Duration {
    (job_lease() / 2).max(std::time::Duration::from_secs(1))
}

/// A claim id: this replica, and a fresh id per claim, so a replica that
/// claims the same job twice does not mistake the claims.
fn new_claim() -> String {
    format!("{}:{}", super::lifecycle::pod_id(), Uuid::new_v4())
}

/// Extend the lease of `claim` on `job_id`. `false` when the job no longer
/// holds `claim` (another replica took it over) or is no longer pending or
/// running (cancelled, completed or failed).
async fn renew_lease(
    pool: &PgPool,
    job_id: &str,
    claim: &str,
    lease: std::time::Duration,
) -> Result<bool, sqlx::Error> {
    sqlx::query(
        "UPDATE backup_jobs SET lease_expires_at = now() + make_interval(secs => $3)
          WHERE job_id = $1 AND claimed_by = $2
            AND job->>'status' IN ('pending', 'running')",
    )
    .bind(job_id)
    .bind(claim)
    .bind(lease.as_secs_f64())
    .execute(pool)
    .await
    .map(|r| r.rows_affected() == 1)
}

/// Renew the lease of `claim` every third of `lease`; returns once the
/// claim is lost, or once the database could not be reached for a whole
/// lease (by then another replica may have taken the job over).
async fn hold_lease(pool: &PgPool, job_id: &str, claim: &str, lease: std::time::Duration) {
    let mut ticker = tokio::time::interval(lease / 3);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    let mut held_until = tokio::time::Instant::now() + lease;
    loop {
        ticker.tick().await;
        let asked = tokio::time::Instant::now();
        match renew_lease(pool, job_id, claim, lease).await {
            Ok(true) => held_until = asked + lease,
            Ok(false) => return,
            Err(e) => {
                tracing::warn!(job_id, error = %e, "renewing a backup job's lease failed");
                if tokio::time::Instant::now() >= held_until {
                    return;
                }
            }
        }
    }
}

/// Run `work`, the body of job `job_id`, in the background while holding
/// the lease of `claim`. A failure is recorded on the job. When the lease
/// is lost (the job was cancelled, or taken over after this replica could
/// not renew it) the work is dropped at its next await point, and its
/// job writes were fenced on the claim anyway.
fn spawn_leased<T, F>(pool: PgPool, job_id: String, claim: String, work: F)
where
    T: BackupJob,
    F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    tokio::spawn(async move {
        let lease = job_lease();
        tokio::select! {
            result = work => {
                if let Err(e) = result {
                    let error = format!("{e:#}");
                    tracing::error!(job_id, kind = T::KIND, error = %error, "backup job failed");
                    JobStore::<T> { pool: &pool, claim: Some(&claim), kind: PhantomData }
                        .fail(&job_id, error)
                        .await;
                }
            }
            () = hold_lease(&pool, &job_id, &claim, lease) => {
                tracing::warn!(
                    job_id,
                    kind = T::KIND,
                    "backup job stopped on this replica: it was cancelled or its lease was lost"
                );
            }
        }
    });
}

/// Take over pending and running jobs whose lease lapsed (their replica
/// died) and run them again on this replica, or fail those already
/// abandoned on [`MAX_JOB_ATTEMPTS`] claims. Runs on every replica: the
/// claim is one atomic statement (`FOR UPDATE SKIP LOCKED`), so each job
/// is taken over by exactly one.
pub async fn recover_abandoned_jobs(state: &Arc<AppState>) {
    let pool = state.postgres.pool();
    let claimed: Vec<(String, String, serde_json::Value, i32, String)> = match sqlx::query_as(
        "WITH due AS (
             SELECT job_id FROM backup_jobs
              WHERE job->>'status' IN ('pending', 'running')
                AND (lease_expires_at IS NULL OR lease_expires_at < now())
              ORDER BY created_at
              LIMIT $3
                FOR UPDATE SKIP LOCKED)
         UPDATE backup_jobs b
            SET claimed_by = $1 || ':' || gen_random_uuid()::text,
                lease_expires_at = now() + make_interval(secs => $2),
                attempts = b.attempts + 1,
                updated_at = now()
           FROM due
          WHERE b.job_id = due.job_id
         RETURNING b.job_id, b.kind, b.job, b.attempts, b.claimed_by",
    )
    .bind(super::lifecycle::pod_id())
    .bind(job_lease().as_secs_f64())
    .bind(RECOVERY_BATCH)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "looking for abandoned backup jobs failed");
            return;
        }
    };
    for (job_id, kind, job, attempts, claim) in claimed {
        tracing::warn!(
            job_id,
            kind,
            attempts,
            "taking over a backup job whose replica stopped"
        );
        if attempts > MAX_JOB_ATTEMPTS {
            let error = format!(
                "abandoned: the replica running the job stopped on each of {MAX_JOB_ATTEMPTS} attempts"
            );
            if kind == ExportJob::KIND {
                exports(pool).claimed(&claim).fail(&job_id, error).await;
            } else {
                imports(pool).claimed(&claim).fail(&job_id, error).await;
            }
            continue;
        }
        let resumed = if kind == ExportJob::KIND {
            serde_json::from_value::<ExportJob>(job)
                .map(|job| start_export(state.clone(), job, claim.clone()))
        } else {
            serde_json::from_value::<ImportJob>(job)
                .map(|job| start_import(state.clone(), job, claim.clone()))
        };
        if let Err(e) = resumed {
            let error = format!("the job document cannot be resumed: {e}");
            exports(pool)
                .claimed(&claim)
                .fail(&job_id, error.clone())
                .await;
            imports(pool).claimed(&claim).fail(&job_id, error).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Periodic cleanup (called from background task)
// ---------------------------------------------------------------------------

/// Delete expired export and import job records: cancelled jobs at once,
/// completed and failed jobs 24 hours after they ended. Archives in the
/// backup bucket are removed separately, by [`sweep_expired_archives`].
pub async fn cleanup_expired_jobs(pool: &PgPool) {
    let max_age = std::time::Duration::from_hours(24);
    match exports(pool).remove_expired(max_age).await {
        Ok(n) if n > 0 => tracing::info!(removed = n, "Export job cleanup completed"),
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "Export job cleanup failed"),
    }
    match imports(pool).remove_expired(max_age).await {
        Ok(n) if n > 0 => tracing::info!(removed = n, "Import job cleanup completed"),
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "Import job cleanup failed"),
    }
}

/// Default of [`archive_retention`]: 30 days.
const DEFAULT_ARCHIVE_RETENTION_DAYS: u64 = 30;

/// How long export and import archives stay in the backup bucket:
/// `AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS` (default 30; a fraction of a
/// day is allowed). `0` keeps them forever (e.g. when the bucket has its
/// own lifecycle policy). A value that is not a non-negative number falls
/// back to the default.
pub fn archive_retention() -> Option<std::time::Duration> {
    #[allow(clippy::cast_precision_loss)]
    let default_days = DEFAULT_ARCHIVE_RETENTION_DAYS as f64;
    let days = std::env::var("AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .unwrap_or(default_days);
    (days > 0.0)
        .then(|| std::time::Duration::try_from_secs_f64(days * 86_400.0).ok())
        .flatten()
}

/// Default of [`archive_sweep_interval`]: once a day.
const DEFAULT_ARCHIVE_SWEEP_INTERVAL_SECS: u64 = 86_400;

/// How often the `backup_archive_retention` lifecycle task runs:
/// `AETERNA_BACKUP_ARCHIVE_SWEEP_INTERVAL_SECS` (default 86400, at least 1).
pub fn archive_sweep_interval() -> std::time::Duration {
    let secs = std::env::var("AETERNA_BACKUP_ARCHIVE_SWEEP_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_ARCHIVE_SWEEP_INTERVAL_SECS);
    std::time::Duration::from_secs(secs)
}

/// Delete export and import archives older than [`archive_retention`]
/// from every tenant's backup bucket (the tenant's own, else the
/// platform's), only under that tenant's prefix (`{prefix}/{tenant}/`).
/// Run by the `backup_archive_retention` lifecycle task, on one replica
/// (required lock). Returns the number of archives deleted.
pub async fn sweep_expired_archives(state: &AppState) -> u64 {
    let Some(retention) = archive_retention() else {
        return 0;
    };
    let cutoff =
        chrono::Utc::now().timestamp() - i64::try_from(retention.as_secs()).unwrap_or(i64::MAX);
    let tenants: Vec<String> = match sqlx::query_scalar("SELECT id::text FROM tenants")
        .fetch_all(state.postgres.pool())
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "archive retention: listing tenants failed");
            return 0;
        }
    };
    let mut deleted = 0u64;
    for tenant in tenants {
        let Some(ExportDestination::S3 {
            bucket,
            prefix,
            region,
            endpoint,
            force_path_style,
        }) = resolve_export_destination(state, &tenant).await
        else {
            continue;
        };
        let key_prefix = if prefix.is_empty() {
            format!("{tenant}/")
        } else {
            format!("{}/{tenant}/", prefix.trim_end_matches('/'))
        };
        let swept = async {
            let client =
                s3::create_s3_client(region.as_deref(), endpoint.as_deref(), force_path_style)
                    .await?;
            s3::delete_expired_archives(&client, &bucket, &key_prefix, cutoff).await
        }
        .await;
        match swept {
            Ok(n) => deleted += n,
            Err(e) => tracing::warn!(
                tenant_id = %tenant,
                error = %format!("{e:#}"),
                "archive retention sweep failed"
            ),
        }
    }
    if deleted > 0 {
        tracing::info!(deleted, "Expired backup archives deleted");
    }
    deleted
}

/// This replica's scratch directory for archives being built or read
/// (never their final home: archives live in the backup bucket).
fn scratch_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("AETERNA_BACKUP_LOCAL_DIR")
            .unwrap_or_else(|_| "/tmp/aeterna-backup-scratch".to_string()),
    )
}

/// Remove scratch archives (`.gz`) older than two hours, left behind by a
/// replica that stopped in the middle of a job.
pub async fn cleanup_temp_files() {
    let dir = scratch_dir();
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let mut cleaned = 0usize;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("gz") {
            continue;
        }
        let age = tokio::fs::metadata(&path)
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
            .unwrap_or_default();
        if age < std::time::Duration::from_secs(TEMP_FILE_MAX_AGE_SECS) {
            continue;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            tracing::info!(path = %path.display(), "Cleaned up orphaned scratch archive");
            cleaned += 1;
        }
    }
    if cleaned > 0 {
        tracing::info!(cleaned, "Scratch archive cleanup completed");
    }
}

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// What to export: `"all"`, `"memories"`, `"knowledge"`, `"governance"`.
    pub target: String,
    /// Export scope: `"tenant"` (current tenant) or `"full"` (all tenants).
    #[serde(default = "default_scope")]
    pub scope: String,
    /// Include governance audit events.
    #[serde(default)]
    pub include_audit: bool,
    /// ISO 8601 timestamp — only export records modified after this time.
    pub since: Option<String>,
}

fn default_scope() -> String {
    "tenant".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    /// Path to the archive (local path or S3 key).
    pub archive_path: String,
    /// Import mode: `"merge"` (keep newer), `"replace"` (overwrite), `"skip_existing"`.
    #[serde(default = "default_import_mode")]
    pub mode: String,
    /// If `true`, perform a dry-run — detect conflicts but do not write data.
    #[serde(default)]
    pub dry_run: bool,
    /// Optional path to a JSON remap file for ID translation.
    pub remap_file: Option<String>,
    /// Trust a signed archive exported from another tenant (PlatformAdmin
    /// only): its private-layer and audit records are restored too.
    #[serde(default)]
    pub trust_foreign_archive: bool,
}

fn default_import_mode() -> String {
    "merge".to_string()
}

/// Request to confirm a dry-run import and execute it for real.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportConfirmRequest {
    /// Override the import mode from the original dry-run (optional).
    pub mode: Option<String>,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        // Export endpoints
        .route("/admin/export", post(handle_create_export))
        .route("/admin/export/{job_id}", get(handle_get_export))
        .route(
            "/admin/export/{job_id}/download",
            get(handle_download_export),
        )
        .route("/admin/export/{job_id}", delete(handle_cancel_export))
        .route("/admin/exports", get(handle_list_exports))
        // Import endpoints
        .route("/admin/import", post(handle_create_import))
        .route("/admin/import/{job_id}", get(handle_get_import))
        .route(
            "/admin/import/{job_id}/confirm",
            post(handle_confirm_import),
        )
        .route("/admin/imports", get(handle_list_imports))
        .route("/admin/stats", get(handle_admin_stats))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Whether `ctx` may see and act on a backup job started in `job_tenant`:
/// a PlatformAdmin, or a TenantAdmin acting in that tenant. Everyone else
/// is told the job does not exist.
fn may_manage_job(caller: &Caller, job_tenant: &str) -> bool {
    caller.is_platform_admin() || (caller.is_tenant_admin() && caller.tenant_id() == job_tenant)
}

/// The request's tenant context and the caller's roles as stored for that
/// tenant ([`crate::server::authz::caller_of`]): every backup decision is
/// made on them, never on a flattened role list.
async fn backup_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(TenantContext, Caller), axum::response::Response> {
    let ctx = authenticated_tenant_context(state, headers).await?;
    let caller = crate::server::authz::caller_of(state, &ctx).await?;
    Ok((ctx, caller))
}

/// The job `job_id` of `store`, if `ctx` may manage it (`Ok(None)`
/// otherwise, also when it does not exist).
async fn visible_job<T: BackupJob>(
    store: &JobStore<'_, T>,
    caller: &Caller,
    job_id: &str,
) -> Result<Option<T>, axum::response::Response> {
    match store.get(job_id).await {
        Ok(job) => Ok(job.filter(|job| may_manage_job(caller, job.tenant_id()))),
        Err(e) => Err(store_error(&e)),
    }
}

/// The jobs of the tenant `ctx` acts in; none unless `ctx` is a TenantAdmin
/// or PlatformAdmin.
async fn listed_jobs<T: BackupJob>(
    store: &JobStore<'_, T>,
    caller: &Caller,
) -> Result<Vec<T>, axum::response::Response> {
    let tenant = caller.tenant_id();
    if !may_manage_job(caller, tenant) {
        return Ok(Vec::new());
    }
    store.list_tenant(tenant).await.map_err(|e| store_error(&e))
}

fn store_error(e: &sqlx::Error) -> axum::response::Response {
    tracing::error!(error = %e, "backup job store failed");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "job_store_error",
        "Backup job store unavailable",
    )
}

/// `POST /api/v1/admin/export` — Initiate an export job.
#[tracing::instrument(skip_all)]
async fn handle_create_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ExportRequest>,
) -> impl IntoResponse {
    let (ctx, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    // Authorization: PlatformAdmin for full scope, TenantAdmin for tenant scope
    if req.scope == "full" {
        if !caller.is_platform_admin() {
            return error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                "PlatformAdmin role required for full-instance export",
            );
        }
    } else if !caller.is_tenant_admin() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for tenant export",
        );
    }

    if signing_key().is_none() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_signing_key",
            "Exports are signed: set AETERNA_BACKUP_SIGNING_KEY (the same on every replica)",
        );
    }

    // Validate target
    let valid_targets = ["all", "memories", "knowledge", "governance"];
    if !valid_targets.contains(&req.target.as_str()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "target must be one of: all, memories, knowledge, governance",
        );
    }

    let job_id = Uuid::new_v4().to_string();
    let tenant_id = ctx.tenant_id.as_str().to_string();

    let job = ExportJob {
        job_id: job_id.clone(),
        tenant_id: tenant_id.clone(),
        status: JobStatus::Pending,
        scope: req.scope.clone(),
        target: req.target.clone(),
        progress_pct: 0,
        entity_counts: EntityCountsResponse::default(),
        archive_bucket: None,
        archive_path: None,
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
        include_audit: req.include_audit,
        since: req.since.clone(),
    };
    let claim = match exports(state.postgres.pool()).insert_claimed(&job).await {
        Ok(claim) => claim,
        Err(e) => return store_error(&e),
    };
    start_export(state.clone(), job, claim);

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": job_id,
            "status": "pending"
        })),
    )
        .into_response()
}

/// `GET /api/v1/admin/export/{job_id}` — Poll export job status.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_get_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    match visible_job(&exports(state.postgres.pool()), &caller, &job_id).await {
        Ok(Some(job)) => (StatusCode::OK, Json(json!(job))).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Export job not found"),
        Err(resp) => resp,
    }
}

/// `GET /api/v1/admin/export/{job_id}/download` — Stream the completed
/// archive from the backup bucket.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_download_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let job = match visible_job(&exports(state.postgres.pool()), &caller, &job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Export job not found");
        }
        Err(resp) => return resp,
    };

    if job.status != JobStatus::Completed {
        return error_response(
            StatusCode::CONFLICT,
            "not_completed",
            "Export job is not completed yet",
        );
    }

    let (Some(bucket), Some(key)) = (&job.archive_bucket, &job.archive_path) else {
        return error_response(
            StatusCode::GONE,
            "no_archive",
            "The job recorded no archive",
        );
    };

    let stream = match fetch_archive(&state, &job.tenant_id, bucket, key).await {
        Ok(stream) => stream,
        Err(e) => {
            tracing::error!(job_id, error = %format!("{e:#}"), "archive download failed");
            return error_response(
                StatusCode::GONE,
                "archive_missing",
                "The archive could not be read from the backup bucket",
            );
        }
    };

    let filename = key
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .map_or_else(|| format!("{job_id}.tar.gz"), str::to_string);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/gzip"),
    );
    if let Ok(value) =
        header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
    {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }

    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

/// The archive `key` in `bucket`, read with the backup destination of
/// `tenant_id` (its endpoint, region and credentials).
async fn fetch_archive(
    state: &AppState,
    tenant_id: &str,
    bucket: &str,
    key: &str,
) -> anyhow::Result<impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send + use<>>
{
    let Some(ExportDestination::S3 {
        region,
        endpoint,
        force_path_style,
        ..
    }) = resolve_export_destination(state, tenant_id).await
    else {
        anyhow::bail!("no backup bucket is configured");
    };
    let client =
        s3::create_s3_client(region.as_deref(), endpoint.as_deref(), force_path_style).await?;
    s3::stream_archive(&client, bucket, key).await
}

/// `DELETE /api/v1/admin/export/{job_id}` — Cancel an export job.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_cancel_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let store = exports(state.postgres.pool());
    match visible_job(&store, &caller, &job_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Export job not found");
        }
        Err(resp) => return resp,
    }
    let mut cancelled = false;
    let updated = store
        .update(&job_id, |job| {
            if matches!(job.status, JobStatus::Pending | JobStatus::Running) {
                job.status = JobStatus::Cancelled;
                cancelled = true;
            }
        })
        .await;
    match updated {
        Err(e) => store_error(&e),
        Ok(_) if cancelled => (
            StatusCode::OK,
            Json(json!({"jobId": job_id, "status": "cancelled"})),
        )
            .into_response(),
        Ok(_) => error_response(
            StatusCode::CONFLICT,
            "not_cancellable",
            "Job is already completed, failed, or cancelled",
        ),
    }
}

/// `GET /api/v1/admin/exports` — List recent export jobs of the caller's
/// tenant (TenantAdmin or PlatformAdmin; others see none).
#[tracing::instrument(skip_all)]
async fn handle_list_exports(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    match listed_jobs(&exports(state.postgres.pool()), &caller).await {
        Ok(jobs) => (StatusCode::OK, Json(json!({ "jobs": jobs }))).into_response(),
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// Import handlers
// ---------------------------------------------------------------------------

/// Query of an archive upload to `POST /api/v1/admin/import`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportUploadParams {
    /// Import mode (default `merge`).
    pub mode: Option<String>,
    /// Detect conflicts without writing.
    #[serde(default)]
    pub dry_run: bool,
    /// See [`ImportRequest::trust_foreign_archive`].
    #[serde(default)]
    pub trust_foreign_archive: bool,
}

/// Default of [`max_upload_bytes`]: 512 MiB.
const DEFAULT_MAX_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;

/// Largest archive `POST /admin/import` accepts as a request body:
/// `AETERNA_BACKUP_MAX_UPLOAD_BYTES`, default 512 MiB.
fn max_upload_bytes() -> u64 {
    std::env::var("AETERNA_BACKUP_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_UPLOAD_BYTES)
}

/// The replicas' shared key for signing export manifests
/// (`AETERNA_BACKUP_SIGNING_KEY`); `None` when unset or empty. Exports
/// fail without it, and every imported archive then counts as unsigned.
pub(crate) fn signing_key() -> Option<Vec<u8>> {
    std::env::var("AETERNA_BACKUP_SIGNING_KEY")
        .ok()
        .map(|k| k.trim().as_bytes().to_vec())
        .filter(|k| !k.is_empty())
}

/// Default number of archives one replica unpacks and verifies at once.
const DEFAULT_MAX_CONCURRENT_EXTRACTIONS: usize = 2;

/// Permits for archive extraction on this replica
/// (`AETERNA_IMPORT_MAX_CONCURRENT_EXTRACTIONS`, default 2). Unpacking and
/// checksumming is CPU and scratch-disk work of the replica doing it, so the
/// bound is per replica; imports beyond it wait for a permit.
static EXTRACTION_PERMITS: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| {
        let permits = std::env::var("AETERNA_IMPORT_MAX_CONCURRENT_EXTRACTIONS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_CONCURRENT_EXTRACTIONS);
        tokio::sync::Semaphore::new(permits)
    });

/// Open and verify the archive at `path` off the async runtime (see
/// [`ArchiveReader`]), at most [`EXTRACTION_PERMITS`] at a time.
async fn open_archive(path: PathBuf) -> anyhow::Result<ArchiveReader> {
    open_archive_with(&EXTRACTION_PERMITS, path).await
}

/// [`open_archive`] with the permits given.
async fn open_archive_with(
    permits: &tokio::sync::Semaphore,
    path: PathBuf,
) -> anyhow::Result<ArchiveReader> {
    let _permit = permits
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("archive extraction permits closed: {e}"))?;
    tokio::task::spawn_blocking(move || ArchiveReader::open(&path))
        .await
        .map_err(|e| anyhow::anyhow!("archive check task failed: {e}"))?
}

/// Largest JSON import request.
const MAX_JSON_REQUEST_BYTES: usize = 64 * 1024;

/// Whether `headers` announce an archive (`application/gzip`,
/// `application/x-gzip` or `application/octet-stream`) rather than JSON.
fn is_archive_upload(headers: &HeaderMap) -> Option<bool> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json");
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "application/json" => Some(false),
        "application/gzip" | "application/x-gzip" | "application/octet-stream" => Some(true),
        _ => None,
    }
}

/// Why an upload was not stored.
enum UploadError {
    TooLarge(u64),
    Invalid(String),
    Failed(anyhow::Error),
}

/// Stream `body` into `path`, refusing more than `limit` bytes.
async fn receive_upload(
    body: Body,
    path: &std::path::Path,
    limit: u64,
) -> Result<u64, UploadError> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| UploadError::Failed(e.into()))?;
    let mut stream = body.into_data_stream();
    let mut received = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| UploadError::Failed(anyhow::anyhow!("reading upload: {e}")))?;
        received += chunk.len() as u64;
        if received > limit {
            return Err(UploadError::TooLarge(limit));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| UploadError::Failed(e.into()))?;
    }
    file.flush()
        .await
        .map_err(|e| UploadError::Failed(e.into()))?;
    Ok(received)
}

/// Store an uploaded archive in the tenant's backup bucket under
/// `{prefix}/{tenant}/imports/{job_id}.tar.gz`; returns its key.
async fn store_upload(
    state: &AppState,
    tenant_id: &str,
    job_id: &str,
    body: Body,
) -> Result<String, axum::response::Response> {
    let Some(ExportDestination::S3 {
        bucket,
        prefix,
        region,
        endpoint,
        force_path_style,
    }) = resolve_export_destination(state, tenant_id).await
    else {
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_backup_bucket",
            "No backup bucket is configured: set the tenant's backup_s3_bucket or AETERNA_BACKUP_S3_BUCKET",
        ));
    };
    let scratch = scratch_dir();
    if let Err(e) = tokio::fs::create_dir_all(&scratch).await {
        tracing::error!(error = %e, "creating the scratch directory failed");
        return Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upload_failed",
            "The archive could not be received",
        ));
    }
    let local = scratch.join(format!("upload-{job_id}.tar.gz"));
    let received = receive_upload(body, &local, max_upload_bytes()).await;
    // Only a well-formed archive is stored: the members and checksums are
    // checked before anything reaches the bucket.
    let received = match received {
        Ok(n) => match open_archive(local.clone()).await {
            Ok(reader) if reader.manifest().is_schema_compatible() => Ok(n),
            Ok(reader) => Err(UploadError::Invalid(format!(
                "archive schema {} is not compatible with this server",
                reader.manifest().schema_version
            ))),
            Err(e) => Err(UploadError::Invalid(format!("{e:#}"))),
        },
        Err(e) => Err(e),
    };
    let stored = match received {
        Ok(_) => {
            let key = if prefix.is_empty() {
                format!("{tenant_id}/imports/{job_id}.tar.gz")
            } else {
                format!(
                    "{}/{tenant_id}/imports/{job_id}.tar.gz",
                    prefix.trim_end_matches('/')
                )
            };
            let uploaded = async {
                let client =
                    s3::create_s3_client(region.as_deref(), endpoint.as_deref(), force_path_style)
                        .await?;
                s3::upload_archive(&client, &bucket, &key, &local).await
            }
            .await;
            uploaded.map(|()| key).map_err(UploadError::Failed)
        }
        Err(e) => Err(e),
    };
    if let Err(e) = tokio::fs::remove_file(&local).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(job_id, error = %e, "removing the uploaded scratch archive failed");
    }
    match stored {
        Ok(key) => Ok(key),
        Err(UploadError::TooLarge(limit)) => Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "archive_too_large",
            &format!("The archive exceeds {limit} bytes (AETERNA_BACKUP_MAX_UPLOAD_BYTES)"),
        )),
        Err(UploadError::Invalid(reason)) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            &format!("Not a valid backup archive: {reason}"),
        )),
        Err(UploadError::Failed(e)) => {
            tracing::error!(job_id, error = %format!("{e:#}"), "storing the uploaded archive failed");
            Err(error_response(
                StatusCode::BAD_GATEWAY,
                "upload_failed",
                "The archive could not be stored in the backup bucket",
            ))
        }
    }
}

/// `POST /api/v1/admin/import` -- Start an import job.
///
/// The body is either a JSON [`ImportRequest`] naming an archive already
/// in the tenant's backup bucket, or the archive itself
/// (`Content-Type: application/gzip`, with `?mode=` and `?dryRun=`), which
/// is stored in the bucket first (`{prefix}/{tenant}/imports/`).
#[tracing::instrument(skip_all)]
async fn handle_create_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<ImportUploadParams>,
    body: Body,
) -> impl IntoResponse {
    let (ctx, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    if !caller.is_tenant_admin() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for import",
        );
    }

    let Some(upload) = is_archive_upload(&headers) else {
        return error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Send a JSON import request or the archive as application/gzip",
        );
    };
    let job_id = Uuid::new_v4().to_string();
    let tenant_id = ctx.tenant_id.as_str().to_string();
    let (mode, dry_run, archive_path, trust_foreign_archive) = if upload {
        let mode = params.mode.clone().unwrap_or_else(default_import_mode);
        if mode.parse::<RestoreMode>().is_err() {
            return invalid_mode();
        }
        if params.trust_foreign_archive && !caller.is_platform_admin() {
            return foreign_trust_refused();
        }
        match store_upload(&state, &tenant_id, &job_id, body).await {
            Ok(key) => (mode, params.dry_run, key, params.trust_foreign_archive),
            Err(resp) => return resp,
        }
    } else {
        let bytes = match axum::body::to_bytes(body, MAX_JSON_REQUEST_BYTES).await {
            Ok(b) => b,
            Err(_) => {
                return error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    "The import request is too large",
                );
            }
        };
        let req: ImportRequest = match serde_json::from_slice(&bytes) {
            Ok(r) => r,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!("Invalid import request: {e}"),
                );
            }
        };
        if req.trust_foreign_archive && !caller.is_platform_admin() {
            return foreign_trust_refused();
        }
        (
            req.mode,
            req.dry_run,
            req.archive_path,
            req.trust_foreign_archive,
        )
    };
    if mode.parse::<RestoreMode>().is_err() {
        return invalid_mode();
    }

    let job = ImportJob {
        job_id: job_id.clone(),
        tenant_id: tenant_id.clone(),
        status: JobStatus::Pending,
        mode: mode.clone(),
        dry_run,
        archive_path: Some(archive_path.clone()),
        progress_pct: 0,
        entity_counts: EntityCountsResponse::default(),
        conflicts: Vec::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
        platform_admin: caller.is_platform_admin(),
        trust_foreign_archive,
    };
    let claim = match imports(state.postgres.pool()).insert_claimed(&job).await {
        Ok(claim) => claim,
        Err(e) => return store_error(&e),
    };
    start_import(state.clone(), job, claim);

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": job_id,
            "status": "pending",
            "dryRun": dry_run,
            "archivePath": archive_path,
        })),
    )
        .into_response()
}

fn foreign_trust_refused() -> axum::response::Response {
    error_response(
        StatusCode::FORBIDDEN,
        "forbidden",
        "Only a PlatformAdmin may trust an archive of another tenant",
    )
}

fn invalid_mode() -> axum::response::Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_mode",
        "mode must be one of: merge, replace, skip_existing",
    )
}

/// `GET /api/v1/admin/import/{job_id}` -- Poll import job status and conflicts.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_get_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    match visible_job(&imports(state.postgres.pool()), &caller, &job_id).await {
        Ok(Some(job)) => (StatusCode::OK, Json(json!(job))).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Import job not found"),
        Err(resp) => resp,
    }
}

/// `POST /api/v1/admin/import/{job_id}/confirm` -- Re-run a dry-run import for real.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_confirm_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Json(req): Json<ImportConfirmRequest>,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    if !caller.is_tenant_admin() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for import confirmation",
        );
    }

    let original = match visible_job(&imports(state.postgres.pool()), &caller, &job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Import job not found");
        }
        Err(resp) => return resp,
    };

    if !original.dry_run || original.status != JobStatus::Completed {
        return error_response(
            StatusCode::CONFLICT,
            "not_confirmable",
            "Only completed dry-run jobs can be confirmed",
        );
    }

    let Some(archive_path) = original.archive_path.clone() else {
        return error_response(
            StatusCode::CONFLICT,
            "not_confirmable",
            "The dry run recorded no archive; start a new import",
        );
    };
    let mode = req.mode.unwrap_or(original.mode.clone());
    if mode.parse::<RestoreMode>().is_err() {
        return invalid_mode();
    }
    let new_job_id = Uuid::new_v4().to_string();

    let new_job = ImportJob {
        job_id: new_job_id.clone(),
        tenant_id: original.tenant_id.clone(),
        status: JobStatus::Pending,
        mode,
        dry_run: false,
        archive_path: Some(archive_path.clone()),
        progress_pct: 0,
        entity_counts: EntityCountsResponse::default(),
        conflicts: Vec::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
        platform_admin: caller.is_platform_admin(),
        trust_foreign_archive: original.trust_foreign_archive && caller.is_platform_admin(),
    };
    let claim = match imports(state.postgres.pool())
        .insert_claimed(&new_job)
        .await
    {
        Ok(claim) => claim,
        Err(e) => return store_error(&e),
    };
    start_import(state.clone(), new_job, claim);

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": new_job_id,
            "status": "pending",
            "dryRun": false,
            "archivePath": archive_path,
        })),
    )
        .into_response()
}

/// `GET /api/v1/admin/imports` -- List recent import jobs.
#[tracing::instrument(skip_all)]
async fn handle_list_imports(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (_, caller) = match backup_caller(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    match listed_jobs(&imports(state.postgres.pool()), &caller).await {
        Ok(jobs) => (StatusCode::OK, Json(json!({ "jobs": jobs }))).into_response(),
        Err(resp) => resp,
    }
}

#[tracing::instrument(skip_all)]
async fn handle_admin_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Tenant numbers are for the tenant's administrators; the instance's
    // tenant count only for a PlatformAdmin.
    let (ctx, caller) = match crate::server::authz::require_tenant_admin(&state, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };
    let pool = state.postgres.pool();
    let tenant_id = ctx.tenant_id.as_str();

    let user_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT u.id) FROM users u JOIN user_roles ur ON ur.user_id = u.id WHERE ur.tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    let memory_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM memory_entries WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_one(pool)
            .await
            .unwrap_or(0);

    let knowledge_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_items WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_one(pool)
            .await
            .unwrap_or(0);

    let mut stats = json!({
        "userCount": user_count,
        "memoryCount": memory_count,
        "knowledgeCount": knowledge_count,
    });
    if caller.is_platform_admin() {
        let tenant_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE status != 'inactive'")
                .fetch_one(pool)
                .await
                .unwrap_or(0);
        stats["tenantCount"] = json!(tenant_count);
    }
    (StatusCode::OK, Json(stats)).into_response()
}

// ---------------------------------------------------------------------------
// Export execution
// ---------------------------------------------------------------------------

/// The tenant's backup bucket: the tenant config's platform-owned `backup_s3_*`
/// fields, else the platform's `AETERNA_BACKUP_S3_*` variables. `None` when neither
/// names a bucket: archives are never kept on a replica's local disk.
async fn resolve_export_destination(
    state: &AppState,
    tenant_id: &str,
) -> Option<ExportDestination> {
    // 1. The tenant's destination, as set by the platform: a tenant-owned
    //    value is ignored (the bucket is reached with the platform's
    //    credentials, so the tenant must not choose the host or bucket).
    if let Ok(Some(config)) = state
        .tenant_config_provider
        .get_config(&mk_core::types::TenantId::new(tenant_id.to_string()).unwrap_or_default())
        .await
    {
        let platform_value = |key: &str| {
            config
                .fields
                .get(key)
                .filter(|f| f.ownership == mk_core::types::TenantConfigOwnership::Platform)
                .and_then(|f| f.value.as_str().map(String::from))
        };
        let bucket = platform_value("backup_s3_bucket");
        let region = platform_value("backup_s3_region");
        let prefix = platform_value("backup_s3_prefix").unwrap_or_default();
        let endpoint = platform_value("backup_s3_endpoint");

        if let Some(bucket) = bucket {
            let force_path_style = endpoint.is_some();
            return Some(ExportDestination::S3 {
                bucket,
                prefix,
                region,
                endpoint,
                force_path_style,
            });
        }
    }

    // 2. Try platform-level env vars
    if let Ok(bucket) = std::env::var("AETERNA_BACKUP_S3_BUCKET") {
        let region = std::env::var("AETERNA_BACKUP_S3_REGION").ok();
        let prefix = std::env::var("AETERNA_BACKUP_S3_PREFIX").unwrap_or_default();
        let endpoint = std::env::var("AETERNA_BACKUP_S3_ENDPOINT").ok();
        return Some(ExportDestination::S3 {
            bucket,
            prefix,
            region,
            endpoint: endpoint.clone(),
            force_path_style: endpoint.is_some(),
        });
    }

    None
}

/// Main export logic — runs inside a spawned Tokio task. The archive is
/// built in this replica's scratch directory, uploaded to the tenant's
/// backup bucket and the scratch copy removed, whatever the outcome.
#[tracing::instrument(skip_all, fields(job_id = %job.job_id, tenant_id = %job.tenant_id))]
async fn run_export(state: &AppState, job: &ExportJob, claim: &str) -> anyhow::Result<()> {
    let job_id = job.job_id.as_str();
    let tenant_id = job.tenant_id.as_str();
    let store = exports(state.postgres.pool()).claimed(claim);
    store.update_status(job_id, JobStatus::Running).await;
    store.checkpoint(job_id, 5).await?;

    let Some(destination) = resolve_export_destination(state, tenant_id).await else {
        anyhow::bail!(
            "no backup bucket is configured: set the tenant's backup_s3_bucket \
             or AETERNA_BACKUP_S3_BUCKET"
        );
    };
    let scratch = scratch_dir();
    tokio::fs::create_dir_all(&scratch).await?;
    let local_archive_path = scratch.join(format!("export-{job_id}.tar.gz"));
    let request = ExportRun {
        job_id,
        tenant_id,
        target: &job.target,
        scope: &job.scope,
        include_audit: job.include_audit,
        since: job.since.clone(),
    };
    let result =
        build_and_upload_export(state, &store, &request, &destination, &local_archive_path).await;
    if let Err(e) = tokio::fs::remove_file(&local_archive_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(job_id, error = %e, "removing the scratch archive failed");
    }
    result
}

/// One export job's parameters.
struct ExportRun<'a> {
    job_id: &'a str,
    tenant_id: &'a str,
    target: &'a str,
    scope: &'a str,
    include_audit: bool,
    since: Option<String>,
}

async fn build_and_upload_export(
    state: &AppState,
    store: &JobStore<'_, ExportJob>,
    run: &ExportRun<'_>,
    destination: &ExportDestination,
    local_archive_path: &std::path::Path,
) -> anyhow::Result<()> {
    let ExportRun {
        job_id,
        tenant_id,
        target,
        scope,
        include_audit,
        ref since,
    } = *run;
    let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let scope_label = if scope == "full" { "full" } else { "tenant" };

    let pool = state.postgres.pool();

    // NOTE (issue #57): a previous `set_config('app.tenant_id', $1, false)`
    // call lived here. It was broken in two ways: (a) it ran against the
    // pool without pinning a connection, so it landed on a random connection
    // and subsequent export queries using different connections never saw
    // the setting; (b) with `false` (session-scoped) it leaked tenant
    // context to the next user of that connection.
    //
    // The call has been removed because the export functions below do not
    // rely on RLS — they all filter with an explicit `WHERE tenant_id = $1`
    // clause. Proper RLS activation for cross-connection export paths
    // requires the architectural decision in issue #58.

    // Build the export scope for the manifest
    let manifest_scope = if scope == "full" {
        ExportScope::FullInstance
    } else {
        ExportScope::Tenant {
            tenant_id: tenant_id.to_string(),
        }
    };

    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("AETERNA_INSTANCE_ID"))
        .unwrap_or_else(|_| "aeterna".to_string());
    let mut manifest = BackupManifest::new(hostname, manifest_scope);

    // Parse "since" timestamp if provided
    let since_epoch: Option<i64> = since.as_ref().and_then(|s| {
        chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.timestamp())
    });
    if since_epoch.is_some() {
        manifest.incremental = true;
        manifest.since_timestamp = since_epoch;
    }

    // Capture postgres txn start
    let txn_start: Option<(String,)> = sqlx::query_as("SELECT NOW()::text")
        .fetch_optional(pool)
        .await?;
    manifest.backend_snapshots.postgres_txn_start = txn_start.map(|(t,)| t);

    // Create archive writer
    let mut writer = ArchiveWriter::new(local_archive_path)?;
    let mut counts = EntityCounts::default();

    store.update_progress(job_id, 10).await;

    // Rows of every tenant for a full-instance export, else the tenant's.
    let tenant_filter = (scope != "full").then_some(tenant_id);
    let mut response_counts = EntityCountsResponse::default();
    let wanted = |spec: &backup_tables::TableSpec| match target {
        "all" => spec.table != backup_tables::GOVERNANCE_EVENTS.table || include_audit,
        "memories" => spec.table == backup_tables::MEMORY_ENTRIES.table,
        "knowledge" => spec.table == backup_tables::KNOWLEDGE_ITEMS.table,
        "governance" => {
            [
                backup_tables::ORG_UNITS.table,
                backup_tables::UNIT_POLICIES.table,
                backup_tables::USER_ROLES.table,
            ]
            .contains(&spec.table)
                || (include_audit && spec.table == backup_tables::GOVERNANCE_EVENTS.table)
        }
        _ => false,
    };
    let mut progress = 10u8;
    for spec in backup_tables::TABLES {
        if !wanted(spec) {
            continue;
        }
        let n = backup_tables::export_table(&mut writer, pool, spec, tenant_filter, since_epoch)
            .await?;
        *backup_tables::count_of(&mut response_counts, spec) = n;
        progress = progress.saturating_add(10).min(80);
        store.checkpoint(job_id, progress).await?;
        if store.is_cancelled(job_id).await {
            return Ok(());
        }
    }

    // Vector-store memories (all layers with a provider), with their owner
    // stamps and embeddings. Not incremental: the store keeps no change
    // feed.
    if target == "all" || target == "memories" {
        response_counts.vector_memories = backup_tables::export_vector_memories(
            &mut writer,
            pool,
            &state.memory_manager,
            tenant_filter,
        )
        .await?;
        store.update_progress(job_id, 85).await;
    }

    if store.is_cancelled(job_id).await {
        return Ok(());
    }

    counts.memories = response_counts.memories;
    counts.knowledge_items = response_counts.knowledge_items;
    counts.policies = response_counts.policies;
    counts.org_units = response_counts.org_units;
    counts.role_assignments = response_counts.role_assignments;
    counts.governance_events = response_counts.governance_events;
    counts.vector_memories = response_counts.vector_memories;
    manifest.entity_counts = counts.clone();

    // Write the manifest, then sign and package off the async runtime.
    let Some(key) = signing_key() else {
        anyhow::bail!("AETERNA_BACKUP_SIGNING_KEY is not set: exports are signed");
    };
    writer.add_manifest(&manifest)?;
    let final_path = tokio::task::spawn_blocking(move || writer.finalize_signed(&key))
        .await
        .map_err(|e| anyhow::anyhow!("archive task failed: {e}"))??;

    store.update_progress(job_id, 90).await;
    store.update_counts(job_id, response_counts).await;

    // Upload to the backup bucket, the archive's only home.
    let ExportDestination::S3 {
        bucket,
        region,
        endpoint,
        force_path_style,
        ..
    } = destination
    else {
        anyhow::bail!("the backup destination is not a bucket");
    };
    let client =
        s3::create_s3_client(region.as_deref(), endpoint.as_deref(), *force_path_style).await?;
    let s3_key = destination.archive_key(tenant_id, &timestamp, &format!("{scope_label}-{target}"));
    s3::upload_archive(&client, bucket, &s3_key, &final_path).await?;
    tracing::info!(bucket, key = %s3_key, "Export archive uploaded to S3");

    store.complete(job_id, bucket.clone(), s3_key).await;

    tracing::info!(
        job_id,
        memories = counts.memories,
        knowledge = counts.knowledge_items,
        policies = counts.policies,
        org_units = counts.org_units,
        roles = counts.role_assignments,
        "Export job completed"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Import execution
// ---------------------------------------------------------------------------

/// The object key an import names: `archive_path` with an optional
/// `s3://` (or `s3:`) scheme and an optional leading `bucket/`. Local paths
/// and keys that climb (`..`) are refused, and a key outside the tenant's
/// prefix (`{prefix}/{tenant_id}/`) is refused unless the caller is a
/// PlatformAdmin: an import reads only the tenant's own archives.
fn import_key(
    archive_path: &str,
    bucket: &str,
    prefix: &str,
    tenant_id: &str,
    is_platform_admin: bool,
) -> anyhow::Result<String> {
    let key = archive_path
        .strip_prefix("s3://")
        .or_else(|| archive_path.strip_prefix("s3:"))
        .unwrap_or(archive_path);
    let key = key
        .strip_prefix(&format!("{bucket}/"))
        .unwrap_or(key)
        .to_string();
    anyhow::ensure!(
        !key.is_empty()
            && !key.starts_with('/')
            && !key.starts_with('.')
            && !key.split('/').any(|part| part == ".."),
        "archivePath must be an object key in the backup bucket, not a local path"
    );
    let tenant_prefix = if prefix.is_empty() {
        format!("{tenant_id}/")
    } else {
        format!("{}/{tenant_id}/", prefix.trim_end_matches('/'))
    };
    anyhow::ensure!(
        is_platform_admin || key.starts_with(&tenant_prefix),
        "archivePath must be under the tenant's prefix {tenant_prefix}"
    );
    Ok(key)
}

/// Download the archive an import names from the tenant's backup bucket
/// into this replica's scratch directory; returns the scratch path, which
/// the caller removes.
async fn fetch_import_archive(
    state: &AppState,
    job_id: &str,
    tenant_id: &str,
    archive_path: &str,
    is_platform_admin: bool,
) -> anyhow::Result<PathBuf> {
    let Some(ExportDestination::S3 {
        bucket,
        prefix,
        region,
        endpoint,
        force_path_style,
    }) = resolve_export_destination(state, tenant_id).await
    else {
        anyhow::bail!(
            "no backup bucket is configured: set the tenant's backup_s3_bucket \
             or AETERNA_BACKUP_S3_BUCKET"
        );
    };
    let key = import_key(archive_path, &bucket, &prefix, tenant_id, is_platform_admin)?;
    let client =
        s3::create_s3_client(region.as_deref(), endpoint.as_deref(), force_path_style).await?;
    let scratch = scratch_dir();
    tokio::fs::create_dir_all(&scratch).await?;
    let local_path = scratch.join(format!("import-{job_id}.tar.gz"));
    s3::download_archive(&client, &bucket, &key, &local_path, max_upload_bytes()).await?;
    Ok(local_path)
}

/// One import job's parameters.
#[derive(Debug, Clone)]
struct ImportRun {
    job_id: String,
    tenant_id: String,
    /// Object key (or `s3://` path) of the archive in the tenant's bucket.
    archive_path: String,
    mode: RestoreMode,
    dry_run: bool,
    /// The caller is a PlatformAdmin: may read any archive of the bucket,
    /// keeps the tenants of a full-instance archive, and may import
    /// PlatformAdmin assignments.
    platform_admin: bool,
    /// See [`ImportJob::trust_foreign_archive`].
    trust_foreign_archive: bool,
}

/// Run the export `job` in the background under `claim` (see
/// [`spawn_leased`]).
fn start_export(state: Arc<AppState>, job: ExportJob, claim: String) {
    let pool = state.postgres.pool().clone();
    let job_id = job.job_id.clone();
    let lease_claim = claim.clone();
    spawn_leased::<ExportJob, _>(pool, job_id, lease_claim, async move {
        run_export(&state, &job, &claim).await
    });
}

/// Run the import `job` in the background under `claim` (see
/// [`spawn_leased`]).
fn start_import(state: Arc<AppState>, job: ImportJob, claim: String) {
    let pool = state.postgres.pool().clone();
    let job_id = job.job_id.clone();
    let lease_claim = claim.clone();
    spawn_leased::<ImportJob, _>(pool, job_id, lease_claim, async move {
        let run = ImportRun {
            archive_path: job
                .archive_path
                .clone()
                .ok_or_else(|| anyhow::anyhow!("the import job names no archive"))?,
            mode: job
                .mode
                .parse::<RestoreMode>()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
            job_id: job.job_id,
            tenant_id: job.tenant_id,
            dry_run: job.dry_run,
            platform_admin: job.platform_admin,
            trust_foreign_archive: job.trust_foreign_archive,
        };
        run_import(&state, &run, &claim).await
    });
}

/// Main import logic — runs inside a spawned Tokio task.
#[tracing::instrument(skip_all, fields(job_id = %run.job_id, tenant_id = %run.tenant_id, dry_run = run.dry_run))]
async fn run_import(state: &AppState, run: &ImportRun, claim: &str) -> anyhow::Result<()> {
    let store = imports(state.postgres.pool()).claimed(claim);
    store.update_status(&run.job_id, JobStatus::Running).await;
    store.checkpoint(&run.job_id, 5).await?;

    // Step 1: Download the archive from the backup bucket into scratch.
    let local_path = fetch_import_archive(
        state,
        &run.job_id,
        &run.tenant_id,
        &run.archive_path,
        run.platform_admin,
    )
    .await?;
    let result = import_archive(state, &store, run, &local_path).await;
    if let Err(e) = tokio::fs::remove_file(&local_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(job_id = %run.job_id, error = %e, "removing the scratch archive failed");
    }
    result
}

/// Whether a validly signed archive's private-layer and audit records may
/// be restored by `run`: an archive of the importing tenant itself; a
/// full-instance or layer archive imported by a PlatformAdmin; or another
/// tenant's archive a PlatformAdmin explicitly vouched for. A TenantAdmin
/// cannot replay another tenant's signed export into their own tenant.
fn archive_is_trusted(scope: &ExportScope, run: &ImportRun) -> bool {
    match scope {
        ExportScope::Tenant { tenant_id } => {
            *tenant_id == run.tenant_id || (run.platform_admin && run.trust_foreign_archive)
        }
        ExportScope::FullInstance | ExportScope::Layer { .. } => run.platform_admin,
    }
}

async fn import_archive(
    state: &AppState,
    store: &JobStore<'_, ImportJob>,
    run: &ImportRun,
    local_path: &std::path::Path,
) -> anyhow::Result<()> {
    let job_id = run.job_id.as_str();
    store.update_progress(job_id, 10).await;

    // Step 2: Unpack the expected members and verify every checksum
    // before anything is written.
    let reader = Arc::new(open_archive(local_path.to_path_buf()).await?);
    let manifest = reader.manifest();
    let signature_valid = signing_key().is_some_and(|key| manifest.signature_is_valid(&key));
    let signed = signature_valid && archive_is_trusted(&manifest.scope, run);
    if !signed {
        tracing::warn!(
            job_id,
            "importing an archive this server did not sign: private-layer and audit records are skipped"
        );
    }
    anyhow::ensure!(
        manifest.is_schema_compatible(),
        "archive schema {} is not compatible with this server",
        manifest.schema_version
    );

    store.update_progress(job_id, 15).await;

    let archived_tenant = match &manifest.scope {
        ExportScope::Tenant { tenant_id } => Some(tenant_id.clone()),
        _ => None,
    };
    let pool = state.postgres.pool();
    let tombstones = storage::gdpr::PostgresGdprStorage::new(pool.clone())
        .tombstones()
        .await
        .map_err(|e| anyhow::anyhow!("reading the erased subjects failed: {e}"))?;
    let target = ImportTarget {
        tenant: &run.tenant_id,
        keep_archived_tenants: run.platform_admin && manifest.scope == ExportScope::FullInstance,
        platform_admin: run.platform_admin,
        signed,
        archived_tenant: archived_tenant.as_deref(),
        tombstones: Some(&tombstones),
    };
    let mut all_conflicts: Vec<ImportConflict> = Vec::new();
    let mut counts = EntityCountsResponse::default();
    let mut progress = 15u8;
    for spec in backup_tables::TABLES {
        let (written, conflicts) =
            backup_tables::import_table(&reader, pool, spec, target, run.mode, run.dry_run).await?;
        *backup_tables::count_of(&mut counts, spec) = written;
        all_conflicts.extend(conflicts);
        progress = progress.saturating_add(10).min(80);
        store.checkpoint(job_id, progress).await?;
    }
    let (written, conflicts) = backup_tables::import_vector_memories(
        &reader,
        pool,
        &state.memory_manager,
        target,
        run.mode,
        run.dry_run,
    )
    .await?;
    counts.vector_memories = written;
    all_conflicts.extend(conflicts);

    store.update_counts(job_id, counts.clone()).await;
    store.set_conflicts(job_id, all_conflicts.clone()).await;
    store.complete(job_id).await;

    tracing::info!(
        job_id,
        dry_run = run.dry_run,
        memories = counts.memories,
        vector_memories = counts.vector_memories,
        knowledge = counts.knowledge_items,
        policies = counts.policies,
        org_units = counts.org_units,
        roles = counts.role_assignments,
        conflicts = all_conflicts.len(),
        "Import job completed"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn error_response(status: StatusCode, error: &str, message: &str) -> axum::response::Response {
    (status, Json(json!({"error": error, "message": message}))).into_response()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Extraction waits for a permit: no more archives are unpacked at once
    /// than the replica's bound.
    #[tokio::test]
    async fn archive_extraction_waits_for_a_permit() {
        let permits = tokio::sync::Semaphore::new(1);
        let held = permits.acquire().await.expect("permit");
        let missing = std::path::PathBuf::from("/nonexistent/archive.tar.gz");
        let waiting = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            open_archive_with(&permits, missing.clone()),
        )
        .await;
        assert!(waiting.is_err(), "extraction ran without a permit");
        drop(held);
        let done = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            open_archive_with(&permits, missing),
        )
        .await
        .expect("extraction ran once a permit was free");
        assert!(done.is_err(), "a missing archive cannot open");
    }
    use mk_core::types::Role;

    #[test]
    fn archive_retention_defaults_to_30_days_and_0_disables_it() {
        // Env vars are process-wide: one test sets and restores them.
        let key = "AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS";
        let saved = std::env::var(key).ok();
        // SAFETY: no other test reads or writes this variable.
        unsafe { std::env::remove_var(key) };
        assert_eq!(
            archive_retention(),
            Some(std::time::Duration::from_secs(30 * 86_400))
        );
        unsafe { std::env::set_var(key, "7") };
        assert_eq!(
            archive_retention(),
            Some(std::time::Duration::from_secs(7 * 86_400))
        );
        unsafe { std::env::set_var(key, "0") };
        assert_eq!(archive_retention(), None);
        unsafe { std::env::set_var(key, "0.5") };
        assert_eq!(
            archive_retention(),
            Some(std::time::Duration::from_secs(43_200))
        );
        unsafe { std::env::set_var(key, "soon") };
        assert_eq!(
            archive_retention(),
            Some(std::time::Duration::from_secs(30 * 86_400))
        );
        unsafe { std::env::set_var(key, "-1") };
        assert_eq!(
            archive_retention(),
            Some(std::time::Duration::from_secs(30 * 86_400))
        );
        match saved {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    #[test]
    fn job_status_serialization() {
        let status = JobStatus::Running;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, "\"running\"");

        let back: JobStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, JobStatus::Running);
    }

    #[test]
    fn entity_counts_response_default() {
        let counts = EntityCountsResponse::default();
        assert_eq!(counts.memories, 0);
        assert_eq!(counts.knowledge_items, 0);
        assert_eq!(counts.policies, 0);
    }

    fn ctx(tenant: &str, roles: &[Role]) -> TenantContext {
        TenantContext::new(
            mk_core::types::TenantId::new(tenant.to_string()).unwrap(),
            mk_core::types::UserId::new("u1".to_string()).unwrap(),
        )
        .with_roles(roles.iter().cloned().map(Into::into).collect())
    }

    #[test]
    fn only_the_jobs_tenant_admins_and_platform_admins_manage_a_job() {
        let caller = |tenant: &str, unit: &str, role: Role, platform: bool| {
            Caller::from_parts("u", tenant, platform, vec![(unit.to_string(), role.into())])
        };
        assert!(may_manage_job(
            &caller("t1", "t1", Role::TenantAdmin, false),
            "t1"
        ));
        assert!(!may_manage_job(
            &caller("t2", "t2", Role::TenantAdmin, false),
            "t1"
        ));
        assert!(
            !may_manage_job(&caller("t1", "p1", Role::TenantAdmin, false), "t1"),
            "a TenantAdmin row on a sub-unit is not tenant-wide"
        );
        assert!(!may_manage_job(
            &caller("t1", "t1", Role::Developer, false),
            "t1"
        ));
        assert!(may_manage_job(
            &caller("t2", "t2", Role::Viewer, true),
            "t1"
        ));
    }

    #[test]
    fn an_import_reads_only_keys_under_the_tenants_prefix() {
        let key = |path: &str, admin: bool| import_key(path, "bkt", "pre", "t1", admin);
        assert_eq!(
            key("pre/t1/exports/a.tar.gz", false).unwrap(),
            "pre/t1/exports/a.tar.gz"
        );
        assert_eq!(
            key("s3://bkt/pre/t1/exports/a.tar.gz", false).unwrap(),
            "pre/t1/exports/a.tar.gz"
        );
        assert_eq!(
            key("s3:pre/t1/exports/a.tar.gz", false).unwrap(),
            "pre/t1/exports/a.tar.gz"
        );
        // Another tenant's archive, a sibling prefix, a climb, local paths.
        assert!(key("pre/t2/exports/a.tar.gz", false).is_err());
        assert!(key("pre/t1x/exports/a.tar.gz", false).is_err());
        assert!(key("pre/t1/../t2/exports/a.tar.gz", false).is_err());
        assert!(key("/tmp/aeterna-exports/a.tar.gz", false).is_err());
        assert!(key("./a.tar.gz", false).is_err());
        assert!(key("", false).is_err());
        // A PlatformAdmin may restore any archive of the bucket.
        assert!(key("pre/t2/exports/a.tar.gz", true).is_ok());
        assert!(key("/etc/passwd", true).is_err());
        // Without a prefix the tenant id leads the key.
        assert!(import_key("t1/exports/a.tar.gz", "bkt", "", "t1", false).is_ok());
        assert!(import_key("t2/exports/a.tar.gz", "bkt", "", "t1", false).is_err());
    }

    #[test]
    fn export_job_serialization() {
        let job = ExportJob {
            job_id: "test-123".into(),
            tenant_id: "t1".into(),
            status: JobStatus::Pending,
            scope: "tenant".into(),
            target: "all".into(),
            progress_pct: 0,
            entity_counts: EntityCountsResponse::default(),
            archive_bucket: None,
            archive_path: None,
            error: None,
            created_at: "2026-04-12T12:00:00Z".into(),
            completed_at: None,
            include_audit: false,
            since: None,
        };
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(json["jobId"], "test-123");
        assert_eq!(json["tenantId"], "t1");
        assert_eq!(json["status"], "pending");
        assert_eq!(json["progressPct"], 0);
    }

    #[test]
    fn export_request_deserialization() {
        let json = r#"{"target":"memories","scope":"tenant","includeAudit":true}"#;
        let req: ExportRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.target, "memories");
        assert_eq!(req.scope, "tenant");
        assert!(req.include_audit);
        assert!(req.since.is_none());
    }

    #[test]
    fn export_request_defaults() {
        let json = r#"{"target":"all"}"#;
        let req: ExportRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.scope, "tenant");
        assert!(!req.include_audit);
    }

    #[test]
    fn error_response_helper() {
        let resp = error_response(StatusCode::FORBIDDEN, "forbidden", "Access denied");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn import_request_deserialization() {
        let json = r#"{"archivePath":"/tmp/backup.tar.gz","mode":"merge","dryRun":true}"#;
        let req: ImportRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.archive_path, "/tmp/backup.tar.gz");
        assert_eq!(req.mode, "merge");
        assert!(req.dry_run);
        assert!(req.remap_file.is_none());
    }

    fn run_of(tenant: &str, platform_admin: bool, trust: bool) -> ImportRun {
        ImportRun {
            job_id: "j".into(),
            tenant_id: tenant.into(),
            archive_path: "a".into(),
            mode: RestoreMode::Merge,
            dry_run: false,
            platform_admin,
            trust_foreign_archive: trust,
        }
    }

    #[test]
    fn a_signed_archive_is_trusted_only_in_its_own_tenant() {
        let of = |t: &str| ExportScope::Tenant {
            tenant_id: t.into(),
        };
        assert!(archive_is_trusted(
            &of("acme"),
            &run_of("acme", false, false)
        ));
        assert!(!archive_is_trusted(
            &of("other"),
            &run_of("acme", false, false)
        ));
        assert!(
            !archive_is_trusted(&of("other"), &run_of("acme", false, true)),
            "only a PlatformAdmin vouches for a foreign archive"
        );
        assert!(!archive_is_trusted(
            &of("other"),
            &run_of("acme", true, false)
        ));
        assert!(archive_is_trusted(
            &of("other"),
            &run_of("acme", true, true)
        ));
        assert!(!archive_is_trusted(
            &ExportScope::FullInstance,
            &run_of("acme", false, false)
        ));
        assert!(archive_is_trusted(
            &ExportScope::FullInstance,
            &run_of("acme", true, false)
        ));
    }

    #[test]
    fn import_request_defaults() {
        let json = r#"{"archivePath":"/tmp/backup.tar.gz"}"#;
        let req: ImportRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.mode, "merge");
        assert!(!req.dry_run);
    }

    #[test]
    fn import_request_with_remap() {
        let json = r#"{"archivePath":"s3://bucket/key.tar.gz","mode":"replace","dryRun":false,"remapFile":"/tmp/remap.json"}"#;
        let req: ImportRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.archive_path, "s3://bucket/key.tar.gz");
        assert_eq!(req.mode, "replace");
        assert_eq!(req.remap_file, Some("/tmp/remap.json".into()));
    }

    #[test]
    fn import_confirm_request_deserialization() {
        let json = r#"{"mode":"replace"}"#;
        let req: ImportConfirmRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.mode, Some("replace".into()));

        let json_empty = r"{}";
        let req2: ImportConfirmRequest = serde_json::from_str(json_empty).unwrap();
        assert!(req2.mode.is_none());
    }

    #[test]
    fn import_job_serialization() {
        let job = ImportJob {
            job_id: "imp-123".into(),
            tenant_id: "t1".into(),
            status: JobStatus::Running,
            mode: "merge".into(),
            dry_run: true,
            archive_path: Some("t1/imports/imp-123.tar.gz".into()),
            progress_pct: 42,
            entity_counts: EntityCountsResponse::default(),
            conflicts: vec![ImportConflict {
                entity_type: "memory".into(),
                entity_id: "mem-1".into(),
                reason: "Record already exists".into(),
                resolution: "kept_newer".into(),
            }],
            error: None,
            created_at: "2026-04-12T12:00:00Z".into(),
            completed_at: None,
            platform_admin: false,
            trust_foreign_archive: false,
        };
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(json["jobId"], "imp-123");
        assert_eq!(json["status"], "running");
        assert_eq!(json["mode"], "merge");
        assert_eq!(json["dryRun"], true);
        assert_eq!(json["progressPct"], 42);
        assert_eq!(json["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(json["conflicts"][0]["entityType"], "memory");
        assert_eq!(json["conflicts"][0]["resolution"], "kept_newer");
    }

    #[test]
    fn import_conflict_serialization() {
        let conflict = ImportConflict {
            entity_type: "knowledge".into(),
            entity_id: "ki-42".into(),
            reason: "Record already exists".into(),
            resolution: "overwritten".into(),
        };
        let json = serde_json::to_value(&conflict).unwrap();
        assert_eq!(json["entityType"], "knowledge");
        assert_eq!(json["entityId"], "ki-42");
        assert_eq!(json["resolution"], "overwritten");
    }
}
