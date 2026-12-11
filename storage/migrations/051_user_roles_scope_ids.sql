-- 051_user_roles_scope_ids.sql
--
-- `user_roles.unit_id` names the resource a role is granted on. For
-- organization, team and project grants that is a hierarchy unit, but a
-- tenant-scope grant is recorded on the tenant itself (`unit_id` = the
-- tenant id, as `POST /admin/roles/grant` with `resourceType: tenant` and
-- tenant manifests without a unit write it) and an instance-scope grant on
-- `__root__`. The foreign key to `organizational_units(id)` made every
-- tenant-scope grant fail. Every grant and revoke path (`/admin/roles/*`
-- and the MCP `governance_role_assign`/`governance_role_remove` tools)
-- checks the target and the caller's stored roles in code instead
-- (`mk_core::authz::Caller::authorize_grant`): a unit grant must name a
-- unit of the caller's tenant, a tenant grant the caller's tenant, and
-- `__root__` takes only PlatformAdmin, granted by a PlatformAdmin. Unit
-- deletion and tenant purge delete their `user_roles` rows explicitly
-- (`storage::cascade`).

ALTER TABLE user_roles DROP CONSTRAINT IF EXISTS user_roles_unit_id_fkey;
