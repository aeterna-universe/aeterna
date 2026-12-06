# Tasks: add-sleep-consolidation

Ownership and ordering:
- **Prerequisite:** `add-temporal-associative-graph` §4 (`llm_job_budget`, `LlmJobBudget`) is merged.
- **Storage owner** (`storage/src/trajectory_store.rs`, `storage/src/consolidation_store.rs`, `storage/migrations/042–044`, `storage/src/cascade.rs`, `storage/src/lib.rs`): §1. Parallel with §2.
- **Knowledge owner** (`knowledge/src/context_architect/llm_adapter.rs`, `knowledge/src/hindsight/replay.rs`, `knowledge/src/pr_proposal_storage.rs`, `knowledge/src/tenant_repo_resolver.rs`): §2. Parallel with §1.
- **Memory owner** (`memory/src/trajectory.rs`, `memory/src/manager.rs`, `memory/src/pruning.rs`, `memory/src/providers/qdrant.rs`, `memory/src/consolidation/*`): §3, after §1.1/§1.4 (the traits) and §2. Internally §3.1–§3.3 (manager refactor) must be serial. Must not run concurrently with `add-temporal-associative-graph` §6 (`manager.rs`).
- **CLI owner** (`cli/src/server/lifecycle.rs`, `cli/src/server/consolidation_jobs.rs`, `cli/src/server/bootstrap.rs`, `cli/src/server/memory_api.rs`): §4, with §4.1 able to start immediately and §4.2+ after §3.

Every task is test-first.

## 1. Storage (storage owner)

- [x] 1.1 Define the `TrajectoryStore` trait, `TrajectoryRecord`, `EpisodeSummary`, `RewardStats`, `TrajectoryError` and `InMemoryTrajectoryStore` in `storage/src/trajectory_store.rs`. Unit tests on the in-memory impl: `closed_episodes` respects `since`/`closed_before`/layers; `reward_stats` counts by sign; results are tenant-scoped.
- [x] 1.2 `storage/migrations/042_memory_trajectory_events.sql` (design D2). Use the next free number if it is taken. (migration not applied: needs Postgres)
- [x] 1.3 `PgTrajectoryStore` using `with_tenant_context`. Testcontainers test `storage/tests/trajectory_store_integration.rs`: tenant B cannot read tenant A's events (RLS); the episode aggregation matches the in-memory impl on the same fixture. (integration test not run: needs Postgres)
- [x] 1.4 Define `ConsolidationLedger`, `CompactionStore`, `ConsolidationCursor`, `JobKind`, `LedgerStatus`, `BeginOutcome`, `LedgerRow` and their in-memory impls in `storage/src/consolidation_store.rs`. Unit tests: `try_begin` state machine (fresh → Started; running with a live lease → LeasedElsewhere; running with an expired lease → Started; failed below max → Started with attempt+1; terminal → AlreadyHandled); the cursor rotates after the last tenant.
- [x] 1.5 `storage/migrations/043_memory_compaction.sql` and `044_consolidation_ledger.sql` (design D4/D6). (migrations not applied: needs Postgres)
- [x] 1.6 Postgres impls of the three traits. Integration test: 3 concurrent `try_begin` calls on the same subject → exactly one `Started`; the `UNIQUE (tenant_id, source_id)` constraint rejects a second summary for the same source. (integration test not run: needs Postgres)
- [x] 1.7 `storage/src/cascade.rs`: tenant deletion also deletes `memory_trajectory_events`, `memory_compaction_members` and `consolidation_ledger`. Extend the existing cascade test. (unit tests run; the integration purge test is not run: needs Postgres)
- [x] 1.8 `storage/src/lib.rs`: module declarations and re-exports.

## 2. Knowledge (knowledge owner)

- [x] 2.1 `knowledge/src/context_architect/llm_adapter.rs`: `LlmServiceClient` wraps `Arc<dyn LlmService<Error = Box<dyn Error + Send + Sync>>>` and implements `LlmClient` (`complete_with_system` concatenates the system and user prompts with a clear separator). Unit test with a recording mock.
- [x] 2.2 `knowledge/src/hindsight/replay.rs`: `request_from_episode(records, memories) -> Option<HindsightNoteRequest>` following design D3 step 6. Tests: an episode without negative rewards → `None`; truncation limits; resolutions only from positive rewards after the first negative; the output is deterministic for shuffled input. Register the module in `knowledge/src/hindsight/mod.rs`.
- [x] 2.3 `PrProposalStorage::propose_on_branch` and `submit_once` in `knowledge/src/pr_proposal_storage.rs`. Tests with the existing `MockGitProvider`: a second `propose_on_branch` on the same branch does not fail and does not create a duplicate commit; `submit_once` returns the existing open PR instead of creating a second one.
- [x] 2.4 `TenantRepositoryResolver::resolve_git_provider(&TenantId) -> Result<Option<Arc<dyn GitProvider>>, RepoResolutionError>` in `knowledge/src/tenant_repo_resolver.rs`. Tests: with a binding → `Some`; without a binding → `Ok(None)`. (public-method test against Postgres not run; the binding logic is tested through its database-free helper)

## 3. Memory (memory owner)

- [x] 3.1 `memory/src/trajectory.rs`: re-export the storage trait and add `episode_id_for(ctx, entry_metadata, ts, window)` (design D2 rules). Proptest: the result is deterministic and the rule precedence is respected.
- [x] 3.2 Refactor `memory/src/manager.rs`: replace `trajectories` with `trajectory_store: Arc<dyn TrajectoryStore>`, add `with_trajectory_store`, and make `record_trajectory` write a `TrajectoryRecord` (failures are counted and never propagated). Update `get_trajectories`, `get_operation_count` and `promote_important_memories`/`trigger_autonomous_optimization` construction. Remove the `CompressionManager` call from `trigger_autonomous_optimization`. Existing manager tests stay green on `InMemoryTrajectoryStore`.
- [x] 3.3 Refactor `memory/src/pruning.rs`: `PruningManager` and `CompressionManager` take `Arc<dyn TrajectoryStore>`; `compress` takes `summary_id: &str` (deterministic) and sets `kind`, `compaction_version` and `source_layer` in the metadata. Update the existing tests.
- [x] 3.4 `memory/src/providers/qdrant.rs`: exclude `compacted_into` entries unless `filters["include_compacted"] == true`. Tests that assert the built filter.
- [x] 3.5 `memory/src/consolidation/mod.rs`: `ConsolidationConfig::from_env` (design D8, with default and env tests), `JobDeadline`, `JobReport`, `TenantReport`, the `ConsolidationJob` trait, `run_job`, and `ConsolidationError`. Test that `run_job` stops at the deadline and advances the cursor.
- [x] 3.6 `memory/src/consolidation/replay.rs`: `HindsightReplayJob` (design D3) with injected `TrajectoryStore`, `ConsolidationLedger`, `LlmJobBudget`, a note sink trait (`HindsightNoteSink`, with a Postgres impl that delegates to `PostgresBackend::create_error_signature`/`create_hindsight_note`) and the tenant LLM resolver. Tests with mocks: a failed episode produces exactly one note and one corrective memory with deterministic ids; a second run is `AlreadyHandled`; budget exhaustion releases the ledger row; no LLM → `skipped`. (Postgres sink integration test not run: needs Postgres)
- [x] 3.7 `memory/src/consolidation/compaction.rs`: `CompactionJob` (clustering, steps, design D4). Tests: a cluster below `min_cluster` is ignored; summary id = `cmp_<cluster_key>`; sources are marked with `compacted_into` and are absent from default search (mock provider); rerunning after a simulated crash between steps 4 and 5 converges.
- [x] 3.8 `ZoomIn` in `memory/src/consolidation/compaction.rs` and the call from `MemoryManager::search_text_with_reasoning`, with a new `expand_compacted: bool` search option. Tests: a low-score summary is replaced by better-scoring sources tagged `expanded_from`; a high-score summary stays; timeout → summary kept and metric incremented.
- [x] 3.9 `MemoryManager::uncompact` and `on_source_deleted` (called from `delete_from_layer`). Tests: uncompact restores the sources to default search and marks the ledger `reverted`; deleting one source deletes the summary and un-hides the rest.
- [x] 3.10 `memory/src/consolidation/proposals.rs`: the `ProposalCandidateSource` trait with a Postgres impl (design D5 SQL), the `ProposalSink` trait (`propose_on_branch` + `submit_once`, impl over `PrProposalStorage`), and `RewardProposalJob`. Tests: a candidate with 2 positive rewards → not proposed; an eligible candidate → one PR and ledger `proposed` with `pr_number`; a second run → no new PR; a simulated crash after the branch is created → the retry reuses the branch and PR; no provider → no ledger row remains. (Postgres candidate source integration test not run: needs Postgres)

## 4. CLI lifecycle (CLI owner)

- [x] 4.1 `cli/src/server/lifecycle.rs`: `spawn_task_with_required_lock` (design D1) with a holder value and `JobDeadline`. Tests: with `redis_conn = None` the task body never runs and the skip metric increments; with a lock already held by someone else the body does not run. If `add-temporal-associative-graph` §8.5 landed first, reuse its helper instead. *(Done: `spawn_task_with_required_lock_and_deadline` plus the `run_required_lock_tick` core, tested with an in-process lock; the Redis lock itself is not run here, no Redis.)*
- [x] 4.2 `cli/src/server/consolidation_jobs.rs`: build `HindsightReplayJob`, `CompactionJob` and `RewardProposalJob` from `AppState` (Postgres stores, `TenantProviderRegistry`, `tenant_repo_resolver`, `llm_job_budget`). Each job runs per tenant with the system `TenantContext`. Test with in-memory stores that one tenant failing does not stop the others. *(Done with in-memory stores; the Postgres-backed `ConsolidationDeps::from_state` is not run: needs Postgres.)*
- [x] 4.3 Register the three tasks in `LifecycleManager::start`, gated by `AETERNA_CONSOLIDATION_ENABLED` and the per-job flags. Update the startup log task count. Test that the registration count follows the flags. *(Done; `LifecycleManager::start` itself not run: needs Postgres. Registration is tested through `register`.)*
- [x] 4.4 `cli/src/server/bootstrap.rs`: wire `PgTrajectoryStore` into `MemoryManager::with_trajectory_store`. *(Done: `wire_consolidation`; the Postgres stores themselves are not run: needs Postgres.)*
- [x] 4.5 `run_retention_purge` in `cli/src/server/lifecycle.rs`: delete `memory_trajectory_events` older than `AETERNA_TRAJECTORY_RETENTION_DAYS`. Test it. *(Done on the in-memory store; the Postgres purge has an `#[ignore]` integration test, not run: needs Docker.)*
- [x] 4.6 `cli/src/server/memory_api.rs`: optional `expandCompacted` in `MemorySearchRequest` and a `POST /api/v1/memory/{id}/uncompact` endpoint (tenant-scoped, `memory:add` permission). Test: 404 for an unknown summary; 200 restores the sources. *(Done; the Axum handler is not run: needs Postgres. The logic is in `uncompact_response`, tested with a real compaction on in-memory stores. `memory:add` is checked in `MemoryManager::uncompact` on the summary layer.)*

## 5. Docs

- [ ] 5.1 Add a section on the consolidation jobs, ledger, zoom-in and the required-lock behaviour to `docs/architecture/` (new `memory-consolidation.md`). Add the env keys and metrics to `AGENTS.md`.
