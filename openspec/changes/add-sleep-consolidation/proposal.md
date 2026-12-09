## Why

The memory system has the parts of an offline "sleep" consolidation loop, but they are disconnected, live in process memory, or discard their output:

- **Trajectories are per-replica.** `MemoryManager.trajectories` and the trajectory maps in `PruningManager`/`CompressionManager` are an in-process `Arc<RwLock<HashMap<..>>>`, keyed inconsistently (by user id in `manager.rs`, by entry id in `pruning.rs`). With 3 replicas, the reward history depends on which pod handled the request, and it is lost on restart. Hindsight replay over failed trajectories needs that history to be durable and shared.
- **Compaction discards its result.** `CompressionManager::compress` writes `compressed_from` metadata and builds a summary `MemoryEntry` with a random id. The only caller (`trigger_autonomous_optimization`) throws the summary away. It also runs per request, over the entire layer. `PruningManager::prune` is a no-op. There is no way to go back from a summary to its sources ("zoom in").
- **The hindsight pipeline is never fed by memory outcomes.** `knowledge/src/hindsight/*` (note generation, promotion) works on error signatures from code errors. Nothing turns a failed memory episode (an agent repeatedly given bad memories) into a corrective lesson.
- **High-value team/org memories never reach governed knowledge.** `PrProposalStorage` and `HindsightPromoter` exist, but no job proposes a memory that has proved its worth. `GovernanceBranch::new` embeds the current date in the branch name, so a naive retry on another day would open a duplicate PR.
- **Lifecycle tasks run unlocked when Redis is absent** (`cli/src/server/lifecycle.rs`, `spawn_task_with_lock`). For jobs that call an LLM or open PRs, that means N replicas do the work N times.

## What Changes

- **Durable trajectories (prerequisite, BREAKING internal API):** a new `TrajectoryStore` trait (Postgres impl, plus an in-memory impl for tests) replaces the in-process maps in `MemoryManager`, `PruningManager` and `CompressionManager`. Events carry `episode_id`, layer and reward.
- **Required-lock lifecycle variant:** `spawn_task_with_required_lock` refuses to run, logs, and counts the skip when Redis is unavailable, and bounds each run by a deadline. All three new jobs use it.
- **Job 1: `hindsight_replay`** (hourly). It finds closed, failed Session/Agent episodes, turns each into a hindsight `ErrorSignature` plus resolutions, generates a note with the existing `HindsightNoteGenerator`, stores it, and writes one corrective memory to the Project layer. A Postgres ledger keeps this idempotent per episode, and it is budgeted per tenant.
- **Job 2: `memory_compaction`** (daily), **reversible.** It clusters cold, low-importance, highly similar memories, writes a deterministic-id summary, records membership in Postgres, and hides the sources from default search with `compacted_into` instead of deleting them. A **zoom-in** retrieval path expands a summary into its sources when the summary's score is below a confidence threshold, or on request. `uncompact` reverses a compaction. Compaction leaves request-time `trigger_autonomous_optimization`.
- **Job 3: `reward_proposal_drafting`** (every 6 h). For Team/Org memories whose importance and positive-reward evidence cross a threshold, it drafts a knowledge proposal PR through `PrProposalStorage` (made idempotent with a caller-supplied branch name). A human must approve: nothing auto-merges. A Postgres ledger guarantees that the same memory is never proposed twice.
- **Triggering decision: plain interval plus a distributed lock, with no idle-window trigger.** `sync/src/presence.rs` is a per-replica `DashMap` keyed by client, with no tenant dimension, and the server never instantiates it *(inferred from grep: no references outside `sync/src/presence.rs`)*. Deriving tenant idleness from it would require a new Redis-backed presence aggregate, which is not cheap. Episode-closure rules (no events for 30 min) already keep jobs off live sessions.

## Capabilities

### Modified Capabilities
- `memory-system`: durable trajectories, reversible compaction with zoom-in, and reward-threshold proposal candidates.
- `hindsight-learning`: replay of failed memory episodes into hindsight notes and corrective memories.
- `knowledge-repository`: idempotent, deduplicated memory-to-knowledge proposal PRs that require human approval.
- `runtime-operations`: required-lock lifecycle tasks and the three consolidation jobs.

## Impact

- **Code:** new `storage/src/trajectory_store.rs`, `storage/src/consolidation_store.rs`, migrations `042`–`044`; `memory/src/manager.rs`, `memory/src/pruning.rs`, `memory/src/providers/qdrant.rs`, new `memory/src/trajectory.rs`, `memory/src/consolidation/{mod,replay,compaction,proposals}.rs`; `knowledge/src/pr_proposal_storage.rs`, `knowledge/src/hindsight/replay.rs` (new), `knowledge/src/context_architect/llm_adapter.rs` (new), `knowledge/src/tenant_repo_resolver.rs`; `cli/src/server/lifecycle.rs`, new `cli/src/server/consolidation_jobs.rs`, `cli/src/server/bootstrap.rs`.
- **Dependency:** this change uses `llm_job_budget` and `LlmJobBudget` from `add-temporal-associative-graph` §4. That section must merge first. Corrective memories and summaries also get linked by that change's linker when it is enabled, but this change does not require the linker.
- **Shared file:** `memory/src/manager.rs` is also edited by `add-temporal-associative-graph` §6. Those sections must be serialised.
- **Out of scope:** LoRA or fine-tuning, neural fast-weight modules, candle/burn, cold-tier (S3) offload of compacted sources, Redis-backed presence.
