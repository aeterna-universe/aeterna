-- 043_memory_compaction.sql
--
-- Membership of reversible memory compaction (openspec change
-- `add-sleep-consolidation`, design D4). A compaction summary memory
-- `cmp_<cluster_key>` stands for N source memories; the sources are retained
-- (hidden from default search through `metadata.compacted_into`) and listed
-- here so zoom-in retrieval, `uncompact` and source deletion can find them
-- with one indexed query.
--
-- `UNIQUE (tenant_id, source_id)`: a memory belongs to at most one summary.
-- RLS: tenant isolation on `app.tenant_id`.

CREATE TABLE IF NOT EXISTS memory_compaction_members (
    tenant_id    TEXT NOT NULL,
    summary_id   TEXT NOT NULL,
    source_id    TEXT NOT NULL,
    source_layer TEXT NOT NULL,
    position     INTEGER NOT NULL,
    created_at   BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, summary_id, source_id),
    UNIQUE (tenant_id, source_id)
);

ALTER TABLE memory_compaction_members ENABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS mcm_tenant_isolation ON memory_compaction_members;
CREATE POLICY mcm_tenant_isolation ON memory_compaction_members FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text)
    WITH CHECK (tenant_id = current_setting('app.tenant_id', true)::text);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON memory_compaction_members TO aeterna_app;
    END IF;
END
$mig$;
