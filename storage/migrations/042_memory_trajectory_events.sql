-- 042_memory_trajectory_events.sql
--
-- Durable memory trajectory log (openspec change `add-sleep-consolidation`,
-- design D2). Until now `MemoryManager` kept trajectories in a process-local
-- HashMap: invisible to the other replicas and lost on restart. Consolidation
-- jobs (hindsight replay, reward-driven proposals) need them in Postgres.
--
-- One row per event. `episode_id` groups events (see `episode_id_for` in the
-- memory crate). Rewards are stored as `(reward_type, reward_score)`.
--
-- RLS: tenant isolation on `app.tenant_id`, like the other tenant tables.
-- Retention: the daily retention purge deletes rows older than
-- AETERNA_TRAJECTORY_RETENTION_DAYS (default 90).

CREATE TABLE IF NOT EXISTS memory_trajectory_events (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    user_id      TEXT NOT NULL,
    agent_id     TEXT,
    episode_id   TEXT NOT NULL,
    memory_id    TEXT NOT NULL,
    memory_layer TEXT NOT NULL,
    operation    TEXT NOT NULL,
    reward_type  TEXT,
    reward_score REAL CHECK (reward_score IS NULL OR (reward_score >= -1 AND reward_score <= 1)),
    query_text   TEXT,
    reasoning    TEXT,
    created_at   BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mte_tenant_episode
    ON memory_trajectory_events (tenant_id, episode_id, created_at);
CREATE INDEX IF NOT EXISTS idx_mte_tenant_memory
    ON memory_trajectory_events (tenant_id, memory_id, created_at);
CREATE INDEX IF NOT EXISTS idx_mte_tenant_layer_time
    ON memory_trajectory_events (tenant_id, memory_layer, created_at);

ALTER TABLE memory_trajectory_events ENABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS mte_tenant_isolation ON memory_trajectory_events;
CREATE POLICY mte_tenant_isolation ON memory_trajectory_events FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text)
    WITH CHECK (tenant_id = current_setting('app.tenant_id', true)::text);

-- The tenant-scoped application role (created by 025) must reach the table
-- and its sequence; guarded so a database without the role still migrates.
DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON memory_trajectory_events TO aeterna_app;
        GRANT USAGE, SELECT ON SEQUENCE memory_trajectory_events_id_seq TO aeterna_app;
    END IF;
END
$mig$;
