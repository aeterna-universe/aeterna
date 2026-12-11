-- 061_tenant_config_documents.sql
--
-- Tenant configuration documents (fields and secret references, never
-- secret values) were kept in each replica's process memory: a change made
-- on one replica did not apply on the others and was lost on restart. They
-- now live here; every replica reads them through a short-lived cache
-- (`storage::tenant_config_provider::CACHE_TTL`). Changes to one tenant's
-- document are serialised by a transaction advisory lock.

CREATE TABLE IF NOT EXISTS tenant_config_documents (
    tenant_id TEXT PRIMARY KEY,
    document JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON tenant_config_documents TO aeterna_app;
    END IF;
END
$mig$;
