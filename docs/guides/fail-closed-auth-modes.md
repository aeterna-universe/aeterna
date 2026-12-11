# Fail-Closed Auth Modes: Dev vs Production

This guide explains Aeterna's two auth modes — **dev/permissive** and **production/fail-closed** — and the expectations for each.

## Overview

Aeterna enforces a strict separation between development and production authentication behaviour.  In production, every request to a tenant-scoped surface MUST carry a validated identity.  In development, explicit opt-in relaxes this requirement to allow local testing without a full identity provider.

The guiding principle is **fail closed**: when in doubt, reject the request rather than fall back to a synthetic default tenant.

---

## Production (Fail-Closed) Mode

**Enabled by default.** Active when `AETERNA_PLUGIN_AUTH_ENABLED=true` (or `plugin_auth.enabled = true` in config).

### Behaviour

| Surface | With valid bearer | Without bearer |
|---------|------------------|----------------|
| `/sync/push`, `/sync/pull` | ✅ Proceeds with validated `TenantContext` | ❌ 401 Unauthorized |
| `/knowledge/*` | ✅ Proceeds with validated `TenantContext` | ❌ 401 Unauthorized |
| `/auth/bootstrap` | ✅ Issues token for resolved tenant | ❌ 500 if tenant not configured |
| MCP `tools/call` | ✅ Payload `tenantContext` validated or injected | ❌ -32003 if payload tenant ≠ caller |
| Webhook events | ✅ Tenant derived from config | ⚠️ Warning logged, falls back to default |
| A2A agent | ✅ API key or trusted-identity validated | ❌ 401 if auth enabled and no credential |
| `/ws` live updates | ✅ Plugin user access token of an active user; acts in the token's tenant only if the user is a member of it (else the user's only tenant) and joins only that tenant's `tenant:<id>:...` rooms | ❌ Refused (also when no JWT secret is configured, the user is suspended or not a member, or the token was revoked) |
| `/webhooks/okta`, `/webhooks/azure` (IdP) | ✅ Okta signature over a fresh timestamp / Azure `clientState` | ❌ 401, and always 401 without `AETERNA_IDP_WEBHOOK_SECRET` |

Every bearer token must carry this server's issuer
(`AETERNA_PLUGIN_AUTH_TOKEN_ISSUER`, default `aeterna`) and audience; the
user it names must be provisioned and active (`users.status = 'active'`,
not deactivated or deleted). Logging out (`/auth/plugin/logout`,
`/auth/admin-ui/revoke`) ends the login session: with the access token as
bearer, or with the session's refresh token alone, every access token issued
in that session (bootstrap and each refresh share its `sid` claim) is refused
on every replica until it would have expired (`revoked_access_tokens`), and
the refresh token is gone. A refresh token of an ended session is refused. A
logout that revokes nothing (no token of that login kind) answers 404
`nothing_revoked`. Tokens minted before sessions existed carry no `sid`:
for those only the bearer itself is revoked. The CLI (`aeterna auth logout`)
and the OpenCode plugin send both tokens.

The unauthenticated authentication endpoints (`/api/v1/auth/plugin/*`,
`/api/v1/auth/admin-ui/*`, `/api/v1/auth/web/*`) are rate limited per client
address in one-minute windows counted in Redis, so the count is shared by
every replica: `AETERNA_AUTH_RATE_LIMIT_PER_MINUTE` (default 30) requests,
then `429` with `Retry-After`. The client address is the TCP peer; behind
load balancers set `AETERNA_TRUSTED_PROXY_HOPS` to the number of proxies
that append to `X-Forwarded-For` (entries further left are client-supplied
and ignored). Without Redis the limit is not enforced, and a Redis error
lets the request through (logged).

When the address the limit would be counted for is private, loopback or
link-local, it is a proxy (the ingress in front of the replicas), not a
client, and every client shares it. Counting the per-client limit there
would let one anonymous client block login and token refresh for everyone,
so those requests are counted in a shared window with its own limit,
`AETERNA_AUTH_RATE_LIMIT_SHARED_PER_MINUTE` (default 600), and the server
logs a warning once. That shared window is a ceiling, not a per-client
limit: set `AETERNA_TRUSTED_PROXY_HOPS` in every deployment behind a proxy.

Cross-origin requests are allowed only from the origins listed in
`AETERNA_CORS_ALLOWED_ORIGINS` (comma-separated); without a list, none
(any origin only under `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`).

The Admin UI web login (`/auth/web/authorize` → `/auth/web/callback`) binds
its OAuth `state` to the browser that started it with an HttpOnly,
`SameSite=Lax` cookie (`Secure` when the redirect base is `https://`); a
callback without that browser's cookie is refused with
`error=invalid_state`, so a callback link made by someone else cannot log a
victim into the sender's account. Every value the callback puts into the
redirect is percent-encoded (an `error` from the provider cannot plant a
token fragment), and the admin UI starts each login with a random nonce
kept in `sessionStorage` (`/auth/web/authorize?nonce=…`, 16-128 URL-safe
characters, kept with the OAuth state in Redis): it accepts tokens from the
fragment only when they come back with that nonce, once.

Kubernetes authentication calls the TokenReview API only over `https://`
and only with a CA bundle to verify the API server
(`AETERNA_K8S_AUTH_CA_BUNDLE_PATH`, default the in-cluster service account
CA). Without one the token is refused, so the reviewer's own token is
never sent to an unverified server; plain HTTP or an unverified
certificate is accepted only under `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`. The
bundle pins the API server: the client trusts every certificate in it and
nothing else (not the built-in public roots). A bearer that is not shaped
like a service-account token (a JWT, at most 8 KB) is refused without a
TokenReview call. Token reviews are not cached: a cache would not reduce the
calls forged tokens cause (each differs), and would keep a deleted service
account's token valid on each replica until it expired.

### Required configuration

```toml
[plugin_auth]
enabled = true
jwt_secret = "<at-least-32-char secret>"
default_tenant_id = "<your-tenant-id>"   # required for bootstrap and webhooks
```

Or via environment:
```bash
AETERNA_PLUGIN_AUTH_ENABLED=true
AETERNA_PLUGIN_AUTH_JWT_SECRET=<secret>
AETERNA_DEFAULT_TENANT_ID=<tenant-id>
```

### Tenant resolution priority (bootstrap / webhooks)

1. `plugin_auth.default_tenant_id` config field
2. `AETERNA_DEFAULT_TENANT_ID` environment variable
3. → If neither is set: bootstrap returns **500**, webhook logs a warning

---

## Development / Permissive Mode

**Explicit opt-in required.** Two independent relaxations exist; each
needs `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`, and the server refuses to start
without it.

### Dev-header identity (no authentication provider)

With no authentication provider configured (neither plugin auth nor
Kubernetes auth) the server **refuses to start** unless
`AETERNA_ALLOW_PERMISSIVE_AUTH=dev` is set, and then logs an `ERROR`
("request headers are trusted as identity (dev-header mode)") and trusts
the request headers:

- `X-User-ID`, `X-Tenant-ID` and `X-User-Role` are taken as given (no
  signature validation); the role in `X-User-Role` is the role the request
  holds on the tenant.
- MCP `tenantContext` payloads are accepted verbatim.

### Allow-all policy engine (`AETERNA_AUTH_BACKEND=allow-all`)

The policy engine is Cedar with the policies shipped in the server
(`policies/cedar/`) unless `AETERNA_AUTH_BACKEND` names another backend.
`AETERNA_AUTH_BACKEND=allow-all` makes every policy-engine check pass. The
server **refuses to start** with it unless `AETERNA_ALLOW_PERMISSIVE_AUTH=dev`
is also set, and then logs an `ERROR` at startup:

```
ERROR aeterna::server::bootstrap: AETERNA_AUTH_BACKEND=allow-all with
      AETERNA_ALLOW_PERMISSIVE_AUTH=dev: every policy-engine check passes.
      Development only; never run this in production.
```

An unknown backend name also stops the server.

### What dev mode MUST NOT do

- Dev mode MUST NOT be used with a publicly accessible Aeterna instance.
- Dev mode MUST NOT be deployed to any environment that holds real tenant data.
- Dev mode MUST NOT be enabled when `AETERNA_PLUGIN_AUTH_JWT_SECRET` is set to a production secret.

---

## Authorisation

Every privileged operation is decided **in code** on the caller's roles as
stored in Postgres (`user_roles`), by one helper (`mk_core::authz`) shared by
the HTTP routes and the MCP tools:

- Unit administration (members, roles, units, governance scopes) needs
  `Admin` on the unit or one of its ancestors (project → team → org →
  tenant), or `TenantAdmin`; nobody grants a role above their own.
- Tenant-wide administration (users, audit log, tenant policies) needs
  `TenantAdmin`.
- `PlatformAdmin` is recognised only from instance-scope rows
  (`tenant_id = unit_id = '__root__'`) and granted only by a PlatformAdmin.
- Service tokens act on their own tenant only; instance-wide operations need
  an instance token (`docs/security/tenant-provisioning-security.md`).

The policy engine is an additional layer on the routes and tools that
consult it; it never replaces a code check. Cedar evaluates the request's
principal (`Aeterna::User`, or `Aeterna::Agent` for a service token) with the
roles the server resolved for that request, so every replica decides alike.
When an OPAL fetcher is configured and unreachable, cached entities are used
for at most `AETERNA_CEDAR_MAX_STALENESS_SECS` (default 60) and checks then
fail.

---

## MCP Tenant Scope Enforcement

When plugin auth is enabled, the MCP HTTP transport enforces the following on every `tools/call` request:

| Scenario | Result |
|----------|--------|
| Payload `tenantContext.tenant_id` matches authenticated caller tenant | ✅ Request proceeds |
| Payload `tenantContext.tenant_id` is **different** from caller tenant | ❌ JSON-RPC error `-32003` |
| No `tenantContext` in payload | ✅ Caller's tenant is **injected** automatically |
| `caller_tenant` is `None` (dev mode / auth disabled) | ✅ Payload accepted verbatim |

This prevents any caller from self-asserting an arbitrary tenant scope in the JSON-RPC payload.

---

## Row-Level Security (RLS)

All `memory_entries`, `sync_state`, and `knowledge_items` tables have Postgres RLS policies enabled:

```sql
CREATE POLICY memory_entries_tenant_isolation ON memory_entries
  FOR ALL USING (tenant_id = current_setting('app.tenant_id', true)::text);
```

Hot-path connections (sync push/pull) call `set_config('app.tenant_id', <tenant>, false)` before executing queries, arming the RLS filter.  Explicit `WHERE tenant_id = $n` clauses are also present as belt-and-suspenders.

---

## Checklist: Hardening a New Endpoint

When adding a new tenant-scoped HTTP handler:

- [ ] Call `tenant_context_from_request` (sync/knowledge) or `authenticated_tenant_context` (org/team/user/tenant APIs) — never construct `TenantContext::default()` directly.
- [ ] When operating on the `memory_entries` or `sync_state` tables, acquire a connection and call `PostgresBackend::activate_tenant_context` before any query.
- [ ] Add a negative test: assert the handler returns 401 when `plugin_auth.enabled = true` and no bearer is present.
- [ ] Authorise privileged work with `server::authz` (HTTP) or `mk_core::authz::Caller` (tools) on the unit acted on, and add a test with a real bearer token showing a non-admin is refused.
