## Why

`POST /user` (register) and `POST /user/invite` answer `409 not_a_member` when the email belongs to a user of another tenant, and `200`/`201` otherwise (`admit_new_user`, `cli/src/server/user_api.rs`). Anyone who may invite into a tenant can therefore test whether any email address has an account on the instance. The check behind the 409 is correct and stays: one tenant must not pull another tenant's user in. What leaks is the answer.

A different error code or message does not fix this, because any answer that differs from the answer for an unknown email is the same signal. The two cases have to look the same in the response and in every later call the inviter can make.

## What Changes

- Inviting or registering an email that belongs to a user who is not a member of the tenant succeeds with the same status and body shape as for an unknown email. Nothing is changed on the existing user and no membership is created.
- The tenant records a **pending invitation** (`tenant_invitations`, new migration) holding the email, the unit and role, the inviter, and a placeholder user id that is returned to the inviter.
- The placeholder is visible to the tenant's admins exactly like a freshly invited user who has not logged in yet: in `GET /user`, `GET /user/{id}`, `GET /user/{id}/roles`, and it accepts role grants and revokes (which edit the invitation) and removal (which deletes it).
- The invited person sees their pending invitations (`GET /user/me/invitations`) and accepts or declines each (`POST /user/me/invitations/{id}/accept`, `.../decline`). Accepting creates the membership (source `invited`) and the invited roles in one transaction and removes the invitation. From then on the tenant sees the real user.
- An invitation expires after 30 days (`AETERNA_INVITATION_TTL_DAYS`), removed by a lifecycle task under the distributed lock.
- **BREAKING** for API clients that relied on `409 not_a_member` from register or invite: that answer is no longer sent by these two routes. Role grants to an arbitrary user id (`POST /user/{id}/roles`) keep it, because the caller already holds the id.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `tenant-admin-control-plane`: register and invite do not reveal whether an email already has an account in another tenant; a user of another tenant joins only by accepting an invitation.

## Impact

- **Affected code**: `cli/src/server/user_api.rs` (register, invite, list, show, roles, removal), a new `storage/src/invitations.rs` with a Postgres store behind a trait, `storage/migrations/069_tenant_invitations.sql`, `cli/src/server/lifecycle.rs` (expiry task), tenant purge and GDPR erasure (`storage/src/cascade.rs`, `storage/src/gdpr.rs`), backup export/import of the new table, OpenAPI and the admin UI user list (pending badge already exists for invited users).
- **Multi-replica**: all state is in PostgreSQL; accept is one transaction; the expiry task takes the distributed lock.
- **Not covered**: response timing. The two paths do different database work; a constant-time path is out of scope and noted in the design.
