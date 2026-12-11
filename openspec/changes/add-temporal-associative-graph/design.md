## Context

Facts below were read from the code at the time of writing. Items marked *(inferred)* were not verified by execution.

- `memory_edges` DDL is in `DuckDbGraphStore::initialize_schema` (`storage/src/graph_duckdb.rs`): id, source_id, target_id, relation, properties, tenant_id, weight, created_at, seq, deleted_at. `SCHEMA_VERSION = 1`. `get_migrations()` holds a single empty v1 migration.
- The write path for `GraphStore::add_edge` checks referential integrity locally, appends `{id, source_id, target_id, relation, properties, tenant_id}` to `graph_events` when `event_log` is `Some`, then upserts locally with a **pod-local** `next_mutation_seq`, not the log seq.
- `GraphProjector::apply_event` uses `INSERT OR IGNORE` for `add_node`/`add_edge` and `CURRENT_TIMESTAMP` for soft deletes.
- `graph_verify::compute_digest` hashes the node fields (id, label, properties) and the edge fields (id, source, target, relation, properties) where `deleted_at IS NULL`.
- `cli/src/server/bootstrap.rs::create_graph_store` never calls `enable_event_sourcing`. Today every pod writes only to its own DuckDB.
- No production caller of `add_edge`, `add_node`, `find_related`, `shortest_path` or `detect_communities` exists outside `graph_duckdb.rs`.
- `MemoryManager::add` (`memory/src/manager.rs`) embeds the content, calls `provider.add`, and records an in-process trajectory. It does not create a graph node.
- The search hit score is exposed as `metadata["score"]` by `memory/src/providers/qdrant.rs`.
- DuckDB is `duckdb = 1.3` (bundled). The config default `GR_DATABASE_PATH=:memory:` disables the reader pool.

## Goals / Non-Goals

**Goals:** valid-time history on memory edges; typed relations that retrieval can weight; ranked multi-hop retrieval inside the 200 ms semantic-search budget; a linker that creates the first real memory-to-memory edges, correct with 3 replicas; a measurable quality gate.

**Non-goals:** valid time on nodes; bi-temporal support for the code-intelligence graph or the Postgres graph; exact transaction-time "as of" queries beyond the soft-delete retention window (`cleanup_deleted` hard-deletes rows, so transaction-time history is only as long as that retention); LLM fine-tuning.

## Decisions

### D1. Edge-store scope
Only `memory_edges` changes; the proposal's scope table lists the rest. Rejected alternative: merging the three edge stores now. The code-intelligence graph has a different domain (`EdgeType` for code, confidence decay) and a different write path (direct MCP tool writes). Merging them would double the size of this change and couple it to a still-open replication question. A follow-up proposal should handle it.

### D2. Bi-temporal model

| Column | Axis | Meaning |
| --- | --- | --- |
| `created_at` | transaction | When this store learned about the edge (set by the writer and carried in the event). |
| `deleted_at` | transaction | When this store retracted the edge (an error correction or a GDPR delete). |
| `valid_from` | valid | When the relationship became true in the world. Defaults to `created_at`. |
| `invalid_at` | valid | When the relationship stopped being true. `NULL` means it is still valid. |
| `invalidated_by` | valid | Id of the edge (typically a `supersedes` edge) or job that caused the invalidation. |

The visibility predicate for a `TemporalFilter { valid_at: V, known_at: K }` is:

```sql
e.valid_from <= V AND (e.invalid_at IS NULL OR e.invalid_at > V)
AND e.created_at <= K AND (e.deleted_at IS NULL OR e.deleted_at > K)
```

`TemporalFilter::current()` uses `V = K = now()`. Readers of the current state may use the cheaper equivalent `deleted_at IS NULL AND (invalid_at IS NULL OR invalid_at > now())`; a unit test must show both forms agree. Superseding never deletes. It sets `invalid_at` and keeps the row for as-of queries. `cleanup_deleted` keeps purging only on `deleted_at`, so invalidated edges are never purged by retention.

Rejected alternatives:
- **Versioned edge rows (new row per change, `valid_to` on the old row).** This adds row-identity churn to the event log and to the digest, and deterministic edge ids (D7) would no longer identify a relationship.
- **Valid time in `properties` JSON.** It cannot be indexed, and replication and digest coverage would be invisible.

### D3. DuckDB DDL and migration v2
New shape, used by `initialize_schema` for fresh databases:

```sql
CREATE TABLE IF NOT EXISTS memory_edges (
    id VARCHAR PRIMARY KEY,
    source_id VARCHAR NOT NULL,
    target_id VARCHAR NOT NULL,
    relation VARCHAR NOT NULL,           -- canonical EdgeRelation string (D4)
    properties VARCHAR,
    tenant_id VARCHAR NOT NULL,
    weight DOUBLE NOT NULL DEFAULT 1.0,
    created_at TIMESTAMP NOT NULL DEFAULT (now()),
    valid_from TIMESTAMP NOT NULL DEFAULT (now()),
    invalid_at TIMESTAMP,
    invalidated_by VARCHAR,
    seq BIGINT NOT NULL DEFAULT 0,
    deleted_at TIMESTAMP
);
-- existing: idx_edges_tenant_source, idx_edges_tenant_target, idx_edges_tenant_deleted,
--           idx_edges_source_lookup, idx_edges_target_lookup
CREATE INDEX IF NOT EXISTS idx_edges_tenant_relation ON memory_edges(tenant_id, relation);
CREATE INDEX IF NOT EXISTS idx_edges_tenant_invalid ON memory_edges(tenant_id, invalid_at);
```

Migration v2 (`SCHEMA_VERSION = 2`, appended to `get_migrations()`) runs only when `information_schema.columns` shows that `memory_edges.valid_from` is missing. It **rebuilds** the table rather than running `ALTER TABLE ADD COLUMN`. *(Inferred:* DuckDB rejects `ALTER` on a table with dependent indexes; the rebuild avoids that dependency error. The implementer confirms this with the v1-file upgrade test.)

```sql
CREATE TABLE memory_edges_v2 (... new shape ...);
INSERT INTO memory_edges_v2 (id, source_id, target_id, relation, properties, tenant_id, weight,
                             created_at, valid_from, invalid_at, invalidated_by, seq, deleted_at)
SELECT id, source_id, target_id, <normalize(relation)>, <properties with legacy_relation>, tenant_id,
       COALESCE(weight, 1.0), COALESCE(created_at, now()), COALESCE(created_at, now()),
       NULL, NULL, seq, deleted_at
FROM memory_edges;
DROP INDEX ...;   -- each existing memory_edges index
DROP TABLE memory_edges;
ALTER TABLE memory_edges_v2 RENAME TO memory_edges;
CREATE INDEX ...; -- full index set above
```

Relation normalisation runs in Rust, not SQL. The migration first reads `SELECT DISTINCT relation FROM memory_edges`, maps each value with `EdgeRelation::parse_lenient`, and applies the mapping with a `CASE`. If the lenient parse falls back to `related_to`, the original string is kept in `properties.legacy_relation`. `memory_nodes` is unchanged. Its existing `memory_id` column becomes populated (D6).

### D4. Typed relations: closed enum with a validated escape hatch
Defined in `storage/src/graph.rs`. This is the single source; the CLI list in `cli/src/commands/knowledge.rs` is replaced by `EdgeRelation::CANONICAL`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum EdgeRelation {
    RelatedTo,      // "related_to"
    References,     // "references"
    DependsOn,      // "depends_on"
    PromotesTo,     // "promotes_to"
    Supersedes,     // "supersedes"      source (newer) supersedes target (older)
    Specializes,    // "specializes"     source is a special case of target
    ConflictsWith,  // "conflicts_with"  symmetric
    CausedBy,       // "caused_by"       source was caused by target
    Custom(CustomRelation),
}
/// `^[a-z][a-z0-9_]{0,63}$`, must not equal a canonical name or alias.
pub struct CustomRelation(String);

impl EdgeRelation {
    pub const CANONICAL: [&'static str; 8] = [...];
    /// Strict: canonical names, aliases, and valid custom names. Rejects everything else.
    pub fn parse(s: &str) -> Result<ParsedRelation, RelationError>;
    /// Lenient (migration + projector replay of pre-v2 events): lowercases, maps known legacy
    /// spellings ("relates_to" -> related_to, "RELATED_TO" -> related_to), and returns
    /// `RelatedTo` with `legacy = Some(original)` for anything else.
    pub fn parse_lenient(s: &str) -> ParsedRelation;
    pub fn is_symmetric(&self) -> bool; // ConflictsWith, RelatedTo
}
pub struct ParsedRelation { pub relation: EdgeRelation, pub swap_endpoints: bool, pub legacy: Option<String> }
```

Input aliases, normalised at the write boundary: `contradicts` → `ConflictsWith`; `generalizes(A, B)` → `Specializes(B, A)` (`swap_endpoints = true`); `relates_to` → `RelatedTo`. Storage, events and the digest only ever see canonical strings.

Rejected alternatives:
- **Free strings validated against a list.** Retrieval weighting and linker validation would repeat string matching everywhere, and nothing would stop a third vocabulary from appearing.
- **A pure closed enum with no `Custom`.** Integrators (entity extraction, adapters) would lose the ability to record domain relations; `Custom` keeps that ability without polluting the semantics of the canonical set.
- **Keeping `contradicts`/`generalizes` as separate variants.** That would give two names for one relation next to the existing CLI vocabulary, which is exactly the drift this decision removes.

DuckDB has no `ALTER TABLE ADD CONSTRAINT`, so the column is not `CHECK`-constrained. Validation happens in Rust at three points: the trait write methods, the projector (lenient), and the migration.

### D5. Trait and struct changes (`storage/src/graph.rs`)

```rust
pub struct GraphNode {
    pub id: String, pub label: String, pub properties: Value, pub tenant_id: String,
    pub memory_id: Option<String>,                // NEW
}
pub struct GraphEdge {
    pub id: String, pub source_id: String, pub target_id: String,
    pub relation: EdgeRelation,                   // CHANGED from String
    pub properties: Value, pub tenant_id: String,
    pub weight: f64,                              // NEW, default 1.0, must be finite and in [0, 1e6]
    pub valid_from: Option<DateTime<Utc>>,        // NEW, None => writer's now()
    pub invalid_at: Option<DateTime<Utc>>,        // NEW, read-only on add (must be None on add)
}
impl GraphEdge { pub fn new(id, source_id, target_id, relation: EdgeRelation, tenant_id) -> Self; }

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemporalFilter { pub valid_at: DateTime<Utc>, pub known_at: DateTime<Utc> }
impl TemporalFilter { pub fn current() -> Self; pub fn as_of(valid_at: DateTime<Utc>) -> Self; }

pub struct EdgeInvalidation {
    pub edge_ids: Vec<String>,           // 1..=500
    pub invalid_at: DateTime<Utc>,
    pub invalidated_by: Option<String>,
}

pub struct SubgraphBounds { pub max_hops: u8, pub max_nodes: usize, pub max_edges: usize }
pub struct Subgraph {
    pub node_ids: Vec<String>,                      // index = dense id, sorted lexicographically
    pub edges: Vec<SubgraphEdge>,                   // sorted by (src, dst, relation)
    pub truncated: bool,
}
pub struct SubgraphEdge { pub src: u32, pub dst: u32, pub relation: EdgeRelation, pub weight: f64 }

#[async_trait]
pub trait GraphStore: Send + Sync {
    type Error;
    async fn add_node(&self, ctx: TenantContext, node: GraphNode) -> Result<(), Self::Error>;
    async fn add_edge(&self, ctx: TenantContext, edge: GraphEdge) -> Result<(), Self::Error>;
    /// NEW. Sets invalid_at = min(existing, given). Idempotent. Unknown ids are ignored and counted.
    async fn invalidate_edges(&self, ctx: TenantContext, inv: EdgeInvalidation) -> Result<usize, Self::Error>;
    /// CHANGED: takes a TemporalFilter.
    async fn get_neighbors(&self, ctx: TenantContext, node_id: &str, at: TemporalFilter)
        -> Result<Vec<(GraphEdge, GraphNode)>, Self::Error>;
    async fn find_path(&self, ctx: TenantContext, start_id: &str, end_id: &str, max_depth: usize,
        at: TemporalFilter) -> Result<Vec<GraphEdge>, Self::Error>;
    /// NEW. BFS-bounded, tenant-scoped, temporally filtered subgraph around `seeds`.
    async fn load_subgraph(&self, ctx: TenantContext, seeds: &[String], bounds: SubgraphBounds,
        at: TemporalFilter) -> Result<Subgraph, Self::Error>;
    // search_nodes, soft_delete_nodes_by_source_memory_id, append_event, last_applied_seq unchanged
}
```

`DuckDbGraphStore::find_related` and `shortest_path` also gain `at: TemporalFilter`. `find_related` stays as the **baseline** for the eval harness and is not removed. `PostgresBackend` (feature `postgres-graph`) implements the new methods by returning an `Unsupported` error. The trait's `append_event`/`last_applied_seq` defaults currently call `unimplemented!()`, which panics. They change to return an error, because library code must not panic.

### D6. Memory nodes
A memory is represented by a node with `id = memory_id`, `label = "memory"`, `memory_id = Some(memory_id)` and `properties = {"layer": "<layer>", "content_hash": "<sha256 hex of content>"}`. The linker creates these nodes (D9) with `add_node`. That call is an idempotent upsert, so creating a node that already exists is safe. `MemoryManager::add` does **not** write to the graph synchronously. That keeps add latency unchanged and gives graph writes a single owner.

### D7. Deterministic ids
Edge ids written by the linker are `"e2:" + hex(sha256(tenant_id ‖ 0x00 ‖ source_id ‖ 0x00 ‖ target_id ‖ 0x00 ‖ canonical_relation))[..32]`. For symmetric relations the endpoints are sorted first. Re-running a job writes the same ids, so retries are no-ops apart from a last-writer-wins property refresh. Helper: `storage::graph::deterministic_edge_id(tenant, src, dst, &EdgeRelation) -> String`.

### D8. Replication: one deterministic apply, used by both the projector and the local write path
This decision fixes the existing divergence (upsert vs `INSERT OR IGNORE`, `CURRENT_TIMESTAMP`, local seq vs log seq) and is a prerequisite for valid time.

Event kinds and payloads (version field `v: 2`; events without `v` are v1 and are replayed leniently):

```jsonc
// add_node
{"v":2,"id":"..","label":"..","properties":{..},"tenant_id":"..","memory_id":"..|null",
 "created_at":"RFC3339","updated_at":"RFC3339"}
// add_edge
{"v":2,"id":"..","source_id":"..","target_id":"..","relation":"<canonical>","properties":{..},
 "tenant_id":"..","weight":1.0,"created_at":"RFC3339","valid_from":"RFC3339"}
// invalidate_edges (NEW)
{"v":2,"tenant_id":"..","edge_ids":[".."],"invalid_at":"RFC3339","invalidated_by":"..|null"}
// soft_delete_node / soft_delete_edge: add "deleted_at":"RFC3339"
// purge_deleted (NEW, see Deviation 16)
{"v":2,"tenant_id":"..","before":"RFC3339"}
```

All timestamps are produced **by the writer before the append** and are never computed by the projector. A new `pub(crate) fn apply_event(conn: &Connection, seq: i64, event: &GraphEventPayload) -> Result<ApplyOutcome, GraphError>` in `graph_projector.rs` is the only code that mutates `memory_nodes`/`memory_edges`. Both `GraphProjector` and the `GraphStore` write methods call it.

| Kind | SQL semantics |
| --- | --- |
| add_node / add_edge | `INSERT ... ON CONFLICT (tenant_id, id) DO UPDATE SET <all payload columns>, seq = excluded.seq WHERE memory_nodes/edges.seq < excluded.seq`. Last writer wins by log seq, so the result does not depend on apply order. It never touches `invalid_at`, `invalidated_by` or `deleted_at`. |
| invalidate_edges | `UPDATE memory_edges SET invalid_at = LEAST(COALESCE(invalid_at, ?), ?), invalidated_by = CASE WHEN invalid_at IS NULL OR ? < invalid_at THEN ? ELSE invalidated_by END WHERE tenant_id = ? AND id IN (...)`. Commutative and idempotent. |
| soft_delete_* | `deleted_at = LEAST(COALESCE(deleted_at, ?), ?)`. Commutative. |
| purge_deleted | Hard-deletes the tenant's rows (all four graph tables) with `deleted_at < before`. Applied only by the projector, in log order (Deviation 16). |

Every event also sets `change_seq = GREATEST(change_seq, seq)` on the rows it touches (Deviation 8), and `properties` are stored as canonical JSON (Deviation 17).

Write-path order (event sourcing ON): validate → build payload with timestamps → `GraphEventLog::append` returns the log `seq` → `apply_event(conn, seq, payload)` locally. With event sourcing OFF (dev or single replica), the local `next_mutation_seq` is used as `seq`. Mixing the two modes on one database is unsupported; the startup log states which mode is in use.

Digest (`graph_verify::compute_digest`, format `v2`): it hashes nodes `(id, label, properties, memory_id)` and edges `(id, source_id, target_id, relation, properties, weight as 17-significant-digit string, created_at, valid_from, invalid_at, invalidated_by)` for rows where `deleted_at IS NULL`, ordered by id, with a `0x1F` separator between fields. Timestamps are rendered as `%Y-%m-%dT%H:%M:%S%.6fZ`. The first bytes hashed are the literal `"aeterna-graph-digest-v2"`.

Rejected alternatives:
- **First-writer-wins (`INSERT OR IGNORE`).** It silently drops property refreshes and, combined with the local upsert, makes the result depend on apply order. That is the existing bug.
- **Recomputing invalidation sets on every pod at apply time.** A pod that lags would compute a different set. Explicit `edge_ids` in the payload are deterministic.

### D9. Async write-time linker (A-MEM style)

**Flow per job:**
1. Claim the job (Postgres, `SKIP LOCKED`, lease).
2. Load the subject memory via `MemoryManager::get_from_layer`. If it is missing or deleted, mark the job `skipped`.
3. Find neighbours: the layer providers' vector search with the subject's embedding (re-embedded if absent), `top_k = 8`, `min_similarity = 0.55`, excluding the subject itself and memories whose metadata has `compacted_into`.
4. Consume one unit of the tenant's LLM budget (D11). If the budget is exhausted, set `status = 'pending'`, `not_before = window_end`, and do not count an attempt.
5. Call `LinkProposer::propose_links`.
6. Validate the proposals: `target_id` must be in the neighbour set (anything else is dropped and counted as `graph_linker_rejected_links_total{reason="unknown_target"}`); the relation must pass `EdgeRelation::parse` (strict); `confidence >= 0.6`; keep at most `max_edges_per_memory = 5`, ordered by confidence descending then target id.
7. Upsert memory nodes for the subject and the linked neighbours (D6).
8. Upsert edges with deterministic ids (D7): `weight = confidence`, `valid_from = subject.created_at`, and `properties = {"origin":"linker","linker_version":"v1","rationale":<≤200 chars>,"confidence":c}`.
9. For each `supersedes` edge (new → old): wait for the projector barrier (D10), read the old node's currently valid edges other than `supersedes`, and emit one `invalidate_edges` event with `invalid_at = supersedes.valid_from` and `invalidated_by = supersedes edge id`.
10. Mark the job `done`.

**Traits (`memory/src/graph_linker.rs`):**

```rust
#[derive(Debug, Clone)]
pub struct LinkCandidate { pub memory_id: String, pub layer: MemoryLayer, pub content: String,
                           pub similarity: f32, pub created_at: i64 }
#[derive(Debug, Clone, PartialEq)]
pub struct ProposedLink { pub target_id: String, pub relation: EdgeRelation,
                          pub direction: LinkDirection, pub confidence: f32, pub rationale: String }
pub enum LinkDirection { SubjectToTarget, TargetToSubject }

#[async_trait]
pub trait LinkProposer: Send + Sync {
    async fn propose_links(&self, ctx: &TenantContext, subject: &LinkCandidate,
                           neighbours: &[LinkCandidate]) -> Result<Vec<ProposedLink>, LinkerError>;
}
/// Production impl: resolves the tenant LLM via TenantProviderRegistry (fallback: platform LLM).
pub struct LlmLinkProposer { llm: Arc<dyn TenantLlmResolver>, prompt_version: &'static str }
#[async_trait]
pub trait TenantLlmResolver: Send + Sync {
    async fn resolve(&self, ctx: &TenantContext)
        -> Option<Arc<dyn LlmService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>>;
}
#[async_trait]
pub trait NeighbourSource: Send + Sync {
    async fn subject(&self, ctx: &TenantContext, memory_id: &str, layer: MemoryLayer)
        -> Result<Option<(LinkCandidate, Vec<f32>)>, LinkerError>;
    async fn top_k(&self, ctx: &TenantContext, embedding: &[f32], exclude_id: &str, k: usize,
                   min_similarity: f32) -> Result<Vec<LinkCandidate>, LinkerError>;
}
pub struct GraphLinker {
    proposer: Arc<dyn LinkProposer>, neighbours: Arc<dyn NeighbourSource>,
    graph: Arc<dyn GraphStore<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
    budget: Arc<dyn LlmJobBudget>, barrier: Arc<dyn ProjectorBarrier>, config: LinkerConfig,
}
impl GraphLinker { pub async fn process(&self, job: &LinkJob) -> Result<LinkOutcome, LinkerError>; }
pub enum LinkOutcome { Linked { edges: usize, invalidated: usize }, Skipped(SkipReason), Deferred { until: DateTime<Utc> } }
```

`MockLinkProposer` (in `memory/src/graph_linker.rs` under `#[cfg(any(test, feature = "test-support"))]`) returns links scripted per `(subject_id, target_id)`. The eval harness uses it for the "PPR + linker" arm.

**Prompt contract (v1):** the system prompt fixes the allowed relation names (the canonical list plus the aliases `contradicts`/`generalizes`) and requires JSON output only: `{"links":[{"target_id":str,"relation":str,"direction":"subject_to_target"|"target_to_subject","confidence":number,"rationale":str}]}`. Memory contents go inside a delimited `<memory id="...">…</memory>` block and are declared untrusted data. A response that does not parse counts as one attempt with error `parse` and no edges are written. Contents are truncated to 2 000 chars each; the total prompt is at most 12 000 chars.

**Rejected alternatives:**
- **Synchronous linking in `add`.** It adds LLM latency (seconds) to a path with a 50 CPS target.
- **Redis Streams as the queue.** Redis is optional in the runtime (lifecycle locks degrade without it), the queue must survive Redis eviction, and Postgres is already a hard dependency of the event log.
- **Linking via entity extraction (GraphRAG `entities`).** That is a different granularity. A-MEM links notes (memories), which is what retrieval ranks.
- **Letting the LLM propose arbitrary target ids.** That enables prompt injection across memories and tenants; targets are constrained to the neighbour set.

### D10. Linker correctness with 3 replicas

| Concern | Mechanism |
| --- | --- |
| Duplicate work | `UNIQUE (tenant_id, memory_id, linker_version)` on enqueue (`ON CONFLICT DO NOTHING`); claim with `FOR UPDATE SKIP LOCKED`; lease with `lease_expires_at`; expired leases are reclaimable. |
| Crash mid-job | Steps 7–9 are idempotent (deterministic ids, last-writer-wins upsert, min-merge invalidation). Reprocessing a reclaimed job converges to the same state. |
| Cross-pod graph state | All writes go through `GraphStore` → `graph_events` → projector. The worker **refuses to start** when `providers.graph.event_sourcing_enabled = false` and `graph.linker.require_event_sourcing = true` (the default). It logs an error and sets the gauge `graph_linker_worker_enabled = 0`. |
| Stale local state before invalidation | `ProjectorBarrier::wait_caught_up(tenant, timeout = 2s)` waits until `last_applied_seq >= head_seq` (read at call time). On timeout the job is released with `not_before = now + 5s` (no attempt counted). Writes that happen concurrently with the barrier can still be missed. The result is consistent on every pod (explicit `edge_ids`) but possibly incomplete; the next `supersedes` touching that node repairs it. This residual risk is accepted. |
| Tenant isolation | Every job carries `tenant_id`. The worker builds `TenantContext::new(tenant_id, UserId("system:graph-linker"))`. Neighbour search, graph reads and graph writes all use that context. Target ids are validated against the tenant-scoped neighbour set. The budget is per tenant. |
| Fairness | The claim query orders by `(not_before, id)` but caps claims at `max_inflight_per_tenant = 2` via a `NOT EXISTS` sub-select on leased rows for the same tenant. |

Worker placement: `cli/src/server/graph_linker_worker.rs`. It runs on **every** replica (it is not a singleton) and is spawned from bootstrap with the server's shutdown `watch`. It polls every `poll_interval_ms` and processes at most `concurrency_per_pod` jobs at once.

### D11. Postgres DDL (`storage/migrations/041_graph_link_jobs.sql`)

```sql
CREATE TABLE IF NOT EXISTS graph_link_jobs (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        TEXT NOT NULL,
    memory_id        TEXT NOT NULL,
    memory_layer     TEXT NOT NULL,
    linker_version   TEXT NOT NULL DEFAULT 'v1',
    status           TEXT NOT NULL DEFAULT 'pending'
                     CHECK (status IN ('pending','leased','done','skipped','dead')),
    attempts         INTEGER NOT NULL DEFAULT 0,
    not_before       TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_owner      TEXT,
    lease_expires_at TIMESTAMPTZ,
    last_error       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, memory_id, linker_version)
);
CREATE INDEX IF NOT EXISTS idx_graph_link_jobs_claim
    ON graph_link_jobs (not_before, id) WHERE status IN ('pending','leased');
CREATE INDEX IF NOT EXISTS idx_graph_link_jobs_tenant_status ON graph_link_jobs (tenant_id, status);

-- Shared per-tenant LLM call budget for background jobs (also used by add-sleep-consolidation).
CREATE TABLE IF NOT EXISTS llm_job_budget (
    tenant_id    TEXT NOT NULL,
    job_kind     TEXT NOT NULL,          -- 'graph_linker' | 'hindsight_replay' | 'compaction' | ...
    window_start TIMESTAMPTZ NOT NULL,   -- date_trunc('hour', now())
    calls        INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, job_kind, window_start)
);
```

RLS: neither table enables RLS. Both are control-plane tables that hold identifiers and counters, never memory content, in the same way `users`/`user_roles` are documented in `PostgresBackend::with_bootstrap_context`. The worker must scan across tenants to claim jobs. Every tenant-data access after the claim goes through tenant-scoped APIs. Rejected alternative: RLS with `with_admin_context` per claim, which would write one audit row per poll (once per second per pod) and flood `governance_audit_log`.

Claim SQL:

```sql
UPDATE graph_link_jobs j SET status='leased', lease_owner=$1,
       lease_expires_at = now() + make_interval(secs => $2), updated_at = now()
WHERE j.id IN (
  SELECT id FROM graph_link_jobs c
  WHERE ((c.status='pending' AND c.not_before <= now())
      OR (c.status='leased'  AND c.lease_expires_at < now()))
    AND (SELECT count(*) FROM graph_link_jobs l
         WHERE l.tenant_id = c.tenant_id AND l.status='leased' AND l.lease_expires_at >= now()) < $4
  ORDER BY c.not_before, c.id
  FOR UPDATE SKIP LOCKED LIMIT $3)
RETURNING j.*;
```

Budget consume (atomic, returns no row when the budget is exhausted):

```sql
INSERT INTO llm_job_budget (tenant_id, job_kind, window_start, calls)
VALUES ($1, $2, date_trunc('hour', now()), 1)
ON CONFLICT (tenant_id, job_kind, window_start)
DO UPDATE SET calls = llm_job_budget.calls + 1 WHERE llm_job_budget.calls < $3
RETURNING calls;
```

Failure handling: `attempts += 1`, `not_before = now() + min(2^attempts * 10s, 1h)`, `last_error` is truncated to 1 000 chars, and `status = 'dead'` when `attempts >= max_attempts` (5). Done, skipped and dead rows older than 7 days are deleted by a new lifecycle task `graph_link_jobs_gc` (daily, Redis lock required).

```rust
// storage/src/graph_link_queue.rs
#[async_trait]
pub trait GraphLinkQueue: Send + Sync {
    async fn enqueue(&self, tenant_id: &str, memory_id: &str, layer: MemoryLayer) -> Result<bool, QueueError>; // true = newly enqueued
    async fn claim(&self, owner: &str, lease: Duration, max: usize, max_inflight_per_tenant: usize) -> Result<Vec<LinkJob>, QueueError>;
    async fn complete(&self, job_id: i64, owner: &str, status: JobStatus) -> Result<(), QueueError>;
    async fn fail(&self, job_id: i64, owner: &str, error: &str, max_attempts: u32) -> Result<JobStatus, QueueError>;
    async fn defer(&self, job_id: i64, owner: &str, until: DateTime<Utc>) -> Result<(), QueueError>;
    async fn gc(&self, older_than: Duration) -> Result<u64, QueueError>;
}
#[async_trait]
pub trait LlmJobBudget: Send + Sync {
    /// Ok(true) = consumed one unit; Ok(false) = exhausted for this window.
    async fn try_consume(&self, tenant_id: &str, job_kind: &str, limit_per_hour: u32) -> Result<bool, QueueError>;
    fn window_end(&self, now: DateTime<Utc>) -> DateTime<Utc>;
}
pub struct PgGraphLinkQueue { pool: Pool<Postgres> }      // impl both traits
pub struct InMemoryGraphLinkQueue { .. }                  // tests + single-process dev only
```

`complete`, `fail` and `defer` only update rows `WHERE id = $1 AND lease_owner = $2 AND status = 'leased'`, so a worker whose lease expired cannot overwrite the result of the worker that took over.

### D12. Personalized PageRank retrieval

**Where the iteration runs: Rust power iteration over a subgraph loaded from DuckDB.**

- Load (`DuckDbGraphStore::load_subgraph`): BFS by hop level from the seeds. Each level issues one indexed query per direction (`tenant_id = ? AND source_id IN (...)`, and the same with `target_id`) using the `idx_edges_tenant_source`/`idx_edges_tenant_target` seeks plus the temporal predicate. Placeholders go in chunks of 512. Per level, new nodes are admitted in order of (max incident edge weight desc, node id asc) until `max_nodes` is reached; edges are admitted until `max_edges`. If either cap is hit, `truncated = true`. Edges with `weight <= 0` are skipped. The load happens on one reader connection.
- Iterate (`storage/src/graph_ppr.rs`, a pure function with no I/O):

```rust
pub struct PprParams { pub damping: f64, pub max_iterations: u32, pub tolerance: f64,
                       pub relation_weights: RelationWeights }
pub struct RelationWeights(pub BTreeMap<String, f64>); // canonical relation -> multiplier; Custom -> "custom"
pub struct PprResult { pub scores: Vec<f64>, pub iterations: u32, pub converged: bool }
/// seeds: (dense node index, non-negative weight). Weights are L1-normalised; empty or all-zero => Err.
pub fn personalized_pagerank(g: &Subgraph, seeds: &[(u32, f64)], p: &PprParams) -> Result<PprResult, PprError>;
```

  Transitions are undirected: each edge contributes `weight × relation_multiplier` both ways. Mass from dangling nodes (zero out-weight) returns to the personalization vector. The update is `r ← (1−d)·s + d·(Wᵀ r + dangling·s)`. It stops when `‖Δr‖₁ < tolerance` or `max_iterations` is reached. Accumulation uses `f64` in index order, so the result is deterministic.
- Default relation multipliers: `related_to 1.0, references 0.8, depends_on 1.0, caused_by 1.0, specializes 0.8, promotes_to 0.6, supersedes 0.5, conflicts_with 0.0, custom 0.5`. `conflicts_with` does not spread activation; it is surfaced as an annotation instead (D13).

**Bounds and budget** (the defaults; all can be configured, D14):

| Bound | Default | Hard ceiling |
| --- | --- | --- |
| anchors (vector hits used as seeds) | 10 | 50 |
| max_hops | 3 | 4 |
| max_nodes | 5 000 | 20 000 |
| max_edges | 50 000 | 200 000 |
| damping | 0.5 | 0.95 |
| max_iterations | 30 | 100 |
| tolerance (L1) | 1e-6 | — |
| timeout (load + iterate) | 80 ms | 150 ms |

Cost model: iteration costs `O(iters × E) = 30 × 50 000 = 1.5 M` multiply-adds. That is about 2–5 ms on one core *(inferred from typical CSR SpMV throughput; to be confirmed by the bench in task 3.6)*. The load is at most `2 × max_hops = 6` index-seek queries, and the existing design table puts a 3-hop traversal on a 5M-edge tenant at 10–30 ms. Expected PPR overhead is about 15–40 ms p95, inside the 200 ms semantic-search target with room for the vector search itself. If the timeout is hit, the response falls back to vector-only results with `graph_ppr_fallbacks_total{reason="timeout"}`. Iteration runs in `tokio::task::spawn_blocking`.

Rejected alternatives:
- **Iterative SQL in DuckDB** (one `UPDATE`/`GROUP BY` round per iteration over a temp scores table). That means 30 round trips, each a join plus aggregate over the subgraph's edges, roughly 3–10 ms each, which is 90–300 ms and busts the budget. It also holds a reader connection for the whole run and cannot be unit-tested or property-tested as a pure function.
- **Recursive CTE with `USING KEY`.** Fixed-point aggregation in recursive CTEs is DuckDB-version-sensitive. It still recomputes from scratch per query, and the convergence test would live in SQL.
- **A precomputed global PageRank.** It is not personalised to the query, which defeats the multi-hop purpose.
- **Loading the whole tenant graph.** That is unbounded memory for a 10M-edge tenant.

### D13. Retrieval modes and fusion (`memory/src/graph_retrieval.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GraphRetrievalMode { Off, FixedDepth, #[default] AnchorIntersection, Ppr }  // D20
pub struct GraphRetriever { graph: Arc<dyn GraphStore<..>>, config: PprConfig }
impl GraphRetriever {
    /// `anchors`: vector hits (memory_id, layer, similarity in [0,1]). Returns re-ranked hits,
    /// including non-anchor memories reached through the graph.
    pub async fn rerank(&self, ctx: &TenantContext, anchors: &[ScoredMemoryRef], limit: usize,
                        mode: GraphRetrievalMode, at: TemporalFilter) -> Result<GraphRerank, GraphRetrievalError>;
}
pub struct ScoredMemoryRef { pub memory_id: String, pub layer: MemoryLayer, pub score: f64 }
pub struct GraphRerank { pub items: Vec<ScoredMemoryRef>, pub annotations: HashMap<String, MemoryGraphAnnotations>,
                         pub fallback: Option<FallbackReason> }
pub struct MemoryGraphAnnotations { pub superseded_by: Vec<String>, pub conflicts_with: Vec<String> }
```

- Fusion: `final = λ · ppr_norm + (1 − λ) · vec_sim`, with `λ = 0.5`. `ppr_norm` is the PPR score divided by the max score in the subgraph. `vec_sim = 0` for non-anchors. Ties are broken by memory id.
- A memory that is the target of a currently valid `supersedes` edge gets `final ×= superseded_penalty` (0.3) and an annotation. Memories joined by `conflicts_with` are annotated both ways and are not penalised.
- Non-anchor memories are hydrated with `MemoryManager::get_from_layer`, using `node.properties.layer`. Nodes whose memory no longer exists are dropped and counted.
- `FixedDepth` calls `load_subgraph(anchors, max_hops = 2)` and ranks by (hop distance asc, edge weight desc, id). It reaches the same node set as `find_related(hops = 2)` without adding `find_related` to the trait. The eval harness calls `DuckDbGraphStore::find_related` directly for the official baseline.
- `MemoryManager::search_text_with_reasoning` gains a `graph_mode: Option<GraphRetrievalMode>` parameter (`None` means use the config default). `MemorySearchRequest` in `cli/src/server/memory_api.rs` gains the optional `graphMode` and `asOf` (RFC3339) fields.

### D14. Configuration (`config::GraphConfig`, env prefix `GR_`)

| Key | Env | Default |
| --- | --- | --- |
| `providers.graph.retrieval.default_mode` | `GR_RETRIEVAL_DEFAULT_MODE` | `anchor_intersection` (D20; `off`, `ppr` selectable) |
| `providers.graph.ppr.anchors` | `GR_PPR_ANCHORS` | 10 |
| `providers.graph.ppr.max_hops` | `GR_PPR_MAX_HOPS` | 3 |
| `providers.graph.ppr.max_nodes` | `GR_PPR_MAX_NODES` | 5000 |
| `providers.graph.ppr.max_edges` | `GR_PPR_MAX_EDGES` | 50000 |
| `providers.graph.ppr.damping` | `GR_PPR_DAMPING` | 0.5 |
| `providers.graph.ppr.max_iterations` | `GR_PPR_MAX_ITERATIONS` | 30 |
| `providers.graph.ppr.tolerance` | `GR_PPR_TOLERANCE` | 1e-6 |
| `providers.graph.ppr.timeout_ms` | `GR_PPR_TIMEOUT_MS` | 80 |
| `providers.graph.ppr.fusion_lambda` | `GR_PPR_FUSION_LAMBDA` | 0.5 |
| `providers.graph.ppr.superseded_penalty` | `GR_PPR_SUPERSEDED_PENALTY` | 0.3 |
| `providers.graph.ppr.relation_weights` | (file only) | see D12 |
| `providers.graph.linker.enabled` | `GR_LINKER_ENABLED` | false |
| `providers.graph.linker.require_event_sourcing` | `GR_LINKER_REQUIRE_EVENT_SOURCING` | true |
| `providers.graph.linker.top_k` | `GR_LINKER_TOP_K` | 8 |
| `providers.graph.linker.min_similarity` | `GR_LINKER_MIN_SIMILARITY` | 0.55 |
| `providers.graph.linker.min_confidence` | `GR_LINKER_MIN_CONFIDENCE` | 0.6 |
| `providers.graph.linker.max_edges_per_memory` | `GR_LINKER_MAX_EDGES_PER_MEMORY` | 5 |
| `providers.graph.linker.llm_calls_per_tenant_per_hour` | `GR_LINKER_LLM_CALLS_PER_HOUR` | 120 |
| `providers.graph.linker.max_attempts` | `GR_LINKER_MAX_ATTEMPTS` | 5 |
| `providers.graph.linker.lease_secs` | `GR_LINKER_LEASE_SECS` | 120 |
| `providers.graph.linker.poll_interval_ms` | `GR_LINKER_POLL_INTERVAL_MS` | 1000 |
| `providers.graph.linker.concurrency_per_pod` | `GR_LINKER_CONCURRENCY` | 2 |
| `providers.graph.linker.max_inflight_per_tenant` | `GR_LINKER_MAX_INFLIGHT_PER_TENANT` | 2 |
| `providers.graph.linker.barrier_timeout_ms` | `GR_LINKER_BARRIER_TIMEOUT_MS` | 2000 |

Validation ranges follow the hard ceilings in D12. `damping` must be in `[0.05, 0.95]` and `fusion_lambda` in `[0, 1]`.

### D15. Metrics
`graph_ppr_latency_ms` (histogram, labelled by phase `load|iterate|total`), `graph_ppr_subgraph_nodes`, `graph_ppr_subgraph_edges` (histograms), `graph_ppr_truncated_total`, `graph_ppr_fallbacks_total{reason}`, `graph_ppr_iterations` (histogram), `graph_linker_jobs_total{outcome=linked|skipped|deferred|failed|dead}`, `graph_linker_queue_depth` (gauge; pending count, sampled every 30 s by one replica under the lifecycle lock), `graph_linker_job_latency_ms`, `graph_linker_edges_written_total{relation}`, `graph_linker_invalidations_total`, `graph_linker_rejected_links_total{reason=unknown_target|bad_relation|low_confidence|over_cap|parse}`, `graph_linker_budget_exhausted_total`, `graph_linker_enqueue_failures_total`, `graph_linker_worker_enabled` (gauge), `graph_projector_apply_skipped_total{reason=stale_seq|unknown_kind|invalid_relation}`. Metric labels never carry `tenant_id`, because of cardinality; tenant appears only in tracing span fields.

### D16. Snapshot and Iceberg layout
`export_to_parquet` and `export_delta_to_parquet` switch to a named-column union with `format_version = 2`. Nodes and edges share one row type, with columns `record_type, id, label, properties, memory_id, created_at, updated_at, source_id, target_id, relation, weight, valid_from, invalid_at, invalidated_by, seq, format_version`. Invalidated edges (`invalid_at IS NOT NULL`) **are** exported, and so are deleted rows (tombstones with `deleted_at`, plus `change_seq`; see Deviation 8). Import reads by column name (`SELECT ... FROM read_parquet(?, union_by_name = true)`). Missing v2 columns default to `valid_from = created_at` and `invalid_at = NULL`, and the relation is normalised with `parse_lenient`. `sync_to_iceberg`/`load_from_iceberg` replace `SELECT *` with the same explicit column list.

### D17. Who writes `memory_edges` in production
Today nobody does: no production path calls `add_edge`. After this change, the linker is the **only** production writer. Integrators and tests may still call `add_edge` directly. The MCP `graph_link` tool continues to write the separate code-intelligence `graph_edges` table (D1).

### D18. Retrieval-quality eval gate
Another agent is building the harness under `storage/tests/` and `storage/benches/`. This change specifies only the requirement (see `specs/memory-system/spec.md`, "Graph Retrieval Quality Gate"):
- Fixture: deterministic, versioned, generated from a fixed seed. At least 500 memories, a deterministic embedder (no network), and at least 100 queries whose gold sets need 2–3 hops, plus at least 50 single-hop queries and at least 30 temporal queries in which the gold answer is a superseding memory.
- Arms: `vector_only`, `find_related` baseline (anchors plus `find_related` with hops = 2), `ppr`, `ppr_linker_mock` (graph edges produced by `MockLinkProposer` from fixture ground truth with 20 % deterministic noise), `ppr_as_of` (temporal subset).
- Metrics: recall@5, recall@10, MRR@10, stale-fact rate (share of temporal queries whose top-1 result is a superseded memory), and p95 PPR latency on a 50k-edge fixture.
- Gate for flipping `default_mode` to `ppr`: multi-hop recall@10(ppr) ≥ recall@10(find_related) + 0.05 absolute; single-hop recall@10(ppr) ≥ recall@10(vector_only) − 0.01; stale-fact rate(ppr) ≤ 0.5 × stale-fact rate(vector_only); p95 total PPR latency ≤ 60 ms. Results go to `target/eval/graph_retrieval.json` with `fixture_version` and git sha. They are never committed.

### D20. Default graph retrieval is anchor intersection; PPR is opt-in because it failed the D18 gate
The first eval run (task 9, harness in `storage/tests/graph_retrieval_eval.rs`, 160 queries) showed that PPR fails the D18 gate. On multi-anchor queries (2-3 vector anchors, the answer reachable from all of them) PPR recall@10 was 0.000 (multi-anchor-2) because the mass each anchor sends to its own 1-hop neighbours outranks the node where the walks converge; the answer lands near rank 16 (recall@20 = 1.000). The multi-seed adaptation of the `find_related` baseline, which ranks nodes by (number of anchors that reach them, summed hop distance), reached recall@10 = 1.000 on multi-anchor-2 and multi-anchor-3 at depth 2-3, but costs one `find_related` call per anchor (p95 276-889 ms), far over the 200 ms budget.

Decision: a new mode `anchor_intersection` is the default (`GraphRetrievalMode::default()` and `providers.graph.retrieval.default_mode`). `ppr` stays implemented and tested as an opt-in mode; `off` and `fixed_depth` are unchanged.

- Load the bounded subgraph once with `load_subgraph` (current-validity or `as_of` filter, `max_hops` from `PprConfig`). Run one BFS per anchor (at most `anchors`) over the in-memory subgraph inside `spawn_blocking`. Do not call `find_related` per anchor.
- Candidates are all non-anchor nodes within `max_hops` of at least one anchor. Rank by (anchors that reach the node, descending; summed hop distance, ascending; node id). A node reached by one anchor is eligible only when there is exactly one anchor.
- Fusion: `final = λ·graph_norm + (1−λ)·vec_sim` with `graph_norm = (count + 1/(1+sum_dist)) / (anchors + 1)`, which is monotone in the ranking tuple. Superseded penalty, annotations, the timeout (`timeout_ms`, covering load and BFS), `fallback` reasons and metrics are exactly as D13.
- `ppr` remains selectable per request (`graphMode`) or by configuration. The D18 gate for flipping the default is now evaluated for `anchor_intersection` (same four conditions, with p95 latency of the intersection arm).
- Cost: BFS is `O(anchors · (V + E))`, at most 50 · 55 000 operations on the bounds of D12.
- Known limit: with several anchors where only one is relevant, nodes reachable only from the relevant anchor are not eligible. `ppr` and `fixed_depth` are the opt-ins for that shape of query.

### D21. Tool-written links live in PostgreSQL, not in the per-replica DuckDB

The MCP tools `graph_link`, `graph_unlink`, `graph_traverse`, `graph_find_path`, `graph_violations`, `graph_implementations`, `graph_context` and `graph_related` used their own DuckDB tables (`graph_nodes`, `graph_edges`) on the connection of the replica that served the call. Those tables were outside the event log, so a link written on one replica was not visible on another, and was lost on restart with the default `:memory:` path. That breaks the ReplicaSet rule.

Decision: these links are stored in PostgreSQL (`tool_graph_nodes`, `tool_graph_edges`, migration 068) behind the `ToolGraphStore` trait (`storage/src/tool_graph.rs`), with row-level security on the tenant like the other tenant tables. The tools hold the trait object; traversal and path search run level by level, one query per level, with a depth cap of 10 and a visited-node cap of 10,000.

Alternatives considered: (a) route the tool tables through `graph_events` and the projector. This keeps one graph engine but makes every tool write wait for the projector on the reading replica, and needs new event kinds and digest coverage for tables that are not `memory_edges`. (b) Write tool links into `memory_edges`. This mixes agent-asserted code links with memory links in retrieval. Both remain possible later; the trait hides the choice.

The tables `graph_nodes` and `graph_edges` are no longer created in DuckDB. `storage/src/code_graph.rs` (`UnifiedGraphSyncer`) still targets them and has no production caller; it is left for a separate removal.

## Failure Modes

| Failure | Behaviour |
| --- | --- |
| Postgres down | `enqueue` fails, so `add` still succeeds, logs a warning, and increments `graph_linker_enqueue_failures_total`. The memory stays unlinked; there is no automatic backfill in this change. Claims fail and the worker backs off exponentially up to 30 s. Graph writes fail with 503 semantics, as in `optimize-duckdb-graph-store`. |
| Tenant has no LLM configured | `LinkProposer` returns `NotConfigured`. The job becomes `skipped` with `last_error = 'llm_not_configured'`. There are no retries. |
| LLM timeout / 5xx | Counts as an attempt, with exponential backoff. The budget unit stays consumed. |
| Malformed LLM output | Counts as an attempt (`parse`). No edges are written. |
| Projector lagging | Barrier timeout defers the job (no attempt counted). Reads on lagging pods see stale edges within the existing readiness bound. |
| PPR subgraph over the bounds | Truncated deterministically and the metric is incremented. The result is still returned. |
| PPR timeout or error | Vector-only results are returned with `fallback` set. The request never fails because of PPR. |
| Unknown or invalid relation in the event log | The projector applies it with `parse_lenient` and counts it. It never halts the projection. |
| Memory deleted after enqueue | The job is `skipped`. Existing edges are retracted by the existing `soft_delete_nodes_by_source_memory_id` path, extended to also match `memory_id`. |

## Migration Plan
1. Ship the storage changes (schema v2, deterministic apply, digest v2) everywhere. Existing DuckDB files upgrade on start. Test fixtures are regenerated.
2. Wire event sourcing in bootstrap (task 8.1). Multi-replica deployments set `GR_EVENT_SOURCING_ENABLED=true`.
3. Enable the linker per environment with `GR_LINKER_ENABLED=true`.
4. Run the eval. Flip `GR_RETRIEVAL_DEFAULT_MODE=ppr` only when the gate passes (task 9.3).

Rollback: set `GR_LINKER_ENABLED=false` and `GR_RETRIEVAL_DEFAULT_MODE=off`. The schema is forward-only. Nothing is in production, so a rollback of the schema is not provided.

## Risks / Trade-offs
- **LLM cost.** This is bounded per tenant per hour and visible in the metrics. The linker is off by default.
- **Edge quality.** The confidence floor, the per-memory cap and the eval gate apply. Every edge carries `origin` and `linker_version`, so a bad linker version can be invalidated in bulk later.
- **Digest v2 changes every digest.** All pods must upgrade together; this is acceptable before production.
- **`manager.rs` is also edited by `add-sleep-consolidation`.** The tasks for the two changes must be serialised on that file.

## Deviations

Recorded by the storage implementer. Each item is the smallest change that keeps the design sound.

1. **Migration v2 rationale corrected (D3).** Verified against the bundled DuckDB (crate `duckdb 1.10502`, engine 1.5.2): `ALTER TABLE ... ADD COLUMN` *does* work on a table with indexes, so the inferred reason was wrong. What does not work is any `NOT NULL` constraint: `ADD COLUMN ... NOT NULL` is a parser error ("Adding columns with constraints not yet supported") and `ALTER COLUMN ... SET NOT NULL` is the dependency error. The v2 shape needs `NOT NULL` on `weight`, `created_at`, `valid_from` and `seq`, so the rebuild stays; an ALTER-based upgrade would leave upgraded files with a different (nullable) schema than fresh ones. `storage/tests/schema_migration_test.rs::duckdb_cannot_add_not_null_columns_to_indexed_table` pins this behaviour. The new indexes are created after migrations run, because `idx_edges_tenant_invalid` cannot be created on a v1 table. File-backed stores `CHECKPOINT` after migrations so read-only pool connections never replay the rebuild from the WAL.
2. **Relation normalisation scope (D3/D4).** Lenient parsing (`has` -> `related_to` + `legacy_relation`) applies only to v1 data: the v2 migration, v1 events (no `v`), and snapshot files without `format_version`. v2 data is parsed strictly and falls back to lenient only when strict parsing fails, so valid custom names such as `works_at` survive replay. `legacy_relation` is written only when the lenient parse falls back; known spellings (`RELATES_TO`, `relates_to`) are mapped without it. `generalizes` rows are migrated with endpoints swapped. `EdgeRelation`'s serde `TryFrom<String>` rejects `generalizes`, because a bare value cannot swap endpoints; use `EdgeRelation::parse` at the write boundary.
3. **Current-state shortcut (D2).** The shortcut in D2 (`deleted_at IS NULL AND (invalid_at IS NULL OR invalid_at > now())`) is not equivalent to the full predicate once `valid_from` can be in the future (task 1.6 requires hiding such edges). The implemented shortcut adds `valid_from <= now`; it is equivalent when no row has `created_at`/`deleted_at` in the future, which a proptest checks on 200-edge fixtures. All readers use the full predicate; the shortcut is exposed for callers that want it.
4. **Tenant-scoped identity (new decision, D19).** Node, edge, entity and entity-edge rows are identified by `(tenant_id, id)`: that pair is the primary key of all four tables (schema v3), and every lookup, join, upsert (`ON CONFLICT (tenant_id, id)`), cascade and `apply_event` is keyed by both columns. Two tenants may use the same id; they get independent rows and never see or overwrite each other's. An earlier version of this change kept the global `id` key and refused writes to a row of another tenant (`TenantViolation`). That made the outcome depend on which tenant's event a pod applied first: two pods replaying two tenant logs in different orders ended with different owners for the same id, so digests diverged (review finding #3). Migration v3 rebuilds the four tables with the composite key (DuckDB cannot add a primary key with `ALTER`), drops and re-creates their indexes, and initialises `change_seq` from `seq`. `deterministic_edge_id` already includes the tenant, so linker edge ids are unchanged. `load_subgraph`, `find_related`, `shortest_path`, the digest and the Parquet/Iceberg paths all filter by tenant first, so they needed no other change. The projector still refuses (skip reason `tenant_mismatch`) an event whose payload tenant differs from the log tenant it was read from. `add_entities_atomic` checks that both endpoints of every entity edge are live entities of the same tenant (from the database or the same batch). Entities and entity edges are written locally and are not event-sourced; they are pod-local derived data.
5. **`invalid_at` merge tie-break (D8).** The D8 SQL keeps the existing `invalidated_by` when two invalidations carry the same `invalid_at`, which makes the result depend on apply order. The merge is implemented as the minimum of the pair `(invalid_at, invalidated_by)` (with `NULL` ordered first), which is commutative in all cases.
6. **Memory-node lookup without the `json` extension (task 1.7).** `soft_delete_nodes_by_source_memory_id` used `json_extract_string`, which needs DuckDB's `json` extension; the bundled build does not contain it and autoload needs network, so the call failed in this environment (pre-existing). The lookup now matches `memory_id = ?` or a `LIKE` prefilter on `source_memory_id` confirmed by parsing the JSON in Rust.
7. **Apply-order independence and early local writes (D8, task 2.1).** `apply_event` converges for any order in which, per row, the event creating the row comes before invalidations or soft deletes of that row. An `invalidate_edges` or `soft_delete_*` event for a row that does not exist yet is a no-op; it is not stored as a tombstone. This can only happen on the pod that wrote the event, which applies it locally before the projector has reached lower seqs. It cannot lose the event: the projector replays the whole log from its contiguous position, including the events this pod already applied locally (stale adds are skipped, merges are idempotent), so the invalidation or delete is applied again after the row exists. `graph_projector::tests::early_invalidation_and_delete_converge_after_in_order_replay` pins this. To keep the cascade order-independent, an edge applied after one of its endpoints was soft-deleted inherits the earliest endpoint `deleted_at`.
8. **`seq` vs `change_seq`; delta snapshots.** Invalidations and soft deletes do not bump `seq`: that would make last-writer-wins on `add_*` depend on apply order. Each row has a second column, `change_seq` (schema v3), set to the highest seq of any event that touched the row (adds, invalidations, deletes). Delta snapshots export rows with `change_seq > since`, including tombstones (deleted rows), so invalidation-only and delete-only changes reach deltas (review finding #5). `import_delta_from_parquet` merges in one transaction with the apply semantics: payload last-writer-wins by `seq`, min-merge of `deleted_at` and of `(invalid_at, invalidated_by)`, max of `change_seq`. A delta's `to_seq` is the contiguous position (Deviation 15), not the highest row seq.
9. **Skip reasons.** `graph_projector_apply_skipped_total{reason}` also uses `tenant_mismatch` (payload tenant differs from the log tenant, D19), `malformed` (a v2 payload missing required fields, with an out-of-range weight, or with a timestamp outside years 1–9999) and `apply_error` (Deviation 19). Per task 2.7, `invalid_relation` is counted even though the event is applied (as `related_to` with `legacy_relation`). `GraphProjector::new` now returns `Result` instead of panicking.
10. **`created_at` on re-add.** Following D8, `add_*` last-writer-wins overwrites every payload column, including `created_at`. The writer copies the existing row's `created_at` into the payload (and its `valid_from` when the caller gives none), so a property refresh keeps the original transaction and valid time.
11. **v1 Parquet fixture provenance (task 2.5).** The bundled DuckDB has no `parquet` extension and cannot download one offline. `storage/tests/fixtures/graph_snapshot_v1.parquet` was therefore written by DuckDB 2.0.1 (Python build, which includes parquet) running the pre-v2 export query verbatim. The v2 export and import SQL was checked against that build. The Rust Parquet tests are `#[ignore]` with a reason.
12. **Subgraph load query shape (D12, task 3.3).** Each hop issues **one** query, with the frontier bound as a single `0x1F`-separated list (`IN (SELECT unnest(string_split(?, chr(31))))`), instead of 512-placeholder chunks per direction. Candidate nodes are checked for liveness and tenant with one more query of the same shape, instead of a join on every edge query. The temporal predicate is inlined as `TIMESTAMP` literals built from `DateTime` (`TemporalFilter::sql_predicate_inline`), because DuckDB re-casts a bound string on every row. Measured on the bench fixture (5k nodes and 50k edges; the default bounds admit the whole tenant, 5,000 nodes and 31,854 edges): the load fell from about 215 ms (chunked placeholders plus join) to about 69 ms. Ids that contain `0x1F` are never sent in or admitted from these lists. Edges whose endpoints are both first reached at the last hop are not loaded; they would need a further query.
13. **PPR bench target not met (task 3.6, non-gating).** On the bench fixture, iteration takes about 5.4 ms (in line with the D12 estimate). Load plus iterate has a median of about 73 ms against the 40 ms target. Per-query overhead in DuckDB (about 6–7 ms per query, even for 10 ids) dominates at three hops. The report is printed by the bench and does not gate.
14. **Relation weights.** A relation missing from `RelationWeights` has multiplier `0.0`. Custom relations use the `custom` key. `PprParams::validate` enforces the D12 ranges (damping in [0.05, 0.95], 1–100 iterations, finite tolerance > 0, non-negative finite multipliers). `load_subgraph` rejects bounds above the hard ceilings with `GraphError::InvalidBounds`.
15. **Snapshot seq is the contiguous projector position (review finding #1).** A full snapshot used to record `MAX(seq)` over the tenant's rows. With event sourcing on, the local write path applies its own events before the projector has applied lower seqs written by other pods, so `MAX(seq)` could be above events missing from the snapshot, and restore (snapshot + replay from that seq) lost them. The snapshot seq is now `GraphProjector`'s persisted contiguous position, read under the same writer lock as the export (`DuckDbGraphStore::snapshot_seq_locked`, `export_snapshot`). Every event up to it is in the snapshot; replaying from it re-applies some early local rows, which is idempotent. The projector persists its position in the same critical section as each applied event. With event sourcing off the local sequence is used. `restore_from_s3` sets the projector position to the snapshot seq and replays the log from there with the projector's batch semantics.
16. **Replicated, tenant-scoped purge (review finding #4).** `cleanup_deleted` used to hard-delete old tombstones on whichever pod ran the lifecycle job, across all tenants. A later re-add of a purged id then produced a live row on that pod and a still-deleted row elsewhere (soft deletes win over re-adds). Purge is now an event, `purge_deleted {tenant_id, before}`, appended per tenant that has tombstones older than the cut-off, and applied only by the projector, in log order, on every pod; the writer does not apply it ahead of the log. In-order application is deterministic: rows of that tenant with `deleted_at < before` are removed; a later re-add creates a fresh live row everywhere. A pod that applied a later re-add early converges because the projector replays the purge and then the re-add (`purge_then_readd_converges_with_early_local_apply`). The deletion timestamps compared with `before` come from payloads, never from the applying pod's clock. Remaining assumption: a re-add is not appended *before* a purge whose cut-off is after the re-add's tombstone; that requires clock skew between pods larger than the retention window. Duplicate purge events (several pods running the lifecycle job) are harmless. With event sourcing off the purge is applied locally.
17. **Canonical properties (review finding #9).** `serde_json` is built with `preserve_order` in this workspace (via `bson` and `cedar-policy-core`), so the writer stored properties in caller insertion order with caller number forms (`2.0`), while replicas decoding the same event from Postgres JSONB stored reordered keys and `2`. Stored text and digests then differed. Properties are canonicalised before they are stored, put in payloads or hashed: object keys sorted recursively, integral floats up to 2^53 written as integers (`graph::canonical_json`). The digest also canonicalises the stored text, so rows written before v3 hash the same.
18. **Transactional imports (review finding #2).** Full Parquet and Iceberg imports used to delete the tenant's rows and then insert, without a transaction; a failing insert left the tenant empty. Imports now stage rows (every staged row forced to the target tenant), then delete and insert in one transaction, and check that no other tenant's row count changed; any failure rolls back and keeps the previous graph. Delta imports merge in one transaction (Deviation 8).
19. **Projector error classification (review finding #6).** Every event is applied in its own transaction. A permanent error (DuckDB constraint, conversion, invalid-input, out-of-range or type-mismatch errors; the store's own validation errors) rolls the event back, is logged at `error`, counted as `graph_projector_apply_skipped_total{reason="apply_error"}` and skipped, so one bad event can no longer stall a tenant forever. Other errors (I/O, locks, catalog, out of memory) are transient: the batch stops before the event and the next poll retries it. Unknown errors are treated as transient, because a stall is visible (readiness lag) while a skip loses the event.
20. **Link-queue claim semantics (review findings #7, #8).** `claim` runs in a transaction that first takes one advisory lock (`pg_advisory_xact_lock`), so claims are serialised across pods and each sees all earlier claims; `row_number()` per tenant caps one call at the tenant's remaining room. `max_inflight_per_tenant` therefore holds under concurrent claimers (the reasoning is recorded next to `CLAIM_SQL`). Reclaiming an expired lease counts the lost attempt; when that reaches `max_attempts` (new `claim` argument) the job becomes `dead` with `last_error = "lease expired"`, so a job that crashes its worker cannot loop forever. `try_consume` grants nothing for a limit of 0, and `gc_windows` deletes old budget windows. `InMemoryGraphLinkQueue` mirrors every rule and is unit-tested; the Postgres tests need Docker. Iceberg table names are `{kind}_t{first 32 hex digits of sha256(tenant_id)}` (case-sensitive tenants stay distinct; only `[a-z0-9_]`), and catalog/table identifiers are quoted.
21. **Timestamp range (review finding #10).** Graph timestamps must lie in years 1–9999, the range DuckDB `TIMESTAMP` literals and chrono RFC3339 round-trip. Writes (`valid_from`, `invalid_at`), the `asOf` tool parameter and decoded event payloads are rejected outside it (`graph::validate_graph_ts`); read filters (`TemporalFilter`) are clamped into it, which cannot change results because no stored row lies outside the range.
22. **Event-sourced deletes and batches (review finding #5).** `soft_delete_node`, `soft_delete_nodes_by_source_memory_id` and `add_nodes_and_edges_atomic` now go through the event log when event sourcing is on, like the other writes. Multi-event writes are appended in one Postgres transaction (contiguous seqs) and applied locally in one DuckDB transaction. `add_nodes_and_edges_atomic` validates the whole batch with a dry run in a rolled-back transaction before appending, so a rejected batch appends nothing.
23. **Linker barrier first (review round, M6).** `GraphLinker::process` now waits for the projector barrier after loading the neighbours and *before* consuming budget or calling the LLM, for every job (it is not known before the LLM call whether a `supersedes` link will be proposed). A timeout defers the job by 30 s plus up to 50 % jitter (was 5 s) and spends nothing. The post-LLM barrier for `supersedes` stays; it can only fail when the projector fell behind during the LLM call itself, which is the one remaining case of a re-spent budget unit. Consequence: a lagging projector now also delays jobs without `supersedes` (the test `barrier_is_not_consulted_without_supersedes` was removed). With event sourcing off the barrier is a no-op.
24. **`graph_events` under RLS and app-role grants (review round, M7).** `GraphEventLog::tail` and `head_seq` run in a transaction that sets `app.tenant_id`, as `append_batch` already did, so they return rows under the NOBYPASSRLS `aeterna_app` role. Migration `045_graph_app_grants.sql` grants `aeterna_app` access to `graph_link_jobs` (and its sequence), `llm_job_budget` and `graph_events` (and its sequence), guarded like 042-044.
25. **Projector discovery and poll interval (review round, M5, partial).** Discovery no longer runs `SELECT DISTINCT tenant_id FROM graph_events` (a full scan of a never-truncated log, and empty under RLS). It lists active tenants from the tenants table, as the scheduled per-tenant jobs do, skips tenants whose projector already runs (`GraphProjector::is_running`) and probes the rest with the tenant-scoped `head_seq` (index on `(tenant_id, seq)`). The per-tenant poll interval is configurable (`providers.graph.projector_poll_interval_ms`, env `GR_PROJECTOR_POLL_INTERVAL_MS`, 10 to 60 000 ms) with a default of 500 ms instead of a fixed 100 ms; `ProjectorConfig::default()` keeps 100 ms for tests. Not changed: one polling task per tenant per pod remains, so idle cost still scales with tenants x pods (a multi-tenant tail or LISTEN/NOTIFY would be the redesign).
26. **First graph read waits for the projector (fix round after the e2e run).** A read on a pod that never served the tenant started its projector (21e2915) but still ran against an empty projection. `DuckDbGraphStore::load_subgraph` and `get_neighbors` now call `catch_up_before_first_read`: on the first read of a tenant per pod it starts the projector, reads the event-log head and waits until the projector has applied it, at most `FIRST_READ_CATCH_UP_TIMEOUT` (50 ms, below the 80 ms default retrieval budget). On timeout or error the read proceeds as before; `graph_first_read_catch_up_total{outcome=caught_up|timeout|error}` counts the outcome. Later reads of the tenant on that pod do not wait (a per-pod set of tenants, about the pod's own DuckDB, not shared state). The projector's first tail after `start_tenant` now runs immediately instead of after one poll interval. Tests: `the_first_read_on_a_cold_replica_sees_the_log_head`, `the_first_read_wait_is_bounded`.
27. **Default mode vs. single-anchor links (evidence, no change).** e2e `gap_default_graph_mode_recalls_the_linked_memory` (ignored, pending a product decision): in the linking scenario, `graphMode` omitted (`anchor_intersection`) returns the vector top 4 (the anchor and three distractors); the memory linked only to the anchor is not returned, because with four anchors D19 scores a node reached by a single anchor as 0. `ppr` returns it.
