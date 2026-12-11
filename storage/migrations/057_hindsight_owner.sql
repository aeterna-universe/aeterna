-- 057_hindsight_owner.sql
--
-- `hindsight_notes` and `error_signatures` hold text an LLM derived from a
-- user's failed episodes (the hindsight replay job). They had no owner
-- column, so a data-subject erasure could not find them. The replay job
-- stamps the episode's user; erasure deletes the user's rows. Rows written
-- before this migration have no owner and are not erased by user.

ALTER TABLE error_signatures ADD COLUMN IF NOT EXISTS user_id TEXT;
ALTER TABLE hindsight_notes ADD COLUMN IF NOT EXISTS user_id TEXT;

CREATE INDEX IF NOT EXISTS idx_error_signatures_tenant_user
    ON error_signatures (tenant_id, user_id) WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_hindsight_notes_tenant_user
    ON hindsight_notes (tenant_id, user_id) WHERE user_id IS NOT NULL;
