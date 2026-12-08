# Schema Migrations

SQL files in this directory are applied in numeric order by the Aeterna migration runner (`cli/src/server/bootstrap.rs` for local/dev, and the Helm post-install job for cluster installs).

## Conventions

- **Filename**: `NNN_short_description.sql` where `NNN` is a zero-padded three-digit sequence number. Next free slot is the maximum existing number + 1.
- **Idempotency**: every statement must be safe to re-run. Use `IF NOT EXISTS` on `CREATE`, `ADD COLUMN IF NOT EXISTS` on `ALTER TABLE`, guarded `DO $$ ... $$` blocks for conditional changes, etc.
- **No transactions**: do not wrap the file in `BEGIN; ... COMMIT;`. The runner already applies each file inside a transaction and records the checksum in `_aeterna_migrations`.
- **Header comment**: top of the file must describe what the migration does and why. Future readers depend on this -- the commit message is harder to find.
- **No data backfill in the SQL**: if a migration needs to rewrite existing rows, keep the column addition here and put the backfill in a separate one-shot script under `storage/backfills/`. This keeps migrations fast and deterministic.

## Downgrade / revert

Aeterna does **not** auto-generate down-migrations. If a migration needs to be reverted:

1. Write a new forward migration (`NNN+1`) that undoes the change.
2. Never edit an applied migration file -- the checksum in `_aeterna_migrations` will mismatch and bootstrap will refuse to start.

### Per-migration downgrade notes

- **063_revoked_access_tokens.sql** -- adds `revoked_access_tokens` (jti, expires_at): logout revokes the presented access token and every replica refuses it until it expires. New table. To revert: `DROP TABLE revoked_access_tokens;` (logout then revokes only the refresh token; the previous code ignores the table).
- **062_webhook_deliveries.sql** -- adds `webhook_deliveries` (provider, delivery id, received_at): each signed GitHub webhook delivery is processed once, a replay is refused. New table. To revert: `DROP TABLE webhook_deliveries;` (the webhook then fails; the previous code ignores the table).
- **061_tenant_config_documents.sql** -- adds `tenant_config_documents` (tenant id, JSON document, updated_at), where the tenant configuration documents live instead of each replica's memory. New table. To revert: `DROP TABLE tenant_config_documents;` (configuration set through the API is lost; the previous code ignores the table).
- **060_gdpr_erasures.sql** -- adds `gdpr_pseudonym_key` (the instance's HMAC key for erasure pseudonyms), `gdpr_erasures` (one tombstone per erased subject and tenant, holding only the pseudonym; archive import drops the records of erased subjects) and the function `aeterna_jsonb_replace_value` (whole-value JSON replacement). To revert: `DROP TABLE gdpr_erasures, gdpr_pseudonym_key; DROP FUNCTION aeterna_jsonb_replace_value(jsonb, text, text);` (erasure and import then fail; dropping the key changes every future pseudonym).
- **059_last_tenant_admin_guard.sql** -- adds two triggers on `user_roles`: a BEFORE DELETE/UPDATE row trigger that takes a per-tenant transaction advisory lock when a TenantAdmin row is removed or changed, and a deferred constraint trigger that fails the transaction with SQLSTATE `AE409` when the tenant is left without a TenantAdmin (tenant purge sets `aeterna.purging_tenant` locally to skip it). To revert: `DROP TRIGGER user_roles_keep_a_tenant_admin ON user_roles; DROP TRIGGER user_roles_lock_tenant_admins ON user_roles; DROP FUNCTION aeterna_check_tenant_admins(); DROP FUNCTION aeterna_lock_tenant_admins();` (concurrent revokes can then remove every TenantAdmin again).
- **055_unit_policies_tenant_scope.sql** -- drops `unit_policies_unit_id_fkey`, so tenant-level policies (whose `unit_id` is the tenant id) can be stored; storage checks that the target is the caller's tenant or one of its units, and tenant purge deletes tenant-level rows too. To revert, re-add the foreign key after deleting the rows it would refuse (tenant-level policy creation then fails again).
- **054_governance_roles_scope.sql** -- replaces the CHECK of `governance_roles` (010: exactly one scope column) with: at least one scope, and at most one of `org_id`, `team_id`, `project_id`. Since 040 renamed `company_id` to `tenant_id` and every role carries its tenant, org-, team- and project-scoped roles were refused. To revert: `ALTER TABLE governance_roles DROP CONSTRAINT governance_roles_scope_check; ALTER TABLE governance_roles ADD CONSTRAINT governance_roles_check CHECK (num_nonnulls(tenant_id, org_id, team_id, project_id) = 1);` (fails while scoped roles exist).
- **053_request_number_lock.sql** -- replaces `generate_request_number()` (010) with a body that first takes a transaction-scoped advisory lock, so concurrent governance requests (several replicas) no longer read the same maximum and fail on `approval_requests_request_number_key`. Same numbering. To revert, re-run the function from `010_governance_workflow.sql` (concurrent request creation can then fail again).
- **052_gdpr_tables.sql** -- creates the GDPR consent and audit tables (RLS, grants to `aeterna_app`); `GdprStorage::initialize` runs the same script under an advisory lock. New tables. To revert: `DROP TABLE gdpr_consents, gdpr_audit_logs;` (consents and the GDPR audit trail are lost).
- **051_user_roles_scope_ids.sql** -- drops `user_roles_unit_id_fkey`, so tenant-scope and instance-scope grants (whose `unit_id` is a tenant id or `__root__`) can be stored; the API checks the resource instead. To revert, re-add the foreign key after deleting the rows it would refuse (tenant-scope grants then fail again).
- **050_graph_link_jobs_owner.sql** -- adds the owner columns `user_id`, `agent_id`, `session_id`, `project_id`, `team_id`, `org_id` to `graph_link_jobs`, which `GET /memory/link-status` uses to count only the jobs of memories the caller can see. Columns only. To revert: `ALTER TABLE graph_link_jobs DROP COLUMN user_id, DROP COLUMN agent_id, DROP COLUMN session_id, DROP COLUMN project_id, DROP COLUMN team_id, DROP COLUMN org_id;` (link-status then fails; the previous code ignores the columns).
- **049_backup_jobs.sql** -- adds the table `backup_jobs` that holds the backup API's export and import jobs (before: process memory or Redis). Table only. To revert: `DROP TABLE backup_jobs;` (the backup API then fails; the previous code ignores the table).
- **048_memory_entries_owner.sql** -- adds the owner columns `user_id`, `agent_id`, `session_id`, `project_id`, `team_id`, `org_id` (and an index) to `memory_entries`, which the sync routes use to apply the memory visibility rule. Columns only. To revert: `ALTER TABLE memory_entries DROP COLUMN user_id, DROP COLUMN agent_id, DROP COLUMN session_id, DROP COLUMN project_id, DROP COLUMN team_id, DROP COLUMN org_id;` (the sync routes then fail; the previous code ignores the columns).
- **047_scope_check_security_definer.sql** -- makes `scope_belongs_to_current_tenant()` (040) `SECURITY DEFINER` with `search_path = public, pg_temp`, so the governance RLS policies work for `aeterna_app`, which has no privilege on organizations/teams/projects (every governance query as `aeterna_app` failed with "permission denied for table organizations"). To revert: `ALTER FUNCTION scope_belongs_to_current_tenant(uuid, uuid, uuid, uuid) SECURITY INVOKER RESET search_path;`.
- **046_fix_governance_notify_trigger.sql** -- replaces the body of `notify_governance_change()` (010), which failed every insert/update on `approval_requests` because it referenced `NEW.request_id`; it now reads the row as JSONB. Same NOTIFY payload. To revert, re-run the function from `010_governance_workflow.sql` (approval-request writes then fail again).
- **045_graph_app_grants.sql** -- grants `aeterna_app` access to `graph_link_jobs` (and its sequence), `llm_job_budget` and `graph_events` (and its sequence), guarded like 042-044. Grants only. To revert: `REVOKE ALL ON graph_link_jobs, llm_job_budget, graph_events FROM aeterna_app;` (the linker, the job budget and the event log then fail under the application role).
- **044_consolidation_ledger.sql** -- adds `consolidation_ledger` (RLS, idempotency ledger of the sleep-consolidation jobs) and `consolidation_cursor` (control plane, no RLS). Both are new and unreferenced by older code. To revert: `DROP TABLE IF EXISTS consolidation_ledger; DROP TABLE IF EXISTS consolidation_cursor;` (jobs would then redo work whose ledger rows are lost; proposal dedup depends on the ledger, so do not revert while proposals are in flight).
- **043_memory_compaction.sql** -- adds `memory_compaction_members` (RLS). New table. To revert: `DROP TABLE IF EXISTS memory_compaction_members;` (summaries stay but their sources can no longer be un-hidden through `uncompact`; clear `compacted_into` on the sources first).
- **042_memory_trajectory_events.sql** -- adds `memory_trajectory_events` (RLS). New table. To revert: `DROP TABLE IF EXISTS memory_trajectory_events;` (trajectory history is lost; consolidation jobs find nothing to replay).
- **041_graph_link_jobs.sql** -- adds `graph_link_jobs` (graph-linker work queue) and `llm_job_budget` (per-tenant hourly LLM call counters). Both tables are new and unreferenced by older code. To revert: `DROP TABLE IF EXISTS graph_link_jobs; DROP TABLE IF EXISTS llm_job_budget;` (queued jobs and counters are lost; the linker re-enqueues nothing automatically).
- **024_normalize_rls_session_variables.sql** -- rewrites three RLS policies from `app.current_tenant_id` to `app.tenant_id`. To revert, re-run the original `CREATE POLICY` blocks from `006_event_streaming.sql:120-138` after `DROP POLICY IF EXISTS`. No data change; policies are metadata only. See issue #59 for context.
- **023_platform_admin_impersonation.sql** -- safe to drop. All three added columns default to `NULL` and are not read by any code until migration 024+. To revert:
  ```sql
  ALTER TABLE users                  DROP COLUMN IF EXISTS default_tenant_id;
  ALTER TABLE referential_audit_log  DROP COLUMN IF EXISTS acting_as_tenant_id;
  ALTER TABLE governance_audit_log   DROP COLUMN IF EXISTS acting_as_tenant_id;
  DROP INDEX IF EXISTS idx_users_default_tenant_id;
  DROP INDEX IF EXISTS idx_referential_audit_log_acting_as_tenant;
  DROP INDEX IF EXISTS idx_governance_audit_log_acting_as_tenant;
  ```
- **022_drop_dead_vector_columns.sql** -- columns were already unused. Reverting is not useful; re-run on clusters with leftover `VECTOR` columns is a no-op via `IF EXISTS`.

## Checksum mismatches

If bootstrap reports `checksum mismatch on migration NNN`, it means the applied SQL on disk differs from what was recorded when the migration first ran. Fix options, in order of preference:

1. **Revert the local edit** to the migration file so it matches the historic bytes, and add a new migration for the new change.
2. In dev databases: wipe the DB (`docker compose down -v`) and re-bootstrap from scratch.
3. In prod: manually update `_aeterna_migrations.checksum` after carefully reviewing the diff. Only do this when you understand exactly what changed and why.

## Testing

Before shipping a migration:

```bash
# Apply against a clean DB
docker compose up -d postgres
cargo run --bin aeterna -- server bootstrap --skip-serve

# Apply against a DB that already has it (idempotency check)
cargo run --bin aeterna -- server bootstrap --skip-serve

# Verify schema
docker compose exec postgres psql -U aeterna -d aeterna -c '\\d+ <table>'
```
