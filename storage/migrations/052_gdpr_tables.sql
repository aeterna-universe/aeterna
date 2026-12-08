-- 052_gdpr_tables.sql
--
-- Consent records and the data-subject audit log of `storage::gdpr`.
-- They used to be created on first use by `PostgresGdprStorage::initialize`,
-- whose multi-statement script could not run as one prepared statement and
-- raced between replicas. The retention task (`gdpr_audit_logs`) and the
-- GDPR admin routes rely on them, so they are part of the schema.

CREATE TABLE IF NOT EXISTS gdpr_consents (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    purpose TEXT NOT NULL,
    granted BOOLEAN NOT NULL,
    granted_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    expires_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (tenant_id, user_id, purpose)
);

CREATE INDEX IF NOT EXISTS idx_gdpr_consents_tenant_user
    ON gdpr_consents (tenant_id, user_id);

CREATE TABLE IF NOT EXISTS gdpr_audit_logs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    action TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    resource_id TEXT,
    ip_address TEXT,
    user_agent TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_gdpr_audit_tenant_user_time
    ON gdpr_audit_logs (tenant_id, user_id, created_at DESC);

ALTER TABLE gdpr_consents ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdpr_audit_logs ENABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS tenant_isolation_gdpr_consents ON gdpr_consents;
CREATE POLICY tenant_isolation_gdpr_consents ON gdpr_consents
    USING (tenant_id = current_setting('app.tenant_id', true));

DROP POLICY IF EXISTS tenant_isolation_gdpr_audit ON gdpr_audit_logs;
CREATE POLICY tenant_isolation_gdpr_audit ON gdpr_audit_logs
    USING (tenant_id = current_setting('app.tenant_id', true));

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON gdpr_consents, gdpr_audit_logs TO aeterna_app;
    END IF;
END
$mig$;
