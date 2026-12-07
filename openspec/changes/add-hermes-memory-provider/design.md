## Context

### Aeterna, as read from the code

- **Memory HTTP API** (`cli/src/server/memory_api.rs`, nested under `/api/v1` behind the auth layer in `cli/src/server/router.rs:37-72`):
  - `POST /memory/search` takes `query`, `limit`, `threshold`, `filters`, `contextSummary`, `graphMode`, `asOf` and `expandCompacted`.
  - `POST /memory/add` takes `content`, `layer` and `metadata`. Reserved metadata keys are rejected.
  - `POST /memory/list`.
  - `POST /memory/feedback` takes `memoryId`, `layer`, `rewardType`, `score` and `reasoning`.
  - `DELETE /memory/{id}` takes a `layer` body and returns 404 for an unknown id.
  - `POST /memory/{id}/uncompact` and `GET /memory/link-status`.
  - Layers accepted by the API are `agent`, `user`, `session`, `project`, `team`, `org` and `tenant` (`memory_api.rs:640-651`).
- **MCP transport** (`cli/src/server/mcp_transport.rs:46-71`) constrains only the tenant from the bearer. User and agent come from the JSON-RPC payload.
- **Identity on HTTP:** `authenticated_tenant_context` returns `TenantContext { tenant_id, user_id, agent_id: None, roles, target_tenant_id }` (`cli/src/server/mod.rs:468-474`). `TenantContext` has no project, team or session field (`mk_core/src/types.rs:433-440`). `LayerIdentifiers` exists (`mk_core/src/types.rs:1137-1153`) but is not used on the HTTP path.
- **Search scoping:** `QdrantProvider::search` filters on `tenant_id` and `compacted_into` only (`memory/src/providers/qdrant.rs:96-106`). `add` stamps `tenant_id`, `user_id` and, when present, `agent_id` (`qdrant.rs:361-372`). Each layer has its own collection (`bootstrap.rs:899-914`). The only check below the tenant is the Cedar `memory:search` permission per layer (`memory/src/manager.rs:852-861`).
- **Session layer:** it is unregistered, with "redis" as the intended backend (`cli/src/server/bootstrap.rs:906`). No Redis memory provider exists. The only `MemoryProviderAdapter` impls are in `memory/src/providers/`.
- **Add path:** `add_with_metadata` uses `id = Uuid::new_v4()` and `created_at = now`. It then enqueues a graph-link job and records a trajectory event (`memory/src/manager.rs:460-528`).
- **Extraction:** `EntityExtractor` (`memory/src/llm/extractor.rs:27-64`) prompts for entities and relations. Nothing calls it. `storage/src/graph_duckdb.rs:661` has an unrelated trait of the same name.
- **Episodes and rewards:**
  - `episode_id_for` uses `session:<session_id>` when the memory's metadata has `session_id` (`memory/src/trajectory.rs:46-64`).
  - `record_reward` takes the episode from the rewarded memory's metadata (`memory/src/manager.rs:1242`).
  - Hindsight replay treats an episode in the `session`/`agent` layers as failed at ≥ 2 negative rewards or a reward sum ≤ −0.5 (`docs/architecture/memory-consolidation.md:78-82`).
  - `POST /sessions` returns a random id, and `POST /sessions/{id}/end` discards `summary` (`cli/src/server/sessions.rs:62-107`).
- **RLM:** it is enabled by default (`config/src/config.rs:1492-1494`, `AETERNA_FEATURE_RLM` default `true` in `cli/src/server/bootstrap.rs:867`). It routes when complexity ≥ 0.3 (`memory/src/rlm/router.rs:73-78`) and returns before `graph_mode`, `threshold` and zoom-in are applied (`memory/src/manager.rs:694-772`). No request timeout layer is mounted in `router.rs`.
- **Service tokens** (`cli/src/server/service_tokens.rs`, `service_token_validator.rs`):
  - A token is an `agents` row with `agent_type = 'service'`, bound to one tenant, with capabilities from `KNOWN_CAPABILITIES`, which include `memory:read|write|delete|promote`.
  - Lifetime is 60 s to 24 h. Minting is PlatformAdmin-only.
  - Revocation is cached in Redis for 60 s.
  - `require_capability` is enforced only in `tenant_api.rs`.
  - `resolve_identity` passes every plug-in bearer to `resolve_user_id_by_idp_bootstrap("github", sub)` (`cli/src/server/mod.rs:258-262, 312-330`). A service token's `sub` is an agent UUID, so the memory routes reject it as `identity_not_provisioned` *(inferred from reading; not executed)*.
- **Precedent for a non-Rust package:** `packages/opencode-plugin/` (TypeScript, Apache-2.0). CI is in `.github/workflows/opencode-plugin-ci.yml`, and the npm publish job is in `.github/workflows/release.yml:444-525`. `adapters/` is a Rust crate, not a package location.

### Hermes, as read from its documentation (2026-12-07)

Sources: the developer guide "Memory Provider Plugins", the user guide "Memory Providers", "Build a Hermes Plugin" and "Submitting to the Plugin Catalog" on the Hermes documentation site.

- **Discovery** happens in this precedence order: bundled (closed to new providers), user `$HERMES_HOME/plugins/<name>/`, project `./.hermes/plugins/<name>/` (opt-in), then the `hermes_agent.memory_providers` entry point. Entry-point discovery does not install packages. The guide says not to pip-install a provider into a PM-managed Hermes environment, and to ship a directory provider with declared dependencies instead. Catalogue installs land in `$HERMES_HOME/plugins/<name>/` at an exact pinned commit (a `subdir` of a monorepo is allowed).
- **ABC:** the required members are `name`, `is_available()` (no network), `initialize(session_id, **kwargs)`, `get_tool_schemas()`, `handle_tool_call()`, `get_config_schema()` and `save_config()`. The optional hooks are:
  - `system_prompt_block`, `prefetch(query, *, session_id)`, `queue_prefetch`, `sync_turn(user, assistant, *, session_id, messages=None)`;
  - `on_session_end`, `on_pre_compress`, `on_memory_write(action, target, content, metadata)`, `shutdown`;
  - `on_profile_created`, `on_profile_renamed`, and `on_turn_start(turn_number, message, **kwargs)`.
  - The guide also names `on_session_switch`, `on_delegation`, `post_setup` and `get_status_config`.
- **`initialize` kwargs:** `hermes_home`, `platform`, `session_title(_source)`, `cwd`, `gateway_session_key`, `user_id`, `user_id_alt`, `user_name`, `chat_id`, `agent_identity` (profile), `resumed`, `message_count`, `agent_workspace`, `agent_context` (`primary|cron|subagent`) and `notice_callback`. Optional keys must be read with `kwargs.get`.
- **Threading and isolation:**
  - `sync_turn` must not block. Background work must use `spawn_context_thread`, never a bare thread, because profile and secret scope live in `contextvars`.
  - Each `register()` must return a new instance, and all binding happens in `initialize`.
  - The manager refuses an instance shared between profiles. `handle_tool_call` receives `hermes_home`, `agent_identity` and `caller_gsk` for assertion, not for rebinding.
- **`on_memory_write`:** for `replace`/`remove`, `metadata["previous_content"]` holds the exact prior entry. Older Hermes omits it, and providers needing exact identity should then skip destructive mirroring.
- **`on_pre_compress`:** best-effort by default. A provider can opt in to `pre_compress_checkpoint_api_version = 2`, where returning means "durably archived". With `compression.checkpoint_required: true` and no v2 provider, Hermes blocks every compression.
- **Subagents:** for `agent_context="subagent"` the host does not call prefetch, sync or session hooks. `initialize`, `on_session_switch` and `on_pre_compress` still run.
- **Secrets:** everything handed to a provider (turns, transcripts, queries, mirrored writes, delegation results, the provider's own tool arguments) passes the host's secret scrub. Credential-named URL query parameters and URL userinfo are masked, except in the provider's own tool arguments. Shapeless credentials are not detected.
- **Prefetch results** are injected in full up to a ceiling of 10 × `hooks.output_spill.max_chars` (default threshold 10 000 characters).
- **Catalogue rules that bind us:**
  - exact SHA pin and no self-updating code;
  - declared capabilities must match what is registered;
  - secrets only through `agent.secret_scope.get_secret` (never `.env` reads);
  - no core overrides;
  - unattended runs must not hang;
  - network calls must be disclosed;
  - `requires_hermes` must be a SemVer floor.
- **Licence:** MIT ("Copyright (c) 2025 Nous Research", `LICENSE` on the default branch).

## Goals / Non-Goals

**Goals:** a correct, isolated, fail-open Hermes memory provider. It writes extracted facts rather than raw transcripts, recalls within a fixed latency and token budget, and runs on the existing hierarchy. The server prerequisites are ones every other client also benefits from.

**Non-goals:** see proposal. In particular there are no named memory banks, no Hermes core patches, no client-side extraction, and no checkpoint API v2 in this change.

## Decisions

### D1. Distribution: catalogue directory provider, plus an entry point for owner-managed installs

One source tree serves both:

```
packages/hermes-plugin/
├── pyproject.toml              # dist "aeterna-hermes", entry point below, deps with upper bounds
├── README.md                   # disclosure (network calls, data sent), config reference
├── tests/
└── aeterna_hermes/             # catalogue `subdir`; also the Python package
    ├── plugin.yaml             # name: aeterna, license: Apache-2.0, python_dependencies, hooks, tools
    ├── __init__.py             # register(ctx) -> ctx.register_memory_provider(AeternaMemoryProvider())
    ├── provider.py  client.py  identity.py  recall.py  ingest.py  mirror.py
    ├── config_schema.py        # dashboard panel (imports only plugins.memory.config_schema)
    └── cli.py                  # register_cli(subparser): hermes aeterna status|whoami|doctor
```

```toml
[project.entry-points."hermes_agent.memory_providers"]
aeterna = "aeterna_hermes:register"
```

The provider name is `aeterna`, used in `memory.provider: aeterna`.

Rejected alternatives:
- **PyPI-only.** The Hermes guide says entry-point discovery installs nothing and that a provider must not be pip-injected into a PM-managed environment. PyPI alone would reach only owner-managed builds.
- **Bundling into Hermes.** Bundled providers are closed to new entries.
- **A separate repository.** It adds release overhead. The catalogue accepts a monorepo `subdir`, and keeping the plug-in next to the server lets the e2e tests (D15) pin both at one commit.

Publishing to PyPI is optional and deferred to the release task (tasks §5.4). The catalogue pin is the primary channel.

### D2. Transport: HTTP REST with a pooled sync client

The plug-in calls `/api/v1/memory/*` and `/api/v1/sessions/*` with `httpx.Client`, which gives keep-alive and per-request timeouts. The dependency is declared with an upper bound in `plugin.yaml` and `pyproject.toml`.

Rejected alternatives:
- **MCP transport.** Until the owner-scope fix the payload asserted user, roles and agent, and only the tenant was checked. The transport now resolves the caller like HTTP, but it still has no project or session input of its own. JSON-RPC over SSE also adds a round trip, which hurts the prefetch budget.
- **stdlib `urllib`.** It has no keep-alive, so every prefetch pays a TLS handshake.

### D3. Identity mapping onto the existing hierarchy (no banks)

| Hermes input | Aeterna scope | Rule |
|---|---|---|
| credential | **tenant** | The service token's tenant (D4). The plug-in never sends a tenant. |
| (none) | **org, team** | Derived server-side from the project's place in the hierarchy. Never sent. |
| `cwd` | **project** | `aeterna.json` `projects` maps absolute path prefixes to project ids; the longest prefix wins. Then `default_project`. Then none: the Project layer is neither written nor searched for this session. Only the resolved id is sent, never the path. The server rejects a project outside the token's binding (403). |
| gateway `user_id` (+ `platform`) | **user** | `ext:<agent_id>:<sha256(platform ‖ 0x00 ‖ user_id)[..32]>`, asserted through the token's external-subject permission (D4). Without a gateway `user_id` (CLI, desktop), the user is the token's bound user. |
| `agent_identity` (profile) | **agent** | The token's agent. One token per profile. `initialize` compares `agent_identity` with the token's agent name from `GET /api/v1/auth/principal` (D4); on a mismatch the provider disables itself for that profile and `doctor` says why. |
| `gateway_session_key`, else `session_id` | **session / episode** | Sent as `sessionId`. Session-layer key (D6), and episode `session:<id>` through the existing `episode_id_for`. |

Visibility that follows from the existing layers:

| Layer | Visible to |
|---|---|
| Agent, Session | Only that agent, or that session. |
| User | Every agent of the same user in the tenant. |
| Project | Everyone with access to the project. |
| Team, Org, Tenant | Everyone below that scope. |

**Two profiles that must never share memories must be separate agents under separate users and separate projects.** Separate agents under the same user still share the User layer. Separate users in the same project still share the Project layer. Even then, both still read the Team, Org and Tenant memories of their common ancestors. The promotion and proposal jobs can lift a memory from one project to the shared team (`add-sleep-consolidation` D5), where the other profile then sees it. Full separation needs separate teams, or separate tenants.

The external-subject namespace includes the agent id. The same chat user talking to two profiles therefore has two distinct Aeterna user identities, and nothing written through one profile's User layer reaches the other.

Rejected alternatives:
- **Named banks or partitions keyed by profile.** The owner decided against them. They would also bypass the Cedar layer model.
- **Provisioning every gateway user as an Aeterna user through the IdP.** Chat users are not Okta identities.
- **The raw `user_id` as the Aeterna user id.** It is personal data and collides across platforms.

### D4. Authentication: one scoped service token per Hermes profile (minimum server change)

Today a service token can be confined to one tenant and a capability list, but it cannot call the memory routes, it cannot be confined below the tenant, and it lives at most 24 h. The change is the minimum that makes a token safe to leave on a gateway host:

1. **Memory routes accept service principals.** `authenticated_tenant_context` first runs `validate_service_token_from_headers`. A live service principal becomes `TenantContext { tenant_id: principal.tenant_id, user_id: bound user or asserted external subject, agent_id: Some(principal.agent_id) }`.
2. **Capabilities are enforced on memory routes:**
   - `memory:read`: search, list, link-status and neighbours;
   - `memory:write`: add, ingest, feedback, uncompact and session end;
   - `memory:delete`: delete.
3. **Bindings** are new nullable columns on `agents`, set at mint time:
   - `bound_user_id` (required for memory capabilities);
   - `bound_project_ids TEXT[]` (empty means no Project-layer access);
   - `external_subjects BOOLEAN` (allows the `X-Aeterna-Subject` header, accepted only in the `ext:<this agent id>:` namespace).
4. **Principal endpoint:** `GET /api/v1/auth/principal` returns the caller's tenant, user, agent (id and name), bound projects, capabilities and expiry. No endpoint returns this today.
5. **Lifetime:** `MAX_EXPIRES_IN_SECONDS` becomes `AETERNA_SERVICE_TOKEN_MAX_TTL_SECS`. The default stays 24 h. The operator raises it, for example to 90 days, for headless memory clients. Revocation (60 s Redis cache) is unchanged.

**Implementation status (unbound service tokens).** Steps 1 and 2 are in
place for tokens without a binding, ahead of step 3. Before, the global auth
layer resolved every bearer's subject as a GitHub login, so a service token
(subject: an agent id) was refused on the memory routes, or, without a user
store, became a user named after its agent id. Now:

- The global auth layer refuses service tokens (`403
  service_token_not_accepted`) except on routes mounted with
  `accepting_service_tokens` (the memory API and the MCP transport), and
  `resolve_identity` refuses them too, so no route resolves an agent id as a
  login.
- On those routes the principal is the token's agent in the token's tenant:
  user `agent:<agent id>`, agent `<agent id>`, no roles, and
  `MemoryScope::service_principal`, which closes every layer but Agent (its
  own memories) and Tenant. `projectId`, `projectName` and `sessionId` are
  refused (`403 service_scope_not_supported`), as is an `X-Tenant-ID`
  naming another tenant (`403 forbidden_tenant`).
- Capabilities are checked per route (`memory:read`: search, list,
  link-status; `memory:write`: add, feedback, uncompact; `memory:delete`:
  delete) and per MCP tool (`memory_search` and the graph tools: read;
  `memory_add`, `memory_feedback`: write; `memory_delete`: delete; every
  other tool is refused).

The bindings (step 3) will let a bound token act for its user instead.

The plug-in reads the token with `get_secret("AETERNA_TOKEN")` (catalogue rule 11). It never refreshes or writes it.

Rejected alternatives:
- **The interactive plug-in JWT with refresh.** The plug-in would have to store and rotate tokens, which catalogue rule 11 forbids, and a gateway has no person to log in.
- **Trusting `X-User-Id`/`X-Agent-Id` headers.** That is the dev-headers mode, and it is unauthenticated.

### D5. Scoped memory identity on the server

- **Request fields.** Memory requests gain optional `projectId` and `sessionId` body fields. The agent comes from the credential and is never accepted from the body.
- **Write path.** The manager stamps `project_id`, `team_id`, `org_id` and `session_id` on writes, together with the existing `tenant_id`, `user_id` and `agent_id`. Team and org are resolved from the project in Postgres and cached in a `DashMap` with a TTL. These become reserved metadata keys.
- **Search filter, per layer.** `search_filter` gains one owner condition per layer:

  | Layer | Owner condition |
  |---|---|
  | Agent | `agent_id` |
  | User | `user_id` |
  | Session | `session_id` (D6) |
  | Project | `project_id` ∈ {request project} |
  | Team | `team_id` of that project |
  | Org | `org_id` of that project |
  | Tenant | tenant only |

  A layer whose identifier is missing is skipped, not searched tenant-wide.
- **Rollout.** Existing points lack the new keys, so the flag `AETERNA_SCOPED_SEARCH` (default `false` in this change, `true` in the next release) gates the filter. While it is `false`, the plug-in's `doctor` reports "server is not scope-filtering; profiles in this tenant can see each other's memories".

Rejected alternative: **a filter only in the plug-in.** Clients cannot enforce isolation.

**Implementation status (owner-scope fix).** The isolation part of D5 is in
place, ahead of the rest of this change, because without it memories leaked
between users and projects of one tenant:

- `TenantContext.scope` (`MemoryScope`) carries session, project, team and org.
  It is never deserialised from a payload. `projectId`/`sessionId` are read
  from the HTTP body (query for uncompact); the project resolves only among
  the projects the caller may act in (any other, known or not, is `404
  project_not_found`) and team/org are derived from the unit hierarchy per
  request (no cache yet). Team and org give read access; writing to them
  needs a role on that unit (`mk_core::visibility::may_write`, `403
  forbidden_layer`).
- Writes stamp the owner keys (`memory/src/scope.rs`); `project_id`,
  `team_id` and `org_id` are reserved metadata keys. Qdrant keeps them as
  top-level keyword-indexed payload fields.
- The owner condition applies to search, list, get, update, delete and patch
  in the Qdrant and mock providers, and to graph retrieval (which starts from
  filtered hits), the linker, compaction, zoom-in/uncompact and hindsight
  replay. Writing to a layer without its identifier is refused
  (`missing_identifier`), and searching it returns nothing.
- **No rollout flag.** `AETERNA_SCOPED_SEARCH` was not added: the filter is
  always on. Points written before it lack the owner keys and are visible
  only in the Tenant layer.
- The MCP transport resolves the caller with the HTTP code path
  (`authenticated_tenant_context`): tenant membership is checked and roles
  come from the role store. A payload `user_id` or tenant other than the
  caller's is refused (`-32003`), payload `roles` are ignored, and a payload
  `agent_id` is only an agent namespace under the caller's user: it selects
  Agent-layer memories but is never the principal of an authorisation check.
- The memory graph applies the same rule. The linker copies a memory's
  layer and owner ids onto its node (`properties.layer`,
  `properties.owner`), so the ids travel in the event log and every replica
  filters identically. `storage::graph::node_visible` is checked in
  `search_nodes`, `get_neighbors`, `find_path` and `load_subgraph`: hidden
  nodes are dropped, edges need both ends visible, and path search only
  walks visible nodes (a hidden end answers like an unknown node). This
  covers the MCP graph tools, the RLM drill-down and graph re-ranking. A
  post-filter by visible memory ids was rejected: it cannot stop a path or a
  PPR walk from crossing a hidden node without loading every node anyway.
- Changes are checked on top of visibility (`mk_core::visibility::may_write`):
  Team and Org need a role on that unit, changes to a Tenant-layer memory
  need its author or an admin, and a service token writes only its own
  Agent layer. Delete, feedback and uncompact of an unseen memory are "not
  found" on every transport and touch nothing (no graph cascade, no
  compaction cleanup). A Qdrant `add` never replaces a point of another
  tenant or owner. Sync push and pull apply the same rule to
  `memory_entries`, and `GET /memory/link-status` counts only jobs of
  visible memories.
- Background jobs: each linker prompt holds only pairwise linkable
  memories and the model's rationale is not stored; hindsight replay keys
  episodes by principal and writes to the principal's own User (service
  principal: Agent) layer. User text in background prompts is inside
  escaped data blocks, a mitigation against prompt injection that
  isolation does not depend on.
- Not yet done: the agent from the credential (HTTP has no agent identity),
  the D6 Session provider and the team/org cache.

### D6. Session layer: Redis provider with TTL

A new `RedisSessionProvider` in `memory/src/providers/redis_session.rs`:

- **Keys:** `aeterna:mem:session:{tenant}:{session_id}` holds a hash of id → entry (JSON with embedding). A sorted set holds `created_at`.
- **TTL:** `AETERNA_SESSION_TTL_SECS`, default 86 400, refreshed on every write. Each session is capped at `AETERNA_SESSION_MAX_ENTRIES` (default 500), and the oldest entries are evicted first.
- **Search** is brute-force cosine over the session's entries. They are bounded and already scoped, so no vector index is needed.
- Requests without `sessionId` skip the layer.

Rejected alternatives:
- **Qdrant with a cleanup job.** It needs a TTL emulation job under a distributed lock, and it gains nothing for ≤ 500 vectors.
- **Redis Stack vector search.** It adds a module dependency that the deployment charts do not carry *(UNVERIFIED for every chart variant)*.

Raw turns stored here (D7) expire with the session. Hindsight replay reads episodes from Postgres trajectories, not from the Session layer, so expiry does not lose episode history.

### D7. Ingestion: raw turn → episode record → extracted facts

`POST /api/v1/memory/ingest` (`memory:write`) takes:

```json
{ "sessionId": "...", "projectId": "...", "idempotencyKey": "<64 hex>",
  "timestamp": "RFC 3339", "turn": { "user": "...", "assistant": "..." },
  "source": "hermes", "mode": "extract" }
```

It returns `202 { "ingestId": "...", "status": "accepted" | "duplicate" }`. The server then:

1. Inserts `(tenant, idempotency_key)` into a new `memory_ingest_ledger` table (Postgres, RLS, `UNIQUE (tenant_id, idempotency_key)`). On a conflict it returns `duplicate` and does nothing else.
2. Writes the raw turn to the Session layer as one entry, `id = "turn:" + key[..32]`, `kind = "turn"`. It also records a trajectory `Add` on episode `session:<sessionId>`.
3. Leaves the ledger row `pending`. Extraction runs in a worker on every replica, claiming rows with `SELECT … FOR UPDATE SKIP LOCKED` and a lease. Replicas therefore share the work without a singleton lock, and a crash releases the lease.
4. The extractor (a new `FactExtractor` next to `EntityExtractor`, with the tenant LLM from `TenantProviderRegistry`) returns at most 8 facts. Each has `text`, `kind` (`preference|fact|decision|procedure|event`), a target layer (`user|project|agent`) and an optional `timestamp`. Facts aimed at a layer whose identifier is absent are dropped.
5. For each fact:
   - `id = "fact:" + hex(sha256(tenant ‖ key ‖ index))[..32]`, so a re-run after a crash overwrites instead of duplicating.
   - A near-duplicate in the same scope (cosine ≥ `AETERNA_INGEST_DEDUP_SIMILARITY`, default 0.92) is not written. A `Helpful` reward of +0.2 on the existing memory is recorded instead.
6. The ledger row becomes `done` with the fact ids. Without a tenant LLM, or when `llm_job_budget` (`add-temporal-associative-graph` §4) is exhausted, it becomes `deferred` and is retried. After 3 failed attempts it becomes `dead`.

Plug-in idempotency key: `sha256(agent_identity ‖ session key ‖ turn_number ‖ sha256(user) ‖ sha256(assistant))`. `turn_number` comes from `on_turn_start`, or `-1` if that hook was not called. The same turn retried after a timeout, or replayed after a process restart, maps to the same key.

`mode: "raw"` skips step 4. It exists for imports and for tenants that disable extraction.

Rejected alternatives:
- **`add` of each raw turn.** Verbatim turns dominate vector neighbourhoods. The benchmark's own harness stores sessions, not turns (`docs/benchmarks/memory-value.md` "Method").
- **Client-side extraction with Hermes's model.** It spends the user's model budget, it would be inconsistent across clients, and it cannot see server-side duplicates.
- **Synchronous extraction in the request.** It would make `sync_turn`'s background thread hold a connection for seconds per turn.

Contradiction handling (superseding an old fact) is not in this change. It is listed under risks.

### D8. Add with occurrence time and idempotency key (MODIFIED `Memory Add Operation`)

`MemoryAddRequest` gains two optional fields:

- `timestamp` (RFC 3339). It sets `created_at` and the graph `valid_from`; `updated_at` stays now. It is rejected if more than 300 s in the future or before 1970-01-01 UTC (`400 invalid_timestamp`). The server keeps the time it stored the memory in the reserved `ingested_at` metadata key; compaction's minimum age counts from it. **Implemented** on HTTP add and the MCP `memory_add` tool (`MemoryManager::add_at`, `MAX_FUTURE_SKEW_SECS`); the benchmark passes LongMemEval session dates through it.
- `idempotencyKey` (`[A-Za-z0-9:_-]{8,128}`). The id becomes `"k:" + hex(sha256(tenant ‖ user ‖ key))[..32]`, and the provider upsert makes a retry a no-op. Without a key the behaviour is unchanged (random UUID).

The plug-in uses the key for `aeterna_remember` and for mirrored built-in notes (D11).

### D9. Recall: bounded prefetch

- **`queue_prefetch(query)`**, after each turn, starts a background search (`spawn_context_thread`). The result is cached in the instance under `(session, sha256(query))` for 120 s.
- **`prefetch(query)`**, before each API call:
  - It returns the cached block for the same session and query.
  - Otherwise it runs one search with a **hard client deadline of 400 ms** (connect 150 ms) and sends `deadlineMs: 250`.
  - If the deadline passes, or the call errors, it returns `""` (fail-open), counts the miss, and lets the request finish in the background to warm the cache.
  - Repeated calls within one turn (tool loops) hit the cache.
- **Search parameters:**
  - `graphMode` comes from config. The default is `off` until the benchmark (tasks §0) shows a graph arm passing, in which case it is that arm.
  - `strategy: "standard"` is always sent, so RLM is never used for prefetch.
  - Defaults are `limit: 12` and `threshold: 0.35`.
  - Memories with `metadata.source = "hermes_builtin"` are excluded, because Hermes already puts the built-in notes in the system prompt.
- **Server latency contract (`memory-system` delta):**
  - An explicit `graphMode` or `strategy: "standard"` bypasses RLM.
  - `AETERNA_FEATURE_RLM` defaults to `false`.
  - `deadlineMs`, when set, makes the server skip graph re-ranking and zoom-in once the deadline is near, return vector order, and mark `degraded: ["graph"]`.
  - The project's target remains semantic search < 200 ms.
- **Token budget:** the injected block is capped at `recall_max_tokens` (default 1 200, estimated as characters / 4), and hard-capped at 8 000 characters, which is below Hermes's 10 000-character spill threshold. Format: a one-line header, then one line per memory in score order, `- [<layer>, <YYYY-MM-DD>] <content truncated to 400 chars>`. Lines are dropped from the bottom when over budget.
- **`system_prompt_block()`** returns a static three-line description of the tools and scope (tenant slug, project id). It makes no network call.

Rejected alternative: **prefetch without a deadline.** A slow or RLM-routed search would stall every model call.

### D10. Session outcome and feedback attribution

- `POST /api/v1/sessions/{id}/end` accepts `{ outcome: "success"|"failure"|"abandoned"|"unknown", score?: [-1,1], reason?: string }`.
  - `failure` records a trajectory event on the caller's episode of the session (`session:<user>:<id>`) with `RewardType::Inaccurate` and score `score ?? -1.0`. With the existing rule (sum ≤ −0.5), hindsight replay then treats the episode as failed.
  - `success` records `+score ?? +0.5`. `unknown` and `abandoned` record nothing.
  - The event's `memory_id` is `session:<id>`.
- `POST /memory/feedback` accepts an optional `sessionId`. When present, the reward event's episode is `session:<user>:<sessionId>` (the session in which the memory was used) instead of the memory's creation episode (`manager.rs:1242`).

**Where the outcome comes from.** Hermes does not report success or failure in `on_session_end(messages)`. The plug-in therefore sends an outcome only from explicit signals:
- the agent's `aeterna_feedback` tool with `session_outcome`;
- negative feedback on recalled memories during the session, which is attributed to the session by `sessionId`.

Otherwise it sends `unknown`. No heuristic sentiment scoring.

### D11. Built-in memory mirroring (`on_memory_write`)

The targets are `memory` → Agent layer and `user` → User layer *(target names UNVERIFIED, see open questions)*. Each mirrored entry carries `metadata.source = "hermes_builtin"` and `builtin_target`, and is written with `idempotencyKey = sha256(agent ‖ target ‖ content)` (D8).

| action | `previous_content` present | `previous_content` absent |
|---|---|---|
| add | — | add |
| replace | delete id(previous), then add id(new) | add new only (no delete) |
| remove | delete id(previous) | skip, log `mirror_skipped_no_previous` |

For each operation in a batch, `previous_content` reflects the earlier operations in that batch, so ids are computed per operation in order. Mirroring is skipped for non-primary `agent_context`.

### D12. `on_pre_compress`: checkpoint API v1 (best-effort)

The plug-in keeps the inherited `pre_compress_checkpoint_api_version` (v1). `on_pre_compress(messages)` sends the user and assistant text of the messages about to be discarded to `/memory/ingest`. Each pair gets an idempotency key derived from its content. The call runs in a background thread and returns `""` immediately.

Why not v2: v2 means "returning = durably archived". Here the raw turn lands in a TTL'd Session layer and fact extraction is asynchronous, so the plug-in could not truthfully promise durability. With `compression.checkpoint_required: true` Hermes would then rightly block compression. `doctor` warns when that setting is on, because this provider does not satisfy it and Hermes will refuse to compress. A durable archive (Postgres episodic store) and v2 are a follow-up.

### D13. Threading, failure modes and fail-open rules

All network work runs on one worker per provider instance, started with `spawn_context_thread`, reading a bounded queue of 64 items. On overflow the oldest `sync_turn` item is dropped and `aeterna_dropped_total` is incremented. `shutdown()` drains for at most 5 s and then abandons the rest. The idempotency keys make a later replay safe.

| Condition | Behaviour |
|---|---|
| Token missing at `is_available` | `False`. No network call. |
| Server unreachable or 5xx on prefetch | `""`. A circuit opens after 5 consecutive failures for 30 s, and prefetch returns `""` without a call. |
| 401 `token_revoked`/`token_expired` | The provider pauses for the session and calls `notice_callback` once (guarded for `None`). Tools return a clear error string. |
| 403 project outside binding | That project is treated as unresolved for the session. `doctor` explains. |
| 429 or ingest `deferred` | No retry from the client. The server owns retries. |
| `sync_turn` network error | Retry twice with jittered backoff in the worker, then drop and count. The key keeps a later replay idempotent. |
| Tool call error | Return a short error string to the model. Never raise into Hermes. |
| `agent_context` ∈ {`cron`, `subagent`} | No `sync_turn`, mirroring, ingest from `on_pre_compress`, or session end. Read tools stay available. |
| `agent_identity` mismatch with token agent | Disabled for the session, with one notice. |

### D14. Multiplexed gateways

`register(ctx)` constructs a new `AeternaMemoryProvider()` each time. `initialize` binds on `self`: the client (from `get_secret`), `hermes_home`, the resolved scope and the worker. Nothing profile-specific is held at module or class level. `handle_tool_call` asserts that `kwargs["hermes_home"]` and `kwargs["agent_identity"]` equal the bound values and refuses otherwise; it never rebinds. Config is read from `$HERMES_HOME/aeterna.json` with `utils.read_json_or_empty` and written with `utils.atomic_json_write`.

### D15. Versioning against Hermes's evolving ABC

- **Defensive reading:** every optional kwarg is read with `kwargs.get` (`resumed`, `message_count`, `notice_callback`, `previous_content`). Hooks declare only the keywords they use; the manager passes only accepted keywords.
- **Minimum Hermes:** `requires_hermes` is set to the first SemVer release that has the `hermes_agent.memory_providers` entry point group, `agent_context`, `spawn_context_thread` and `previous_content`. The exact number is UNVERIFIED. Task 4.1 determines it from Hermes release notes and tests against it.
- **CI matrix:** the floor version and the latest Hermes release.
- **Server compatibility:** the plug-in calls `GET /api/v1/memory` (discovery) at the first network use, not in `is_available`. Without `/memory/ingest` it writes nothing automatically (raw turns are never sent to `add`) and keeps the tools. Without `/memory/{id}/neighbors` it hides `aeterna_related`.

### D16. Tools

| Tool | Call | Notes |
|---|---|---|
| `aeterna_search(query, layers?, limit?)` | `POST /memory/search` | Same scope as prefetch. Returns id, layer, date and content. |
| `aeterna_remember(content, layer=user\|project\|agent)` | `POST /memory/add` with `idempotencyKey` | Credential-shaped URL parameters are masked first (Hermes leaves the provider's own tool arguments' URLs intact). |
| `aeterna_forget(memory_id, layer)` | `DELETE /memory/{id}` | 404 means "not found in your scope". |
| `aeterna_feedback(memory_id?, layer?, helpful\|irrelevant\|outdated\|inaccurate, session_outcome?)` | `POST /memory/feedback` with `sessionId`; `POST /sessions/{id}/end` for the outcome | |
| `aeterna_related(memory_id, depth≤2)` | `GET /memory/{id}/neighbors` | Registered only if discovery lists the endpoint. |

The tool names are declared in `plugin.yaml` (catalogue rule 6).

## Hook mapping

| Hermes hook | Aeterna call | Failure behaviour |
|---|---|---|
| `is_available()` | none: `bool(get_secret("AETERNA_TOKEN")) and server_url set` | — |
| `initialize(session_id, **kw)` | none synchronous. The worker runs `GET /api/v1/auth/principal` (new, D4) and discovery in the background. | Fail-open. The provider stays registered, and calls fail fast until whoami succeeds. |
| `system_prompt_block()` | none (static text from config) | — |
| `on_turn_start(turn_number, message, **kw)` | none. Records `turn_number` for idempotency keys. | — |
| `prefetch(query, session_id)` | `POST /memory/search` (cached; 400 ms hard deadline) | `""` |
| `queue_prefetch(query, session_id)` | `POST /memory/search` in background | ignored |
| `sync_turn(user, assistant, session_id, messages)` | enqueue → `POST /memory/ingest`. `messages` is not sent. | retry ×2, then drop and count |
| `on_session_end(messages)` | `POST /sessions/{id}/end` with the outcome (D10) | logged |
| `on_pre_compress(messages)` | `POST /memory/ingest` per user/assistant pair (v1, D12) | logged; compression proceeds |
| `on_memory_write(action, target, content, metadata)` | add/delete per D11 | logged |
| `on_session_switch(...)` | rebind session scope; flush queue | — |
| `on_profile_created(name, home)` | none (cannot mint tokens). Writes a stub `aeterna.json` and prints the mint command for the operator. | logged; never fails the create |
| `on_profile_renamed(old, new, home)` | none. Agent identity is the token, so nothing to re-key. `doctor` flags `agent_identity` ≠ token agent name. | — |
| `shutdown()` | drain the queue ≤ 5 s and close the client | — |
| `get_config_schema()` / `save_config()` | local files only | — |
| `hermes aeterna status` | `GET /memory` + `GET /memory/link-status` | prints the error |
| `hermes aeterna whoami` | `GET /api/v1/auth/principal`: tenant, user, agent, bound projects, capabilities, expiry | prints the error |
| `hermes aeterna doctor` | whoami + scope check + a search with `deadlineMs` (latency) + checks of `AETERNA_SCOPED_SEARCH`, `checkpoint_required` and Hermes version | non-zero exit on a failed check |

`get_config_schema()` prompts only for `server_url` and `AETERNA_TOKEN` (secret, env var). Everything else lives in `$HERMES_HOME/aeterna.json`: `projects`, `default_project`, `graph_mode`, `recall_max_tokens`, `limit` and `threshold`.

## Privacy

Hermes scrubs recognisable secrets and credential URL parameters from everything it hands the provider. It does not scrub shapeless passwords or opaque tokens, and it leaves URLs intact in the provider's own tool arguments. In addition, the plug-in:

- never sends `messages` (tool calls and results may hold file paths and command output), `cwd`, `hermes_home`, `user_name`, `chat_id` or `session_title`;
- sends the gateway user only as the hashed external subject (D3). This is pseudonymous, not anonymous;
- masks credential-named query parameters and URL userinfo in `aeterna_remember` content;
- documents in its README exactly which fields leave the device (catalogue rule 13).

Server side, the extraction prompt instructs the model to drop credentials and contact details. The existing `PII Redaction` requirement in `openspec/specs/memory-system/spec.md` applies to extracted facts *(UNVERIFIED that it is implemented on the add path; task 2.4.5 checks it)*.

## Test strategy

- **Server (Rust, test first):** unit tests per prerequisite.
  - Search-filter construction per layer.
  - Redis session provider against `testcontainers` Redis: TTL, cap, isolation between sessions and tenants.
  - Ingest ledger state machine with an in-memory impl and a Postgres integration test (3 concurrent claims → one owner).
  - Deterministic fact ids with proptest.
  - Service-token principal on memory routes: capability 403, binding 403, external-subject namespace.
- **Plug-in unit tests (pytest):** identity mapping table, idempotency keys, recall formatting and budget, the mirroring table, the fail-open table (with a fake HTTP server), and the threading contract (work runs on `spawn_context_thread`, and `sync_turn` returns in < 5 ms with a server that sleeps 2 s).
- **Hermes contract tests:** following the guide's Testing section, using `agent.memory_manager.MemoryManager` from a pinned Hermes install:
  - `add_provider`, `initialize_all(session_id=…, platform="cli", hermes_home=tmp, agent_identity=…)`;
  - `handle_tool_call` routing, `sync_all`, `on_session_end`, `shutdown_all`;
  - `agent_context="subagent"` and `"cron"` make no write calls;
  - two profiles in one process (multiplexed) never mix bindings, and a shared instance is refused.
  
  CI also runs `hermes plugins validate packages/hermes-plugin/aeterna_hermes --install-deps` and `hermes plugins doctor`.
- **Plug-in ↔ real server e2e:** `cli/tests/hermes_e2e.rs` reuses `cli/tests/e2e_support` (real Postgres, Redis and Qdrant, the stub LLM, and the `aeterna serve` binary). It mints two service tokens and drives the Python provider through a small harness script. It asserts that:
  - a turn becomes facts;
  - a retried turn is a duplicate;
  - prefetch returns the fact within the deadline;
  - mirroring replace and remove work;
  - session-end failure reaches replay's episode input.
- **Isolation tests (mapping rule):** in one tenant, the following never see each other's Agent, Session or User memories:
  - profile A and profile B with separate users and projects;
  - external subjects of agent A and agent B;
  - a token without the project binding (403).

  Same user, different agents *do* share the User layer. That test pins the documented consequence.

## Risks / Trade-offs

- **The benchmark may say no.** That is a valid outcome; §0 stops the work.
- **Scoped search is breaking.** Existing memories lack `project_id`/`session_id`, so with `AETERNA_SCOPED_SEARCH=true` they disappear from scoped results. A backfill is out of scope. The flag defaults off for one release.
- **Imported dates and age-based jobs.** `timestamp` sets `created_at`, which compaction uses for age. Imported history becomes compaction-eligible at once. Ingested facts carry no importance, and compaction never runs on memories without importance with default settings (`docs/benchmarks/memory-value.md`, "Known product gaps"), so in practice nothing changes until per-scope policy lands.
- **No contradiction handling.** A changed preference adds a new fact next to the old one. Recall shows both, and the dated lines let the model prefer the newer.
- **Extraction cost.** One LLM call per turn per tenant, bounded by `llm_job_budget`. Over budget, raw turns are kept for the session TTL only, so un-extracted turns are lost after the TTL. This is accepted and counted.
- **Long-lived tokens on gateway hosts.** The 90-day option widens exposure. Mitigations: bindings, 60 s revocation, and `whoami` showing the expiry.
- **Hermes churn.** Hermes moves fast. The catalogue's pinned-plug-in import check warns Hermes authors before they break listed plug-ins.

## Open Questions

- UNVERIFIED: the exact `target` strings Hermes passes to `on_memory_write` for `MEMORY.md` and `USER.md` (assumed `memory` and `user`).
- UNVERIFIED: whether Hermes awaits `prefetch` synchronously before the model call, and with what timeout. The user guide says "background, non-blocking"; the developer guide says "Before each API call". D9's deadline holds either way.
- UNVERIFIED: the minimum Hermes SemVer that has all of D15's features.
- UNVERIFIED: whether `hermes-agent` is installable from PyPI at a pinned version for CI, or only from a git tag.
- UNVERIFIED: whether Hermes core already constrains `httpx`. If so, the plug-in's dependency admission is a no-op; otherwise the bound must fit Hermes's constraints.
- UNVERIFIED: whether a catalogue `subdir` that is itself an importable package (`aeterna_hermes`) loads with intra-package imports when installed as a directory provider. Task 4.10 runs `hermes plugins validate` on it before submission.
- UNVERIFIED: whether the return value of a v1 `on_pre_compress` is used by Hermes. The guide documents the return only for v2.
- Open: whether the default `recall_max_tokens` (1 200) is right. It should be set from the benchmark's `top_k` result, not guessed. Task 0.3 records it.
