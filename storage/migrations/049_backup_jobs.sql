-- 049_backup_jobs.sql
--
-- Export and import jobs of the backup API (`/api/v1/admin/export*`,
-- `/admin/import*`). They were kept in process memory (or, when Redis was
-- configured, in Redis), so with several replicas a job started on one
-- replica was unknown to the others. One row per job; `job` holds the job
-- document returned by the API. `tenant_id` is the tenant that started the
-- job: only its TenantAdmins (and PlatformAdmins) may see or act on it.
--
-- Control-plane table read across tenants by the hourly cleanup, so RLS is
-- deliberately NOT enabled (same reasoning as 041_graph_link_jobs); every
-- API query filters on `tenant_id` or checks it against the caller.

CREATE TABLE IF NOT EXISTS backup_jobs (
    job_id     TEXT PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN ('export', 'import')),
    tenant_id  TEXT NOT NULL,
    job        JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_backup_jobs_tenant
    ON backup_jobs (kind, tenant_id, created_at DESC);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON backup_jobs TO aeterna_app;
    END IF;
END
$mig$;
