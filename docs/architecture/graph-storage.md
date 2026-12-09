# Graph Storage

This document describes the memory graph (`memory_nodes` and `memory_edges` in
the DuckDB graph store). The code-intelligence graph and the Postgres graph
backend are separate stores; see [Out-of-scope edge stores](#out-of-scope-edge-stores).

## Partitioning contract

The DuckDB graph cold-start path uses month-based partition keys.

- Partition strategy: `YYYY-MM`
- Partition derivation source: node `created_at`
- Example: a node created at `2026-05-19T08:45:00Z` maps to partition `2026-05`

### Operational rules

- Partitions are treated as immutable once a month closes.
- Live writes always belong to the current month partition.
- Cold-start prewarm and lazy-load paths normalize date-like inputs to the
  canonical `YYYY-MM` partition key before reading from object storage.

Month partitions keep the S3/object-store keyspace predictable, align with the
cold-start lazy-loading model, and avoid unbounded partition fan-out from
per-day or per-event naming.

## Bi-temporal edge model

Each row in `memory_edges` carries two time axes.

| Column           | Axis        | Meaning                                                                              |
| ---------------- | ----------- | ------------------------------------------------------------------------------------ |
| `created_at`     | transaction | When this store learned about the edge. Set by the writer and carried in the event.  |
| `deleted_at`     | transaction | When this store retracted the edge (error correction or delete). `NULL` if live.     |
| `valid_from`     | valid       | When the relationship became true. Defaults to the writer's `created_at`.            |
| `invalid_at`     | valid       | When the relationship stopped being true. `NULL` means it is still valid.            |
| `invalidated_by` | valid       | Id of the edge (typically a `supersedes` edge) or job that caused the invalidation. |

Node rows have no valid time.

### Visibility predicate

For a `TemporalFilter { valid_at: V, known_at: K }`:

```sql
e.valid_from <= V AND (e.invalid_at IS NULL OR e.invalid_at > V)
AND e.created_at <= K AND (e.deleted_at IS NULL OR e.deleted_at > K)
```

- `TemporalFilter::current()` uses `V = K = now()`.
- `TemporalFilter::as_of(V)` sets `K = now()` and filters on valid time `V`.
- The cheaper current-state form (`deleted_at IS NULL AND (invalid_at IS NULL OR invalid_at > now())`
  plus `valid_from <= now`) is exposed for callers that want it. All readers in
  the store use the full predicate.
- Superseding never deletes a row. It sets `invalid_at` and keeps the row for
  as-of queries.
- Invalidations merge as the minimum of `(invalid_at, invalidated_by)`, with
  `NULL` ordered first. The merge is commutative.

### `asOf` on memory search

The memory search request accepts an optional `asOf` field (RFC3339). It is
parsed into a `TemporalFilter` and applied to the graph read. The field is
defined in `cli/src/server/memory_api.rs`.

### Transaction-time history

Transaction-time history lasts only as long as the soft-delete retention window.
Purge is an event (`purge_deleted`) applied by the projector in log order on
every pod (see [Event kinds](#event-kinds-and-the-single-apply-path)). Only rows
with `deleted_at` are purged. Invalidated edges are never purged by retention.

## Typed relations and aliases

`EdgeRelation` in `storage/src/graph.rs` is the single source of relation names.

| Canonical name   | Notes                                  |
| ---------------- | -------------------------------------- |
| `related_to`     | Default. Symmetric.                    |
| `references`     |                                        |
| `depends_on`     |                                        |
| `promotes_to`    |                                        |
| `supersedes`     | Source (newer) supersedes target (older). |
| `specializes`    | Source is a special case of target.    |
| `conflicts_with` | Symmetric.                             |
| `caused_by`      | Source was caused by target.           |

Any other name is a custom relation. It must match `^[a-z][a-z0-9_]{0,63}$` and must not
equal a canonical name or alias.

Aliases are normalised at the write boundary (`EdgeRelation::parse`):

| Input           | Stored as                                         |
| --------------- | ------------------------------------------------- |
| `contradicts`   | `conflicts_with`                                  |
| `generalizes`   | `specializes`, with the endpoints swapped         |
| `relates_to`    | `related_to`                                      |

Storage, events and the digest only ever see canonical strings. Lenient parsing
(`EdgeRelation::parse_lenient`) applies only to v1 data (migration, v1 events,
snapshots without `format_version`). An unknown legacy value becomes
`related_to` with the original kept in `properties.legacy_relation`.

DuckDB has no `ADD CONSTRAINT`, so the relation column is not `CHECK`-constrained.
Validation happens in Rust at the write methods, in the projector and in the
migration.

## Tenant-scoped identity

The primary key of the four graph tables (nodes, edges, entities and entity
edges) is `(tenant_id, id)` (schema v3). Two tenants may use the same id. Their rows are
independent. Every lookup, join, upsert, cascade and `apply_event` is keyed by
both columns.

Edge ids written by the linker are deterministic and include the tenant:

```
"e2:" + hex(sha256(tenant_id 0x00 source_id 0x00 target_id 0x00 canonical_relation))[..32]
```

For symmetric relations the endpoints are sorted first. Helper:
`storage::graph::deterministic_edge_id`.

Memory nodes use `id = memory_id`, `label = "memory"`, `memory_id = Some(memory_id)`,
and `properties = {"layer", "content_hash", "owner"}`. `owner` holds the
memory's stamped owner ids (`user_id`, `agent_id`, `session_id`, `project_id`,
`team_id`, `org_id`, those it has).

## Owner scope (design D5)

Graph reads apply the memory visibility rule
([overview](overview.md#memory-visibility-owner-scope)) to memory nodes:

- A node with a `memory_id` is visible to a caller exactly when the memory is:
  `properties.layer` and `properties.owner` are checked with the same rule
  the memory providers use (`mk_core::visibility`). A memory node without a
  layer is visible only to system jobs; one without owner ids only in the
  Tenant layer. Nodes without a `memory_id` carry no owner.
- An edge is returned only when both endpoints are visible. Linker edges
  carry origin, linker version and confidence; the model's free-text
  rationale is not stored, and each linker prompt holds only memories that
  are pairwise linkable (each visible to the other's owner). `get_neighbors` of a hidden node returns nothing, exactly as for an
  unknown node.
- `find_path` searches only through visible nodes. A path through a hidden
  node is not returned, and a hidden start or end gives the same empty
  result as an unknown node or no path.
- `load_subgraph` (graph re-ranking) admits only visible nodes, so ranking
  and the `supersededBy` / `conflictsWith` annotations never involve a
  hidden memory.
- `search_nodes` applies the limit after dropping hidden nodes.

The filter is applied in the store (`storage::graph::node_visible`) on every
read, from data that arrives through the node's `add_node` event. All
replicas therefore see the same nodes for the same caller; no per-pod state
is involved. The graph linker reads with an all-owners context and writes
the owner ids it reads from each memory. Nodes written before this rule
have no owner ids and become visible again (to their owners) when the
linker next writes them.

The MCP tools `graph_query`, `graph_neighbors` and `graph_path`, the RLM
drill-down and graph re-ranking all read through these methods with the
caller's context.

The separate tables `graph_nodes` / `graph_edges` used by the MCP tools
`graph_link`, `graph_unlink`, `graph_traverse`, `graph_find_path`,
`graph_violations`, `graph_implementations`, `graph_context` and
`graph_related` (`tools/src/graph`) are not created by the server; those
tools fail on every call and hold no memory data.

## Schema versions

| Version | Change                                                                                       |
| ------- | -------------------------------------------------------------------------------------------- |
| 1       | Original `memory_edges` shape.                                                               |
| 2       | Adds `valid_from`, `invalid_at`, `invalidated_by`, relation normalisation. Table is rebuilt. |
| 3       | Composite `(tenant_id, id)` key on the four graph tables. Adds `change_seq`.                 |

The rebuild is used because DuckDB cannot add `NOT NULL` columns or a primary
key with `ALTER` (see Deviation 1 and Deviation 4 in
`openspec/changes/add-temporal-associative-graph/design.md`). File-backed stores
run `CHECKPOINT` after migrations.

## Event kinds and the single apply path

When `providers.graph.event_sourcing_enabled` is on, every mutation is appended to
the Postgres `graph_events` table and then applied to DuckDB.

| Kind                | Payload fields (v = 2)                                                                  | Apply semantics                                                                                    |
| ------------------- | --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `add_node`          | id, label, properties, tenant_id, memory_id, created_at, updated_at                    | Upsert. Last writer wins by log `seq`. Does not touch `deleted_at`.                                 |
| `add_edge`          | id, source_id, target_id, relation, properties, tenant_id, weight, created_at, valid_from | Upsert. Last writer wins by log `seq`. Does not touch `invalid_at`, `invalidated_by`, `deleted_at`. |
| `invalidate_edges`  | tenant_id, edge_ids (1..=500), invalid_at, invalidated_by                              | Min-merge of `(invalid_at, invalidated_by)`. Commutative and idempotent.                          |
| `soft_delete_node`  | tenant_id, id, deleted_at                                                              | `deleted_at = min(existing, given)`. Commutative.                                                  |
| `soft_delete_edge`  | tenant_id, id, deleted_at                                                              | As above.                                                                                          |
| `purge_deleted`     | tenant_id, before                                                                      | Hard-deletes that tenant's rows with `deleted_at < before`. Applied by the projector only.        |

Rules:

- All timestamps are produced by the writer before the append. The projector
  never reads its own clock.
- `apply_event` in `storage/src/graph_projector.rs` is the only code that
  mutates the graph tables. Both the projector and the local write path call it.
- Every event sets `change_seq = max(change_seq, seq)` on the rows it touches.
  Invalidations and deletes do not bump `seq`.
- Properties are stored as canonical JSON (object keys sorted, integral floats
  written as integers up to 2^53). See `graph::canonical_json`.

### Write path

1. Validate the request and build the payload with timestamps.
2. If event sourcing is on: append to `graph_events`, which returns the log `seq`.
   Then apply locally with that `seq`.
3. If event sourcing is off: apply locally with the local sequence.

Mixing the two modes on one database is unsupported. The startup log states which
mode is in use.

### Projector

One task per tenant per pod. It polls `graph_events` every 100 ms (`poll_interval`)
and applies each event in its own transaction. Its position is persisted in the
same critical section as each applied event.

- A permanent apply error rolls back that event, logs it at `error`, and skips it
  (`apply_error`).
- A transient error (I/O, locks, catalog) stops the batch before that event and
  the next poll retries it.
- An event whose payload tenant differs from the log tenant is skipped
  (`tenant_mismatch`).

## Digest

`graph_verify::compute_digest(tenant_id)` produces a SHA-256 digest. Its format
is `v2` and it starts with the literal `aeterna-graph-digest-v2`.

- Nodes: `(id, label, properties, memory_id)` for rows with `deleted_at IS NULL`.
- Edges: `(id, source_id, target_id, relation, properties, weight, created_at,
  valid_from, invalid_at, invalidated_by)` for rows with `deleted_at IS NULL`.
- Rows are ordered by id. Fields are separated by `0x1F`. Weight is rendered
  with 17 significant digits. Timestamps use `%Y-%m-%dT%H:%M:%S%.6fZ`.

Pods are compared through `GET /api/v1/internal/graph/digest`. The digest changes
for every tenant when moving from v1 to v2 (all pods must upgrade together).

## Snapshots

- `snapshot_full` records `snapshot_seq` in the object metadata. The value is the
  projector's contiguous applied position, not `MAX(seq)` over the rows. Every
  event up to it is in the snapshot.
- Parquet export uses `format_version = 2` with one shared row type for nodes
  and edges. Invalidated rows and tombstones are exported.
- Delta snapshots export rows with `change_seq > since`, including tombstones.
- `restore_from_s3` loads the full snapshot and deltas, then replays the log
  from `snapshot_seq`. Replay is idempotent.
- Imports run in one transaction. A failure rolls back and keeps the previous
  graph.

## Link-job queue and LLM budget

Migration `storage/migrations/041_graph_link_jobs.sql` creates two control-plane
tables. Neither enables RLS, because the linker must scan across tenants to claim
jobs. Neither holds memory content.

| Table             | Purpose                                                                  |
| ----------------- | ------------------------------------------------------------------------ |
| `graph_link_jobs` | One row per `(tenant_id, memory_id, linker_version)`. Status: `pending`, `leased`, `done`, `skipped`, `dead`. |
| `llm_job_budget`  | Hourly call counter per `(tenant_id, job_kind, window_start)`. Shared with the consolidation jobs. |

- Enqueue is `ON CONFLICT DO NOTHING`.
- Claim uses `FOR UPDATE SKIP LOCKED` with a lease (`lease_expires_at`). An
  expired lease can be reclaimed. Reclaiming counts a lost attempt. When the
  attempts reach `max_attempts` the job becomes `dead`.
- Claims are serialised with `pg_advisory_xact_lock`, so `max_inflight_per_tenant`
  holds across pods.
- `complete`, `fail` and `defer` only update rows whose `lease_owner` matches,
  so a worker with an expired lease cannot overwrite another worker's result.
- Failures back off exponentially: `min(2^attempts × 10 s, 1 h)`.
- Budget consume is one atomic `INSERT ... ON CONFLICT DO UPDATE ... WHERE calls < limit`.
  It returns no row when the window is exhausted. A limit of 0 grants nothing.
- Done, skipped and dead rows older than 7 days are deleted by the
  `graph_link_jobs_gc` lifecycle task (daily, under the Redis lock).

## Linker worker

`cli/src/server/graph_linker_worker.rs` runs on every replica. It is not a
singleton. Each job:

1. Claims a job and loads the subject memory.
2. Finds neighbours with vector search (`top_k`, `min_similarity`).
3. Consumes one LLM budget unit. If the budget is exhausted, the job is deferred.
4. Asks the proposer for links. Targets must be in the neighbour set.
5. Validates links: relation parses strictly, confidence is at least
   `min_confidence`, and at most `max_edges_per_memory` are kept.
6. Upserts memory nodes and edges with deterministic ids.
7. For each `supersedes` edge, waits for the projector barrier (2 s timeout), then
   emits one `invalidate_edges` event.

### Refuse-to-start rule

With `providers.graph.linker.require_event_sourcing = true` (the default), the
worker refuses to start when event sourcing is off. It logs an error and sets
`graph_linker_worker_enabled` to `0`. Without that requirement it runs without
the barrier. Cross-pod correctness needs the event log, so the default refuses.

The linker is off by default (`GR_LINKER_ENABLED=false`).

## Retrieval modes

`GraphRetrievalMode` is defined in `memory/src/graph_retrieval.rs`.

| Mode                 | Behaviour                                                                                                                                 |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `off`                | No graph re-ranking.                                                                                                                      |
| `fixed_depth`        | Anchors plus nodes within 2 hops, ranked by hop distance, then edge weight, then id.                                                      |
| `anchor_intersection` | **Default.** Loads one bounded subgraph, runs one BFS per anchor in memory, and ranks by how many anchors reach a node and the summed hop distance. |
| `ppr`                | Opt-in. Personalized PageRank over the bounded subgraph (see below). Failed its evaluation gate.                                          |

### anchor_intersection

- Loads the subgraph once with `load_subgraph` (current or `as_of` validity,
  `max_hops` from `PprConfig`). Runs one BFS per anchor inside `spawn_blocking`.
  It does not call `find_related` per anchor.
- Candidates are non-anchor nodes within `max_hops` of at least one anchor.
  Ranking: anchors reaching the node (descending), summed hop distance
  (ascending), node id.
- Fusion: `final = λ · graph_norm + (1 − λ) · vec_sim`, with
  `graph_norm = (count + 1/(1 + sum_dist)) / (anchors + 1)`, `λ = fusion_lambda`.
- Known limit: with several anchors where only one is relevant, nodes reachable
  only from the relevant anchor are not eligible.

### ppr (opt-in)

Power iteration over the subgraph in `storage/src/graph_ppr.rs` (a pure function).
Transitions are undirected. Each edge contributes `weight × relation_multiplier`
in both directions. Default multipliers: `related_to 1.0`, `references 0.8`,
`depends_on 1.0`, `caused_by 1.0`, `specializes 0.8`, `promotes_to 0.6`,
`supersedes 0.5`, `conflicts_with 0.0`, `custom 0.5`. A relation missing from the
map has multiplier `0.0`.

PPR does not pass the retrieval-quality gate. The evaluation is recorded in
`openspec/changes/add-temporal-associative-graph/design.md` (D20):

- On the multi-anchor-2 category, PPR recall@10 was 0.000. The answer ranked
  near 16 (recall@20 = 1.000). Each anchor sends most of its mass to its own
  one-hop neighbours, which outranks the node where the walks converge.
- Latency: the bench median for load plus iterate was about 73 ms, against a 40 ms
  bench target. The gate for p95 total PPR latency is 60 ms. Per-query DuckDB
  overhead dominates at three hops (Deviation 13).
- Because PPR failed, `ppr` is not the default. `anchor_intersection` is the
  default, and the same four gate conditions must be evaluated for it.

The design records a recall@10 of 1.000 on multi-anchor-2 and multi-anchor-3 for
the multi-seed `find_related` adaptation that `anchor_intersection` is modelled
on. It does not record a measured recall for `anchor_intersection` itself, and no
gate result for it is recorded in the change documents. The full eval
(`storage/tests/graph_retrieval_eval.rs`) is `#[ignore]` and its output is not
committed.

The shared-hub case (several anchors reaching one hub, where the relevant memory
sits beyond it) is unsolved for both `anchor_intersection` and `ppr`.

### Fallbacks

A PPR or graph error, or a timeout (`timeout_ms`, covering load and BFS), returns
the vector-only result with `fallback` set. The request does not fail.

## Out-of-scope edge stores

Three edge stores exist. Only `memory_edges` is covered by this document.

| Store                              | Location                             | Status                                                                                  |
| ---------------------------------- | ------------------------------------ | --------------------------------------------------------------------------------------- |
| Code-intelligence `graph_edges`    | `storage/src/code_graph.rs`          | Written by the MCP `graph_link` tool. Different domain and write path. Not bi-temporal. |
| Postgres graph `graph_edges`       | `storage/src/postgres.rs`, feature `postgres-graph` | New methods return `Unsupported`. Not bi-temporal.                          |
| Entity edges (DuckDB)              | `storage/src/graph_duckdb.rs` (entity tables) | Pod-local derived data. Written locally, not event-sourced. Not bi-temporal.   |

Merging the stores is a follow-up proposal.

## Configuration

Keys use the `GR_` prefix and map to `providers.graph.*` in `config/src/config.rs`.

| Key                                                   | Env                                  | Default                 |
| ----------------------------------------------------- | ------------------------------------ | ----------------------- |
| `providers.graph.event_sourcing_enabled`              | `GR_EVENT_SOURCING_ENABLED`          | `false`                 |
| `providers.graph.retrieval.default_mode`              | `GR_RETRIEVAL_DEFAULT_MODE`          | `anchor_intersection`   |
| `providers.graph.ppr.anchors`                         | `GR_PPR_ANCHORS`                     | `10`                    |
| `providers.graph.ppr.max_hops`                        | `GR_PPR_MAX_HOPS`                    | `3`                     |
| `providers.graph.ppr.max_nodes`                       | `GR_PPR_MAX_NODES`                   | `5000`                  |
| `providers.graph.ppr.max_edges`                       | `GR_PPR_MAX_EDGES`                   | `50000`                 |
| `providers.graph.ppr.damping`                         | `GR_PPR_DAMPING`                     | `0.5`                   |
| `providers.graph.ppr.max_iterations`                  | `GR_PPR_MAX_ITERATIONS`              | `30`                    |
| `providers.graph.ppr.tolerance`                       | `GR_PPR_TOLERANCE`                   | `1e-6`                  |
| `providers.graph.ppr.timeout_ms`                      | `GR_PPR_TIMEOUT_MS`                  | `80`                    |
| `providers.graph.ppr.fusion_lambda`                   | `GR_PPR_FUSION_LAMBDA`               | `0.5`                   |
| `providers.graph.ppr.superseded_penalty`              | `GR_PPR_SUPERSEDED_PENALTY`          | `0.3`                   |
| `providers.graph.ppr.relation_weights`                | (config file only)                   | see Relation multipliers |
| `providers.graph.linker.enabled`                      | `GR_LINKER_ENABLED`                  | `false`                 |
| `providers.graph.linker.require_event_sourcing`       | `GR_LINKER_REQUIRE_EVENT_SOURCING`   | `true`                  |
| `providers.graph.linker.top_k`                        | `GR_LINKER_TOP_K`                    | `8`                     |
| `providers.graph.linker.min_similarity`               | `GR_LINKER_MIN_SIMILARITY`           | `0.55`                  |
| `providers.graph.linker.min_confidence`               | `GR_LINKER_MIN_CONFIDENCE`           | `0.6`                   |
| `providers.graph.linker.max_edges_per_memory`         | `GR_LINKER_MAX_EDGES_PER_MEMORY`     | `5`                     |
| `providers.graph.linker.llm_calls_per_tenant_per_hour`| `GR_LINKER_LLM_CALLS_PER_HOUR`       | `120`                   |
| `providers.graph.linker.max_attempts`                 | `GR_LINKER_MAX_ATTEMPTS`             | `5`                     |
| `providers.graph.linker.lease_secs`                   | `GR_LINKER_LEASE_SECS`               | `120`                   |
| `providers.graph.linker.poll_interval_ms`             | `GR_LINKER_POLL_INTERVAL_MS`         | `1000`                  |
| `providers.graph.linker.concurrency_per_pod`          | `GR_LINKER_CONCURRENCY`              | `2`                     |
| `providers.graph.linker.max_inflight_per_tenant`      | `GR_LINKER_MAX_INFLIGHT_PER_TENANT`  | `2`                     |
| `providers.graph.linker.barrier_timeout_ms`           | `GR_LINKER_BARRIER_TIMEOUT_MS`       | `2000`                  |

Ranges follow the hard ceilings: anchors 1–50, max_hops 1–4, max_nodes 1–20000,
max_edges 1–200000, damping 0.05–0.95, max_iterations 1–100, timeout_ms 1–10000.
`fusion_lambda` must be in `[0, 1]`.

### Relation multipliers

`relation_weights` is set in the config file only. Keys are canonical relation
names, plus `custom` for all custom relations. The defaults are listed under
[ppr (opt-in)](#ppr-opt-in).

## Metrics

Labels never carry `tenant_id`. Tenant appears only in tracing span fields.

| Metric                                  | Type      | Description                                                                 |
| --------------------------------------- | --------- | --------------------------------------------------------------------------- |
| `graph_nodes_total`                     | Gauge     | Total live nodes per tenant                                                 |
| `graph_edges_total`                     | Gauge     | Total live edges per tenant                                                 |
| `graph_traversal_depth`                 | Histogram | Traversal depth per query                                                   |
| `graph_duckdb_lock_wait_ms`             | Histogram | Writer lock acquisition latency                                             |
| `graph_partition_load_ms`               | Histogram | Cold-start partition load latency                                           |
| `graph_snapshot_bytes`                  | Histogram | Bytes written in snapshots                                                  |
| `graph_ppr_latency_ms{phase}`           | Histogram | PPR latency. `phase` is `load`, `iterate` or `total`                        |
| `graph_ppr_subgraph_nodes`              | Histogram | Nodes in the loaded subgraph                                                |
| `graph_ppr_subgraph_edges`              | Histogram | Edges in the loaded subgraph                                                |
| `graph_ppr_truncated_total`             | Counter   | Subgraph loads truncated by the bounds                                      |
| `graph_ppr_fallbacks_total{reason}`     | Counter   | Fallbacks to vector-only results. `reason` is `timeout`, `error` or `no_seeds` |
| `graph_ppr_iterations`                  | Histogram | Power-iteration rounds per query                                            |
| `graph_linker_jobs_total{outcome}`      | Counter   | Linker job outcomes: `linked`, `skipped`, `deferred`, `failed`, `dead`      |
| `graph_linker_queue_depth`              | Gauge     | Pending link jobs. Sampled every 30 s by one replica under the lifecycle lock |
| `graph_linker_job_latency_ms`           | Histogram | Linker job latency                                                          |
| `graph_linker_edges_written_total{relation}` | Counter | Edges written by the linker, by canonical relation                      |
| `graph_linker_invalidations_total`      | Counter   | Edges invalidated by the linker                                             |
| `graph_linker_rejected_links_total{reason}` | Counter | Proposed links dropped: `unknown_target`, `bad_relation`, `low_confidence`, `over_cap`, `parse` |
| `graph_linker_budget_exhausted_total`   | Counter   | LLM budget refusals                                                         |
| `graph_linker_enqueue_failures_total`   | Counter   | Failed link-job enqueues from `add`                                         |
| `graph_linker_worker_enabled`           | Gauge     | `1` when the linker worker runs on this pod, `0` when it refused to start   |
| `graph_projector_apply_skipped_total{reason}` | Counter | Events skipped by the projector: `stale_seq`, `unknown_kind`, `tenant_mismatch`, `malformed`, `apply_error`, `invalid_relation` |
| `graph_write_lock_wait_seconds`         | Histogram | Writer lock wait time                                                       |
| `graph_retrieval_hydration_dropped_total` | Counter | Graph nodes dropped because their memory no longer exists                 |

## Known limitations

- Entities and entity edges are not event-sourced. They are pod-local derived data
  (Deviation 4 in `design.md`).
- Purge (`purge_deleted`) assumes bounded clock skew between pods. A re-add
  appended before a purge whose cut-off is after the re-add's tombstone needs
  skew larger than the retention window (Deviation 16).
- The bi-temporal model is for `memory_edges` only. Nodes have no valid time.
- Transaction-time history is limited by the soft-delete retention window.
- Integration tests that need Postgres or object storage are `#[ignore]` and were
  not run in the authoring environment. The Parquet tests are `#[ignore]` with a
  reason (Deviation 11). The Postgres link-queue tests need Docker (Deviation 20).
- PPR does not pass its evaluation gate. The shared-hub case is unsolved for both
  `anchor_intersection` and `ppr`.
- The linker can miss a concurrent write during the projector barrier. The result
  is consistent across pods but possibly incomplete, and the next `supersedes` on
  that node repairs it.
