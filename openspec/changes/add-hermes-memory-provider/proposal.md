## Why

Hermes Agent (Nous Research, MIT licence) lets one external memory provider run beside its built-in `MEMORY.md`/`USER.md` notes. A provider plug-in that talks to the Aeterna server would give Hermes users Aeterna's tenant-scoped, hierarchical memory without changing Hermes.

This is a distribution channel, not a new memory capability. It is only worth building if Aeterna's retrieval actually helps an agent, so nothing in this change is implemented until the memory value benchmark (`docs/benchmarks/memory-value.md`, `.github/workflows/memory-benchmark.yml`) has been run and its verdict recorded (tasks §0).

The integration also depends on server behaviour that does not exist today. Each item was checked in the code:

- **No Session-layer storage.** `plan_layer_providers` leaves `MemoryLayer::Session` unregistered (`cli/src/server/bootstrap.rs:906`). An add to the `session` layer fails with "No provider for layer" (`memory/src/manager.rs:497-500`).
- **No scoping below the tenant.** HTTP requests always build `TenantContext { agent_id: None, .. }` (`cli/src/server/mod.rs:468-474`). The Qdrant search filter matches `tenant_id` only (`memory/src/providers/qdrant.rs:96-106`). Inside one tenant, every caller who may search a layer sees every user's, agent's and project's memories in that layer.
- **No timestamp or caller id on add.** `MemoryAddRequest` has `content`, `layer` and `metadata` only (`cli/src/server/memory_api.rs:47-52`). The manager sets a random UUID and `created_at = now` (`memory/src/manager.rs:486-495`). History cannot be imported with its real dates, and a retried write creates a duplicate.
- **No fact extraction on add.** `memory/src/llm/extractor.rs` extracts graph entities and relations, not durable facts. Nothing calls it: its only reference is the re-export in `memory/src/llm/mod.rs:27`. Raw chat turns stored verbatim would swamp retrieval.
- **No episode outcome.** `POST /sessions/{id}/end` ignores its body and returns `ended: true` (`cli/src/server/sessions.rs:88-107`). A reward is attributed to the episode of the memory that receives it, not the session in which it was given (`memory/src/manager.rs:1242`). Hindsight replay therefore cannot learn from a failed Hermes session.
- **RLM routing ignores `graphMode` and is on by default.** The default comes from `config/src/config.rs:1492-1494` and `AETERNA_FEATURE_RLM` (`cli/src/server/bootstrap.rs:867`). The RLM branch returns before `graph_mode`, `threshold` and zoom-in are applied (`memory/src/manager.rs:694-772`). The RLM path makes LLM calls and has no deadline, so it does not fit a recall call that runs before every model call.
- **Service tokens cannot call the memory API.** Tokens are tenant-bound and carry `memory:*` capabilities (`cli/src/server/service_tokens.rs:52-67`). But `resolve_identity` treats every plug-in bearer as a GitHub login (`cli/src/server/mod.rs:258-262`), and `require_capability` is called only in `tenant_api.rs`. Tokens also expire after at most 24 h (`service_tokens.rs:49`).

## What Changes

**Server prerequisites** (Rust, this repository):

- A Redis-backed **Session-layer provider** with TTL, scoped to one session.
- **Scoped memory identity**: memory requests carry project, agent and session identifiers. The server validates them against the credential and the hierarchy, stamps them on writes, and filters every layer by its owner on search.
- **Add with `occurredAt` and `idempotencyKey`** (MODIFIED `Memory Add Operation`).
- **`POST /api/v1/memory/ingest`**: it stores the raw turn as a Session-layer episode record and extracts durable facts asynchronously, with deterministic ids.
- **Session outcome reward**: `POST /api/v1/sessions/{id}/end` accepts an outcome. Feedback accepts an optional `sessionId` that sets the episode of the reward.
- **Search latency contract**: an explicit `graphMode` or `strategy: "standard"` bypasses RLM, and RLM is off by default (MODIFIED `Complexity-Based Query Routing`). A request `deadlineMs` drops optional stages instead of overrunning.
- **Service tokens for memory clients**: memory routes accept service principals and enforce `memory:*` capabilities. A token can be bound to one user, one agent and a set of projects. The maximum lifetime is configurable. A new `GET /api/v1/auth/principal` returns the caller's scope.
- `GET /api/v1/memory/{id}/neighbors` for the graph-neighbours tool. It is optional: the plug-in hides the tool when the endpoint is absent.

**Plug-in** (`packages/hermes-plugin/`, Python, new): an `aeterna` memory provider implementing Hermes's `MemoryProvider` ABC. It includes hooks, five tools, `config_schema.py`, `cli.py` (`hermes aeterna status|whoami|doctor`) and `plugin.yaml`. It is distributed as a plug-in catalogue entry pinned to a commit of this repository (directory provider), and as a Python distribution exposing a `hermes_agent.memory_providers` entry point for owner-managed installs.

## Capabilities

### New Capabilities
- `hermes-memory-provider`: the plug-in's contract with Hermes and with the Aeterna API.

### Modified Capabilities
- `memory-system`: Session-layer storage, scoped identity, add with occurrence time and idempotency, ingest with fact extraction, session outcome reward, search deadline, RLM routing.
- `user-auth`: scoped service tokens on memory routes, configurable token lifetime, and a caller principal endpoint.

## Impact

- **Server code:** `cli/src/server/{memory_api,sessions,mod,service_tokens,service_token_validator,bootstrap}.rs`; `memory/src/{manager,trajectory}.rs`, `memory/src/providers/{qdrant,redis_session}.rs` (new), `memory/src/ingest/` (new); `storage/migrations/` (token bindings, ingest ledger); `config/src/config.rs` (RLM default).
- **New package:** `packages/hermes-plugin/`, the first Python package in the repository. CI follows `.github/workflows/opencode-plugin-ci.yml`. `version-consistency.yml` is extended. The catalogue entry is a PR to `NousResearch/hermes-agent` adding `plugin-catalog/aeterna.yaml`.
- **Licence:** Hermes Agent is MIT (`LICENSE` on its default branch). Aeterna and the plug-in are Apache-2.0. The plug-in imports Hermes's public interfaces (`agent.memory_provider`, `agent.secret_scope`, `plugins.memory.config_schema`) at run time and vendors no Hermes code. MIT imposes no condition on an Apache-2.0 work that only calls it.
- **Behaviour change for existing clients:** search results within a tenant narrow to the caller's scope. The RLM default flips to off. Both are breaking for clients that rely on today's tenant-wide results, and both ship behind flags with a deprecation note (design D5, D9).
- **Out of scope / follow-ups:** per-scope policy (retention, linking on/off, consolidation settings, graph mode per team or project) is a separate later change. Also out of scope: Hermes `pre_compress_checkpoint_api_version = 2` (durable transcript archiving), TenantAdmin self-service token minting, importing existing Hermes session databases, and Hermes context-engine plug-ins.

## Non-goals

- No named "memory banks" or partitions outside the existing tenant → org → team → project → user → agent (+ session) hierarchy.
- No changes to Hermes core. The plug-in uses public surfaces only (catalogue rule 9).
- No client-side LLM extraction, and no use of Hermes's model credentials.
- No automatic writes from `cron` or `subagent` agent contexts.
