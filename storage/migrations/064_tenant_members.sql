-- Migration 064: tenant membership, independent of role grants.
--
-- A role was the only link between a user and a tenant, and any
-- TenantAdmin could create one for any user id by granting a role. That
-- let the admin of one tenant reach (list, export, erase) users of another
-- tenant. Membership is now its own record, created only through a path
-- the user or their home tenant controls:
--
-- - `registered` / `invited`: the user was created by this tenant;
-- - `idp_sync`: the tenant's identity provider (GitHub org, Okta) lists
--   the user;
-- - `platform`: a PlatformAdmin added the user;
-- - `role`: the user already held a role in the tenant (every grant keeps
--   this record), and `backfill` for roles granted before this migration.
--
-- A role grant needs an existing membership (or an existing role in the
-- tenant). A GDPR erasure removes the tenant's membership and touches only
-- the tenant's records; the `users` identity goes only when no other
-- tenant holds a membership or a role, and the user's home tenant (the
-- tenant that registered or invited them) is the erasing tenant, gone, or
-- unknown.
CREATE TABLE IF NOT EXISTS tenant_members (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    source TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_tenant_members_user ON tenant_members (user_id);

ALTER TABLE users ADD COLUMN IF NOT EXISTS home_tenant_id TEXT;

INSERT INTO tenant_members (tenant_id, user_id, source)
SELECT DISTINCT r.tenant_id, r.user_id, 'backfill'
  FROM user_roles r
ON CONFLICT (tenant_id, user_id) DO NOTHING;

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, DELETE ON tenant_members TO aeterna_app;
    END IF;
END
$mig$;
