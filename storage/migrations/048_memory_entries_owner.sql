-- 048_memory_entries_owner.sql
--
-- `memory_entries` (the store of the local-first sync routes
-- `/api/v1/sync/push` and `/sync/pull`) was scoped by tenant only, so any
-- user of a tenant could pull and overwrite every entry of that tenant.
-- The owner identifiers of the memory visibility rule
-- (`mk_core::visibility`) are now stored on each entry: the user, agent and
-- session that wrote it and the project, team and org it was written in.
-- Pull returns, and push may overwrite, only entries the caller can see
-- (and, for push, wrote). `user_id` also backs the GDPR export/erasure and
-- cascade queries, which already filter on it.
--
-- Rows written before this migration have no owner and are therefore
-- visible only through the Tenant layer rule (i.e. only if their layer is
-- `tenant`), and no user can overwrite them through push.

ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS user_id TEXT;
ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS agent_id TEXT;
ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS session_id TEXT;
ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS project_id TEXT;
ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS team_id TEXT;
ALTER TABLE memory_entries ADD COLUMN IF NOT EXISTS org_id TEXT;

CREATE INDEX IF NOT EXISTS idx_memory_entries_owner
    ON memory_entries (tenant_id, memory_layer, user_id);
