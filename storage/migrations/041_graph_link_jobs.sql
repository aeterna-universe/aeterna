-- 041_graph_link_jobs.sql
--
-- Durable work queue for the asynchronous graph linker
-- (openspec change `add-temporal-associative-graph`, design D9/D11) and a
-- shared per-tenant, per-hour budget counter for background LLM calls.
--
-- Both tables are control-plane tables that hold identifiers and counters
-- only, never memory content. RLS is deliberately NOT enabled: the worker
-- must scan across tenants to claim jobs, and every tenant-data access after
-- the claim goes through tenant-scoped APIs. Enabling RLS with an admin
-- context per claim would write one audit row per poll.

CREATE TABLE IF NOT EXISTS graph_link_jobs (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        TEXT NOT NULL,
    memory_id        TEXT NOT NULL,
    memory_layer     TEXT NOT NULL,
    linker_version   TEXT NOT NULL DEFAULT 'v1',
    status           TEXT NOT NULL DEFAULT 'pending'
                     CHECK (status IN ('pending','leased','done','skipped','dead')),
    attempts         INTEGER NOT NULL DEFAULT 0,
    not_before       TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_owner      TEXT,
    lease_expires_at TIMESTAMPTZ,
    last_error       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, memory_id, linker_version)
);

CREATE INDEX IF NOT EXISTS idx_graph_link_jobs_claim
    ON graph_link_jobs (not_before, id) WHERE status IN ('pending','leased');
CREATE INDEX IF NOT EXISTS idx_graph_link_jobs_tenant_status
    ON graph_link_jobs (tenant_id, status);

-- Shared per-tenant LLM call budget for background jobs
-- (also used by add-sleep-consolidation).
CREATE TABLE IF NOT EXISTS llm_job_budget (
    tenant_id    TEXT NOT NULL,
    job_kind     TEXT NOT NULL,          -- 'graph_linker' | 'hindsight_replay' | 'compaction' | ...
    window_start TIMESTAMPTZ NOT NULL,   -- date_trunc('hour', now())
    calls        INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, job_kind, window_start)
);
