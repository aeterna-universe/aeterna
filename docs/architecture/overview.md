# Architecture: Memory-Knowledge System

## Overview
The Memory-Knowledge System is a hierarchical storage and governed knowledge framework for AI agents. It provides a structured way for agents to store and retrieve memory across different scopes (from session to organization) while adhering to organizational knowledge (ADRs, Policies, Patterns, Specs).

## 7-Layer Memory Hierarchy
1. **Agent**: Private to the specific agent instance.
2. **User**: Private to the user interacting with the agent.
3. **Session**: Specific to a single interaction session.
4. **Project**: Shared across a specific project.
5. **Team**: Shared across a team.
6. **Org**: Shared across an organization.
7. **Tenant**: Shared across the entire tenant.

## Memory visibility (owner scope)

Every memory is stamped on write with its owner: `tenant_id`, `user_id`,
`agent_id`, and the `session_id`, `project_id`, `team_id` and `org_id` of the
writing request (`memory/src/scope.rs`). A memory in layer L is visible only
to a request whose identifier for L's scope equals the memory's, and always
only within its tenant:

| Layer   | Visible when                                                       |
| ------- | ------------------------------------------------------------------ |
| Agent   | same user and same agent (no agent matches only no agent)          |
| User    | same user                                                          |
| Session | same user and same session                                         |
| Project | same project                                                       |
| Team    | same team                                                          |
| Org     | same org                                                           |
| Tenant  | same tenant                                                        |

- A request without a layer's identifier sees nothing of that layer and
  cannot write to it (`400 missing_identifier` over HTTP).
- The rule is applied in every provider read path (search, list, get,
  update, delete, payload patch) of the Qdrant and mock providers, so get,
  feedback, delete and uncompact of another owner's memory behave as "not
  found" (MCP `memory_delete`: `-32004`) and change nothing: a delete looks
  the memory up through the caller's filter before the graph cascade and
  the compaction cleanup run. Qdrant stores the owner ids as top-level,
  keyword-indexed payload fields; they are authoritative over the metadata
  copies. Collections are shared by all tenants, so a Qdrant `add` whose id
  names a point of another tenant or owner is refused rather than
  replacing it.
- **Writing needs more than seeing** (`mk_core::visibility::may_write`).
  Agent, User, Session and Project memories can be changed by whoever sees
  them. Team and Org memories need a role on that team or org itself (a
  role on one of its projects is not enough) or tenant/platform
  administration. Tenant-layer memories may be added by any member of the
  tenant but feedback, delete and uncompact need their author or an admin.
  A service token writes, rates and deletes only its own Agent-layer
  memories (it reads the Tenant layer). A denied change is `403
  forbidden_layer` over HTTP (`-32003` over MCP, `rejected` with
  `forbidden_layer` on sync push).
- **Memories written before this rule** have no owner fields and are
  therefore visible only in the Tenant layer. There is no compatibility
  flag; re-import them through an owner's context to make them visible again.
- **Where the scope comes from.** Over HTTP the tenant comes from
  `X-Tenant-ID` (membership checked) and the user from the token. `projectId`
  and `sessionId` are optional body fields (query parameters for
  `POST /memory/{id}/uncompact`). Add (HTTP and MCP `memory_add`) also
  takes an optional `timestamp` (RFC 3339): when the memory happened. It
  becomes the memory's creation time and its graph edges' valid-from (so
  `asOf` reads see it from then); a time before 1970-01-01 UTC or more than
  300 s ahead of the server is refused (`400 invalid_timestamp`). The time
  the server stored the memory is kept in the reserved `ingested_at`
  metadata key, and age-based processing (compaction's minimum age) counts
  from it, so backdating does not make a memory older. The project must be
  a project of the tenant on which the caller holds a role (on it, its team
  or its org) unless the caller is a tenant or platform admin; any other
  project, unknown or not, is `404 project_not_found` (by id and by name),
  so the answer does not tell whether it exists. Its team and org are
  derived from the unit hierarchy (they give read access; writing to them
  needs a role on them, see above). HTTP has no agent identity. Over
  MCP the caller's tenant, user and roles are resolved by the same code as
  HTTP (`authenticated_tenant_context`: token, `X-Tenant-ID` or the payload
  tenant, membership checked, roles from the role store). The payload
  `tenantContext` may repeat that tenant and user but not name others
  (`-32003`); its `roles` are ignored. A payload `agent_id` only names an
  agent namespace under the caller's own user (Agent-layer memories of that
  user and agent); it is never the principal of an authorisation check. The
  memory and graph tools take `projectId` (or `projectName`) and `sessionId`
  in their arguments; the transport authorises them with the HTTP code path
  (`memory_api::apply_scope`) and the tools act in the resolved scope
  (`tools::caller_context`). `TenantContext::scope` is never deserialised
  from a payload. Both APIs also accept `projectName` in place of
  `projectId`: among the projects the caller may act in it must name
  exactly one (`409 ambiguous_project_name` when it names several, `404
  project_not_found` when none).
- **`GET /memory/link-status`** counts only the link jobs of memories the
  caller can see in the scope it names (`projectId`/`projectName`,
  `sessionId` query parameters, as for search); a link job records its
  memory's owner for this.
- **Service tokens** reach the memory API and MCP memory tools as their own
  agent in their own tenant (user `agent:<agent id>`): only that agent's
  Agent-layer memories and the Tenant layer, gated by `memory:read`,
  `memory:write` and `memory:delete`. They cannot name a project or session.
  Every other route refuses them (`service_token_not_accepted`).
- **The memory graph** applies the same rule: a memory's graph node carries
  its layer and owner ids, a node is returned only when its memory is
  visible, an edge only when both ends are, and paths never pass through a
  hidden node (see [Graph storage](graph-storage.md#owner-scope-design-d5)).
- **System jobs** (linker, compaction, hindsight replay) read with an
  all-owners context that cannot write, partition their work by owner, and
  write through the owner's context. The linker links two memories only when
  each is visible to the other's owner and both are private (agent, user,
  session) or both shared (project, team, org, tenant); its neighbours are
  split so that every prompt holds only memories that are pairwise
  linkable, and the model's free-text rationale is not stored on edges.
  Hindsight replay works on episodes keyed by their principal (user or
  agent) and writes the corrective memory to that principal's own User
  layer (a service principal's Agent layer), never to the project, team or
  org of a memory it rated.
- **Untrusted text in prompts.** Memory content and feedback reasoning go
  into the linker, compaction and hindsight prompts only inside escaped
  data blocks, with an instruction that they are data. This is a
  mitigation against prompt injection, not a guarantee; isolation does not
  depend on it, because no prompt mixes text of owners who cannot see each
  other and results are written only where the owner of the input may
  write.

## 4-Type Knowledge Repository
1. **ADR (Architectural Decision Record)**: Captures technical decisions.
2. **Policy**: Governs behavior and compliance.
3. **Pattern**: Best practices and reusable solutions.
4. **Spec**: Functional and technical specifications.

## Crate Structure
- `core`: Fundamental types and traits.
- `memory`: Implementation of the 7-layer memory system.
- `knowledge`: Implementation of the knowledge repository.
- `sync`: Coordination between memory and knowledge.
- `storage`: Physical storage adapters (PostgreSQL, Qdrant, Redis).
- `adapters`: Ecosystem integrations (e.g., OpenCode).
- `tools`: MCP tool interface for agents.
- `config`: System-wide configuration.
- `utils`: Shared utilities.
- `errors`: Unified error handling.

## Memory layer providers at startup

`cli/src/server/bootstrap.rs` registers one `QdrantProvider` per layer
(`agent`, `user`, `project`, `team`, `org`, `tenant`) on the `MemoryManager`,
using a separate collection per layer (`{QD_COLLECTION}_{layer}`). Each read
filters on the tenant and on the owner fields of the layer (see
[Memory visibility](#memory-visibility-owner-scope)).

- Enabled when `QD_HOST` is set and a platform embedding provider is
  configured (its dimension sizes the collections). Otherwise the server still
  starts and logs a warning; memory add/search then fail.
- The Rust client uses gRPC: `QD_GRPC_PORT` (default 6334), not `QD_PORT`.
  The Helm chart sets it from `vectorStore.grpcPort` (default 6334) and lets
  the server's NetworkPolicy reach that port.
  `AETERNA_VECTOR_STORE_API_KEY` is used as the API key when set.
- `session` is intended for Redis; no Redis provider exists yet, so it stays
  unregistered and the server logs a warning at startup.
