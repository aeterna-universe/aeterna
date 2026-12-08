## ADDED Requirements

### Requirement: Scoped API Tokens
The system SHALL issue short-lived, scoped, revocable API tokens for non-interactive callers (CI, automation). Scoped tokens SHALL be JWTs signed by the same key as user access tokens but distinguished by a `token_type: "scoped"` claim and a `scopes: [...]` claim. Interactive users SHALL continue to use the existing OAuth-based access tokens.

#### Scenario: Create a scoped token
- **WHEN** a PlatformAdmin POSTs `/api/v1/auth/tokens` with `{scopes: ["tenants:provision"], expiresIn: "4h", description: "ci-deploy"}`
- **THEN** the server SHALL mint a JWT containing `token_type: "scoped"`, the requested `scopes`, `exp` set according to `expiresIn`, and a unique `tokenId`
- **AND** the server SHALL persist the token metadata (id, subject, scopes, expiresAt, description, not the token itself) to allow revocation and listing
- **AND** the response SHALL include the raw token string exactly once

#### Scenario: Token TTL is bounded
- **WHEN** a caller requests `expiresIn` greater than 24 hours
- **THEN** the server SHALL reject with HTTP 400 and message `"expiresIn exceeds maximum (24h)"`

#### Scenario: Token TTL default
- **WHEN** `expiresIn` is omitted
- **THEN** the server SHALL default to 4 hours

### Requirement: Scope Vocabulary for Tenant Provisioning
The system SHALL define the scopes `tenants:read`, `tenants:render`, `tenants:diff`, `tenants:provision`, `tenants:watch`, `connections:manage` and `instance` for tenant provisioning. A request succeeds if the caller has either the required role or the required scope. A scoped token SHALL act only on the tenant it was minted for unless it carries `instance`.

#### Scenario: Scope meanings
- **WHEN** a scoped token is checked
- **THEN** `tenants:read` SHALL allow listing and getting tenant records
- **AND** `tenants:render` SHALL allow rendering manifests (secret references only, never values)
- **AND** `tenants:diff` and `tenants:provision` SHALL allow submitting manifests to `/api/v1/admin/tenants/diff` and `/api/v1/admin/tenants/provision`
- **AND** `tenants:watch` SHALL allow the tenant event stream and `connections:manage` the connection grants

#### Scenario: A token is bound to its tenant
- **WHEN** a scoped token minted for tenant A without `instance` reads, renders, diffs or provisions tenant B, lists all tenants or creates a tenant
- **THEN** the request SHALL fail with HTTP 403

#### Scenario: Scope permits a single operation
- **WHEN** a scoped token bearing `tenants:provision` submits a manifest to `/api/v1/admin/tenants/provision`
- **THEN** the request SHALL succeed even if the subject is not a PlatformAdmin
- **AND** the audit entry SHALL record the subject and the `tokenId` that authorized the call

#### Scenario: Scope does not grant adjacent operations
- **WHEN** a scoped token bearing only `tenants:read` attempts to call `/api/v1/admin/tenants/provision`
- **THEN** the request SHALL fail with HTTP 403
- **AND** the response SHALL indicate the missing scope

### Requirement: Token Revocation and Listing
The system SHALL provide endpoints to list and revoke scoped tokens. Revocation SHALL take effect on every server instance for the next request: each request bearing a scoped token SHALL be checked against the persistent token record shared by all instances, with no per-instance cache.

#### Scenario: Revoke a token
- **WHEN** a PlatformAdmin DELETEs `/api/v1/auth/tokens/{tokenId}`
- **THEN** the server SHALL mark the token revoked in persistent storage
- **AND** every server instance SHALL reject the token on the next request, including instances that accepted it just before
- **AND** this SHALL hold with or without a shared Redis
- **AND** the audit log SHALL record the revocation

#### Scenario: List tokens
- **WHEN** a PlatformAdmin GETs `/api/v1/auth/tokens`
- **THEN** the server SHALL return metadata for all non-expired tokens issued by the caller (and all tokens if the caller is a PlatformAdmin)
- **AND** the raw token strings SHALL NOT appear in the response

### Requirement: Token Flag on CLI Rejected
The CLI SHALL NOT accept a `--token` command-line flag, to prevent tokens leaking into shell history or process listings. Tokens SHALL be supplied via `AETERNA_API_TOKEN`, the OS keychain, or the mode-gated `~/.aeterna/credentials` file.

#### Scenario: --token flag rejected
- **WHEN** a user invokes any CLI command with `--token <value>`
- **THEN** the CLI SHALL exit with code 1
- **AND** the error message SHALL list the three accepted sources

### Requirement: Platform-Owned Backup Destination
Backup destination settings (`backup_s3_*` tenant configuration keys) SHALL be set only by a PlatformAdmin or an instance service token, and exports and imports SHALL use only destination values owned by the platform.

#### Scenario: Tenant admin cannot redirect backups
- **WHEN** a TenantAdmin writes a `backup_s3_endpoint` or `backup_s3_bucket` key in its tenant configuration
- **THEN** the server SHALL refuse the write
- **AND** a later export SHALL NOT connect to an endpoint the tenant chose

#### Scenario: Tenant config upsert keeps platform fields
- **WHEN** a TenantAdmin replaces its tenant configuration document
- **THEN** the platform-owned backup fields SHALL be kept unchanged

### Requirement: Knowledge Curation Requires a Role at the Layer
Creating, changing, deleting, approving or rejecting knowledge SHALL require a stored role at or above the item's layer, checked in code on the caller's server-stored roles.

#### Scenario: Developer cannot curate organization knowledge
- **WHEN** a Developer on a project approves or edits a knowledge item on the Org layer
- **THEN** the server SHALL refuse with 403 and leave the item unchanged

#### Scenario: Layer roles
- **WHEN** a caller curates knowledge
- **THEN** TenantAdmin SHALL be allowed on every layer, Architect on Org, Team and Project, TechLead on Team and Project, and Developer on Project
- **AND** Viewer and Agent SHALL be refused on every layer

### Requirement: Authenticated Live-Update Channel
The `/ws` live-update channel SHALL accept only a valid user access token and SHALL let a client join only rooms of the token's tenant.

#### Scenario: Connection without a valid token
- **WHEN** a client connects to `/ws` with a missing, forged or service token, or no JWT secret is configured
- **THEN** the server SHALL refuse the connection

#### Scenario: Foreign room
- **WHEN** a client subscribes to a room not named `tenant:<its tenant>:...`, or to more than 64 rooms
- **THEN** the server SHALL refuse the subscription

### Requirement: Fail-Closed Identity Provider Webhooks
IdP webhooks SHALL be refused unless a webhook secret is configured and the call proves knowledge of it.

#### Scenario: No secret configured
- **WHEN** `AETERNA_IDP_WEBHOOK_SECRET` is unset
- **THEN** every Okta and Azure AD webhook call SHALL be answered with 401

#### Scenario: Replayed Okta call
- **WHEN** an Okta webhook carries a valid signature over a timestamp more than 300 seconds from the server clock
- **THEN** the server SHALL answer 401

#### Scenario: Azure notification without clientState
- **WHEN** any Azure AD notification in a batch lacks the configured secret as its `clientState`
- **THEN** the server SHALL answer 401 and process none of the batch

### Requirement: Backup Jobs Survive Replica Loss
A backup job SHALL run under a lease held by one replica; a job whose lease lapses SHALL be taken over by exactly one other replica, and SHALL never run on two replicas at once.

#### Scenario: Replica dies mid-job
- **WHEN** the replica running an export or import stops renewing its lease
- **THEN** another replica SHALL claim the job within about 1.5 lease periods and run it to completion
- **AND** the job SHALL be failed as abandoned after 3 claims

#### Scenario: Superseded replica
- **WHEN** a replica finds its claim on a job taken over or cancelled
- **THEN** it SHALL stop the job and its updates SHALL NOT be written
