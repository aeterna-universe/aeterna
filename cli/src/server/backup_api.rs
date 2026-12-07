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
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use mk_core::traits::TenantConfigProvider;
use mk_core::types::{Role, TenantContext};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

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
    pub memories: u64,
    pub knowledge_items: u64,
    pub policies: u64,
    pub org_units: u64,
    pub role_assignments: u64,
    pub governance_events: u64,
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
    pub progress_pct: u8,
    pub entity_counts: EntityCountsResponse,
    pub conflicts: Vec<ImportConflict>,
    pub error: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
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
}

impl BackupJob for ExportJob {
    const KIND: &'static str = "export";
    fn job_id(&self) -> &str {
        &self.job_id
    }
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
}

impl BackupJob for ImportJob {
    const KIND: &'static str = "import";
    fn job_id(&self) -> &str {
        &self.job_id
    }
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
}

/// Export or import jobs in Postgres, so that a job started on one replica
/// is seen, polled, cancelled and downloaded on every other.
struct JobStore<'a, T> {
    pool: &'a PgPool,
    kind: PhantomData<fn() -> T>,
}

fn exports(pool: &PgPool) -> JobStore<'_, ExportJob> {
    JobStore {
        pool,
        kind: PhantomData,
    }
}

fn imports(pool: &PgPool) -> JobStore<'_, ImportJob> {
    JobStore {
        pool,
        kind: PhantomData,
    }
}

/// Jobs returned by one listing, newest first.
const LIST_LIMIT: i64 = 200;

impl<T: BackupJob> JobStore<'_, T> {
    async fn insert(&self, job: &T) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO backup_jobs (job_id, kind, tenant_id, job) VALUES ($1, $2, $3, $4)",
        )
        .bind(job.job_id())
        .bind(T::KIND)
        .bind(job.tenant_id())
        .bind(sqlx::types::Json(job))
        .execute(self.pool)
        .await
        .map(|_| ())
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
    /// Returns whether the job exists.
    async fn update(
        &self,
        job_id: &str,
        change: impl FnOnce(&mut T) + Send,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(sqlx::types::Json<T>,)> = sqlx::query_as(
            "SELECT job FROM backup_jobs WHERE job_id = $1 AND kind = $2 FOR UPDATE",
        )
        .bind(job_id)
        .bind(T::KIND)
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

    async fn fail(&self, job_id: &str, error: String) {
        self.record(job_id, "failure", |j| {
            if j.status != JobStatus::Cancelled {
                j.status = JobStatus::Failed;
                j.error = Some(error);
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

    async fn fail(&self, job_id: &str, error: String) {
        self.record(job_id, "failure", |j| {
            if j.status != JobStatus::Cancelled {
                j.status = JobStatus::Failed;
                j.error = Some(error);
                j.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// Periodic cleanup (called from background task)
// ---------------------------------------------------------------------------

/// Delete expired export and import job records: cancelled jobs at once,
/// completed and failed jobs 24 hours after they ended. Archives in the
/// backup bucket are kept (their retention is the bucket's lifecycle
/// policy).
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
fn may_manage_job(ctx: &TenantContext, job_tenant: &str) -> bool {
    ctx.has_known_role(&Role::PlatformAdmin)
        || (ctx.has_known_role(&Role::TenantAdmin) && ctx.tenant_id.as_str() == job_tenant)
}

/// The job `job_id` of `store`, if `ctx` may manage it (`Ok(None)`
/// otherwise, also when it does not exist).
async fn visible_job<T: BackupJob>(
    store: &JobStore<'_, T>,
    ctx: &TenantContext,
    job_id: &str,
) -> Result<Option<T>, axum::response::Response> {
    match store.get(job_id).await {
        Ok(job) => Ok(job.filter(|job| may_manage_job(ctx, job.tenant_id()))),
        Err(e) => Err(store_error(&e)),
    }
}

/// The jobs of the tenant `ctx` acts in; none unless `ctx` is a TenantAdmin
/// or PlatformAdmin.
async fn listed_jobs<T: BackupJob>(
    store: &JobStore<'_, T>,
    ctx: &TenantContext,
) -> Result<Vec<T>, axum::response::Response> {
    let tenant = ctx.tenant_id.as_str();
    if !may_manage_job(ctx, tenant) {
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
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    // Authorization: PlatformAdmin for full scope, TenantAdmin for tenant scope
    if req.scope == "full" {
        if !ctx.has_known_role(&Role::PlatformAdmin) {
            return error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                "PlatformAdmin role required for full-instance export",
            );
        }
    } else if !ctx.has_known_role(&Role::TenantAdmin) && !ctx.has_known_role(&Role::PlatformAdmin) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for tenant export",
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
    };
    if let Err(e) = exports(state.postgres.pool()).insert(&job).await {
        return store_error(&e);
    }

    // Spawn background task
    let bg_state = state.clone();
    let bg_job_id = job_id.clone();
    let bg_target = req.target.clone();
    let bg_scope = req.scope.clone();
    let bg_include_audit = req.include_audit;
    let bg_since = req.since.clone();
    let bg_tenant_id = tenant_id.clone();

    tokio::spawn(async move {
        let result = run_export(
            &bg_state,
            &bg_job_id,
            &bg_tenant_id,
            &bg_target,
            &bg_scope,
            bg_include_audit,
            bg_since,
        )
        .await;

        if let Err(e) = result {
            tracing::error!(job_id = %bg_job_id, error = %e, "Export job failed");
            exports(bg_state.postgres.pool())
                .fail(&bg_job_id, format!("{e:#}"))
                .await;
        }
    });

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
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    match visible_job(&exports(state.postgres.pool()), &ctx, &job_id).await {
        Ok(Some(job)) => (StatusCode::OK, Json(json!(job))).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Export job not found"),
        Err(resp) => resp,
    }
}

/// `GET /api/v1/admin/export/{job_id}/download` — Download the completed
/// archive from the backup bucket.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_download_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    let job = match visible_job(&exports(state.postgres.pool()), &ctx, &job_id).await {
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

    let bytes = match fetch_archive(&state, &job.tenant_id, bucket, key).await {
        Ok(b) => b,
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

    (StatusCode::OK, headers, Body::from(bytes)).into_response()
}

/// The archive `key` in `bucket`, read with the backup destination of
/// `tenant_id` (its endpoint, region and credentials).
async fn fetch_archive(
    state: &AppState,
    tenant_id: &str,
    bucket: &str,
    key: &str,
) -> anyhow::Result<Vec<u8>> {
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
    s3::read_archive(&client, bucket, key).await
}

/// `DELETE /api/v1/admin/export/{job_id}` — Cancel an export job.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_cancel_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    let store = exports(state.postgres.pool());
    match visible_job(&store, &ctx, &job_id).await {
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
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    match listed_jobs(&exports(state.postgres.pool()), &ctx).await {
        Ok(jobs) => (StatusCode::OK, Json(json!({ "jobs": jobs }))).into_response(),
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// Import handlers
// ---------------------------------------------------------------------------

/// `POST /api/v1/admin/import` -- Start an import job.
#[tracing::instrument(skip_all)]
async fn handle_create_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ImportRequest>,
) -> impl IntoResponse {
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    if !ctx.has_known_role(&Role::TenantAdmin) && !ctx.has_known_role(&Role::PlatformAdmin) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for import",
        );
    }

    let valid_modes = ["merge", "replace", "skip_existing"];
    if !valid_modes.contains(&req.mode.as_str()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_mode",
            "mode must be one of: merge, replace, skip_existing",
        );
    }

    let job_id = Uuid::new_v4().to_string();
    let tenant_id = ctx.tenant_id.as_str().to_string();
    let is_platform_admin = ctx.has_known_role(&Role::PlatformAdmin);

    let job = ImportJob {
        job_id: job_id.clone(),
        tenant_id: tenant_id.clone(),
        status: JobStatus::Pending,
        mode: req.mode.clone(),
        dry_run: req.dry_run,
        progress_pct: 0,
        entity_counts: EntityCountsResponse::default(),
        conflicts: Vec::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
    };
    if let Err(e) = imports(state.postgres.pool()).insert(&job).await {
        return store_error(&e);
    }

    let bg_state = state.clone();
    let bg_job_id = job_id.clone();
    let bg_archive_path = req.archive_path.clone();
    let bg_mode = req.mode.clone();
    let bg_dry_run = req.dry_run;
    let bg_tenant_id = tenant_id.clone();

    tokio::spawn(async move {
        let result = run_import(
            &bg_state,
            &bg_job_id,
            &bg_tenant_id,
            &bg_archive_path,
            &bg_mode,
            bg_dry_run,
            is_platform_admin,
        )
        .await;

        if let Err(e) = result {
            tracing::error!(job_id = %bg_job_id, error = %e, "Import job failed");
            imports(bg_state.postgres.pool())
                .fail(&bg_job_id, format!("{e:#}"))
                .await;
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": job_id,
            "status": "pending",
            "dryRun": req.dry_run
        })),
    )
        .into_response()
}

/// `GET /api/v1/admin/import/{job_id}` -- Poll import job status and conflicts.
#[tracing::instrument(skip_all, fields(job_id))]
async fn handle_get_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    match visible_job(&imports(state.postgres.pool()), &ctx, &job_id).await {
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
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    if !ctx.has_known_role(&Role::TenantAdmin) && !ctx.has_known_role(&Role::PlatformAdmin) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "TenantAdmin role required for import confirmation",
        );
    }

    let original = match visible_job(&imports(state.postgres.pool()), &ctx, &job_id).await {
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

    let new_job_id = Uuid::new_v4().to_string();
    let mode = req.mode.unwrap_or(original.mode.clone());

    let new_job = ImportJob {
        job_id: new_job_id.clone(),
        tenant_id: original.tenant_id.clone(),
        status: JobStatus::Pending,
        mode,
        dry_run: false,
        progress_pct: 0,
        entity_counts: EntityCountsResponse::default(),
        conflicts: Vec::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
    };
    if let Err(e) = imports(state.postgres.pool()).insert(&new_job).await {
        return store_error(&e);
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "jobId": new_job_id,
            "status": "pending",
            "dryRun": false,
            "note": "A new import job has been created with dry_run=false. Submit a new POST /admin/import to supply the archive path and start the real import."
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
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };

    match listed_jobs(&imports(state.postgres.pool()), &ctx).await {
        Ok(jobs) => (StatusCode::OK, Json(json!({ "jobs": jobs }))).into_response(),
        Err(resp) => resp,
    }
}

#[tracing::instrument(skip_all)]
async fn handle_admin_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let ctx = match authenticated_tenant_context(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(resp) => return resp,
    };
    let pool = state.postgres.pool();
    let tenant_id = ctx.tenant_id.as_str();

    let tenant_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE status != 'inactive'")
            .fetch_one(pool)
            .await
            .unwrap_or(0);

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

    (
        StatusCode::OK,
        Json(json!({
            "tenantCount": tenant_count,
            "userCount": user_count,
            "memoryCount": memory_count,
            "knowledgeCount": knowledge_count,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Export execution
// ---------------------------------------------------------------------------

/// The tenant's backup bucket: the tenant config's `backup_s3_*` fields,
/// else the platform's `AETERNA_BACKUP_S3_*` variables. `None` when neither
/// names a bucket: archives are never kept on a replica's local disk.
async fn resolve_export_destination(
    state: &AppState,
    tenant_id: &str,
) -> Option<ExportDestination> {
    // 1. Try tenant config
    if let Ok(Some(config)) = state
        .tenant_config_provider
        .get_config(&mk_core::types::TenantId::new(tenant_id.to_string()).unwrap_or_default())
        .await
    {
        let bucket = config
            .fields
            .get("backup_s3_bucket")
            .and_then(|f| f.value.as_str().map(String::from));
        let region = config
            .fields
            .get("backup_s3_region")
            .and_then(|f| f.value.as_str().map(String::from));
        let prefix = config
            .fields
            .get("backup_s3_prefix")
            .and_then(|f| f.value.as_str().map(String::from))
            .unwrap_or_default();
        let endpoint = config
            .fields
            .get("backup_s3_endpoint")
            .and_then(|f| f.value.as_str().map(String::from));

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
#[tracing::instrument(skip_all, fields(job_id, tenant_id, target, scope))]
async fn run_export(
    state: &AppState,
    job_id: &str,
    tenant_id: &str,
    target: &str,
    scope: &str,
    include_audit: bool,
    since: Option<String>,
) -> anyhow::Result<()> {
    let store = exports(state.postgres.pool());
    store.update_status(job_id, JobStatus::Running).await;
    store.update_progress(job_id, 5).await;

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
        target,
        scope,
        include_audit,
        since,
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

    // --- Export memories ---
    if target == "all" || target == "memories" {
        let memory_count =
            export_memories(&mut writer, pool, tenant_id, scope, since_epoch).await?;
        counts.memories = memory_count;
        store.update_progress(job_id, 30).await;
    }

    // Check for cancellation
    if store.is_cancelled(job_id).await {
        return Ok(());
    }

    // --- Export knowledge ---
    if target == "all" || target == "knowledge" {
        let knowledge_count =
            export_knowledge(&mut writer, pool, tenant_id, scope, since_epoch).await?;
        counts.knowledge_items = knowledge_count;
        store.update_progress(job_id, 50).await;
    }

    if store.is_cancelled(job_id).await {
        return Ok(());
    }

    // --- Export governance ---
    if target == "all" || target == "governance" {
        let (org_count, policy_count, role_count) =
            export_governance(&mut writer, pool, tenant_id, scope).await?;
        counts.org_units = org_count;
        counts.policies = policy_count;
        counts.role_assignments = role_count;
        store.update_progress(job_id, 70).await;

        if include_audit {
            let event_count =
                export_governance_events(&mut writer, pool, tenant_id, scope, since_epoch).await?;
            counts.governance_events = event_count;
        }
        store.update_progress(job_id, 80).await;
    }

    if store.is_cancelled(job_id).await {
        return Ok(());
    }

    // Update entity counts in the manifest
    manifest.entity_counts = counts.clone();

    // Write manifest and finalize
    writer.add_manifest(&manifest)?;
    let final_path = writer.finalize()?;

    store.update_progress(job_id, 90).await;

    // Update counts in the job store
    store
        .update_counts(
            job_id,
            EntityCountsResponse {
                memories: counts.memories,
                knowledge_items: counts.knowledge_items,
                policies: counts.policies,
                org_units: counts.org_units,
                role_assignments: counts.role_assignments,
                governance_events: counts.governance_events,
            },
        )
        .await;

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
// Per-table export helpers
// ---------------------------------------------------------------------------

/// Export memory entries to `memories.ndjson`.
async fn export_memories(
    writer: &mut ArchiveWriter,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    scope: &str,
    since: Option<i64>,
) -> anyhow::Result<u64> {
    let rows: Vec<serde_json::Value> = if scope == "full" {
        if let Some(since_ts) = since {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at FROM memory_entries WHERE updated_at >= $1 ORDER BY created_at) t",
            )
            .bind(since_ts)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at FROM memory_entries ORDER BY created_at) t",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        }
    } else if let Some(since_ts) = since {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at FROM memory_entries WHERE tenant_id = $1 AND updated_at >= $2 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .bind(since_ts)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at FROM memory_entries WHERE tenant_id = $1 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let count = rows.len() as u64;
    if count > 0 {
        let mut ndjson = writer.create_ndjson_writer("memories.ndjson")?;
        for row in &rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    tracing::info!(count, "Exported memory entries");
    Ok(count)
}

/// Export knowledge items to `knowledge.ndjson`.
async fn export_knowledge(
    writer: &mut ArchiveWriter,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    scope: &str,
    since: Option<i64>,
) -> anyhow::Result<u64> {
    let rows: Vec<serde_json::Value> = if scope == "full" {
        if let Some(since_ts) = since {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, tenant_id, type, title, content, tags, properties, created_at, updated_at FROM knowledge_items WHERE updated_at >= $1 ORDER BY updated_at) t",
            )
            .bind(since_ts)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, tenant_id, type, title, content, tags, properties, created_at, updated_at FROM knowledge_items ORDER BY updated_at) t",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        }
    } else if let Some(since_ts) = since {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, tenant_id, type, title, content, tags, properties, created_at, updated_at FROM knowledge_items WHERE tenant_id = $1 AND updated_at >= $2 ORDER BY updated_at) t",
        )
        .bind(tenant_id)
        .bind(since_ts)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, tenant_id, type, title, content, tags, properties, created_at, updated_at FROM knowledge_items WHERE tenant_id = $1 ORDER BY updated_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let count = rows.len() as u64;
    if count > 0 {
        let mut ndjson = writer.create_ndjson_writer("knowledge.ndjson")?;
        for row in &rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    tracing::info!(count, "Exported knowledge items");
    Ok(count)
}

/// Export organizational units, policies, and role assignments.
async fn export_governance(
    writer: &mut ArchiveWriter,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    scope: &str,
) -> anyhow::Result<(u64, u64, u64)> {
    // Org units
    let org_rows: Vec<serde_json::Value> = if scope == "full" {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, name, type, parent_id, tenant_id, metadata, created_at FROM organizational_units ORDER BY created_at) t",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, name, type, parent_id, tenant_id, metadata, created_at FROM organizational_units WHERE tenant_id = $1 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let org_count = org_rows.len() as u64;
    if org_count > 0 {
        let mut ndjson = writer.create_ndjson_writer("org_units.ndjson")?;
        for row in &org_rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    // Policies
    let policy_rows: Vec<serde_json::Value> = if scope == "full" {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, unit_id, policy, created_at, updated_at FROM unit_policies ORDER BY created_at) t",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT p.id, p.unit_id, p.policy, p.created_at, p.updated_at FROM unit_policies p INNER JOIN organizational_units o ON p.unit_id = o.id WHERE o.tenant_id = $1 ORDER BY p.created_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let policy_count = policy_rows.len() as u64;
    if policy_count > 0 {
        let mut ndjson = writer.create_ndjson_writer("policies.ndjson")?;
        for row in &policy_rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    // Role assignments
    let role_rows: Vec<serde_json::Value> = if scope == "full" {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT user_id, tenant_id, unit_id, role, created_at FROM user_roles ORDER BY created_at) t",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT user_id, tenant_id, unit_id, role, created_at FROM user_roles WHERE tenant_id = $1 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let role_count = role_rows.len() as u64;
    if role_count > 0 {
        let mut ndjson = writer.create_ndjson_writer("role_assignments.ndjson")?;
        for row in &role_rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    tracing::info!(
        org_count,
        policy_count,
        role_count,
        "Exported governance data"
    );
    Ok((org_count, policy_count, role_count))
}

/// Export governance audit events.
async fn export_governance_events(
    writer: &mut ArchiveWriter,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    scope: &str,
    since: Option<i64>,
) -> anyhow::Result<u64> {
    let rows: Vec<serde_json::Value> = if scope == "full" {
        if let Some(since_ts) = since {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, event_type, tenant_id, payload, EXTRACT(EPOCH FROM created_at)::BIGINT AS timestamp FROM governance_events WHERE EXTRACT(EPOCH FROM created_at)::BIGINT >= $1 ORDER BY created_at) t",
            )
            .bind(since_ts)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else {
            sqlx::query_scalar(
                "SELECT row_to_json(t) FROM (SELECT id, event_type, tenant_id, payload, EXTRACT(EPOCH FROM created_at)::BIGINT AS timestamp FROM governance_events ORDER BY created_at) t",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        }
    } else if let Some(since_ts) = since {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, event_type, tenant_id, payload, EXTRACT(EPOCH FROM created_at)::BIGINT AS timestamp FROM governance_events WHERE tenant_id = $1 AND EXTRACT(EPOCH FROM created_at)::BIGINT >= $2 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .bind(since_ts)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_scalar(
            "SELECT row_to_json(t) FROM (SELECT id, event_type, tenant_id, payload, EXTRACT(EPOCH FROM created_at)::BIGINT AS timestamp FROM governance_events WHERE tenant_id = $1 ORDER BY created_at) t",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };

    let count = rows.len() as u64;
    if count > 0 {
        let mut ndjson = writer.create_ndjson_writer("governance_events.ndjson")?;
        for row in &rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }

    tracing::info!(count, "Exported governance events");
    Ok(count)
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
    s3::download_archive(&client, &bucket, &key, &local_path).await?;
    Ok(local_path)
}

/// Main import logic — runs inside a spawned Tokio task.
#[tracing::instrument(skip_all, fields(job_id, tenant_id, mode, dry_run))]
async fn run_import(
    state: &AppState,
    job_id: &str,
    tenant_id: &str,
    archive_path: &str,
    mode: &str,
    dry_run: bool,
    is_platform_admin: bool,
) -> anyhow::Result<()> {
    let store = imports(state.postgres.pool());
    store.update_status(job_id, JobStatus::Running).await;
    store.update_progress(job_id, 5).await;

    // Step 1: Download the archive from the backup bucket into scratch.
    let local_path =
        fetch_import_archive(state, job_id, tenant_id, archive_path, is_platform_admin).await?;
    let result = import_archive(state, &store, job_id, tenant_id, &local_path, mode, dry_run).await;
    if let Err(e) = tokio::fs::remove_file(&local_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(job_id, error = %e, "removing the scratch archive failed");
    }
    result
}

async fn import_archive(
    state: &AppState,
    store: &JobStore<'_, ImportJob>,
    job_id: &str,
    tenant_id: &str,
    local_path: &std::path::Path,
    mode: &str,
    dry_run: bool,
) -> anyhow::Result<()> {
    store.update_progress(job_id, 10).await;

    // Step 2: Open archive and validate checksums
    let reader = ArchiveReader::open(local_path)?;
    let mismatches = reader.validate_checksums()?;
    if !mismatches.is_empty() {
        let details: Vec<String> = mismatches
            .iter()
            .map(|m| {
                format!(
                    "{}: expected={} actual={}",
                    m.filename, m.expected, m.actual
                )
            })
            .collect();
        anyhow::bail!(
            "Checksum validation failed for {} file(s): {}",
            mismatches.len(),
            details.join(", ")
        );
    }

    store.update_progress(job_id, 15).await;

    // Step 3: Read manifest to understand scope
    let manifest = reader.manifest();
    let entity_counts = &manifest.entity_counts;

    tracing::info!(
        memories = entity_counts.memories,
        knowledge = entity_counts.knowledge_items,
        policies = entity_counts.policies,
        org_units = entity_counts.org_units,
        role_assignments = entity_counts.role_assignments,
        governance_events = entity_counts.governance_events,
        "Archive manifest read"
    );

    let pool = state.postgres.pool();
    let mut all_conflicts: Vec<ImportConflict> = Vec::new();
    let mut counts = EntityCountsResponse::default();

    // Step 4: Import memories
    if entity_counts.memories > 0 {
        let (mem_count, mem_conflicts) =
            import_memories(&reader, pool, tenant_id, mode, dry_run).await?;
        counts.memories = mem_count;
        all_conflicts.extend(mem_conflicts);
        store.update_progress(job_id, 30).await;
    }

    // Step 5: Import knowledge
    if entity_counts.knowledge_items > 0 {
        let (ki_count, ki_conflicts) =
            import_knowledge(&reader, pool, tenant_id, mode, dry_run).await?;
        counts.knowledge_items = ki_count;
        all_conflicts.extend(ki_conflicts);
        store.update_progress(job_id, 50).await;
    }

    // Step 6: Import governance (org_units, policies, role_assignments)
    if entity_counts.org_units > 0
        || entity_counts.policies > 0
        || entity_counts.role_assignments > 0
    {
        let (gov_counts, gov_conflicts) =
            import_governance(&reader, pool, tenant_id, mode, dry_run).await?;
        counts.org_units = gov_counts.0;
        counts.policies = gov_counts.1;
        counts.role_assignments = gov_counts.2;
        all_conflicts.extend(gov_conflicts);
        store.update_progress(job_id, 70).await;
    }

    // Step 7: Import governance events
    if entity_counts.governance_events > 0 {
        let (ev_count, ev_conflicts) =
            import_governance_events(&reader, pool, tenant_id, mode, dry_run).await?;
        counts.governance_events = ev_count;
        all_conflicts.extend(ev_conflicts);
        store.update_progress(job_id, 85).await;
    }

    // Update job store with results
    store.update_counts(job_id, counts.clone()).await;
    store.set_conflicts(job_id, all_conflicts.clone()).await;

    store.complete(job_id).await;

    tracing::info!(
        job_id,
        dry_run,
        memories = counts.memories,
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
// Per-table import helpers
// ---------------------------------------------------------------------------

/// Import memory entries from `memories.ndjson`.
async fn import_memories(
    reader: &ArchiveReader,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    mode: &str,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let ndjson = match reader.open_ndjson::<serde_json::Value>("memories.ndjson") {
        Ok(r) => r,
        Err(_) => return Ok((0, Vec::new())),
    };

    let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();

    if records.is_empty() {
        return Ok((0, Vec::new()));
    }

    let mut conflicts = Vec::new();

    if dry_run {
        // Collect IDs and check for existing records
        let ids: Vec<String> = records
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();

        let existing: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id::text, updated_at::text FROM memory_entries WHERE id = ANY($1) AND tenant_id = $2",
        )
        .bind(&ids)
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();

        for (existing_id, existing_updated) in &existing {
            let incoming_updated = records
                .iter()
                .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(existing_id))
                .and_then(|r| r.get("updated_at").and_then(|v| v.as_str()));

            let resolution = match mode {
                "merge" => {
                    if incoming_updated > existing_updated.as_deref() {
                        "overwritten"
                    } else {
                        "kept_newer"
                    }
                }
                "replace" => "overwritten",
                "skip_existing" => "skipped",
                _ => "skipped",
            };

            conflicts.push(ImportConflict {
                entity_type: "memory".into(),
                entity_id: existing_id.clone(),
                reason: "Record already exists".into(),
                resolution: resolution.into(),
            });
        }
    } else {
        // Real import
        for record in &records {
            let id = record
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let content = record
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let memory_layer = record
                .get("memory_layer")
                .and_then(|v| v.as_str())
                .unwrap_or("episodic");
            let importance_score: f64 = record
                .get("importance_score")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.5);
            let properties = record
                .get("properties")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let created_at = record
                .get("created_at")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let updated_at = record
                .get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            let query = match mode {
                "merge" => sqlx::query(
                    "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz, $8::timestamptz) \
                         ON CONFLICT (id) DO UPDATE SET \
                           content = EXCLUDED.content, \
                           memory_layer = EXCLUDED.memory_layer, \
                           importance_score = EXCLUDED.importance_score, \
                           properties = EXCLUDED.properties, \
                           updated_at = EXCLUDED.updated_at \
                         WHERE EXCLUDED.updated_at > memory_entries.updated_at",
                ),
                "replace" => sqlx::query(
                    "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz, $8::timestamptz) \
                         ON CONFLICT (id) DO UPDATE SET \
                           content = EXCLUDED.content, \
                           memory_layer = EXCLUDED.memory_layer, \
                           importance_score = EXCLUDED.importance_score, \
                           properties = EXCLUDED.properties, \
                           updated_at = EXCLUDED.updated_at",
                ),
                _ => {
                    // skip_existing
                    sqlx::query(
                        "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, importance_score, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz, $8::timestamptz) \
                         ON CONFLICT (id) DO NOTHING",
                    )
                }
            };

            query
                .bind(id)
                .bind(tenant_id)
                .bind(content)
                .bind(memory_layer)
                .bind(importance_score)
                .bind(&properties)
                .bind(created_at)
                .bind(updated_at)
                .execute(pool)
                .await?;
        }
    }

    let count = records.len() as u64;
    tracing::info!(count, dry_run, mode, "Imported memory entries");
    Ok((count, conflicts))
}

/// Import knowledge items from `knowledge.ndjson`.
async fn import_knowledge(
    reader: &ArchiveReader,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    mode: &str,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let ndjson = match reader.open_ndjson::<serde_json::Value>("knowledge.ndjson") {
        Ok(r) => r,
        Err(_) => return Ok((0, Vec::new())),
    };

    let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();
    if records.is_empty() {
        return Ok((0, Vec::new()));
    }

    let mut conflicts = Vec::new();

    if dry_run {
        let ids: Vec<String> = records
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();

        let existing: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id::text, updated_at::text FROM knowledge_items WHERE id = ANY($1) AND tenant_id = $2",
        )
        .bind(&ids)
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();

        for (existing_id, existing_updated) in &existing {
            let incoming_updated = records
                .iter()
                .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(existing_id))
                .and_then(|r| r.get("updated_at").and_then(|v| v.as_str()));

            let resolution = match mode {
                "merge" => {
                    if incoming_updated > existing_updated.as_deref() {
                        "overwritten"
                    } else {
                        "kept_newer"
                    }
                }
                "replace" => "overwritten",
                _ => "skipped",
            };

            conflicts.push(ImportConflict {
                entity_type: "knowledge".into(),
                entity_id: existing_id.clone(),
                reason: "Record already exists".into(),
                resolution: resolution.into(),
            });
        }
    } else {
        for record in &records {
            let id = record
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let r#type = record
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let title = record
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let content = record
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let tags = record
                .get("tags")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let properties = record
                .get("properties")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let created_at = record
                .get("created_at")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let updated_at = record
                .get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            let query = match mode {
                "merge" => sqlx::query(
                    "INSERT INTO knowledge_items (id, tenant_id, type, title, content, tags, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::timestamptz, $9::timestamptz) \
                         ON CONFLICT (id) DO UPDATE SET \
                           type = EXCLUDED.type, \
                           title = EXCLUDED.title, \
                           content = EXCLUDED.content, \
                           tags = EXCLUDED.tags, \
                           properties = EXCLUDED.properties, \
                           updated_at = EXCLUDED.updated_at \
                         WHERE EXCLUDED.updated_at > knowledge_items.updated_at",
                ),
                "replace" => sqlx::query(
                    "INSERT INTO knowledge_items (id, tenant_id, type, title, content, tags, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::timestamptz, $9::timestamptz) \
                         ON CONFLICT (id) DO UPDATE SET \
                           type = EXCLUDED.type, \
                           title = EXCLUDED.title, \
                           content = EXCLUDED.content, \
                           tags = EXCLUDED.tags, \
                           properties = EXCLUDED.properties, \
                           updated_at = EXCLUDED.updated_at",
                ),
                _ => sqlx::query(
                    "INSERT INTO knowledge_items (id, tenant_id, type, title, content, tags, properties, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::timestamptz, $9::timestamptz) \
                         ON CONFLICT (id) DO NOTHING",
                ),
            };

            query
                .bind(id)
                .bind(tenant_id)
                .bind(r#type)
                .bind(title)
                .bind(content)
                .bind(&tags)
                .bind(&properties)
                .bind(created_at)
                .bind(updated_at)
                .execute(pool)
                .await?;
        }
    }

    let count = records.len() as u64;
    tracing::info!(count, dry_run, mode, "Imported knowledge items");
    Ok((count, conflicts))
}

/// Import governance data (org_units, policies, role_assignments).
async fn import_governance(
    reader: &ArchiveReader,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    mode: &str,
    dry_run: bool,
) -> anyhow::Result<((u64, u64, u64), Vec<ImportConflict>)> {
    let mut all_conflicts = Vec::new();

    // --- Org units ---
    let org_count = {
        let ndjson = match reader.open_ndjson::<serde_json::Value>("org_units.ndjson") {
            Ok(r) => r,
            Err(_) => return Ok(((0, 0, 0), all_conflicts)),
        };
        let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();

        if dry_run {
            let ids: Vec<String> = records
                .iter()
                .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(String::from))
                .collect();
            let existing: Vec<(String,)> = sqlx::query_as(
                "SELECT id::text FROM organizational_units WHERE id = ANY($1) AND tenant_id = $2",
            )
            .bind(&ids)
            .bind(tenant_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();

            for (existing_id,) in &existing {
                let resolution = if mode == "skip_existing" {
                    "skipped"
                } else {
                    "overwritten"
                };
                all_conflicts.push(ImportConflict {
                    entity_type: "org_unit".into(),
                    entity_id: existing_id.clone(),
                    reason: "Record already exists".into(),
                    resolution: resolution.into(),
                });
            }
        } else {
            for record in &records {
                let id = record
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let name = record
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let r#type = record
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let parent_id = record.get("parent_id").and_then(|v| v.as_str());
                let metadata = record
                    .get("metadata")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let created_at = record
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                let query = match mode {
                    "skip_existing" => sqlx::query(
                        "INSERT INTO organizational_units (id, name, type, parent_id, tenant_id, metadata, created_at) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz) \
                             ON CONFLICT (id) DO NOTHING",
                    ),
                    _ => {
                        // merge and replace both overwrite for org units (no updated_at)
                        sqlx::query(
                            "INSERT INTO organizational_units (id, name, type, parent_id, tenant_id, metadata, created_at) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz) \
                             ON CONFLICT (id) DO UPDATE SET \
                               name = EXCLUDED.name, \
                               type = EXCLUDED.type, \
                               parent_id = EXCLUDED.parent_id, \
                               metadata = EXCLUDED.metadata",
                        )
                    }
                };

                query
                    .bind(id)
                    .bind(name)
                    .bind(r#type)
                    .bind(parent_id)
                    .bind(tenant_id)
                    .bind(&metadata)
                    .bind(created_at)
                    .execute(pool)
                    .await?;
            }
        }

        records.len() as u64
    };

    // --- Policies ---
    let policy_count = {
        let ndjson = match reader.open_ndjson::<serde_json::Value>("policies.ndjson") {
            Ok(r) => r,
            Err(_) => {
                return Ok(((org_count, 0, 0), all_conflicts));
            }
        };
        let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();

        if !dry_run {
            for record in &records {
                let id = record
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let unit_id = record
                    .get("unit_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let policy = record
                    .get("policy")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let created_at = record
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let updated_at = record
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                let query = match mode {
                    "merge" => sqlx::query(
                        "INSERT INTO unit_policies (id, unit_id, policy, created_at, updated_at) \
                             VALUES ($1, $2, $3, $4::timestamptz, $5::timestamptz) \
                             ON CONFLICT (id) DO UPDATE SET \
                               policy = EXCLUDED.policy, \
                               updated_at = EXCLUDED.updated_at \
                             WHERE EXCLUDED.updated_at > unit_policies.updated_at",
                    ),
                    "replace" => sqlx::query(
                        "INSERT INTO unit_policies (id, unit_id, policy, created_at, updated_at) \
                             VALUES ($1, $2, $3, $4::timestamptz, $5::timestamptz) \
                             ON CONFLICT (id) DO UPDATE SET \
                               policy = EXCLUDED.policy, \
                               updated_at = EXCLUDED.updated_at",
                    ),
                    _ => sqlx::query(
                        "INSERT INTO unit_policies (id, unit_id, policy, created_at, updated_at) \
                             VALUES ($1, $2, $3, $4::timestamptz, $5::timestamptz) \
                             ON CONFLICT (id) DO NOTHING",
                    ),
                };

                query
                    .bind(id)
                    .bind(unit_id)
                    .bind(&policy)
                    .bind(created_at)
                    .bind(updated_at)
                    .execute(pool)
                    .await?;
            }
        }

        records.len() as u64
    };

    // --- Role assignments ---
    let role_count = {
        let ndjson = match reader.open_ndjson::<serde_json::Value>("role_assignments.ndjson") {
            Ok(r) => r,
            Err(_) => {
                return Ok(((org_count, policy_count, 0), all_conflicts));
            }
        };
        let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();

        if !dry_run {
            for record in &records {
                let user_id = record
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let unit_id = record.get("unit_id").and_then(|v| v.as_str());
                let role = record
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let created_at = record
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                // user_roles likely has a composite key (user_id, tenant_id, unit_id, role)
                let query = match mode {
                    "skip_existing" => sqlx::query(
                        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) \
                             VALUES ($1, $2, $3, $4, $5::timestamptz) \
                             ON CONFLICT DO NOTHING",
                    ),
                    _ => sqlx::query(
                        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) \
                             VALUES ($1, $2, $3, $4, $5::timestamptz) \
                             ON CONFLICT DO NOTHING",
                    ),
                };

                query
                    .bind(user_id)
                    .bind(tenant_id)
                    .bind(unit_id)
                    .bind(role)
                    .bind(created_at)
                    .execute(pool)
                    .await?;
            }
        }

        records.len() as u64
    };

    tracing::info!(
        org_count,
        policy_count,
        role_count,
        dry_run,
        "Imported governance data"
    );
    Ok(((org_count, policy_count, role_count), all_conflicts))
}

/// Import governance events from `governance_events.ndjson`.
async fn import_governance_events(
    reader: &ArchiveReader,
    pool: &sqlx::PgPool,
    tenant_id: &str,
    mode: &str,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let ndjson = match reader.open_ndjson::<serde_json::Value>("governance_events.ndjson") {
        Ok(r) => r,
        Err(_) => return Ok((0, Vec::new())),
    };

    let records: Vec<serde_json::Value> = ndjson.filter_map(std::result::Result::ok).collect();
    if records.is_empty() {
        return Ok((0, Vec::new()));
    }

    let conflicts = Vec::new();

    if !dry_run {
        for record in &records {
            let id = record
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let event_type = record
                .get("event_type")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let payload = record
                .get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let timestamp = record
                .get("timestamp")
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            let query = match mode {
                "skip_existing" => sqlx::query(
                    "INSERT INTO governance_events (id, event_type, tenant_id, payload, timestamp) \
                         VALUES ($1, $2, $3, $4, $5::timestamptz) \
                         ON CONFLICT (id) DO NOTHING",
                ),
                _ => sqlx::query(
                    "INSERT INTO governance_events (id, event_type, tenant_id, payload, timestamp) \
                         VALUES ($1, $2, $3, $4, $5::timestamptz) \
                         ON CONFLICT (id) DO UPDATE SET \
                           event_type = EXCLUDED.event_type, \
                           payload = EXCLUDED.payload, \
                           timestamp = EXCLUDED.timestamp",
                ),
            };

            query
                .bind(id)
                .bind(event_type)
                .bind(tenant_id)
                .bind(&payload)
                .bind(timestamp)
                .execute(pool)
                .await?;
        }
    }

    let count = records.len() as u64;
    tracing::info!(count, dry_run, mode, "Imported governance events");
    Ok((count, conflicts))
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
        assert!(may_manage_job(&ctx("t1", &[Role::TenantAdmin]), "t1"));
        assert!(!may_manage_job(&ctx("t2", &[Role::TenantAdmin]), "t1"));
        assert!(!may_manage_job(&ctx("t1", &[Role::Developer]), "t1"));
        assert!(!may_manage_job(&ctx("t1", &[]), "t1"));
        assert!(may_manage_job(&ctx("t2", &[Role::PlatformAdmin]), "t1"));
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
