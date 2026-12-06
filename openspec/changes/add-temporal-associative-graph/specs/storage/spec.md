## ADDED Requirements

### Requirement: Bi-Temporal Memory Edges
The DuckDB `memory_edges` table SHALL record transaction time (`created_at`, `deleted_at`) and valid time (`valid_from`, `invalid_at`, `invalidated_by`) for every edge. Superseding or invalidating an edge SHALL set `invalid_at` and SHALL NOT delete the row. Every graph read operation SHALL accept a `TemporalFilter`. `TemporalFilter::current()` SHALL return only edges that are not deleted and whose valid interval contains the current time.

#### Scenario: Invalidated edge hidden from current reads
- **WHEN** an edge with `valid_from = T0` is invalidated with `invalid_at = T1`
- **THEN** `get_neighbors` with `TemporalFilter::current()` SHALL NOT return the edge
- **AND** `get_neighbors` with `TemporalFilter::as_of(t)` for `T0 <= t < T1` SHALL return the edge
- **AND** the row SHALL still exist in `memory_edges`

#### Scenario: Future-valid edge hidden
- **WHEN** an edge is written with `valid_from` later than now
- **THEN** current reads SHALL NOT return it until `valid_from` has passed

#### Scenario: Invalidation is commutative
- **WHEN** two invalidations of the same edge with `invalid_at = T2` and `invalid_at = T1` (where `T1 < T2`) are applied in either order
- **THEN** the stored `invalid_at` SHALL be `T1`
- **AND** `invalidated_by` SHALL be the id supplied with the `T1` invalidation

#### Scenario: Retention does not purge invalidated edges
- **WHEN** `cleanup_deleted` runs
- **THEN** it SHALL hard-delete only rows whose `deleted_at` is older than the cutoff
- **AND** rows that are invalidated but not deleted SHALL be retained

### Requirement: Graph Schema Migration v2
The graph store SHALL upgrade an existing v1 DuckDB database to schema version 2 at startup through the existing versioned migration mechanism. The upgrade SHALL rebuild `memory_edges` with the bi-temporal columns, set `valid_from = created_at` for existing rows, and normalise existing relation strings. A fresh database SHALL be created directly at version 2, and re-running the migration SHALL be a no-op.

#### Scenario: v1 file upgrades
- **WHEN** a store opens a DuckDB file created with the v1 schema and containing edges with relations `RELATES_TO` and `has`
- **THEN** `get_current_schema_version()` SHALL return 2
- **AND** every edge SHALL have `valid_from` equal to its `created_at` and `invalid_at` NULL
- **AND** `RELATES_TO` SHALL be stored as `related_to`
- **AND** `has` SHALL be stored as `related_to` with `properties.legacy_relation = "has"`

#### Scenario: Idempotent re-open
- **WHEN** an already-migrated database is opened again
- **THEN** no migration SHALL run and the migration history SHALL be unchanged

### Requirement: Graph Writes Never Cross Tenants
Node, edge, entity and entity-edge ids SHALL be unique across tenants. A write through any graph store API, and any replayed graph event, SHALL be refused when the target id already belongs to a different tenant, and SHALL NOT modify that row.

#### Scenario: Cross-tenant id reuse refused
- **WHEN** tenant A owns node `n1` and tenant B calls `add_node` with id `n1`
- **THEN** the call SHALL fail with a tenant-violation error
- **AND** tenant A SHALL still read its own label and properties for `n1`
- **AND** the same SHALL hold for edges, `add_nodes_and_edges_atomic` and `add_entities_atomic`

#### Scenario: Replayed event cannot cross tenants
- **WHEN** the projector applies an `add_node` or `add_edge` event whose id belongs to another tenant
- **THEN** the row SHALL be left unchanged and the event SHALL be counted as skipped with reason `tenant_mismatch`

### Requirement: Typed Edge Relations
Memory-graph edges SHALL carry an `EdgeRelation` from the canonical vocabulary `related_to`, `references`, `depends_on`, `promotes_to`, `supersedes`, `specializes`, `conflicts_with`, `caused_by`, or a custom name matching `^[a-z][a-z0-9_]{0,63}$` that does not collide with a canonical name or alias. Storage, events and digests SHALL contain only canonical strings. The CLI SHALL derive its relation list from this vocabulary.

#### Scenario: Alias normalisation
- **WHEN** a caller adds an edge A→B with relation `contradicts`
- **THEN** the stored relation SHALL be `conflicts_with`

#### Scenario: Generalizes is stored inverted
- **WHEN** a caller adds an edge A→B with relation `generalizes`
- **THEN** the stored edge SHALL be B→A with relation `specializes`

#### Scenario: Invalid relation rejected on write
- **WHEN** a caller adds an edge with relation `Has Part!`
- **THEN** `add_edge` SHALL return a validation error and no event SHALL be appended

#### Scenario: Lenient replay of legacy events
- **WHEN** the projector applies a pre-v2 event whose relation is not canonical
- **THEN** it SHALL store `related_to`, keep the original in `properties.legacy_relation`, increment `graph_projector_apply_skipped_total{reason="invalid_relation"}`, and continue projecting

### Requirement: Deterministic Graph Event Apply
All mutations of `memory_nodes` and `memory_edges` SHALL go through one apply function shared by the local write path and the projector. That function SHALL NOT read the wall clock. Upserts SHALL be last-writer-wins by log `seq`, and invalidation and soft delete SHALL merge timestamps by minimum. With event sourcing enabled, the local write path SHALL use the `seq` returned by the event log.

#### Scenario: Apply order does not matter
- **WHEN** the same set of `add_edge`, `invalidate_edges` and `soft_delete_edge` events is applied to two empty stores in two different orders
- **THEN** both stores SHALL produce identical v2 digests

#### Scenario: Stale update ignored
- **WHEN** an `add_edge` event with `seq = 5` is applied after an `add_edge` event for the same id with `seq = 9`
- **THEN** the stored row SHALL keep the values from `seq = 9`

### Requirement: Complete Graph Event Payloads
Graph event payloads (version 2) SHALL carry every persisted column, including `weight`, `created_at`, `valid_from`, `memory_id` and `deleted_at`, with timestamps chosen by the writer before the append. A new `invalidate_edges` event kind SHALL carry explicit edge ids, `invalid_at` and `invalidated_by`.

#### Scenario: Invalidation replicated by explicit ids
- **WHEN** a writer invalidates edges E1 and E2
- **THEN** exactly one `invalidate_edges` event listing E1 and E2 SHALL be appended
- **AND** every pod applying it SHALL invalidate exactly E1 and E2

#### Scenario: Weight survives replication
- **WHEN** pod A writes an edge with `weight = 0.42` and pod B applies it from the log
- **THEN** pod B SHALL store `weight = 0.42`

### Requirement: Graph Digest v2
The consistency digest SHALL cover node `id`, `label`, `properties`, `memory_id`, and edge `id`, `source_id`, `target_id`, `relation`, `properties`, `weight`, `created_at`, `valid_from`, `invalid_at`, `invalidated_by`, for rows that are not deleted, in id order, with a fixed version prefix and a fixed timestamp format.

#### Scenario: Validity drift detected
- **WHEN** two pods hold the same edges but differ only in one edge's `invalid_at`
- **THEN** their digests SHALL differ

#### Scenario: Weight drift detected
- **WHEN** two pods differ only in one edge's `weight`
- **THEN** their digests SHALL differ

### Requirement: Named-Column Graph Snapshots
Parquet full and delta snapshots and Iceberg sync SHALL use an explicit, named column list (format version 2) that includes the bi-temporal columns and `weight`. Snapshots SHALL include edges that are invalidated but not deleted. Import SHALL read by column name and SHALL accept version-1 files by defaulting `valid_from` to `created_at` and `invalid_at` to NULL.

#### Scenario: Round trip keeps validity
- **WHEN** a tenant with one invalidated edge is exported and imported into an empty store
- **THEN** the imported edge SHALL have the same `valid_from`, `invalid_at`, `invalidated_by` and `weight`

#### Scenario: v1 snapshot still imports
- **WHEN** a version-1 Parquet snapshot is imported
- **THEN** the import SHALL succeed and every edge SHALL be currently valid with `valid_from = created_at`

### Requirement: Bounded Subgraph Loading
The graph store SHALL provide `load_subgraph(ctx, seeds, bounds, at)`. It SHALL return a tenant-scoped, temporally filtered subgraph found by breadth-first expansion from the seeds, limited by `max_hops`, `max_nodes` and `max_edges`. When it hits a limit it SHALL truncate deterministically: nodes in order of incident edge weight descending, then node id ascending. It SHALL report truncation, and it SHALL NOT return nodes or edges of any other tenant.

#### Scenario: Bounds respected
- **WHEN** `load_subgraph` is called with `max_nodes = 100` on a graph where 3 hops reach 1 000 nodes
- **THEN** the result SHALL contain exactly 100 nodes and `truncated = true`
- **AND** two calls with identical inputs SHALL return identical subgraphs

#### Scenario: Tenant isolation
- **WHEN** tenant A and tenant B each have edges, and a seed list names nodes of both tenants
- **THEN** `load_subgraph` under tenant A SHALL return only tenant A's nodes and edges

### Requirement: Personalized PageRank Computation
The storage crate SHALL provide a pure, deterministic `personalized_pagerank` function over a loaded subgraph. The function SHALL treat edges as undirected, scale transitions by `weight × relation multiplier`, return dangling-node mass to the personalization vector, and stop when the L1 change falls below `tolerance` or when `max_iterations` is reached. `conflicts_with` SHALL have multiplier 0 by default. Scores SHALL be non-negative and sum to 1.

#### Scenario: Seed proximity ordering
- **WHEN** PPR runs on the path graph S–A–B with seed S
- **THEN** score(S) > score(A) > score(B) and the scores SHALL sum to 1 within 1e-9

#### Scenario: Conflicts do not spread activation
- **WHEN** the seed S is connected to node C only by a `conflicts_with` edge
- **THEN** score(C) SHALL be 0

#### Scenario: Determinism
- **WHEN** PPR runs twice on the same subgraph and seeds, with the edges supplied in different orders
- **THEN** the score vectors SHALL be bitwise identical

### Requirement: Graph Link Job Queue
The platform SHALL provide a durable Postgres-backed queue (`graph_link_jobs`) for write-time linking. Enqueue SHALL be idempotent per `(tenant_id, memory_id, linker_version)`. Claims SHALL use `FOR UPDATE SKIP LOCKED` with an expiring lease and a per-tenant in-flight cap. Completion, failure and deferral SHALL succeed only for the current lease owner. Failures SHALL back off exponentially and become `dead` after `max_attempts`. The queue SHALL NOT store memory content.

#### Scenario: Exactly-once processing across replicas
- **WHEN** three workers concurrently claim from a queue of 100 pending jobs
- **THEN** each job SHALL be leased by exactly one worker at a time
- **AND** all 100 jobs SHALL reach a terminal status

#### Scenario: Expired lease reclaimed
- **WHEN** worker W1 leases a job and does not finish before `lease_expires_at`
- **THEN** worker W2 SHALL be able to claim it
- **AND** a later `complete` call from W1 SHALL NOT change the job

#### Scenario: Duplicate enqueue ignored
- **WHEN** the same memory is enqueued twice for the same linker version
- **THEN** only one job row SHALL exist

### Requirement: Per-Tenant Background LLM Budget
The platform SHALL meter background LLM calls per `(tenant_id, job_kind)` per hourly window in the Postgres table `llm_job_budget`, using an atomic conditional increment. A call SHALL be made only after a unit has been consumed successfully. When the budget is exhausted, the caller SHALL defer the work to the end of the window without counting a failure.

#### Scenario: Budget enforced under concurrency
- **WHEN** 10 workers concurrently try to consume from a budget of 5 calls per hour for one tenant
- **THEN** exactly 5 consumes SHALL succeed in that window
