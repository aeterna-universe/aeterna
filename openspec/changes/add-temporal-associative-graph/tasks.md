# Tasks: add-temporal-associative-graph

Ownership and ordering:
- **Storage owner A** (`storage/src/graph.rs`, `graph_duckdb.rs`, `graph_projector.rs`, `graph_verify.rs`, `graph_ppr.rs`, `postgres.rs`): §1 → §2 → §3, serial. They all touch `graph_duckdb.rs`.
- **Storage owner B** (`storage/src/graph_link_queue.rs`, `storage/migrations/041_*`): §4. Parallel with §1–§3; no shared files.
- **Config owner**: §5. Parallel with everything.
- **Memory owner** (`memory/src/graph_linker.rs`, `memory/src/graph_retrieval.rs`, `memory/src/manager.rs`): §6. Starts after §1.1–§1.3 (types), §4.1 (traits) and §5 have merged. It must not run concurrently with `add-sleep-consolidation` §3, because both edit `manager.rs`.
- **Tools owner** (`tools/src/memory.rs`): §7, after §1.
- **CLI owner** (`cli/src/server/*`, `cli/src/commands/knowledge.rs`): §8, after §4 and §6.
- **Eval**: §9, after §3 and §6, and after the external harness lands.

Every task is test-first: write the failing test named in the task, then implement.

## 1. Storage: types, relations, schema v2 (owner A)

- [x] 1.1 Test then implement `EdgeRelation`, `CustomRelation`, `ParsedRelation`, `RelationError`, `EdgeRelation::{parse, parse_lenient, is_symmetric, CANONICAL}` in `storage/src/graph.rs`. Unit tests cover the canonical round-trip, the aliases `contradicts`/`generalizes` (the endpoint swap)/`relates_to`, rejection of invalid custom names, and custom names that collide with canonical names. Add a proptest showing that `parse(to_string(r)) == r` for all `r`.
- [x] 1.2 Test then implement `deterministic_edge_id` in `storage/src/graph.rs`. Tests cover stability, sorting of symmetric relations, and tenant separation.
- [x] 1.3 Extend `GraphNode` (`memory_id`) and `GraphEdge` (`relation: EdgeRelation`, `weight`, `valid_from`, `invalid_at`), and add `GraphEdge::new`, `TemporalFilter`, `EdgeInvalidation`, `SubgraphBounds`, `Subgraph`, `SubgraphEdge` in `storage/src/graph.rs`. Change the trait signatures as in design D5, and make the `append_event`/`last_applied_seq` defaults return an error instead of `unimplemented!()`. Fix every compile site in `storage/src/graph_duckdb.rs`, `storage/src/postgres.rs` (new methods → `Unsupported`), `storage/tests/*`, `storage/benches/graph_pool_bench.rs`, `memory/tests/graph_integration.rs` and `memory/tests/rlm_graph_integration.rs` by updating the test literals to `GraphEdge::new(..)`.
- [x] 1.4 In `storage/tests/schema_migration_test.rs`, add failing tests: a fresh store reports version 2; a v1-shaped DuckDB file (created with the old DDL plus rows with relations `"RELATES_TO"` and `"has"`) upgrades to v2 with `valid_from = created_at`, the relations normalised, and the legacy value kept in `properties.legacy_relation`; re-opening the store is a no-op.
- [x] 1.5 Implement migration v2 in `storage/src/graph_duckdb.rs` (`SCHEMA_VERSION = 2`, `get_migrations`, the new DDL in `initialize_schema`, table rebuild as in D3, the two new indexes). Make 1.4 pass.
- [x] 1.6 Add the `TemporalFilter` parameter to `find_related`, `shortest_path`, `get_edge_by_id`, `get_neighbors`, `find_path`, `detect_communities` and `get_stats` in `storage/src/graph_duckdb.rs`, applying the D2 predicate. Tests in `storage/tests/graph_duckdb_test.rs`: an invalidated edge is hidden by `current()` and visible by `as_of(before invalid_at)`; an edge with `valid_from` in the future is hidden; the current-state shortcut equals the full predicate on a 200-edge proptest fixture.
- [x] 1.7 Extend `soft_delete_nodes_by_source_memory_id` to also match `memory_nodes.memory_id = ?`. Test it.

## 2. Storage: deterministic replication (owner A, after §1)

- [x] 2.1 Add a failing test in `storage/tests/graph_convergence_test.rs`: apply the same event set to two DuckDB instances in two different orders (including two `add_edge` events for the same id with different properties, and two `invalidate_edges` events with different `invalid_at`) and assert that the digests are equal.
- [x] 2.2 Define the `GraphEventPayload` enum (v1 lenient and v2 strict deserialisation) and the single `apply_event(conn, seq, &GraphEventPayload) -> Result<ApplyOutcome, GraphError>` in `storage/src/graph_projector.rs` with the D8 SQL semantics. Payload timestamps only; no `CURRENT_TIMESTAMP`/`now()`. The projector loop calls it.
- [x] 2.3 Refactor `GraphStore::{add_node, add_edge, soft_delete_nodes_by_source_memory_id}` and add `invalidate_edges` in `storage/src/graph_duckdb.rs`: build the v2 payload → append (log seq) → `apply_event` locally; with event sourcing off, use the local seq. Remove the separate upsert SQL. Make 2.1 pass. Add a test that `add_edge` rejects `invalid_at: Some(_)` and a non-finite `weight`.
- [x] 2.4 Digest v2 in `storage/src/graph_verify.rs` (D8 field list, prefix, timestamp format). Tests: weight drift and `invalid_at` drift both change the digest; equal states hash equally.
- [x] 2.5 Named-column Parquet export/import, `format_version = 2`, in `storage/src/graph_duckdb.rs` (`export_to_parquet`, `export_delta_to_parquet`, `import_from_parquet`, `import_delta_from_parquet`, `add_nodes_and_edges_atomic`). Tests in `storage/tests/backup_recovery_test.rs`: a v2 round trip keeps `valid_from`/`invalid_at`/`weight`; a v1 file (checked-in tiny fixture generated by the old code path) still imports.
- [x] 2.6 Replace `SELECT *` in `sync_to_iceberg`/`load_from_iceberg` with the explicit v2 column list. Compile-level test only; Iceberg is N/A in CI.
- [x] 2.7 Add a projector test: an event with an invalid relation applies via `parse_lenient` and increments `graph_projector_apply_skipped_total{reason="invalid_relation"}`. The projector does not stop.

## 3. Storage: subgraph loading and PPR (owner A, after §2)

- [x] 3.1 New `storage/src/graph_ppr.rs`: `PprParams`, `RelationWeights` (with `Default` = D12 multipliers), `PprResult`, `PprError`, and `personalized_pagerank`. Unit tests: on a 3-node path the seed ranks first and the score decreases with distance; the scores sum to 1 ± 1e-9; dangling mass returns to the seeds; `conflicts_with` edges carry no mass; identical inputs give bitwise-identical outputs; empty seeds give an error.
- [x] 3.2 Proptests in `storage/src/graph_ppr.rs`: for random graphs (≤ 200 nodes), all scores are ≥ 0, they sum to 1, convergence happens within `max_iterations` for `damping ≤ 0.85`, and the result is permutation-invariant with respect to edge input order.
- [x] 3.3 `DuckDbGraphStore::load_subgraph` plus the trait impl, with level-wise BFS, 512-placeholder chunks, deterministic admission order and the `truncated` flag. Tests: bounds are respected exactly; the temporal filter is applied; another tenant's edges are never loaded (two-tenant fixture); results are identical across runs.
- [x] 3.4 Register `graph_ppr_*` metrics in `storage/src/observability/graph_metrics.rs`.
- [x] 3.5 Add `pub mod graph_ppr; pub mod graph_link_queue;` and the re-exports in `storage/src/lib.rs` (coordinate with owner B; owner A owns `lib.rs`).
- [x] 3.6 Bench `storage/benches/graph_ppr_bench.rs` (criterion): load plus iterate on 5k nodes/50k edges, asserting a median under 40 ms in a non-gating report.

## 4. Storage: link-job queue and LLM budget (owner B, parallel)

- [x] 4.1 `storage/src/graph_link_queue.rs`: the `GraphLinkQueue` and `LlmJobBudget` traits, `LinkJob`, `JobStatus`, `QueueError`, and `InMemoryGraphLinkQueue`. Unit tests on the in-memory impl: enqueue is idempotent, a claim respects leases and `max_inflight_per_tenant`, the backoff schedule is followed, and `dead` is reached after `max_attempts`.
- [x] 4.2 `storage/migrations/041_graph_link_jobs.sql` with the D11 DDL (use the next free migration number if 041 is taken; update `storage/migrations/README.md`).
- [x] 4.3 `PgGraphLinkQueue` implementing both traits with the D11 SQL. Testcontainers integration test `storage/tests/graph_link_queue_integration.rs`: 3 concurrent claimers over 100 jobs process each job exactly once; an expired lease is reclaimed by another owner and the stale owner's `complete` is a no-op; the budget allows exactly N consumes per window under 10 concurrent callers.

## 5. Config (config owner, parallel)

- [x] 5.1 Add `GraphRetrievalConfig`, `PprConfig` and `LinkerConfig` to `config/src/config.rs` under `GraphConfig`, with the D14 defaults and `validate` ranges. Wire the env vars in `config/src/loader.rs`. Tests: defaults; env overrides; out-of-range values are rejected.

## 6. Memory: linker and graph retrieval (memory owner)

- [x] 6.1 `memory/src/graph_linker.rs`: `LinkCandidate`, `ProposedLink`, `LinkDirection`, `LinkProposer`, `TenantLlmResolver`, `NeighbourSource`, `ProjectorBarrier`, `LinkerError`, `LinkOutcome`, and `MockLinkProposer` (behind `test-support`). Add `test-support` to `memory/Cargo.toml` if absent.
- [x] 6.2 Write the prompt builder and response parser for v1 first as failing tests: candidates are delimited; truncation limits are applied; parsing accepts valid JSON, rejects prose, rejects unknown relations, and drops out-of-set `target_id`s. Then implement `LlmLinkProposer`.
- [x] 6.3 `GraphLinker::process` with the D9 flow. Tests using the mocks plus an in-memory `DuckDbGraphStore` (`:memory:`): edges are written with deterministic ids; re-processing gives an identical digest; `supersedes` invalidates the old node's other edges with the right `invalid_at`/`invalidated_by`; budget exhaustion → `Deferred`; a missing memory → `Skipped`; a barrier timeout → `Deferred` with no edges; the cap and confidence filters work.
- [x] 6.4 A `NeighbourSource` impl over `MemoryManager` (`memory/src/graph_linker.rs`) that excludes the subject and `compacted_into` entries. Test it with the existing mock providers.
- [x] 6.5 `MemoryManager::with_link_queue(Arc<dyn GraphLinkQueue>)`. In `add`, after `provider.add` succeeds, enqueue the job (best effort: never fail `add`, increment the metric on error). Test it in `memory/src/manager.rs`'s tests with `InMemoryGraphLinkQueue`.
- [x] 6.6 `memory/src/graph_retrieval.rs`: `GraphRetrievalMode`, `GraphRetriever::rerank` (D13 fusion, penalty, annotations, timeout → fallback, `spawn_blocking`). Tests: a multi-hop fixture where the gold memory is not a vector hit gets ranked into the top `limit`; a superseded memory is demoted and annotated; a timeout returns the anchors unchanged with a `fallback`.
- [x] 6.7 Thread `graph_mode` and `as_of` through `MemoryManager::search_text_with_reasoning` (`memory/src/manager.rs`). `None` means use the config default. Fix callers (`cli/src/server/memory_api.rs`, `tools/src/memory.rs`, `sync`) by passing `None` (or coordinate with §7/§8). Test: mode `off` gives results identical to today.

## 7. Tools (tools owner, after §1)

- [x] 7.1 Update `GraphNeighborsTool`/`GraphPathTool` in `tools/src/memory.rs` to pass `TemporalFilter`. Add an optional `asOf` (RFC3339) parameter to the `graph_neighbors` and `graph_path` JSON schemas. Output edges include `validFrom`, `invalidAt` and `weight`. Tests: invalid `asOf` → a tool error; the default is current.
- [x] 7.2 Update `packages/opencode-plugin/src/types.ts` `GraphEdge` with the optional `validFrom`, `invalidAt` and `weight` fields (type-only change).

## 8. CLI wiring (CLI owner, after §4 and §6)

- [x] 8.1 In `cli/src/server/bootstrap.rs::create_graph_store`, when `providers.graph.event_sourcing_enabled` is set, build `GraphEventLog` + `GraphProjector`, call `enable_event_sourcing`, and start projectors for the active tenants. Test: the flag on gives a store with an event log; the flag off gives one without.
- [x] 8.2 New `cli/src/server/graph_linker_worker.rs`: the poll loop with `concurrency_per_pod`, owner id `<hostname>:<pid>:<uuid>`, shutdown `watch`, and the refuse-to-start rule (D10) with `graph_linker_worker_enabled`. Tests with `InMemoryGraphLinkQueue` + `MockLinkProposer`: it processes jobs, stops on shutdown, and refuses when event sourcing is off and required.
- [x] 8.3 Wire `PgGraphLinkQueue` into `MemoryManager` (`with_link_queue`) and spawn the worker in `bootstrap.rs` when `linker.enabled`.
- [x] 8.4 `cli/src/server/memory_api.rs`: optional `graphMode` and `asOf` in `MemorySearchRequest`; graph annotations go into each item's `metadata.graph`. Tests: a bad mode → 400; the default is unchanged.
- [x] 8.5 `cli/src/server/lifecycle.rs`: the `graph_link_jobs_gc` daily task (calling `GraphLinkQueue::gc` and `LlmJobBudget::gc_windows`) plus the `graph_linker_queue_depth` sampler. Both use the required-lock variant from `add-sleep-consolidation` §4.1 if it has merged; otherwise add `spawn_task_with_required_lock` here (whichever change lands first owns it; the other reuses it).
- [x] 8.6 Replace the hard-coded `valid_relation_types` in `cli/src/commands/knowledge.rs` (both occurrences) with `storage::graph::EdgeRelation::CANONICAL` plus `caused_by`. Test the help/error text.

## 9. Eval gate

- [ ] 9.1 Once the external harness under `storage/tests`/`storage/benches` exists, add the arms `ppr`, `ppr_linker_mock` and `ppr_as_of` to it, following design D18. No harness code is specified here.
- [ ] 9.2 Record the baseline numbers (`vector_only`, `find_related`) and the PPR numbers in `target/eval/graph_retrieval.json`. Attach the summary to the PR description; do not commit the output.
- [ ] 9.3 D20: the default is `anchor_intersection` because PPR failed the D18 gate. Re-run the gate for the intersection arm (add it to the harness); if a condition fails, record the gap here. Flip the default to `ppr` (in `config/src/config.rs`/`loader.rs`) only if PPR later passes.

## 10. Docs

- [x] 10.1 Update `docs/architecture/graph-storage.md`: the bi-temporal model, the event kinds v2, digest v2, PPR, the linker, and the out-of-scope edge stores.
- [x] 10.2 Update the `AGENTS.md` metric and flag tables with the D14 keys and D15 metrics.

## 11. Storage review fixes (design Deviations 4, 7, 8, 15-22)

- [x] 11.1 Tenant-scoped identity: schema v3, `(tenant_id, id)` keys everywhere; same-id rows per tenant are independent; two-pod different-order apply test.
- [x] 11.2 Snapshot seq = contiguous projector position, read under the export lock; restore replays from it (end-to-end test needs the parquet extension).
- [x] 11.3 Full imports replace the tenant graph in one transaction with the tenant forced; delta imports merge in one transaction.
- [x] 11.4 Canonical JSON properties in storage, payloads and the digest.
- [x] 11.5 Deletes and atomic batches go through the event log; replicated tenant-scoped `purge_deleted`; `change_seq` carries invalidations and deletes into deltas.
- [x] 11.6 Projector classifies apply errors (skip permanent with `reason="apply_error"`, retry transient).
- [x] 11.7 Link queue: serialised claims with per-tenant ranking, attempts on lease reclaim, zero budget, budget-window GC, entity-edge endpoint check, hashed and quoted Iceberg identifiers.
- [x] 11.8 Timestamp range validation at the write and tool boundary; clamped read filters.
- [x] 11.9 Docker-dependent graph tests are `#[ignore]` with a reason instead of returning early.

## 12. Tool-written graph links on a shared store (design D21)

- [x] 12.1 `storage/src/tool_graph.rs`: the `ToolGraphStore` trait, `PgToolGraphStore`, and `InMemoryToolGraphStore` (tests). One contract test run against both; a two-pool test that a link written through one pool is read through the other.
- [x] 12.2 `storage/migrations/068_tool_graph.sql`: `tool_graph_nodes` and `tool_graph_edges` with row-level security on the tenant; both tables in the tenant purge (`storage/src/cascade.rs`).
- [x] 12.3 `tools/src/graph/mod.rs`: the eight tools use `ToolGraphStore`; traversal is one query per level, with depth and visited-node caps.
- [x] 12.4 `tools/src/server.rs` and `cli/src/server/bootstrap.rs`: the tools are registered through `McpServer::with_tool_graph_store` with the Postgres store when the graph is enabled; `DuckDbGraphStore` no longer creates the `graph_nodes` and `graph_edges` tables.
