-- 045_graph_app_grants.sql
--
-- Grants for the application role `aeterna_app` (NOBYPASSRLS) on the graph
-- tables that predate the consolidation migrations, in the same guarded form
-- as 042-044 (no-op when the role does not exist).
--
-- * graph_link_jobs, llm_job_budget (041): control-plane tables without RLS;
--   the linker queue and the shared LLM budget of all background jobs.
-- * graph_events (034): RLS on `app.tenant_id`; every read and write runs in
--   a transaction that sets it.

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON graph_link_jobs TO aeterna_app;
        GRANT USAGE, SELECT ON SEQUENCE graph_link_jobs_id_seq TO aeterna_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON llm_job_budget TO aeterna_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON graph_events TO aeterna_app;
        GRANT USAGE, SELECT ON SEQUENCE graph_events_id_seq TO aeterna_app;
    END IF;
END
$mig$;
