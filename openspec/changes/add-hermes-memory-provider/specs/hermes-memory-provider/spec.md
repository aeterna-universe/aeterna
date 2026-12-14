## ADDED Requirements

### Requirement: Provider Packaging and Registration
The Hermes plug-in SHALL be a memory provider named `aeterna`. The same tree SHALL load as a catalogue directory provider and as a `hermes_agent.memory_providers` entry point. `register(ctx)` SHALL construct a new provider instance on every call. `plugin.yaml` SHALL declare the licence, a SemVer `requires_hermes` floor, bounded Python dependencies, and every hook and tool the plug-in registers.

#### Scenario: New instance per load
- **WHEN** `register(ctx)` is called twice in one process
- **THEN** two distinct provider instances SHALL be registered

#### Scenario: Declared capabilities match
- **WHEN** `hermes plugins validate` runs on the pinned plug-in directory
- **THEN** the declared tools and hooks SHALL equal those registered

### Requirement: Availability Without Network
`is_available()` SHALL return true only when a server URL is configured and `AETERNA_TOKEN` is readable through `get_secret`. It SHALL make no network call.

#### Scenario: Token absent
- **WHEN** `AETERNA_TOKEN` is not set for the active profile
- **THEN** `is_available()` SHALL return false without opening a connection

### Requirement: Identity Mapping onto the Aeterna Hierarchy
The plug-in SHALL map Hermes identity onto the existing hierarchy only, with no named banks:
- tenant from the credential;
- org and team derived by the server;
- project from configuration matched against `cwd`;
- user from the gateway `user_id` as an agent-namespaced external subject, else the token's bound user;
- agent from the token, checked against `agent_identity`;
- session from `gateway_session_key`, else `session_id`.

#### Scenario: Workspace path not sent
- **WHEN** `cwd` matches a configured project prefix
- **THEN** requests SHALL carry the project id
- **AND** no request SHALL contain the `cwd` path

#### Scenario: Profile does not match token agent
- **WHEN** `agent_identity` differs from the agent name of the token's principal
- **THEN** the provider SHALL make no memory calls for that session
- **AND** `hermes aeterna doctor` SHALL report the mismatch

#### Scenario: Same chat user, two profiles
- **WHEN** one gateway user talks to profiles bound to agents A and B
- **THEN** the external subjects sent SHALL differ
- **AND** User-layer memories written through A SHALL NOT be returned through B

### Requirement: Profile Isolation in Multiplexed Gateways
The provider SHALL bind its client, scope and worker in `initialize` from `hermes_home` and secrets read during `initialize`. It SHALL keep no profile-specific state at module or class level. `handle_tool_call` SHALL refuse a call whose `hermes_home` or `agent_identity` differs from the bound values.

#### Scenario: Interleaved profiles
- **WHEN** two profiles' turns run concurrently in one gateway process
- **THEN** every request SHALL carry the credential and scope of the profile that made it

### Requirement: Non-Blocking Turn Sync
`sync_turn` SHALL return without network I/O. It SHALL enqueue the turn to a bounded worker started with `spawn_context_thread`, which sends it to the ingest endpoint with a deterministic idempotency key. `messages` SHALL NOT be sent.

#### Scenario: Slow server
- **WHEN** the server takes 2 s to answer
- **THEN** `sync_turn` SHALL return in under 5 ms

#### Scenario: Retried turn
- **WHEN** the same turn is sent twice after a timeout
- **THEN** both requests SHALL carry the same idempotency key

### Requirement: No Automatic Writes Outside Primary Context
When `agent_context` is `cron` or `subagent`, the provider SHALL NOT ingest turns, mirror built-in writes, send pre-compress transcripts or end sessions. Read tools SHALL remain available.

#### Scenario: Cron run
- **WHEN** the provider is initialized with `agent_context="cron"` and a turn completes
- **THEN** no write request SHALL be sent

### Requirement: Bounded Recall
`prefetch` SHALL return a cached result for the same session and query when one exists. Otherwise it SHALL search with a hard client deadline of 400 ms and `strategy: "standard"`, and return an empty string on timeout or error. The injected block SHALL stay within the configured token budget and under 8 000 characters, and SHALL exclude mirrored built-in notes.

#### Scenario: Deadline exceeded
- **WHEN** the search has not answered after 400 ms
- **THEN** `prefetch` SHALL return an empty string
- **AND** the model call SHALL proceed

#### Scenario: Budget enforced
- **WHEN** the results exceed the token budget
- **THEN** the lowest-ranked lines SHALL be dropped until the block fits

### Requirement: Built-in Memory Mirroring
`on_memory_write` SHALL mirror built-in note writes with ids derived from the content. For `replace` and `remove` it SHALL delete the entry derived from `previous_content`. When `previous_content` is absent it SHALL NOT delete anything.

#### Scenario: Replace with previous content
- **WHEN** a `replace` arrives with `previous_content`
- **THEN** the mirrored entry for the previous content SHALL be deleted and the new content added

#### Scenario: Remove without previous content
- **WHEN** a `remove` arrives without `previous_content`
- **THEN** no delete request SHALL be sent

### Requirement: Best-Effort Pre-Compress Ingestion
The provider SHALL NOT advertise pre-compress checkpoint API version 2. `on_pre_compress` SHALL queue the discarded user and assistant text for ingestion and return without waiting. `doctor` SHALL warn when `compression.checkpoint_required` is enabled.

#### Scenario: Checkpoint required by operator
- **WHEN** `compression.checkpoint_required` is true and `hermes aeterna doctor` runs
- **THEN** it SHALL report that this provider does not satisfy the checkpoint gate

### Requirement: Fail-Open Operation
Server or network failures SHALL never raise into Hermes. Tools SHALL return an error string. A revoked or expired token SHALL pause the provider for the session and emit one notice through `notice_callback` when it is provided.

#### Scenario: Server down
- **WHEN** the Aeterna server is unreachable during a turn
- **THEN** prefetch SHALL return an empty string, sync SHALL be retried at most twice in the background, and the turn SHALL complete

### Requirement: Transmitted Data Limits
The plug-in SHALL NOT send `messages`, `cwd`, `hermes_home`, `user_name`, `chat_id` or `session_title`. It SHALL send the gateway user only as a hashed external subject. It SHALL mask credential-named URL parameters in content passed to `aeterna_remember`.

#### Scenario: Credential in a remembered URL
- **WHEN** the agent calls `aeterna_remember` with a URL containing `?api_key=...`
- **THEN** the stored content SHALL contain the URL with the key value masked

### Requirement: Operator CLI
The plug-in SHALL provide `hermes aeterna status`, `whoami` and `doctor`. `doctor` SHALL exit non-zero when any check fails: token validity, `agent_identity` match, project binding, server scope filtering, search latency within the deadline, and Hermes version.

#### Scenario: Server not scope-filtering
- **WHEN** the server reports scoped search disabled
- **THEN** `doctor` SHALL fail that check and state that profiles in the tenant can see each other's memories
