-- 050_graph_link_jobs_owner.sql
--
-- `GET /api/v1/memory/link-status` counted every link job of the tenant,
-- so any member learned how many memories others added and when. Each job
-- now carries the owner identifiers of its memory (the columns of the
-- memory visibility rule, `mk_core::visibility`), and the route counts only
-- the jobs of memories the caller can see.
--
-- Jobs enqueued before this migration have no owner and are counted only
-- through the Tenant layer rule (i.e. only if their layer is `tenant`).

ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS user_id TEXT;
ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS agent_id TEXT;
ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS session_id TEXT;
ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS project_id TEXT;
ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS team_id TEXT;
ALTER TABLE graph_link_jobs ADD COLUMN IF NOT EXISTS org_id TEXT;
