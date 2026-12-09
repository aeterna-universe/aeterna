-- 055_unit_policies_tenant_scope.sql
--
-- `unit_policies.unit_id` names what a policy is attached to. Organization,
-- team and project policies sit on a hierarchy unit, but a tenant-level
-- policy (`POST /api/v1/govern/policies` with `layer: tenant`) is stored on
-- the tenant itself (`unit_id` = the tenant id), as tenant-scope role grants
-- are since 051. The foreign key to `organizational_units(id)` made every
-- tenant-level policy fail. Storage checks the target instead
-- (`PostgresBackend::add_unit_policy`): the caller's tenant id or a unit of
-- that tenant. Who may attach a policy is checked in code on the caller's
-- stored roles (`mk_core::authz`: TenantAdmin for the tenant, Admin of the
-- unit or an ancestor otherwise). Tenant purge deletes both kinds of rows
-- (`storage::cascade`).

ALTER TABLE unit_policies DROP CONSTRAINT IF EXISTS unit_policies_unit_id_fkey;
