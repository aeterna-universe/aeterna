-- 059_last_tenant_admin_guard.sql
--
-- A tenant must keep at least one TenantAdmin. The API checked this with a
-- count followed by a separate delete, so two admins revoking each other on
-- two replicas both succeeded and left the tenant without an administrator.
-- The invariant now lives in the database, where every path that removes a
-- `user_roles` row (revoke, role change, member removal, GDPR erase, archive
-- import) goes through it:
--
-- - a BEFORE DELETE/UPDATE row trigger takes a transaction-scoped advisory
--   lock per tenant when a TenantAdmin row is removed or changed, so
--   concurrent removals in one tenant are serialised;
-- - a deferred constraint trigger checks at commit that the tenant still has
--   a TenantAdmin and otherwise fails with SQLSTATE AE409, rolling the whole
--   transaction back.
--
-- Purging a whole tenant sets `aeterna.purging_tenant` to the tenant id for
-- its transaction (`SET LOCAL`), which skips the check for that tenant only.

CREATE OR REPLACE FUNCTION aeterna_lock_tenant_admins() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF lower(OLD.role) = 'tenantadmin' THEN
        PERFORM pg_advisory_xact_lock(
            hashtextextended('aeterna:tenant-admins:' || OLD.tenant_id, 0));
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END
$$;

CREATE OR REPLACE FUNCTION aeterna_check_tenant_admins() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF lower(OLD.role) = 'tenantadmin'
       AND coalesce(current_setting('aeterna.purging_tenant', true), '') <> OLD.tenant_id
       AND NOT EXISTS (
           SELECT 1 FROM user_roles
            WHERE tenant_id = OLD.tenant_id AND lower(role) = 'tenantadmin')
    THEN
        RAISE EXCEPTION 'refusing to remove the last TenantAdmin of the tenant'
            USING ERRCODE = 'AE409';
    END IF;
    RETURN NULL;
END
$$;

DROP TRIGGER IF EXISTS user_roles_lock_tenant_admins ON user_roles;
CREATE TRIGGER user_roles_lock_tenant_admins
    BEFORE DELETE OR UPDATE ON user_roles
    FOR EACH ROW EXECUTE FUNCTION aeterna_lock_tenant_admins();

DROP TRIGGER IF EXISTS user_roles_keep_a_tenant_admin ON user_roles;
CREATE CONSTRAINT TRIGGER user_roles_keep_a_tenant_admin
    AFTER DELETE OR UPDATE ON user_roles
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION aeterna_check_tenant_admins();
