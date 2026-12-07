## ADDED Requirements

### Requirement: Scoped Memory Identity Within a Tenant
Memory writes SHALL record the project, team, org and session of the request, alongside tenant, user and agent. When scoped search is enabled, each layer SHALL be searched only for its owner: agent, user, session, project, the project's team, or the project's org. A layer whose identifier is absent from the request SHALL be skipped.

#### Scenario: Another user's User-layer memory
- **WHEN** users U1 and U2 of the same tenant both have User-layer memories and U2 searches with scoped search enabled
- **THEN** no memory written by U1 in the User layer SHALL be returned

#### Scenario: Project not given
- **WHEN** a search request carries no project id
- **THEN** the Project, Team and Org layers SHALL NOT be searched for that request

#### Scenario: Flag off
- **WHEN** `AETERNA_SCOPED_SEARCH` is false
- **THEN** the search filter SHALL be the tenant-only filter used before this change

### Requirement: Memory Scope on Every Transport
The HTTP memory API and the MCP memory and graph tools SHALL accept `projectId` or `projectName`, and `sessionId`, and SHALL authorise them with one shared code path. A project SHALL resolve only among the projects the caller may act in (a role on the project, its team or its org, or tenant/platform administration); a project name SHALL resolve only when exactly one of those has it. A project that is unknown and one the caller may not act in SHALL get the same answer.

#### Scenario: MCP names a project
- **WHEN** a member of project P calls `memory_add` over MCP with `projectId` P and layer `project`
- **THEN** the memory SHALL be stored in project P and a later MCP or HTTP search naming P SHALL find it

#### Scenario: Unknown project over MCP
- **WHEN** an MCP memory tool names a project id that is not a project of the tenant
- **THEN** the response SHALL be a JSON-RPC error with code -32004 and error `project_not_found`

#### Scenario: Project without a role over MCP
- **WHEN** an MCP memory tool names, by id or by name, a project on which the caller holds no role
- **THEN** the response SHALL be a JSON-RPC error with code -32004 and error `project_not_found`, as for an unknown project

#### Scenario: Ambiguous project name
- **WHEN** a request names a project by a name that two projects the caller may act in share
- **THEN** the response SHALL be 409 `ambiguous_project_name`

### Requirement: Writes to Shared Layers Need a Role on the Unit
Adding, rating (feedback), deleting and uncompacting a memory SHALL require, beyond seeing it: for the Team and Org layers, a role on that team or org itself or tenant/platform administration; for changes to an existing Tenant-layer memory, being its author or an admin (any tenant member MAY add to the Tenant layer). A service token SHALL write, rate and delete only its own Agent-layer memories. A denied change SHALL be 403 `forbidden_layer` over HTTP and -32003 over MCP.

#### Scenario: Project member writes to the team layer
- **WHEN** a developer of project P, holding no role on P's team T, adds, rates or deletes a Team-layer memory of T
- **THEN** the request SHALL be refused with 403 `forbidden_layer` and nothing SHALL change

#### Scenario: Tenant member deletes another member's tenant memory
- **WHEN** a tenant member who is not an admin deletes a Tenant-layer memory written by another member
- **THEN** the request SHALL be refused with 403 `forbidden_layer`

#### Scenario: Service token writes to the tenant layer
- **WHEN** a service token adds a Tenant-layer memory
- **THEN** the request SHALL be refused with 403 `forbidden_layer`

### Requirement: Changes to an Unseen Memory Are Not Found
A delete, feedback or uncompact of a memory the caller cannot see SHALL behave as for an unknown id on every transport (HTTP 404, MCP -32004) and SHALL change nothing: no graph node, edge or compaction membership SHALL be touched.

#### Scenario: MCP delete of another project's memory
- **WHEN** a member of project Y calls `memory_delete` over MCP with the id of a project X memory
- **THEN** the response SHALL be -32004 and the memory, its graph node and its compaction membership SHALL be unchanged

### Requirement: Background Jobs Stay in the Owner's Scope
Background jobs SHALL put into one LLM prompt only memories that are pairwise visible to each other's owners, and SHALL write results only where the owner of their input may write. The graph linker SHALL NOT store the model's free-text rationale. User-written text in these prompts SHALL be inside escaped data blocks marked as data; this is a mitigation against prompt injection, and isolation SHALL NOT depend on it.

#### Scenario: Linker neighbours from two visibility classes
- **WHEN** a memory's link candidates include memories that are not visible to each other's owners
- **THEN** they SHALL be sent to the model in separate prompts

### Requirement: Hindsight Replay Writes to the Principal's Own Layer
Hindsight replay SHALL key episodes by their principal and SHALL write its corrective memory to that principal's User layer (a service principal's Agent layer), never to the project, team or org of a memory the principal rated.

#### Scenario: Rating another project's shared memory
- **WHEN** a user's episode fails after the user rated a Tenant-layer memory written in project X, which the user is not a member of
- **THEN** the corrective memory SHALL be written to the user's own User layer and SHALL NOT be visible in project X

### Requirement: Link Status Counts Only Visible Jobs
`GET /memory/link-status` SHALL count only the link jobs of memories the caller can see in the scope the request names (`projectId`/`projectName`, `sessionId`).

#### Scenario: Another user's adds
- **WHEN** user U2 adds User-layer memories and user U1 of the same tenant reads the link status
- **THEN** U2's link jobs SHALL NOT be counted

### Requirement: Reward Proposals State the Scope They Widen
A reward proposal SHALL take only Team and Org memories as sources. Its draft and pull request SHALL state the source scope (the memory's team or org) and the target scope (the tenant knowledge layer it would join).

#### Scenario: Private memory offered as a source
- **WHEN** a highly rewarded Agent, User, Session or Project memory reaches the proposal job
- **THEN** no branch, pull request or ledger row SHALL be created for it

#### Scenario: Team memory proposed
- **WHEN** a Team memory of team T in tenant X is proposed
- **THEN** the draft and the pull request description SHALL name team T as the source scope and the team-layer knowledge of tenant X as the target scope

### Requirement: Session Layer Storage
The Session layer SHALL be stored in Redis, keyed by tenant and session, with a TTL refreshed on every write and a per-session entry cap. A search without a session id SHALL NOT search the Session layer.

#### Scenario: Session expiry
- **WHEN** no write reaches session S for longer than the session TTL
- **THEN** S's Session-layer entries SHALL no longer be returned

#### Scenario: Entry cap
- **WHEN** a write would exceed the per-session cap
- **THEN** the oldest entry of that session SHALL be evicted

### Requirement: Turn Ingestion With Fact Extraction
The system SHALL provide an ingest operation. It accepts one conversation turn with a session id and an idempotency key, stores the raw turn as a Session-layer episode record, and extracts durable facts asynchronously into the User, Project or Agent layer. Fact ids SHALL be deterministic. Extraction SHALL run on any replica without duplicating work.

#### Scenario: Duplicate turn
- **WHEN** a turn is ingested twice with the same idempotency key
- **THEN** the second request SHALL return `duplicate`
- **AND** no additional memory SHALL be written

#### Scenario: Crash during extraction
- **WHEN** extraction stops after writing some facts and is run again
- **THEN** the same fact ids SHALL be written and no duplicates SHALL exist

#### Scenario: No LLM or budget exhausted
- **WHEN** the tenant has no LLM or its extraction budget is exhausted
- **THEN** the raw turn SHALL be kept and extraction SHALL be marked deferred and retried later

#### Scenario: Near-duplicate fact
- **WHEN** an extracted fact is at least as similar as the dedup threshold to an existing memory in the same scope
- **THEN** no new memory SHALL be written and a positive reward SHALL be recorded on the existing one

### Requirement: Session Outcome Reward
Ending a session SHALL accept an outcome. A `failure` outcome SHALL record a negative reward on the caller's episode of that session (`session:<user>:<id>`). A `success` outcome SHALL record a positive reward. `unknown` and `abandoned` SHALL record nothing. Feedback that names a session SHALL attribute its reward to that session's episode.

#### Scenario: Failed session reaches replay
- **WHEN** session S ends with outcome `failure`
- **THEN** hindsight replay's closed-episode query SHALL report the caller's episode of S (`session:<user>:S`) as failed once it is closed

#### Scenario: Feedback in a later session
- **WHEN** memory M, created in session A, receives negative feedback naming session B
- **THEN** the reward event SHALL belong to the caller's episode of session B (`session:<user>:B`)

### Requirement: Search Deadline
A search request MAY carry a deadline. When the remaining time is too short for graph re-ranking or compaction zoom-in, the system SHALL skip those stages, return the vector-ranked results, and list the skipped stages in the response as degraded.

#### Scenario: Slow graph store
- **WHEN** a search with `deadlineMs: 250` reaches graph re-ranking with under 30 % of the deadline left
- **THEN** vector-ranked results SHALL be returned with `degraded` containing `graph`

### Requirement: Memory Graph Neighbours Endpoint
The HTTP API SHALL expose the graph neighbours of a memory, limited to depth 2. The memory and every neighbour returned SHALL be within the caller's scope.

#### Scenario: Memory outside scope
- **WHEN** the caller requests neighbours of a memory outside its scope
- **THEN** the response SHALL be 404

### Requirement: Owner-Scoped Memory Graph Reads
Every read of the memory graph on behalf of a caller SHALL return a memory's node only when the memory is visible to the caller, an edge only when both of its endpoints are visible, and a path only when every node on it is visible. The memory's layer and owner ids SHALL be stored on its node and carried in the graph event log.

#### Scenario: Neighbour in another project
- **WHEN** memory A of project X is linked to memory B of project Y and a member of X only requests A's neighbours
- **THEN** neither B, its node id and content hash nor the edge SHALL be returned

#### Scenario: Path through a hidden memory
- **WHEN** the only path from A to C passes through a memory the caller cannot see
- **THEN** path finding SHALL return no path

#### Scenario: Hidden node is indistinguishable from an unknown one
- **WHEN** the caller requests the neighbours of, or a path to, a memory it cannot see
- **THEN** the response SHALL be the same as for a node id that does not exist

## MODIFIED Requirements

### Requirement: Memory Add Operation
The system SHALL provide a method to store information in memory with automatic embedding generation and governance validation. The caller MAY supply an occurrence time and an idempotency key.

#### Scenario: Add memory with content, layer, and tenant context
- **WHEN** adding a memory with valid content, layer, and TenantContext
- **THEN** system SHALL validate TenantContext authorization
- **AND** system SHALL validate memory content against governance policies
- **AND** system SHALL generate a unique ID
- **AND** system SHALL generate vector embedding
- **AND** system SHALL persist memory to provider with tenant isolation
- **AND** system SHALL return memory entry with all fields

#### Scenario: Add memory with missing tenant context
- **WHEN** adding a memory without TenantContext
- **THEN** system SHALL return MISSING_TENANT_CONTEXT error
- **AND** error SHALL indicate TenantContext is required

#### Scenario: Add memory with missing identifier
- **WHEN** adding a memory without required layer identifier
- **THEN** system SHALL return MISSING_IDENTIFIER error
- **AND** error SHALL indicate which identifier is required

#### Scenario: Add with occurrence time
- **WHEN** adding a memory over HTTP or MCP with `timestamp` (RFC 3339) in the past
- **THEN** the memory's creation time and the valid-from time of the graph edges drawn for it SHALL equal `timestamp`
- **AND** its update time SHALL be the time of the request

#### Scenario: Occurrence time in the future or before the epoch
- **WHEN** `timestamp` is more than 300 seconds after the server's current time, before 1970-01-01T00:00:00Z, or is not RFC 3339
- **THEN** the system SHALL reject the request with 400 `invalid_timestamp` (an MCP error over MCP)

#### Scenario: Backdated memory and compaction age
- **WHEN** a memory is added with a `timestamp` older than the compaction minimum age
- **THEN** the server SHALL record the time it stored the memory (`ingested_at`) and compaction SHALL NOT consider the memory before the minimum age has passed since then

#### Scenario: Retried add with idempotency key
- **WHEN** the same user adds a memory twice with the same idempotency key
- **THEN** both calls SHALL return the same memory id and exactly one memory SHALL exist

### Requirement: Complexity-Based Query Routing
The system SHALL automatically route memory search queries based on computed complexity, using the RLM executor for complex queries and standard vector search for simple queries. RLM routing SHALL be disabled by default. A request that sets a graph mode or the standard strategy SHALL bypass RLM.

#### Scenario: Simple query routed to standard search
- **WHEN** a memory search query has complexity score below routing threshold (default: 0.3)
- **THEN** system SHALL route to standard vector search
- **AND** system SHALL NOT invoke RLM executor
- **AND** system SHALL return results with standard latency

#### Scenario: Complex query routed to RLM executor
- **WHEN** RLM routing is enabled and a memory search query has complexity score at or above routing threshold
- **THEN** system SHALL route to RLM executor internally
- **AND** system SHALL execute decomposition strategy
- **AND** system SHALL return unified results (user sees results, not decomposition)

#### Scenario: RLM failure falls back to standard search
- **WHEN** RLM executor fails (timeout, error, or depth limit)
- **THEN** system SHALL fall back to standard vector search
- **AND** system SHALL log failure for observability
- **AND** system SHALL return best-effort results

#### Scenario: Explicit graph mode bypasses RLM
- **WHEN** RLM routing is enabled and a complex query is sent with `graphMode` set
- **THEN** system SHALL use standard search with the requested graph mode
- **AND** the threshold and compaction zoom-in SHALL apply

#### Scenario: Default configuration
- **WHEN** the server starts without RLM configuration
- **THEN** RLM routing SHALL be disabled
