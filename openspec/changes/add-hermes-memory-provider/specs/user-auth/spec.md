## ADDED Requirements

### Requirement: Scoped Service Tokens for Memory Clients
Memory API routes SHALL accept service tokens. The tenant SHALL come from the token, and the agent SHALL be the token's agent. The user SHALL be the token's bound user, or an external subject in the token's own agent namespace if the token allows external subjects. The routes SHALL enforce the `memory:read`, `memory:write` and `memory:delete` capabilities and the token's bound projects.

#### Scenario: Service token searches memory
- **WHEN** a live service token with `memory:read` calls memory search
- **THEN** the request SHALL run with the token's tenant, bound user and agent

#### Scenario: Missing capability
- **WHEN** a service token without `memory:write` calls memory add
- **THEN** the response SHALL be 403 `missing_capability`

#### Scenario: Project outside binding
- **WHEN** a service token names a project that is not among its bound projects
- **THEN** the response SHALL be 403 `project_not_bound`

#### Scenario: Foreign external subject
- **WHEN** a service token for agent A asserts an external subject in agent B's namespace
- **THEN** the response SHALL be 403

### Requirement: Unbound Service Token Memory Principal
A service token without a bound user SHALL act on the memory API and the MCP memory tools as its own agent in its own tenant, reaching only its Agent-layer memories and the Tenant layer, within its capabilities. It SHALL read the Tenant layer but write, rate and delete only its own Agent-layer memories. Routes that do not validate service tokens SHALL refuse them; a service token's subject SHALL never be resolved as a user login.

#### Scenario: Tenant memory search
- **WHEN** a service token with `memory:read` searches memory
- **THEN** Tenant-layer memories of its tenant SHALL be returned and no User, Session, Project, Team or Org memory

#### Scenario: Writing to the tenant layer
- **WHEN** a service token with `memory:write` and `memory:delete` adds or deletes a Tenant-layer memory
- **THEN** the response SHALL be 403 `forbidden_layer`

#### Scenario: Naming a project
- **WHEN** an unbound service token names a project or session
- **THEN** the response SHALL be 403 `service_scope_not_supported`

#### Scenario: Another tenant
- **WHEN** a service token names another tenant in `X-Tenant-ID`
- **THEN** the response SHALL be 403 `forbidden_tenant`

#### Scenario: Route without service token support
- **WHEN** a service token calls a route that does not accept service tokens
- **THEN** the response SHALL be 403 `service_token_not_accepted`

### Requirement: Configurable Service Token Lifetime
The maximum service-token lifetime SHALL be configurable. The default SHALL remain 24 hours, and a fixed upper ceiling SHALL apply. Minting a token with memory capabilities SHALL require a bound user who holds a role in the token's tenant.

#### Scenario: Default lifetime cap
- **WHEN** no lifetime override is configured and a token is minted with a longer lifetime
- **THEN** the request SHALL be rejected as it is today

#### Scenario: Memory token without bound user
- **WHEN** a token with `memory:read` is minted without a bound user
- **THEN** the mint request SHALL fail with 400

### Requirement: Caller Principal Endpoint
The API SHALL return the authenticated caller's tenant, user, agent, bound projects, capabilities and token expiry, for both user and service tokens.

#### Scenario: Service token principal
- **WHEN** a service token calls the principal endpoint
- **THEN** the response SHALL include the agent id and name, the bound projects and the expiry

### Requirement: Server-Derived MCP Caller Identity
The MCP transport SHALL resolve the caller's tenant, user and roles with the HTTP memory API's code path, from the server's records. Payload roles SHALL be ignored; a payload tenant or user other than the caller's SHALL be refused. An unauthenticated payload agent id SHALL only name an agent namespace under the caller's user, never an authorisation principal.

#### Scenario: Asserted admin role
- **WHEN** a caller with no admin role sends a `tools/call` whose `tenantContext.roles` lists `PlatformAdmin`
- **THEN** authorisation SHALL see only the roles the server records for the caller
- **AND** the call SHALL return no memory the caller could not read without the asserted role

#### Scenario: Asserted foreign user
- **WHEN** a caller sends a `tools/call` whose `tenantContext.user_id` is another user
- **THEN** the response SHALL be a JSON-RPC error with code -32003

#### Scenario: Asserted agent
- **WHEN** a user token sends a `tools/call` with `tenantContext.agent_id` set
- **THEN** the tool SHALL act on that agent's Agent-layer memories of the caller's own user
- **AND** the authorisation check SHALL use the user as principal, not the agent

#### Scenario: Not a member of the tenant
- **WHEN** a caller names a tenant it holds no role in
- **THEN** the response SHALL be a JSON-RPC error with code -32003
