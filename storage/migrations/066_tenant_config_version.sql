-- Migration 066: a version for each tenant config document.
--
-- Every write reads the stored document under the tenant's advisory lock
-- and bumps `version`; a client that names the version it read
-- (`If-Match`) fails with 409 when someone changed the document since,
-- instead of undoing that change.
ALTER TABLE tenant_config_documents
    ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1;
