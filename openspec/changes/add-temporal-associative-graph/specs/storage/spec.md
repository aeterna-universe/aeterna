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

#### Scenario: Purge is replicated and tenant-scoped
- **WHEN** `cleanup_deleted` runs with event sourcing enabled
- **THEN** it SHALL append one `purge_deleted` event per tenant with old tombstones and SHALL NOT hard-delete rows ahead of the projector
- **AND** every pod SHALL apply the purge at its log position, so a node that is deleted, purged and re-added SHALL be live on every pod

### Requirement: Graph Schema Migration v2
The graph store SHALL upgrade an existing v1 DuckDB database to schema version 2 at startup through the existing versioned migration mechanism. The upgrade SHALL rebuild `memory_edges` with the bi-temporal columns, set `valid_from = created_at` for existing rows, and normalise existing relation strings.

#### Scenario: v1 file upgrades
- **WHEN** a store opens a DuckDB file created with the v1 schema and containing edges with relations `RELATES_TO` and `has`
- **THEN** `get_current_schema_version()` SHALL return 3
- **AND** every edge SHALL have `valid_from` equal to its `created_at` and `invalid_at` NULL
- **AND** `RELATES_TO` SHALL be stored as `related_to`
- **AND** `has` SHALL be stored as `related_to` with `properties.legacy_relation = "has"`

### Requirement: Graph Schema Migration v3
Migration v3 SHALL rebuild `memory_nodes`, `memory_edges`, `entities` and `entity_edges` with primary key `(tenant_id, id)` and a `change_seq` column. A fresh database SHALL be created directly at the latest version (3), and re-running the migrations SHALL be a no-op.

#### Scenario: Idempotent re-open
- **WHEN** an already-migrated database is opened again
- **THEN** no migration SHALL run and the migration history SHALL be unchanged

### Requirement: Graph Writes Never Cross Tenants
Node, edge, entity and entity-edge rows SHALL be identified by `(tenant_id, id)` (schema version 3). Every write through any graph store API, and any replayed graph event, SHALL read and modify only rows of its own tenant. The same id used by two tenants SHALL give two independent rows.

#### Scenario: Same id in two tenants gives independent rows
- **WHEN** tenant A owns node `n1` and tenant B calls `add_node` with id `n1`
- **THEN** the call SHALL succeed and create tenant B's own row
- **AND** tenant A SHALL still read its own label and properties for `n1`
- **AND** the same SHALL hold for edges, `add_nodes_and_edges_atomic` and `add_entities_atomic`

#### Scenario: Apply order across tenants does not matter
- **WHEN** two pods apply the logs of tenants A and B, which both use id `n1`, in different orders
- **THEN** both pods SHALL hold the same rows and the same per-tenant digests

#### Scenario: Replayed event cannot cross tenants
- **WHEN** the projector reads an event from tenant A's log whose payload names tenant B
- **THEN** no row SHALL change and the event SHALL be counted as skipped with reason `tenant_mismatch`

#### Scenario: Entity edges stay inside the tenant
- **WHEN** `add_entities_atomic` is called with an entity edge whose endpoint is not a live entity of the calling tenant
- **THEN** the call SHALL fail and nothing SHALL be written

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

#### Scenario: Property key order does not matter
- **WHEN** the writer stores properties `{"zeta": 1, "alpha": 2.0}` and a replica decodes the same event as `{"alpha": 2, "zeta": 1}`
- **THEN** the stored properties text and the digests SHALL be identical

### Requirement: Named-Column Graph Snapshots
Parquet full and delta snapshots and Iceberg sync SHALL use an explicit, named column list (format version 2) that includes the bi-temporal columns and `weight`. Snapshots SHALL include edges that are invalidated, and deleted rows as tombstones. A snapshot SHALL record as its seq the projector's contiguous applied position, read under the same lock as the export. Delta snapshots SHALL contain every row changed (added, invalidated or deleted) after the previous delta.

#### Scenario: Round trip keeps validity
- **WHEN** a tenant with one invalidated edge is exported and imported into an empty store
- **THEN** the imported edge SHALL have the same `valid_from`, `invalid_at`, `invalidated_by` and `weight`

#### Scenario: Restore after projector lag loses nothing
- **WHEN** a pod has applied its own event at seq 2 locally while seq 1 from another pod is not yet applied, and a snapshot is taken
- **THEN** the snapshot seq SHALL be at most 0, and restoring the snapshot and replaying the log SHALL yield both rows

### Requirement: Graph Snapshot Import
A full snapshot import SHALL replace the tenant's graph in one transaction and SHALL force every row to the target tenant. Import SHALL read by column name and SHALL accept version-1 files by defaulting `valid_from` to `created_at` and `invalid_at` to NULL.

#### Scenario: Failed import keeps previous data
- **WHEN** a full import fails part-way
- **THEN** the tenant's previous graph SHALL be unchanged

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
The platform SHALL provide a durable Postgres-backed queue (`graph_link_jobs`) for write-time linking. Enqueue SHALL be idempotent per `(tenant_id, memory_id, linker_version)`. The queue SHALL NOT store memory content.

#### Scenario: Duplicate enqueue ignored
- **WHEN** the same memory is enqueued twice for the same linker version
- **THEN** only one job row SHALL exist

### Requirement: Graph Link Job Leases
Claims SHALL use `FOR UPDATE SKIP LOCKED` with an expiring lease and a per-tenant in-flight cap. Completion, failure and deferral SHALL succeed only for the current lease owner. The per-tenant cap SHALL hold for a single claim call and across concurrent claimers.

#### Scenario: Exactly-once processing across replicas
- **WHEN** three workers concurrently claim from a queue of 100 pending jobs
- **THEN** each job SHALL be leased by exactly one worker at a time
- **AND** all 100 jobs SHALL reach a terminal status

#### Scenario: Expired lease reclaimed
- **WHEN** worker W1 leases a job and does not finish before `lease_expires_at`
- **THEN** worker W2 SHALL be able to claim it
- **AND** a later `complete` call from W1 SHALL NOT change the job

#### Scenario: Per-tenant cap under concurrent claimers
- **WHEN** ten workers concurrently claim with `max_inflight_per_tenant = 3` from 30 pending jobs of one tenant
- **THEN** exactly 3 jobs of that tenant SHALL be leased

### Requirement: Graph Link Job Retries
Failures SHALL back off exponentially and the job SHALL become `dead` after `max_attempts`; reclaiming an expired lease SHALL count as a failed attempt.

#### Scenario: Crashing job becomes dead
- **WHEN** a job's lease expires `max_attempts` times without completion
- **THEN** the job SHALL be `dead` and SHALL NOT be claimed again

### Requirement: Per-Tenant Background LLM Budget
The platform SHALL meter background LLM calls per `(tenant_id, job_kind)` per hourly window in the Postgres table `llm_job_budget`, using an atomic conditional increment. A call SHALL be made only after a unit has been consumed successfully. When the budget is exhausted, the caller SHALL defer the work to the end of the window without counting a failure.

#### Scenario: Budget enforced under concurrency
- **WHEN** 10 workers concurrently try to consume from a budget of 5 calls per hour for one tenant
- **THEN** exactly 5 consumes SHALL succeed in that window

#### Scenario: Zero budget
- **WHEN** the budget limit is 0
- **THEN** no consume SHALL succeed

### Requirement: Projector Error Handling
The graph projector SHALL apply each event in its own transaction. An event that fails with a permanent error SHALL be rolled back, logged, counted as `graph_projector_apply_skipped_total{reason="apply_error"}` and skipped. An event that fails with a transient error SHALL stop the batch and be retried on the next poll.

#### Scenario: Poison event does not stall the tenant
- **WHEN** events 1, 2 and 3 are applied and event 2 fails with a constraint error
- **THEN** events 1 and 3 SHALL be applied, event 2 SHALL be counted as skipped, and the position SHALL be 3

### Requirement: Graph Timestamp Range
Graph timestamps SHALL lie in years 1 to 9999. Writes and event payloads with `valid_from` or `invalid_at` outside that range, and an `asOf` tool parameter outside it, SHALL be rejected. Read filters SHALL be clamped into the range.

#### Scenario: Far-future as-of read
- **WHEN** `load_subgraph` is called with an as-of instant in year 10000
- **THEN** it SHALL succeed and return the currently valid edges

### Requirement: Shared Store For Tool-Written Graph Links
The links written by the MCP tools `graph_link` and `graph_unlink` SHALL be stored in PostgreSQL (`tool_graph_edges`, `tool_graph_nodes`), keyed by `(tenant_id, id)` and protected by row-level security on the tenant. The tools `graph_traverse`, `graph_find_path`, `graph_violations`, `graph_implementations`, `graph_context` and `graph_related` SHALL read that store. None of these tools SHALL read or write a per-replica database. Erasing a tenant SHALL delete its rows.

#### Scenario: A link written on one replica is read on another
- **WHEN** `graph_link` is served by one replica
- **AND** `graph_traverse` from the link's source is then served by another replica
- **THEN** the traversal SHALL return the link's target

#### Scenario: Links stay in their tenant
- **WHEN** two tenants link the same pair of node ids
- **THEN** each tenant SHALL read only its own link
- **AND** unlinking in one tenant SHALL leave the other tenant's link in place

#### Scenario: Linking again replaces the link
- **WHEN** the same `(source, target, edge type)` is linked twice in a tenant
- **THEN** one link SHALL exist, carrying the later properties and confidence

#### Scenario: Traversal is bounded
- **WHEN** a traversal or path search is requested with a depth above 10
- **THEN** the depth SHALL be treated as 10
- **AND** a traversal SHALL stop after visiting 10,000 nodes
