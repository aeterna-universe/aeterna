-- 058_backup_job_leases.sql
--
-- Export and import jobs run as background tasks on the replica that
-- accepted them. When that replica died the job stayed `running` forever.
-- A job is now claimed with a lease: `claimed_by` names the claim (the
-- replica and a fresh id per claim), `lease_expires_at` is renewed by the
-- running replica every third of the lease, and `attempts` counts claims.
-- Any replica takes over a pending or running job whose lease has expired
-- (atomically, so exactly one does) and runs it again, or fails it once it
-- has been abandoned on too many attempts. A replica whose renewal finds the
-- claim gone stops the job, and its job writes are fenced on the claim.

ALTER TABLE backup_jobs ADD COLUMN IF NOT EXISTS claimed_by TEXT;
ALTER TABLE backup_jobs ADD COLUMN IF NOT EXISTS lease_expires_at TIMESTAMPTZ;
ALTER TABLE backup_jobs ADD COLUMN IF NOT EXISTS attempts INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_backup_jobs_lease
    ON backup_jobs (lease_expires_at)
    WHERE job->>'status' IN ('pending', 'running');
