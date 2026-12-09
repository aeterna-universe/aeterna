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
