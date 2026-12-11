-- 047_scope_check_security_definer.sql
--
-- `scope_belongs_to_current_tenant()` (040) backs the RLS policies of
-- governance_configs, approval_requests and governance_roles (and, through
-- approval_request_belongs_to_current_tenant(), approval_decisions and
-- escalation_queue). It reads organizations, teams and projects, on which
-- the application role `aeterna_app` (025) has no privilege. Postgres checks
-- those privileges when it plans the policy expression, whatever CASE
-- branch a row takes, so every query on those tables as `aeterna_app`
-- failed with "permission denied for table organizations".
--
-- The function now runs as its owner (SECURITY DEFINER) with a fixed
-- search_path, the usual pattern for RLS helper functions. It still only
-- answers whether a scope belongs to `app.tenant_id`; the app role gets no
-- access to the hierarchy tables. Function attributes only.

ALTER FUNCTION scope_belongs_to_current_tenant(uuid, uuid, uuid, uuid)
    SECURITY DEFINER
    SET search_path = public, pg_temp;
