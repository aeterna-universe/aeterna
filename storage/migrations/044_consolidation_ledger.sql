-- 044_consolidation_ledger.sql
--
-- Idempotency ledger and round-robin cursor of the sleep-consolidation jobs
-- (openspec change `add-sleep-consolidation`, design D6).
--
-- `consolidation_ledger`: one row per (tenant, job kind, subject) where the
-- subject is an episode id (hindsight_replay), a cluster key (compaction) or
-- a memory id (reward_proposal). `try_begin` upserts the row with a lease so
-- that at most one replica handles a subject; terminal rows are never redone.
-- RLS: tenant isolation on `app.tenant_id`.
--
-- `consolidation_cursor`: control-plane table that remembers the last tenant a
-- job finished so that a job that hit its deadline resumes after it. Holds
-- tenant ids only, so RLS is deliberately NOT enabled (same reasoning as
-- 041_graph_link_jobs).

CREATE TABLE IF NOT EXISTS consolidation_ledger (
    tenant_id        TEXT NOT NULL,
    job_kind         TEXT NOT NULL
                     CHECK (job_kind IN ('hindsight_replay','compaction','reward_proposal')),
    subject_key      TEXT NOT NULL,
    status           TEXT NOT NULL
                     CHECK (status IN ('running','done','skipped','failed','dead',
                                       'proposed','rejected','reverted')),
    attempts         INTEGER NOT NULL DEFAULT 0,
    lease_owner      TEXT,
    lease_expires_at TIMESTAMPTZ,
    result_ref       TEXT,
    pr_number        BIGINT,
    last_error       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_kind, subject_key)
);

CREATE INDEX IF NOT EXISTS idx_consolidation_ledger_status
    ON consolidation_ledger (job_kind, status, updated_at);

ALTER TABLE consolidation_ledger ENABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS consolidation_ledger_tenant_isolation ON consolidation_ledger;
CREATE POLICY consolidation_ledger_tenant_isolation ON consolidation_ledger FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text)
    WITH CHECK (tenant_id = current_setting('app.tenant_id', true)::text);

CREATE TABLE IF NOT EXISTS consolidation_cursor (
    job_kind       TEXT PRIMARY KEY,
    last_tenant_id TEXT,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON consolidation_ledger TO aeterna_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON consolidation_cursor TO aeterna_app;
    END IF;
END
$mig$;
