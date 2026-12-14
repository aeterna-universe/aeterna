## Context

A `users` row is instance-wide and unique by email. Membership of a tenant is its own record since migration 064 and is created only by the tenant registering or inviting a new user, by the tenant's identity provider, or by a platform administrator. `admit_new_user` enforces this for register and invite by refusing an existing non-member with `409 not_a_member`, which doubles as an account-existence oracle for every tenant admin.

## Goals / Non-Goals

- Goal: for a caller without membership-independent knowledge, an invite or registration of an email that exists elsewhere is indistinguishable from one of an unknown email, in the response and in follow-up calls on the returned id.
- Goal: a user of another tenant still joins only with their own consent.
- Non-goal: hiding existence from platform administrators, or from someone who shares a tenant with the user.
- Non-goal: constant-time responses.

## Decisions

### D1. A pending invitation with a placeholder id, not a shadow user row

The existing user is not touched. The tenant gets a row in `tenant_invitations`:

```sql
CREATE TABLE tenant_invitations (
    tenant_id      TEXT NOT NULL,
    id             UUID NOT NULL,            -- placeholder user id shown to the tenant
    email          TEXT NOT NULL,
    display_name   TEXT NOT NULL,
    status         TEXT NOT NULL,            -- what the tenant sees: 'active' (register) or 'inactive' (invite)
    grants         JSONB NOT NULL,           -- [{unit_id, role}]
    invited_by     TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at     TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, email)
);
```

with row-level security on the tenant, like the other tenant tables.

Alternative considered: a second `users` row with the same email, owned by the inviting tenant. It would make every follow-up call work without special cases, but `users.email` is unique and the identity-provider sync upserts on it, so two rows per email break login resolution. Rejected.

Alternative considered: answer every invite with `202 accepted` and no user object. It hides the difference in the first response but the inviter then lists the tenant's users and sees whether the user appeared. Rejected.

### D2. The placeholder behaves like an invited user who has not logged in

A freshly invited user is a `users` row with status `inactive`, a derived display name and the invited roles. The placeholder returns the same fields from the invitation. The user routes resolve an id in this order: member user, then invitation of the tenant. Role grants and revokes on a placeholder edit `grants`; removal deletes the invitation. A re-invite of the same email in the same tenant returns the same placeholder, as a re-invite of a member returns the same user.

### D3. Acceptance is the user's own call

`GET /user/me/invitations` lists the invitations for the caller's own verified email across tenants (tenant name, inviter, roles). `POST .../accept` runs in one transaction: lock the invitation row, admit the member with source `invited`, insert the role rows, delete the invitation. A second accept, on any replica, finds no row and answers `404`. `decline` deletes the invitation; the tenant then sees the placeholder disappear, which is what removing an invited user looks like.

After acceptance the tenant sees the real user id in place of the placeholder. This reveals the account only after the user agreed to join.

### D4. Expiry

Invitations expire after `AETERNA_INVITATION_TTL_DAYS` (default 30). A daily lifecycle task under the required distributed lock deletes expired rows. Tenant purge and GDPR erasure of the invited email delete them too.

## Risks / Trade-offs

- A tenant admin can still learn that an account exists if the placeholder later turns into a real user. That is consent, not a leak.
- A fresh invitee who never logs in and a placeholder that is never accepted now differ in lifetime: the placeholder expires after 30 days. To keep them alike, the same task also removes invited users who never logged in after the same period. This changes behaviour for stale invites and is called out in the tasks.
- Timing: the placeholder path does one insert, the fresh path an insert plus role rows. Not addressed.

## Migration Plan

Migration 069 adds the table. No backfill. Older binaries ignore the table and answer `409 not_a_member` again.
