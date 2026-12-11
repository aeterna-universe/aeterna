-- Migration 068: the knowledge/code graph of the MCP graph tools, shared.
--
-- `graph_link`, `graph_unlink` and the six graph read tools kept their
-- nodes and edges in each replica's own DuckDB database (`graph_nodes`,
-- `graph_edges` there), outside the event log that replicates the memory
-- graph. An edge linked on one replica was invisible on every other, and
-- gone after a restart of an in-memory database.
--
-- The tool graph now lives here, in one place every replica reads and
-- writes (`storage::tool_graph::PgToolGraphStore`). The names differ from
-- the legacy relational `graph_nodes` / `graph_edges` tables, which have
-- another schema.
--
-- Tenant content: row-level security on `app.tenant_id`; every read and
-- write runs in a transaction that sets it, and names the tenant as well.
-- A tenant purge deletes the tenant's rows (`storage::cascade`).

CREATE TABLE IF NOT EXISTS tool_graph_nodes (
    tenant_id   TEXT NOT NULL,
    id          TEXT NOT NULL,
    node_type   TEXT NOT NULL,
    label       TEXT NOT NULL,
    properties  JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
);

CREATE INDEX IF NOT EXISTS idx_tool_graph_nodes_label
    ON tool_graph_nodes (tenant_id, node_type, label);

CREATE TABLE IF NOT EXISTS tool_graph_edges (
    tenant_id   TEXT NOT NULL,
    id          TEXT NOT NULL,
    source_id   TEXT NOT NULL,
    target_id   TEXT NOT NULL,
    edge_type   TEXT NOT NULL,
    properties  JSONB NOT NULL DEFAULT '{}'::jsonb,
    confidence  DOUBLE PRECISION NOT NULL DEFAULT 1.0,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
);

CREATE INDEX IF NOT EXISTS idx_tool_graph_edges_source
    ON tool_graph_edges (tenant_id, source_id);
CREATE INDEX IF NOT EXISTS idx_tool_graph_edges_target
    ON tool_graph_edges (tenant_id, target_id);
CREATE INDEX IF NOT EXISTS idx_tool_graph_edges_type
    ON tool_graph_edges (tenant_id, edge_type);

ALTER TABLE tool_graph_nodes ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tool_graph_nodes_tenant_isolation ON tool_graph_nodes;
CREATE POLICY tool_graph_nodes_tenant_isolation ON tool_graph_nodes
    FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text);

ALTER TABLE tool_graph_edges ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tool_graph_edges_tenant_isolation ON tool_graph_edges;
CREATE POLICY tool_graph_edges_tenant_isolation ON tool_graph_edges
    FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON tool_graph_nodes TO aeterna_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON tool_graph_edges TO aeterna_app;
    END IF;
END
$mig$;
