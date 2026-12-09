# Aeterna Agent Integration Guide

How AI agents interact with the Aeterna memory and knowledge framework.

---

## 🔴 HARD CONSTRAINT — Public vs Internal Repository Split

**This repository is a PUBLIC OSS codebase.** A **separate internal repository**
owns everything related to deploying it on internal infrastructure.

Agents MUST respect this split at all times — in code, configuration, commit
messages, PR titles, PR bodies, issue bodies, review comments, filenames,
and inline code comments and docstrings.

### Categories that MUST NOT appear in this public repo

No specific forbidden strings are enumerated here on purpose — listing them
would itself be a leak. The **authoritative list** is maintained in the
internal repo and enforced mechanically by the leak-guard (see below).
Categorically, nothing from any of these classes belongs here:

- Any identifier naming a specific internally operated environment, cluster,
  namespace, tenant, customer, region, or availability zone
- Any internally owned domain, hostname, subdomain, or private DNS zone
- Any internally owned IP range, CIDR block, VPC/subnet identifier, or VPN
  endpoint
- Cloud account identifiers, resource ARNs/URNs, bucket names, database
  identifiers, managed-cluster names
- Secret-management paths, key-management identifiers, IAM role/policy
  identifiers
- GitOps/CD application names, release names, or pipeline identifiers tied
  to specific environments
- Internal ticket/incident identifiers, runbook names, internal URLs to
  wikis/dashboards/observability tools
- Production data of any kind, even if it looks anonymised

### What belongs in the INTERNAL repo instead

- Environment-specific Helm/Kustomize overlays
- IaC (Terraform / Pulumi / CDK) describing real cloud resources
- GitOps application manifests targeting real clusters
- Secret references (SealedSecrets, ExternalSecrets, SOPS-encrypted files)
- Runbooks, playbooks, on-call docs, incident post-mortems
- Anything mentioning a real environment by name

### What IS OK in this public repo

- Generic, environment-agnostic code and configuration
- Sample values files using placeholder hostnames drawn from IANA-reserved
  examples (see RFC 2606 / RFC 5737)
- Abstract wording ("a development environment", "the staging cluster",
  "an internal deployment") — never bound to a specific real target
- Fictional test fixtures that don't resemble anything real

### Before any commit or PR

Agents MUST, before `git commit` / `gh pr create`:

1. Run the leak-guard (see `docs/leak-guard.md`) against the staged diff
   AND the commit message AND any PR/issue body drafted. This checks both
   generic shape-based rules (committed in-repo) and a project-specific
   denylist loaded from outside the repo.
2. If anything matches, stop. Either scrub the draft or move the topic to
   the internal repo. Do NOT commit first and "clean up later" — rewriting
   public history is a partial mitigation, not a fix.

### Remediation if a leak does ship

- PR bodies/titles: `gh pr edit <n> --body-file <scrubbed.md>` (immediate,
  no history rewrite).
- Commit messages on an unmerged branch: `git rebase -i` + reword,
  force-push.
- Commit messages already on `master`: `git filter-branch --msg-filter`
  scoped to the affected range, then `git push --force-with-lease` after
  explicit human approval. This is loud and partial — GitHub retains
  old SHAs via the events/timeline API, and third-party mirrors/archives
  may have already captured the content. Prevention > cure.
- **Credentials** (tokens, keys, passwords, session cookies): history
  rewrites do not erase them from third-party caches. Rotate the credential
  at its source system immediately; clean up the repo as a secondary step.

### Code comments and docstrings

Inline comments and doc strings are part of the public surface and subject
to every rule above. No "note to self" references to internal systems in
source files.

See `docs/leak-guard.md` for the enforcement mechanism (CI + local hook).

---

## MCP Tools

Aeterna exposes tools via the Model Context Protocol (MCP), defined in `tools/src/server.rs` and implemented across `tools/src/`. Tools are registered in the `ToolRegistry` and served over HTTP at `/mcp/*`.

### Memory Tools

| Tool                          | Cedar Action   | Description                                    |
| ----------------------------- | -------------- | ---------------------------------------------- |
| `memory_add`                  | AddMemory      | Store a new memory entry with embedding        |
| `memory_search`               | SearchMemory   | Semantic search across memory layers           |
| `memory_delete`               | DeleteMemory   | Remove a memory entry                          |
| `memory_feedback`             | FeedbackMemory | Provide relevance feedback on search results   |
| `memory_optimize`             | OptimizeMemory | Trigger memory optimization (dedup, promotion) |
| `memory_reason`               | ReasonMemory   | R1-style reflective reasoning over memories    |
| `memory_close`                | CloseMemory    | Close a working memory session                 |
| `aeterna_memory_promote`      | AddMemory      | Promote memory to a higher layer               |
| `aeterna_memory_auto_promote` | OptimizeMemory | Auto-promote based on importance scoring       |

### Knowledge Tools

| Tool                       | Cedar Action     | Description                          |
| -------------------------- | ---------------- | ------------------------------------ |
| `knowledge_query`          | QueryKnowledge   | Search knowledge entries             |
| `knowledge_get`            | QueryKnowledge   | Retrieve a specific knowledge entry  |
| `knowledge_list`           | QueryKnowledge   | List knowledge entries with filters  |
| `knowledge_propose`        | ProposeKnowledge | Submit a knowledge proposal          |
| `knowledge_promote`        | PromoteKnowledge | Promote knowledge through governance |
| `knowledge_approve`        | ApproveKnowledge | Approve a pending knowledge proposal |
| `knowledge_reject`         | RejectKnowledge  | Reject a pending knowledge proposal  |
| `knowledge_link`           | ModifyKnowledge  | Link knowledge entries together      |
| `knowledge_review_pending` | QueryKnowledge   | List pending proposals for review    |

### Graph Tools

| Tool                    | Cedar Action | Description                               |
| ----------------------- | ------------ | ----------------------------------------- |
| `graph_query`           | QueryGraph   | Query the memory relationship graph       |
| `graph_neighbors`       | QueryGraph   | Find neighbors of a graph node            |
| `graph_path`            | QueryGraph   | Find shortest path between nodes          |
| `graph_link`            | ModifyGraph  | Create a relationship between nodes       |
| `graph_unlink`          | ModifyGraph  | Remove a relationship                     |
| `graph_traverse`        | QueryGraph   | Traverse the graph from a starting node   |
| `graph_find_path`       | QueryGraph   | Find paths with constraints               |
| `graph_violations`      | QueryGraph   | Detect constraint violations in the graph |
| `graph_implementations` | QueryGraph   | Find implementation nodes                 |

### Governance Tools

| Tool                        | Description                    |
| --------------------------- | ------------------------------ |
| `governance_request_create` | Create a governance request    |
| `governance_request_get`    | Get governance request details |
| `governance_request_list`   | List governance requests       |
| `governance_approve`        | Approve a governance request   |
| `governance_reject`         | Reject a governance request    |
| `governance_configure`      | Configure governance settings  |
| `governance_config_get`     | Get governance configuration   |
| `governance_role_assign`    | Assign a governance role       |
| `governance_role_revoke`    | Revoke a governance role       |
| `governance_role_list`      | List governance roles          |
| `governance_audit_list`     | List audit events              |

### Sync and Context Tools

| Tool                          | Description                                  |
| ----------------------------- | -------------------------------------------- |
| `sync_now`                    | Trigger immediate memory-knowledge sync      |
| `sync_status`                 | Check sync status                            |
| `resolve_federation_conflict` | Resolve conflicts during sync                |
| `context_assemble`            | Assemble context from multiple memory layers |
| `hindsight_query`             | Query past decisions and reasoning           |
| `meta_loop_status`            | Check meta-reasoning loop status             |
| `note_capture`                | Capture a note for later processing          |

### Tool Interface

All tools implement the `Tool` trait (`tools/src/tools.rs`):

```rust
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn input_schema(&self) -> Value;       // JSON Schema
    async fn call(&self, params: Value) -> Result<Value, Box<dyn Error + Send + Sync>>;
}
```

Tools are registered in the `ToolRegistry` which provides:

- JSON Schema validation of inputs
- Policy-backend check before execution (an extra layer; tools that change
  roles, units, policies or knowledge also check the caller's stored roles)
- Timeout enforcement
- Error classification (InvalidInput, NotFound, ProviderError, RateLimited, InternalError)

---

## A2A Protocol

Aeterna supports agent-to-agent communication via the A2A protocol, implemented in the `agent-a2a/` crate using the Radkit SDK.

### Architecture

- **Route**: `/a2a/*` on the Aeterna server
- **SDK**: `radkit = "0.0.4"` with `a2a-types = "0.1"`
- **Auth**: Separate `A2aAuthState` for agent authentication

### Capabilities

- **Agent cards**: Agents can discover each other's capabilities
- **Task lifecycle**: Create, update, and complete tasks across agents
- **Message passing**: Structured message exchange between agents

### Configuration

The `A2aConfig` is initialized during server bootstrap and shared via `AppState`. Agent-to-agent routes are mounted at `/a2a/*` with their own authentication layer separate from the user-facing JWT auth.

---

## OpenCode Plugin

Published as `@aeterna-org/opencode-plugin`, this provides the primary integration point for OpenCode-based AI agents.

### Features

- **MCP tools**: All 11+ core tools available via MCP transport
- **Hooks**: Lifecycle hooks for session start/end, memory capture
- **Context injection**: Automatic context assembly from memory layers
- **Session management**: WebSocket-based real-time sync

### Plugin Auth Flow

1. Plugin initiates GitHub OAuth via `POST /api/v1/auth/plugin/bootstrap`
2. User authenticates with GitHub
3. Server issues JWT (access + refresh tokens)
4. Plugin includes JWT in all subsequent MCP requests
5. Tokens refresh automatically via `POST /api/v1/auth/plugin/refresh`

---

## Agent Memory Hierarchy

Agents interact with a 7-layer memory system that spans from volatile agent-local context to durable tenant-wide knowledge.

### Layers (lowest to highest precedence)

```
Agent (1)    -- Volatile, per-agent working context
User (2)     -- Per-user preferences, history
Session (3)  -- Session-scoped working memory
Project (4)  -- Project-level shared knowledge
Team (5)     -- Team-wide conventions
Org (6)      -- Organization policies
Tenant (7)   -- Tenant-wide standards
```

### Promotion Rules

Memories can be promoted from lower layers to higher layers through:

1. **Manual promotion**: Via `aeterna_memory_promote` tool with governance approval
2. **Auto-promotion**: Via `aeterna_memory_auto_promote` based on importance scoring
3. **Governance gates**: Promotions to Team/Org/Tenant layers require approval from users with appropriate roles

### Importance Scoring

The `memory_optimize` tool triggers importance scoring that considers:

- Access frequency
- Relevance feedback (from `memory_feedback`)
- Age decay
- Cross-reference count (graph degree)

### Per-Tenant Embedding

Each tenant can configure its own embedding provider. When an agent stores or searches memory, the `TenantProviderRegistry` resolves the correct embedding service:

1. Check tenant config for `embedding_provider` / `embedding_model` / `embedding_api_key`
2. If configured, use tenant-specific provider (OpenAI, Google Vertex, AWS Bedrock)
3. Otherwise fall back to platform default

---

## ReplicaSet-Aware Agent Design

Aeterna runs as a Kubernetes ReplicaSet. Agents connecting via MCP or A2A must account for:

- **Request routing is non-sticky** -- consecutive requests from the same agent may hit different replicas. Do not assume in-process state persists between requests.
- **Memory operations are immediately consistent** -- writes to PostgreSQL/Qdrant are visible to all replicas immediately.
- **Cache staleness window** -- provider registry and quota caches have TTL (1h and 5min respectively). A config change may take up to TTL to propagate to all replicas.
- **Export/import jobs** -- job state is stored in the Postgres `backup_jobs` table, so polling from any replica works. Archives (exports and uploaded imports) live in the S3 backup bucket, never on a replica's disk; downloads are served from S3.
- **WebSocket connections are per-replica** -- if a replica restarts, WebSocket clients must reconnect (potentially to a different replica).

---

## Integration Patterns

### LangChain Adapter

The `adapters/src/langchain.rs` module provides a LangChain-compatible interface:

- Memory backend adapter for LangChain's memory abstraction
- Tool wrappers for LangChain's tool interface
- Chain-of-thought integration with the reasoning engine

### OpenCode Adapter

The `adapters/src/opencode.rs` module provides:

- Plugin configuration and lifecycle management
- Hook registration for memory capture
- Context window optimization via CCA (Context Compression Architecture)

### Custom Agent Integration via MCP

Any agent that speaks MCP can connect to Aeterna:

1. Connect to `/mcp/*` endpoint with a valid JWT
2. List available tools via MCP tool listing
3. Call tools with JSON parameters matching the tool's input schema
4. Handle responses (success with JSON result, or error with classification)

### Custom Agent Integration via REST API

Agents can also use the REST API directly:

1. Authenticate via GitHub OAuth to obtain JWT
2. Set `X-Tenant-ID` and Authorization headers on all requests
3. Use `/api/v1/memories/*` for memory operations
4. Use `/api/v1/knowledge/*` for knowledge queries
5. Use `/api/v1/governance/*` for governance operations

---

## Authorization for Agents

Privileged operations are authorised in code on the roles the server has
stored for the caller (`mk_core::authz::Caller`), never on roles the caller
claims in a header or payload, and never on the policy engine alone:

- Role grants and revokes, unit creation, policy changes, governance
  configuration, audit reads, tenant administration and backups need
  TenantAdmin of the tenant (PlatformAdmin only from an instance-scope row)
  or Admin on the unit or one of its ancestors, as the operation requires.
- Knowledge curation (create, update, delete, approve, reject) needs a role
  at or above the item's layer: TenantAdmin for every layer, Architect for
  Org/Team/Project, TechLead for Team/Project, Developer for Project; Viewer
  and Agent curate nothing.
- Memories are scoped to their owner and unit.

The policy backend (`AETERNA_AUTH_BACKEND`: Cedar by default, or Permit) is
an additional layer: each tool name maps to an action (e.g. `memory_add` ->
`AddMemory`) that the backend may deny, but an allow from it never grants
anything the code check refuses.

Agents with the `Agent` role have a restricted permission set focused on memory and knowledge read/write operations. Governance and admin operations require higher roles.

---

## OpenSpec Workflow for Contributors

For AI coding assistants contributing to Aeterna, see the OpenSpec workflow below. All non-trivial changes require a validated proposal before implementation.

### Quick Reference

```bash
openspec list              # Active changes
openspec list --specs      # Existing capabilities
openspec show <change>     # View details
openspec validate <change> --strict  # Validate
openspec archive <change-id> --yes   # Archive after deployment
```

### Three-Stage Workflow

1. **Create**: Proposal + tasks + delta specs in `openspec/changes/<change-id>/`
2. **Implement**: Follow tasks.md sequentially, TDD with 80% coverage minimum
3. **Archive**: Move to `changes/archive/` after deployment

See `openspec/` directory and the OpenSpec CLI for full workflow documentation.

---

## RLS Enforcement (issue #58)

Row-Level Security is authoritative tenant isolation at runtime, not a paper artifact. Every query against an RLS-protected table flows through one of two helpers on `PostgresBackend`:

- **`with_tenant_context(&ctx, |tx| …)`** — the default. Opens a transaction on the tenant pool (`aeterna_app`, NOBYPASSRLS), issues `SET LOCAL app.tenant_id = $1`, runs the body, commits. Every tenant-scoped handler MUST use this helper.
- **`with_admin_context(&ctx, action, |tx| …)`** — narrow. Opens a transaction on the admin pool (`aeterna_admin`, BYPASSRLS), runs the body, writes an `admin_scope = TRUE` audit row, commits. Used ONLY for PlatformAdmin cross-tenant endpoints (`?tenant=*`), scheduled cross-tenant jobs, and the migration runner.

### Rules

1. **Direct pool access is forbidden.** `backend.pool()` and `backend.admin_pool()` MUST NOT be used outside the two helpers. `cli/tests/admin_pool_access_lint.rs` + `storage/tests/admin_pool_access_lint.rs` enforce this (warn-level today; deny-level once Bundle A.3 Wave 6 lands).
2. **`WHERE tenant_id = ?` stays.** The explicit app-layer tenant filter is required defense in depth on top of RLS. RLS is the floor; the `WHERE` clause is the ceiling. Any query where they disagree is a bug surfaced by `storage/tests/rls_enforcement_test.rs`.
3. **Scheduled jobs pick explicitly.** Scheduled cross-tenant work uses `with_admin_context(&TenantContext::system_ctx(), …)`. Scheduled per-tenant work enumerates tenants via admin, then dispatches each tenant through `with_tenant_context(&TenantContext::from_scheduled_job(id, job), …)`.

See `openspec/changes/decide-rls-enforcement-model/design.md` for the full rationale.

---

## Graph Storage: Event-Sourced WAL Coordination

Phase 2 of `optimize-duckdb-graph-store` adds event-sourced write coordination across pods.

### Feature Flags

| Flag                                     | Default | Description                                               |
| ---------------------------------------- | ------- | --------------------------------------------------------- |
| `providers.graph.event_sourcing_enabled` | `true`  | Dual-write mutations to Postgres event log + local DuckDB |
| `providers.graph.retrieval.default_mode` | `anchor_intersection` | Default graph re-ranking mode for memory search (`off`, `fixed_depth`, `anchor_intersection`, `ppr`) |
| `providers.graph.linker.enabled` | `false` | Run the write-time memory linker worker |
| `providers.graph.linker.require_event_sourcing` | `true` | Linker worker refuses to start unless event sourcing is enabled |

### Metrics (Prometheus)

| Metric                      | Type      | Description                       |
| --------------------------- | --------- | --------------------------------- |
| `graph_nodes_total`         | Gauge     | Total live nodes per tenant       |
| `graph_edges_total`         | Gauge     | Total live edges per tenant       |
| `graph_traversal_depth`     | Histogram | Traversal depth per query         |
| `graph_duckdb_lock_wait_ms` | Histogram | Writer lock acquisition latency   |
| `graph_partition_load_ms`   | Histogram | Cold-start partition load latency |
| `graph_snapshot_bytes`      | Histogram | Bytes written in snapshot uploads |
| `graph_ppr_latency_ms` | Histogram | PPR latency by `phase` (`load`, `iterate`, `total`) |
| `graph_ppr_subgraph_nodes` | Histogram | Nodes in the loaded PPR subgraph |
| `graph_ppr_subgraph_edges` | Histogram | Edges in the loaded PPR subgraph |
| `graph_ppr_truncated_total` | Counter | Subgraph loads truncated by the bounds |
| `graph_ppr_fallbacks_total` | Counter | Fallbacks to vector-only results, by `reason` (`timeout`, `error`, `no_seeds`) |
| `graph_ppr_iterations` | Histogram | Power-iteration rounds per query |
| `graph_linker_jobs_total` | Counter | Linker job outcomes by `outcome` (`linked`, `skipped`, `deferred`, `failed`, `dead`) |
| `graph_linker_queue_depth` | Gauge | Pending link jobs (sampled every 30 s under the lifecycle lock) |
| `graph_linker_job_latency_ms` | Histogram | Linker job latency |
| `graph_linker_edges_written_total` | Counter | Edges written by the linker, by `relation` |
| `graph_linker_invalidations_total` | Counter | Edges invalidated by the linker |
| `graph_linker_rejected_links_total` | Counter | Proposed links dropped, by `reason` (`unknown_target`, `bad_relation`, `low_confidence`, `over_cap`, `parse`) |
| `graph_linker_budget_exhausted_total` | Counter | Linker LLM budget refusals |
| `graph_linker_enqueue_failures_total` | Counter | Failed link-job enqueues from `add` |
| `graph_linker_worker_enabled` | Gauge | `1` when the linker worker runs on this pod, `0` when it refused to start |
| `graph_projector_apply_skipped_total` | Counter | Events skipped by the projector, by `reason` (`stale_seq`, `unknown_kind`, `tenant_mismatch`, `malformed`, `apply_error`, `invalid_relation`) |
| `lifecycle_task_skipped_total` | Counter | Lock-required task ticks that did not run, by `task` and `reason` (`no_lock`, `held_elsewhere`, `lock_error`) |
| `lifecycle_task_duration_seconds` | Histogram | Wall time of a lock-required task body, by `task` |
| `lifecycle_task_deadline_hit_total` | Counter | Task runs stopped by the job deadline, by `task` |
| `consolidation_items_total` | Counter | Consolidation items by `job` and `outcome` (`done`, `skipped`, `failed`, `already_handled`) |
| `consolidation_budget_exhausted_total` | Counter | Consolidation items stopped by the LLM budget, by `job` |
| `consolidation_proposals_total` | Counter | Reward proposals by `outcome` (`proposed`, `no_provider`, `provider_error`) |
| `memory_compaction_sources_hidden_total` | Counter | Source memories marked as compacted |
| `memory_zoom_in_total` | Counter | Zoom-in results by `outcome` (`expanded`, `kept_summary`, `timeout`, `error`) |
| `memory_zoom_in_latency_ms` | Histogram | Zoom-in latency |
| `memory_trajectory_record_failures_total` | Counter | Trajectory writes that failed (the user operation still succeeds) |

### Key Modules

| Module                     | Purpose                                                       |
| -------------------------- | ------------------------------------------------------------- |
| `storage::graph_event_log` | Postgres event log: `append()`, `tail()`, `head_seq()`        |
| `storage::graph_projector` | Per-tenant tokio task that tails events and applies to DuckDB |
| `storage::graph_verify`    | SHA-256 digest computation for divergence detection           |

### Server Endpoints

| Endpoint                        | Method | Auth          | Description                                                       |
| ------------------------------- | ------ | ------------- | ----------------------------------------------------------------- |
| `/api/v1/internal/graph/digest` | GET    | PlatformAdmin | Returns SHA-256 digest of a tenant's graph state (`?tenant_id=X`) |

### Cron Jobs

| Job                        | Schedule | Description                                                                                                                               |
| -------------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `verify_graph_consistency` | Hourly   | Iterates all active tenants, computes SHA-256 digests via `graph_verify`, emits `graph_consistency_divergences_total` counter on mismatch |

### Environment Variables

| Variable                    | Default | Description                     |
| --------------------------- | ------- | ------------------------------- |
| `GR_EVENT_SOURCING_ENABLED` | `false` | Enable event-sourced dual-write |
| `GR_PROJECTOR_POLL_INTERVAL_MS` | `500` | Per-tenant graph projector poll interval (10 to 60000) |
| `GR_RETRIEVAL_DEFAULT_MODE` | `anchor_intersection` | Default graph retrieval mode (`off`, `fixed_depth`, `anchor_intersection`, `ppr`) |
| `GR_PPR_ANCHORS` | `10` | Vector hits used as graph seeds (max 50) |
| `GR_PPR_MAX_HOPS` | `3` | Subgraph hop bound (max 4) |
| `GR_PPR_MAX_NODES` | `5000` | Subgraph node bound (max 20000) |
| `GR_PPR_MAX_EDGES` | `50000` | Subgraph edge bound (max 200000) |
| `GR_PPR_DAMPING` | `0.5` | PPR damping (0.05 to 0.95) |
| `GR_PPR_MAX_ITERATIONS` | `30` | PPR iteration cap (max 100) |
| `GR_PPR_TOLERANCE` | `1e-6` | PPR L1 convergence tolerance |
| `GR_PPR_TIMEOUT_MS` | `80` | Time bound for subgraph load and iteration |
| `GR_PPR_FUSION_LAMBDA` | `0.5` | Weight of the graph score in fusion (0 to 1) |
| `GR_PPR_SUPERSEDED_PENALTY` | `0.3` | Score multiplier for superseded memories |
| `GR_LINKER_ENABLED` | `false` | Enable the write-time linker worker |
| `GR_LINKER_REQUIRE_EVENT_SOURCING` | `true` | Linker refuses to start without event sourcing |
| `GR_LINKER_TOP_K` | `8` | Neighbours offered to the LLM per memory |
| `GR_LINKER_MIN_SIMILARITY` | `0.55` | Neighbour similarity floor |
| `GR_LINKER_MIN_CONFIDENCE` | `0.6` | Confidence floor for proposed links |
| `GR_LINKER_MAX_EDGES_PER_MEMORY` | `5` | Links kept per memory |
| `GR_LINKER_LLM_CALLS_PER_HOUR` | `120` | Linker LLM budget per tenant per hour |
| `GR_LINKER_MAX_ATTEMPTS` | `5` | Attempts before a link job is dead |
| `GR_LINKER_LEASE_SECS` | `120` | Link job lease length |
| `GR_LINKER_POLL_INTERVAL_MS` | `1000` | Worker poll interval |
| `GR_LINKER_CONCURRENCY` | `2` | Link jobs per pod at once |
| `GR_LINKER_MAX_INFLIGHT_PER_TENANT` | `2` | Leased link jobs per tenant |
| `GR_LINKER_BARRIER_TIMEOUT_MS` | `2000` | Projector barrier wait before a job is deferred |
| `AETERNA_LLM_PROVIDER` | `none` | Platform LLM provider: `openai`, `google`, `bedrock`, `anthropic` (alias `claude`), `none` |
| `AETERNA_EMBEDDING_PROVIDER` | value of `AETERNA_LLM_PROVIDER` | Platform embedding provider: `openai`, `google`, `bedrock`, `none`; required when the LLM provider is `anthropic` |
| `ANTHROPIC_API_KEY` | (none) | API key of the `anthropic` LLM provider (secret) |
| `AETERNA_ANTHROPIC_MODEL` | `claude-haiku-5-5` | Model of the `anthropic` LLM provider |
| `AETERNA_ANTHROPIC_MAX_TOKENS` | `4096` | `max_tokens` per Anthropic call (thinking counts toward it) |
| `AETERNA_ANTHROPIC_EFFORT` | `low` | `output_config.effort` of Anthropic calls; empty = model default |
| `AETERNA_ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | Anthropic API base URL override (gateways, test stubs) |
| `AETERNA_OPENAI_EMBEDDING_DIMENSION` | table by model, else `1536` | Vector size of an OpenAI-compatible embedding endpoint (e.g. `384` for `BAAI/bge-small-en-v1.5`) |
| `AETERNA_BENCH_SERVER_URL` | `http://127.0.0.1:8080` | `aeterna-bench`: base URL of the server under test (`docs/benchmarks/memory-value.md`) |
| `AETERNA_BENCH_METRICS_URL` | (none) | `aeterna-bench`: server Prometheus endpoint; needed for server cost accounting and `graph_ppr_consolidated` |
| `AETERNA_BENCH_ADMIN_LOGIN` | `bench-admin` | `aeterna-bench`: login of the bootstrapped platform admin used to create tenants |
| `AETERNA_BENCH_ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | `aeterna-bench`: answer/judge API base URL override (test stubs) |
| `AETERNA_CONSOLIDATION_ENABLED` | `false` | Master switch for the consolidation job schedules |
| `AETERNA_CONSOLIDATION_DEADLINE_FRACTION` | `0.8` | Share of the interval a consolidation run may use |
| `AETERNA_CONSOLIDATION_LEASE_SECS` | `600` | Consolidation ledger lease length |
| `AETERNA_HINDSIGHT_REPLAY_ENABLED` | `true` | Enable `hindsight_replay` |
| `AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS` | `3600` | Replay job interval |
| `AETERNA_HINDSIGHT_REPLAY_EPISODE_IDLE_SECS` | `1800` | Idle time before an episode counts as closed |
| `AETERNA_HINDSIGHT_REPLAY_LOOKBACK_SECS` | `604800` | How far back replay reads episodes |
| `AETERNA_HINDSIGHT_REPLAY_MIN_NEGATIVE` | `2` | Negative rewards that mark an episode failed |
| `AETERNA_HINDSIGHT_REPLAY_MAX_REWARD_SUM` | `-0.5` | Reward sum at or below which an episode counts as failed |
| `AETERNA_HINDSIGHT_REPLAY_LLM_CALLS_PER_HOUR` | `20` | Replay LLM budget per tenant per hour |
| `AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS` | `3600` | Window for agent and user episode ids |
| `AETERNA_TRAJECTORY_RETENTION_DAYS` | `90` | Trajectory event retention |
| `AETERNA_COMPACTION_ENABLED` | `true` | Enable `memory_compaction` |
| `AETERNA_COMPACTION_INTERVAL_SECS` | `86400` | Compaction job interval |
| `AETERNA_COMPACTION_MIN_AGE_SECS` | `604800` | Minimum age of a compaction candidate |
| `AETERNA_COMPACTION_MAX_IMPORTANCE` | `0.5` | Importance below which a memory is a candidate |
| `AETERNA_COMPACTION_SIMILARITY` | `0.85` | Neighbour similarity threshold for clusters |
| `AETERNA_COMPACTION_MIN_CLUSTER` | `3` | Minimum cluster size |
| `AETERNA_COMPACTION_MAX_CLUSTER` | `20` | Maximum cluster size |
| `AETERNA_COMPACTION_MAX_CLUSTERS_PER_TENANT` | `50` | Clusters processed per tenant per run |
| `AETERNA_COMPACTION_LLM_CALLS_PER_HOUR` | `30` | Compaction LLM budget per tenant per hour |
| `AETERNA_ZOOM_IN_THRESHOLD` | `0.6` | Summary score below which zoom-in runs |
| `AETERNA_ZOOM_IN_MAX_SOURCES` | `10` | Sources fetched per zoom-in |
| `AETERNA_ZOOM_IN_TIMEOUT_MS` | `50` | Zoom-in time bound |
| `AETERNA_REWARD_PROPOSAL_ENABLED` | `true` | Enable `reward_proposal_drafting` |
| `AETERNA_REWARD_PROPOSAL_INTERVAL_SECS` | `21600` | Reward proposal job interval |
| `AETERNA_REWARD_PROPOSAL_MIN_IMPORTANCE` | `0.85` | Minimum importance for a proposal candidate |
| `AETERNA_REWARD_PROPOSAL_MIN_POSITIVE` | `3` | Positive rewards required for a proposal candidate |
| `AETERNA_REWARD_PROPOSAL_LOOKBACK_SECS` | `2592000` | Reward lookback for proposal candidates |
| `AETERNA_REWARD_PROPOSAL_MAX_PER_TENANT` | `20` | Proposal candidates per tenant per run |
| `AETERNA_REWARD_PROPOSAL_BASE_BRANCH` | `main` | Branch the proposal pull requests target |
