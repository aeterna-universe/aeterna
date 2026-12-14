## Why

The memory graph (`memory_edges` in `storage/src/graph_duckdb.rs`) exists, but it does not yet do the job it was built for:

1. **No real writer.** No production code path calls `GraphStore::add_edge` or `find_related`. Only tests do. Production code reads the graph with `get_neighbors` (`memory/src/manager.rs`, `memory/src/rlm/strategy.rs`, `tools/src/memory.rs`) and `find_path` (`tools/src/memory.rs`), but nothing ever writes memory-to-memory edges. `MemoryManager::add` never creates a graph node either.
2. **No notion of time.** Edges carry only transaction time (`created_at`, `deleted_at`). When a fact changes, the only option is to delete the old edge, which throws away history. Default reads cannot tell "was true" apart from "is true".
3. **Untyped relations.** `relation` is a free `String`. The CLI already validates its own list (`cli/src/commands/knowledge.rs`), tests use another, and retrieval cannot weight relations because it cannot know what they mean.
4. **Retrieval ignores the graph's structure.** `find_related` is a depth-capped recursive CTE that ignores `weight` and `relation`, and it returns every node within N hops in no useful order. Multi-hop questions need ranked spreading activation that starts from the vector-search hits.
5. **Replication drops data.** The `add_edge` event payload omits `weight`. The projector uses `INSERT OR IGNORE` while the local write path upserts, so the order in which updates arrive decides the result. The projector stamps `CURRENT_TIMESTAMP` on soft deletes, so each pod records a different time. The consistency digest ignores weight and timestamps. Adding valid-time columns without fixing this would make the pods' graphs diverge without any alert.

## What Changes

- **BREAKING (storage):** `memory_edges` gains valid time (`valid_from`, `invalid_at`, `invalidated_by`) next to the existing transaction time (`created_at`, `deleted_at`). DuckDB schema migration v2 rebuilds the table. Superseding marks edges invalid; it never deletes them. Every read method takes a `TemporalFilter` (by default, edges that are currently valid and not deleted).
- **BREAKING (storage API):** `GraphEdge.relation` becomes `EdgeRelation`, a closed enum built on the CLI's existing vocabulary (`related_to`, `references`, `depends_on`, `promotes_to`, `supersedes`, `specializes`, `conflicts_with`) plus the new `caused_by`, and a validated `Custom` escape hatch. `contradicts` and `generalizes` are accepted on input and normalised to canonical form. `GraphEdge` gains `weight`, `valid_from`, `invalid_at`. `GraphNode` gains `memory_id`.
- **Replication correctness:** the event payloads for `add_node` and `add_edge` carry every column, timestamps included. A new `invalidate_edges` event kind is added. The projector and the local write path share one deterministic apply function: last writer wins by log `seq`, and `invalid_at` merges as a min (commutative). The digest covers weight and validity. Parquet and Iceberg export and import move from positional to named columns, and v1 files still import.
- **Personalized PageRank retrieval:** a new opt-in retrieval mode loads a bounded, tenant-scoped, temporally filtered subgraph around the vector-search anchors and runs power iteration in Rust. The result is fused with vector similarity. Bounds are 5 000 nodes, 50 000 edges, 30 iterations, and an 80 ms hard timeout that falls back to vector-only results.
- **Async write-time linker (A-MEM style):** `MemoryManager::add` enqueues a durable job in Postgres. Workers on every replica claim jobs with `FOR UPDATE SKIP LOCKED`, fetch the top-K vector neighbours, ask the tenant's LLM (behind the `LinkProposer` trait) for typed links, validate the answer, and write deterministic-ID edges through the event-sourced write path. Work is limited by a per-tenant hourly call budget in Postgres. The worker refuses to run on more than one replica unless event sourcing is enabled. The linker becomes the first production writer of `memory_edges`.
- **Retrieval-quality eval gate:** multi-hop recall@k, MRR and stale-fact rate on a deterministic fixture, comparing vector-only, `find_related`, PPR, and PPR with the mock-LLM linker. PPR becomes the default only after it passes the gate.

### Scope: which edge stores this change touches

| Store | Location | Decision |
| --- | --- | --- |
| `memory_edges` (DuckDB, event-sourced) | `storage/src/graph_duckdb.rs` | **In scope.** Gets bi-temporal columns, typed relations, PPR and the linker. |
| `graph_edges` with `edge_type` + `confidence` (code-intelligence graph, same DuckDB file) | `tools/src/graph/mod.rs`, `storage/src/code_graph.rs` | **Out of scope, left unchanged.** It models code structure (`implements`, `calls`, `violates`, …) with its own `EdgeType` enum and confidence decay, and it is written only by the `graph_link`/`graph_unlink` MCP tools. Known gap, recorded and not fixed here: it bypasses the event log, so it diverges across pods. A follow-up change should route it through the event log or move it to Postgres. |
| Postgres `graph_edges` | `storage/src/postgres.rs` (behind the `postgres-graph` feature, deprecated by `optimize-duckdb-graph-store` §14.1) | **Out of scope.** It only has to compile against the changed trait; new methods return `Unsupported`. A latent bug is recorded, not fixed: `soft_delete_nodes_by_source_memory_id` updates `graph_edges.deleted_at`, but the `CREATE TABLE` does not define that column. |

## Capabilities

### Modified Capabilities
- `storage`: bi-temporal `memory_edges`, typed relations, a deterministic replication apply, a widened digest, named-column snapshots, subgraph loading, PPR, and the link-job queue and LLM budget tables.
- `memory-system`: memory nodes in the graph, the async linker, the graph retrieval modes (`off`, `fixed_depth`, `ppr`), and the eval gate.

## Impact

- **Code:** `storage/src/graph.rs`, `storage/src/graph_duckdb.rs`, `storage/src/graph_projector.rs`, `storage/src/graph_verify.rs`, `storage/src/postgres.rs` (trait stubs only), new `storage/src/graph_ppr.rs`, new `storage/src/graph_link_queue.rs`, new `storage/migrations/041_graph_link_jobs.sql`; `config/src/config.rs` and `config/src/loader.rs`; new `memory/src/graph_linker.rs` and `memory/src/graph_retrieval.rs`, plus `memory/src/manager.rs`; `tools/src/memory.rs`; `cli/src/server/bootstrap.rs`, new `cli/src/server/graph_linker_worker.rs`, `cli/src/server/memory_api.rs`, `cli/src/server/lifecycle.rs`, `cli/src/commands/knowledge.rs`.
- **Data:** this is a breaking DuckDB schema change (migration v2), and the digest format changes. Nothing is in production, so there is no dual-format window. All pods must run the same version before the digest comparison means anything.
- **Dependencies:** this change requires the event-sourcing path from `optimize-duckdb-graph-store`. Its §9 is marked done, but `cli/src/server/bootstrap.rs::create_graph_store` never calls `enable_event_sourcing` and ignores `providers.graph.event_sourcing_enabled`. Task 8.1 of this change wires it.
- **Out of scope:** LoRA or fine-tuning, any neural fast-weight module, candle/burn, the code-intelligence graph, the Postgres graph backend, and entity-level GraphRAG (`entities`/`entity_edges`).
