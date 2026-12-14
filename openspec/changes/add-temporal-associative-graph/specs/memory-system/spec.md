## ADDED Requirements

### Requirement: Memory Nodes in the Graph
Each memory that participates in the graph SHALL be represented by a graph node whose `id` and `memory_id` equal the memory id, whose `label` is `memory`, and whose properties include the memory layer and a content hash. Creating a memory node SHALL be an idempotent upsert. `MemoryManager::add` SHALL NOT write to the graph synchronously.

#### Scenario: Node created by the linker
- **WHEN** the linker processes a job for memory M
- **THEN** a node with `id = M`, `memory_id = M` and `label = "memory"` SHALL exist for the tenant

#### Scenario: Add latency unaffected
- **WHEN** `MemoryManager::add` is called with the graph enabled
- **THEN** the call SHALL NOT wait on any graph store write

### Requirement: Asynchronous Write-Time Memory Linking
After a memory is added, the system SHALL enqueue a link job. The job SHALL fetch the memory's top-K same-tenant vector neighbours and ask the tenant's LLM, through the `LinkProposer` trait, for typed links to them. Edges SHALL be written with deterministic ids through the event-sourced graph write path. A failure to enqueue SHALL NOT fail the memory add.

#### Scenario: Typed links written
- **WHEN** memory N is added and the mock proposer returns `N supersedes O` (confidence 0.9) and `N caused_by C` (confidence 0.7), where O and C are neighbours
- **THEN** the graph SHALL contain exactly those two edges with `weight` equal to the confidence and `properties.origin = "linker"`

#### Scenario: Idempotent reprocessing
- **WHEN** the same job is processed twice, for example after a lease expiry
- **THEN** the tenant's graph digest SHALL be the same after the second run as after the first

#### Scenario: Supersession invalidates instead of deleting
- **WHEN** the linker writes `N supersedes O` with `valid_from = T`
- **THEN** every currently valid edge of O except `supersedes` edges SHALL get `invalid_at = T` and `invalidated_by` equal to the supersedes edge id
- **AND** no edge SHALL be deleted

#### Scenario: Enqueue failure does not fail add
- **WHEN** the job queue is unavailable during `MemoryManager::add`
- **THEN** the add SHALL succeed and `graph_linker_enqueue_failures_total` SHALL increase

### Requirement: Linker Output Validation
The linker SHALL accept a proposed link only if its target is in the neighbour set, its relation parses strictly, and its confidence is at least the configured minimum. It SHALL keep at most the configured number of links per memory, ordered by confidence. Memory content SHALL be passed to the LLM as delimited untrusted data.

#### Scenario: Low-confidence link dropped
- **WHEN** the proposer returns a link with confidence below `min_confidence`
- **THEN** no edge SHALL be written for it

#### Scenario: Out-of-set target rejected
- **WHEN** the proposer returns a link to a memory id that is not in the neighbour set
- **THEN** no edge SHALL be written for it
- **AND** `graph_linker_rejected_links_total{reason="unknown_target"}` SHALL increase

### Requirement: Linker Budget, Isolation and Replica Safety
The linker SHALL consume one unit of the tenant's background LLM budget before each LLM call and defer the job when the budget is exhausted. Every neighbour search and graph access for a job SHALL use the job tenant's `TenantContext`. Workers SHALL run on every replica, coordinate only through the Postgres queue, and refuse to start when graph event sourcing is disabled unless `require_event_sourcing` is explicitly off.

#### Scenario: Budget exhausted
- **WHEN** a tenant's hourly linker budget is used up
- **THEN** further jobs for that tenant SHALL be deferred to the next window with no LLM call and no attempt counted

#### Scenario: Worker refuses without event sourcing
- **WHEN** the server starts with the linker enabled, event sourcing disabled and `require_event_sourcing = true`
- **THEN** the linker worker SHALL NOT start and `graph_linker_worker_enabled` SHALL be 0

#### Scenario: Tenant without LLM
- **WHEN** a job belongs to a tenant with no resolvable LLM
- **THEN** the job SHALL be marked `skipped` with reason `llm_not_configured` and SHALL NOT be retried

### Requirement: Linker Projector Barrier
Before computing the edges to invalidate for a `supersedes` link, the linker SHALL wait until the local projector has applied the tenant's event log up to its head. If that wait exceeds the configured barrier timeout, the linker SHALL defer the job without writing edges and without counting an attempt.

#### Scenario: Barrier timeout defers
- **WHEN** the local projector stays behind the log head for longer than `barrier_timeout_ms`
- **THEN** the job SHALL be deferred with no edges written

### Requirement: Graph-Augmented Retrieval Modes
Memory search SHALL accept an optional graph retrieval mode (`off`, `fixed_depth`, `anchor_intersection`, `ppr`) and an optional `as_of` time. When no mode is supplied the configured default SHALL apply; the shipped default SHALL be `anchor_intersection`. Superseded memories SHALL be demoted, and superseded or conflicting memories SHALL be annotated.

#### Scenario: Superseded memory demoted
- **WHEN** memory O is superseded by N and both are candidates
- **THEN** O's fused score SHALL be multiplied by the superseded penalty
- **AND** O's result metadata SHALL list N under `graph.superseded_by`

#### Scenario: As-of retrieval
- **WHEN** search runs in `ppr` mode with `as_of` earlier than the supersession time
- **THEN** O SHALL NOT be demoted and the edges O had at that time SHALL be traversed

#### Scenario: Default is anchor intersection
- **WHEN** no graph mode is supplied and the configured default is the shipped default
- **THEN** search SHALL use `anchor_intersection`

#### Scenario: Off is vector-only
- **WHEN** the graph mode is `off`, or the configured default is `off` and none is supplied
- **THEN** results SHALL be identical to vector-only search

### Requirement: Anchor-Intersection Ranking
In `anchor_intersection` mode the system SHALL load one bounded subgraph around the vector hits and run a breadth-first search from each anchor in memory. It SHALL rank non-anchor nodes by the number of anchors that reach them (descending), then by summed hop distance (ascending), and SHALL fuse the result with vector similarity. A node reached by a single anchor SHALL be eligible only when there is a single anchor.

#### Scenario: Multi-anchor intersection
- **WHEN** a query has two or more vector anchors and the gold memory G is within the hop limit of every anchor and is not a vector hit
- **THEN** search in `anchor_intersection` mode SHALL include G within `limit` results
- **AND** a node reached from only some of the anchors SHALL rank below G or be omitted

### Requirement: Personalized PageRank Retrieval
In `ppr` mode the system SHALL seed Personalized PageRank with the vector hits weighted by similarity, run it over a bounded subgraph under the temporal filter, and fuse the scores as `λ·ppr_norm + (1−λ)·vector_similarity`.

#### Scenario: Multi-hop memory surfaced
- **WHEN** a query's gold memory G is two hops from the top vector hit and is not itself a vector hit
- **THEN** search in `ppr` mode SHALL include G within `limit` results

### Requirement: Graph Retrieval Latency Bound
Graph-augmented retrieval SHALL complete within a configured timeout (default 80 ms). On timeout or error it SHALL return the vector-only ranking with a fallback reason, and the search request SHALL NOT fail because of graph retrieval.

#### Scenario: Error fallback
- **WHEN** the graph store returns an error during subgraph loading
- **THEN** the response SHALL contain the vector-only ranking with `fallback = "error"`

#### Scenario: Timeout fallback
- **WHEN** subgraph loading plus iteration exceeds the timeout
- **THEN** the response SHALL contain the vector-only ranking
- **AND** `graph_ppr_fallbacks_total{reason="timeout"}` SHALL increase

### Requirement: Graph Retrieval Quality Gate
The project SHALL maintain a deterministic, versioned retrieval-quality evaluation comparing `vector_only`, the `find_related` baseline (hops = 2), `anchor_intersection`, `ppr`, `ppr` over mock-linker edges, and `ppr` with `as_of`. The fixture SHALL contain at least 500 memories, 100 multi-hop, 50 single-hop and 30 temporal queries, and SHALL use an offline deterministic embedder. The evaluation SHALL report recall@5, recall@10, MRR@10, stale-fact rate and p95 PPR latency.

#### Scenario: Deterministic results
- **WHEN** the evaluation is run twice on the same commit
- **THEN** every reported quality metric SHALL be identical

### Requirement: Graph Retrieval Default Gate
`anchor_intersection` is the default graph retrieval mode because personalized PageRank failed this gate (multi-anchor recall@10 of 0.000 against 1.000 for anchor intersection; design D20). `ppr` SHALL become the default only when: multi-hop recall@10 beats `find_related` by at least 0.05 absolute; single-hop recall@10 is no more than 0.01 below `vector_only`; stale-fact rate is at most half that of `vector_only`; and p95 PPR latency is at most 60 ms on the 50k-edge fixture.

#### Scenario: Gate passes
- **WHEN** every gate condition holds on the recorded evaluation
- **THEN** the default retrieval mode MAY be switched to `ppr`
- **AND** until then `ppr` SHALL remain opt-in per request or configuration

#### Scenario: Gate blocks default flip
- **WHEN** PPR multi-hop recall@10 exceeds the `find_related` baseline by less than 0.05
- **THEN** the default retrieval mode SHALL NOT be `ppr`
