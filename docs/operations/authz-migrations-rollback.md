# Authorization migrations 059-067: rollback and locking

Migrations are forward-only (`aeterna admin migrate down` answers
`down_migrations_not_supported`). This page says what each authorization
migration of this series changes, what a binary older than it does against a
migrated database, and how to undo it by hand before such a rollback.

Take a database backup before applying them, and before any manual undo.

## What each migration changes

| Migration | Change | An older binary afterwards |
|---|---|---|
| 059 `last_tenant_admin_guard` | Row trigger `user_roles_lock_tenant_admins` (advisory lock per tenant) and deferred constraint trigger `user_roles_keep_a_tenant_admin` (SQLSTATE `AE409` when a tenant would lose its last TenantAdmin). | Keeps the triggers. Its tenant purge does not set `aeterna.purging_tenant`, so purging a tenant that still has admins fails with `AE409`. |
| 060 `gdpr_erasures` | `gdpr_pseudonym_key`, `gdpr_erasures`, `aeterna_jsonb_replace_value()`. | Ignores them; erasure tombstones are not honoured on import. |
| 061 `tenant_config_documents` | Tenant configuration in Postgres. | Ignores the table: tenant configuration is silently absent. |
| 062 `webhook_deliveries` | Delivery ids and body hashes of signed webhooks, org-sync pending markers. | Ignores it: replays are accepted again. |
| 063 `revoked_access_tokens` | Revoked access-token ids and login sessions. | Ignores it: logged-out tokens work until they expire. |
| 064 `tenant_members` | Tenant membership separate from roles; `users.home_tenant_id`. Backfilled from `user_roles`. | Ignores both; membership is again implied by a role. |
| 065 `effective_tenant_admins` | Redefines `aeterna_check_tenant_admins()` to count only tenant-scope TenantAdmin rows of active users; deletes sub-unit TenantAdmin rows. | The deleted rows are gone (they granted nothing). The redefined check stays. |
| 066 `tenant_config_version` | `tenant_config_documents.version` for compare-and-swap writes. | Ignores the column. |
| 067 `login_capable_tenant_admins` | Redefines `aeterna_check_tenant_admins()` again: a user the identity provider deactivated (`is_active = false`) is not counted as a remaining TenantAdmin. | The redefined check stays. |

## Undo by hand before deploying an older binary

Only the triggers change what an older binary can do; tables and columns
it does not know are ignored. To roll back below 059, run in one transaction:

```sql
BEGIN;
DROP TRIGGER IF EXISTS user_roles_keep_a_tenant_admin ON user_roles;
DROP TRIGGER IF EXISTS user_roles_lock_tenant_admins ON user_roles;
DROP FUNCTION IF EXISTS aeterna_check_tenant_admins();
DROP FUNCTION IF EXISTS aeterna_lock_tenant_admins();
DELETE FROM _aeterna_migrations WHERE version IN (59, 65);
COMMIT;
```

Removing the history rows of 059 and 065 makes the next roll-forward
create the triggers and the effective-admin check again.

Leave the tables in place: a later roll-forward re-applies nothing (the
migration history still lists them), so dropping them would lose the data
without recreating the schema. If you must remove the history too, delete the
rows of the migrations you undid from `_aeterna_migrations`, then drop
their objects; roll-forward then re-applies them (064 backfills membership
again from `user_roles`).

The sub-unit TenantAdmin rows migration 065 deletes are not restorable
from the database; restore them from the backup if an older binary needs
them (they granted nothing in any version since 059).

## After upgrading: review the backfilled memberships

Migration 064 gives every user who held a role in a tenant a membership of
that tenant (`source = 'backfill'`). Before 064, a TenantAdmin could grant
a role to any user id, including a user of another tenant. Such a grant
became a membership in the backfill, and nothing removes it later.

List the backfilled memberships of users who belong to more than one
tenant, with the roles behind each, and check the ones you do not expect:

```sql
SELECT m.user_id, u.email, m.tenant_id,
       array_agg(DISTINCT r.role) AS roles,
       min(r.created_at) AS first_granted
  FROM tenant_members m
  JOIN users u ON u.id::text = m.user_id
  LEFT JOIN user_roles r
         ON r.tenant_id = m.tenant_id AND r.user_id = m.user_id
 WHERE m.source = 'backfill'
   AND (SELECT count(*) FROM tenant_members o WHERE o.user_id = m.user_id) > 1
 GROUP BY m.user_id, u.email, m.tenant_id
 ORDER BY m.user_id, first_granted;
```

Remove a membership that should not exist through the tenant's member
removal, so that the user's roles in that tenant go with it.

## Lock ordering

The row trigger of 059 takes `pg_advisory_xact_lock` on
`hashtextextended('aeterna:tenant-admins:' || tenant_id, 0)` for each
TenantAdmin row it removes or changes, held until the transaction ends.

- Every code path removes role rows of one tenant per transaction
  (revoke, member removal, GDPR erase of one tenant, archive import of one
  tenant, tenant purge). Removals in different tenants never wait for each
  other.
- A transaction that has to touch the TenantAdmin rows of several tenants
  must take these locks itself first, in ascending tenant-id order, before
  removing anything:

  ```sql
  SELECT pg_advisory_xact_lock(hashtextextended('aeterna:tenant-admins:' || t, 0))
    FROM unnest($1::text[]) AS t ORDER BY t;
  ```

  Otherwise two such transactions locking the same tenants in opposite
  orders deadlock; Postgres then aborts one of them with SQLSTATE `40P01`
  (no hang, but the caller sees an error and must retry).
