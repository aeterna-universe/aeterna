-- Migration 067: the last-TenantAdmin invariant counts admins who can log in.
--
-- Migration 065 counted a tenant-scope TenantAdmin row when its user had
-- `status = 'active'` and was not deleted. Login also requires `is_active`
-- (`PostgresBackend::resolve_user_id_by_idp`), and identity-provider sync
-- deactivates a user by clearing `is_active` only, leaving `status`
-- untouched. An administrator deprovisioned by the identity provider
-- therefore still counted, and the tenant's last working administrator
-- could be removed.
--
-- The check now requires `is_active` as well, so it counts exactly the
-- users authentication accepts.

CREATE OR REPLACE FUNCTION aeterna_check_tenant_admins() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF lower(OLD.role) = 'tenantadmin'
       AND OLD.unit_id = OLD.tenant_id
       AND coalesce(current_setting('aeterna.purging_tenant', true), '') <> OLD.tenant_id
       AND NOT EXISTS (
           SELECT 1 FROM user_roles r
             JOIN users u ON u.id::text = r.user_id
            WHERE r.tenant_id = OLD.tenant_id
              AND r.unit_id = r.tenant_id
              AND lower(r.role) = 'tenantadmin'
              AND u.status = 'active'
              AND u.is_active
              AND u.deleted_at IS NULL)
    THEN
        RAISE EXCEPTION 'refusing to remove the last TenantAdmin of the tenant'
            USING ERRCODE = 'AE409';
    END IF;
    RETURN NULL;
END
$$;
