## 1. Storage

- [ ] 1.1 `storage/src/invitations.rs`: `InvitationStore` trait, in-memory implementation for unit tests, contract test (create is idempotent per tenant and email; grants edit; accept returns the invitation once; expiry).
- [ ] 1.2 `storage/migrations/069_tenant_invitations.sql` with row-level security; `PgInvitationStore`; the contract test against Postgres; a two-pool test that of two concurrent accepts exactly one succeeds.
- [ ] 1.3 Tenant purge (`storage/src/cascade.rs`), GDPR erasure by email (`storage/src/gdpr.rs`), backup export and import.

## 2. API

- [ ] 2.1 Failing e2e test first: invite of an email of another tenant's user and of an unknown email answer alike; show, list and roles answer alike for both ids; the other tenant's user has no membership.
- [ ] 2.2 `admit_new_user` records an invitation instead of answering `409` (register and invite).
- [ ] 2.3 The user routes resolve a placeholder id: `GET /user`, `GET /user/{id}`, `GET /user/{id}/roles`, role grant and revoke, removal.
- [ ] 2.4 `GET /user/me/invitations`, `POST /user/me/invitations/{id}/accept`, `POST /user/me/invitations/{id}/decline`, with role floors and audit rows.
- [ ] 2.5 OpenAPI, regenerated admin UI types.

## 3. Lifecycle

- [ ] 3.1 Daily expiry task under the required distributed lock; the same period removes invited users who never logged in (called out as a behaviour change).

## 4. Docs

- [ ] 4.1 `docs/guides/tenant-admin-control-plane.md` and `docs/guides/admin-provisioning-guide.md`: what an invite of an existing account does; the removed `409` on these routes.
