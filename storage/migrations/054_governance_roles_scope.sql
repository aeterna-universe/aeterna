-- 054_governance_roles_scope.sql
--
-- `governance_roles` (migration 010) required exactly one of
-- company_id/org_id/team_id/project_id. Migration 040 renamed company_id to
-- tenant_id, and every role now carries its tenant (the row-level security
-- policy `governance_roles_tenant_isolation` checks it first), so a role
-- scoped to an org, team or project has two scope columns set and the old
-- CHECK refused it: `POST /api/v1/govern/roles` with `scope: "org:<id>"`
-- failed with 23514. A role names its tenant (or, for rows written before
-- the tenant was always set, at least one scope) and at most one of
-- org, team and project.

ALTER TABLE governance_roles DROP CONSTRAINT IF EXISTS governance_roles_check;
ALTER TABLE governance_roles DROP CONSTRAINT IF EXISTS governance_roles_scope_check;
ALTER TABLE governance_roles ADD CONSTRAINT governance_roles_scope_check CHECK (
    num_nonnulls(tenant_id, org_id, team_id, project_id) >= 1
    AND num_nonnulls(org_id, team_id, project_id) <= 1
);
