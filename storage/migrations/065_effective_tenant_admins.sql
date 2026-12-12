-- Migration 065: the last-TenantAdmin invariant counts effective admins.
--
-- Migration 059 counted every `user_roles` row with the TenantAdmin role,
-- on any unit and for users of any status. Only a TenantAdmin row on the
-- tenant itself (`unit_id = tenant_id`) held by an active, not deleted user
-- grants anything (`Caller::from_parts`), so a tenant could be left with a
-- legacy sub-unit row or a suspended admin and no working administrator.
--
-- - The check fires when a tenant-scope TenantAdmin row is removed or
--   changed and requires another one held by an active user.
-- - Sub-unit TenantAdmin rows grant nothing and are removed (archive import
--   wrote role rows verbatim before migration 059).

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
              AND u.deleted_at IS NULL)
    THEN
        RAISE EXCEPTION 'refusing to remove the last TenantAdmin of the tenant'
            USING ERRCODE = 'AE409';
    END IF;
    RETURN NULL;
END
$$;

DELETE FROM user_roles
 WHERE lower(role) = 'tenantadmin' AND unit_id <> tenant_id;
