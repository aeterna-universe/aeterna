## Context

Facts below were read from the code. Items marked *(inferred)* were not verified by execution.

- `LifecycleManager::spawn_task_with_lock` (`cli/src/server/lifecycle.rs`) runs `SET aeterna:lifecycle:{name} 1 NX EX <interval_secs>` and never releases the lock, so a task runs at most once per interval across replicas. When `redis_conn` is `None`, the task runs **unlocked on every replica**.
- `run_importance_decay` updates `memory_entries.importance_score` in Postgres. `memory_entries` has `id, tenant_id, content, memory_layer, properties, importance_score, device_id, created_at, updated_at, deleted_at, last_accessed_at` (BIGINT epoch seconds).
- The only `MemoryProviderAdapter` impl is `memory/src/providers/qdrant.rs`. Its `search` ignores `filters` except for a fixed layer condition. The server bootstrap registers no layer providers *(inferred from grep: `register_provider` is only called in tests, `tools` and `sync`)*. This change uses the `MemoryManager` API and does not assume a particular backend.
- `MemoryManager::record_reward` averages the reward into `importance_score` and records an in-process trajectory event. `MemoryTrajectoryEvent { operation, entry_id, reward, reasoning, timestamp }` and `RewardSignal { reward_type, score ∈ [-1, 1], .. }` live in `mk_core`.
- `CompressionManager::compress` builds `MemoryEntry { id: "compressed_<uuid>", metadata.compressed_from, .. }` and its caller discards it.
- `ColdTierManager` (`memory/src/cold_tier.rs`) archives JSON batches to S3. Its index is an in-process `RwLock`, and `restore_entries` can only restore a whole tenant (there is no per-id lookup). It is not wired into the server.
- `HindsightNoteGenerator<C: LlmClient>` (knowledge) generates a `HindsightNote` from an `ErrorSignature` plus `Vec<Resolution>`. `PostgresBackend::create_hindsight_note` stores it. `hindsight_notes.error_signature_id` has an FK to `error_signatures`. No production adapter exists from `mk_core::LlmService` to `knowledge::LlmClient` (only test mocks).
- `PrProposalStorage::propose` derives the branch from `GovernanceBranch::new("propose", slug)`, which appends `%Y%m%d`. `list_open_prs(Some("governance/"))` exists.
- `sync/src/presence.rs::PresenceTracker` is a `DashMap<ClientId, ClientPresence>` with no tenant field. No server module references it *(inferred from grep)*.

## Goals / Non-Goals

**Goals:** periodic, replica-safe, idempotent, budgeted consolidation jobs on the existing `LifecycleManager`; durable trajectories; reversible compaction with zoom-in; deduplicated proposals that require human approval.

**Non-goals:** a new daemon; idle-window scheduling; S3 cold-tier offload of compacted sources; automatic merging of knowledge PRs; model training of any kind.

## Decisions

### D1. Scheduling: interval plus a required distributed lock, no idle trigger
A new `LifecycleManager::spawn_task_with_required_lock(name, interval, deadline_fraction, shutdown_rx, redis_conn, task_fn)`:
- If `redis_conn` is `None`, it does not run the task. It logs `warn!` once per process per task and increments `lifecycle_task_skipped_total{task, reason="no_lock"}` on every tick.
- On a tick it acquires `SET aeterna:lifecycle:{name} <pod_id> NX EX <interval_secs>`. The value identifies the holder for debugging. Ticks where acquisition fails are counted as `reason="held_elsewhere"`.
- It passes the task a `JobDeadline` (`Instant::now() + interval × deadline_fraction`, where `deadline_fraction = 0.8`). Jobs check it between tenants and between items, stop cleanly when it passes, and resume next run from a cursor (D7).

Rejected alternatives:
- **Idle-window triggering via `PresenceTracker`.** Presence is per replica, keyed by client and not tenant, and the server never instantiates it. Making it tenant-aware and replica-global means a new Redis presence subsystem. Episode closure (D3) already avoids touching live sessions.
- **Reusing `spawn_task_with_lock` as-is.** It runs unlocked without Redis, which would multiply LLM calls and PRs by the replica count.
- **Postgres advisory locks.** They are session-scoped; holding a pooled connection for a whole job run is fragile. Redis is already the lifecycle lock substrate.

### D2. Durable trajectories (prerequisite)
`memory/src/trajectory.rs`:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryRecord {
    pub tenant_id: String, pub user_id: String, pub agent_id: Option<String>,
    pub episode_id: String, pub memory_id: String, pub layer: MemoryLayer,
    pub operation: MemoryOperation, pub reward: Option<RewardSignal>,
    pub query_text: Option<String>,      // truncated to 2 000 chars
    pub reasoning: Option<String>, pub created_at: i64,
}
#[async_trait]
pub trait TrajectoryStore: Send + Sync {
    async fn record(&self, ctx: &TenantContext, rec: TrajectoryRecord) -> Result<(), TrajectoryError>;
    async fn for_memory(&self, ctx: &TenantContext, memory_id: &str, limit: usize) -> Result<Vec<TrajectoryRecord>, TrajectoryError>;
    async fn operation_count(&self, ctx: &TenantContext) -> Result<u64, TrajectoryError>;
    /// Episodes in `layers` whose last event is older than `closed_before` and newer than `since`.
    async fn closed_episodes(&self, ctx: &TenantContext, layers: &[MemoryLayer], since: i64,
                             closed_before: i64, limit: usize) -> Result<Vec<EpisodeSummary>, TrajectoryError>;
    async fn episode(&self, ctx: &TenantContext, episode_id: &str) -> Result<Vec<TrajectoryRecord>, TrajectoryError>;
    async fn reward_stats(&self, ctx: &TenantContext, memory_id: &str, since: i64) -> Result<RewardStats, TrajectoryError>;
}
pub struct EpisodeSummary { pub episode_id: String, pub layer: MemoryLayer, pub events: u32,
                            pub negative_rewards: u32, pub reward_sum: f32, pub last_event_at: i64 }
pub struct RewardStats { pub positive: u32, pub negative: u32, pub mean: f32 }
pub struct InMemoryTrajectoryStore { .. }   // tests / single-process dev only
```

`PgTrajectoryStore` lives in `storage/src/trajectory_store.rs` and uses `PostgresBackend::with_tenant_context`. Because of the dependency direction (memory depends on storage), the trait is defined in `storage` and re-exported by `memory::trajectory`.

**Episode id rule** (deterministic, computed in `MemoryManager::record_trajectory`):
1. If the memory entry's metadata has a string `session_id`, use `"session:" + session_id`.
2. Otherwise, if `ctx.agent_id` is `Some(a)`, use `"agent:" + a + ":" + floor(created_at / episode_window_secs)`.
3. Otherwise, use `"user:" + user_id + ":" + floor(created_at / episode_window_secs)`.

The default `episode_window_secs` is 3600. *(Inferred:* clients do not send a session id today, so rules 2 and 3 are heuristics. The rule lives in one function, `episode_id_for(ctx, entry, ts)`, so it can be changed in one place.)

`MemoryManager` replaces `trajectories: Arc<RwLock<HashMap<..>>>` with `trajectory_store: Arc<dyn TrajectoryStore>`. The default is `InMemoryTrajectoryStore`; the server wires the Postgres store. `get_operation_count`, `get_trajectories`, `PruningManager::new` and `CompressionManager::new` take the store. A recording failure is logged and counted (`memory_trajectory_record_failures_total`) and never fails the user operation.

DDL (`storage/migrations/042_memory_trajectory_events.sql`):

```sql
CREATE TABLE IF NOT EXISTS memory_trajectory_events (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    user_id      TEXT NOT NULL,
    agent_id     TEXT,
    episode_id   TEXT NOT NULL,
    memory_id    TEXT NOT NULL,
    memory_layer TEXT NOT NULL,
    operation    TEXT NOT NULL,
    reward_type  TEXT,
    reward_score REAL CHECK (reward_score IS NULL OR (reward_score >= -1 AND reward_score <= 1)),
    query_text   TEXT,
    reasoning    TEXT,
    created_at   BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mte_tenant_episode ON memory_trajectory_events (tenant_id, episode_id, created_at);
CREATE INDEX IF NOT EXISTS idx_mte_tenant_memory  ON memory_trajectory_events (tenant_id, memory_id, created_at);
CREATE INDEX IF NOT EXISTS idx_mte_tenant_layer_time ON memory_trajectory_events (tenant_id, memory_layer, created_at);
ALTER TABLE memory_trajectory_events ENABLE ROW LEVEL SECURITY;
CREATE POLICY mte_tenant_isolation ON memory_trajectory_events FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text);
```

Retention: the existing daily `retention_purge` deletes rows older than `AETERNA_TRAJECTORY_RETENTION_DAYS` (default 90).

### D3. Job 1: `hindsight_replay` (interval 1 h)
For each tenant, using the round-robin cursor (D7), and stopping at the deadline:
1. `closed_episodes(layers = [Session, Agent], since = now − 7 d, closed_before = now − episode_idle_secs (1800), limit = 50)`.
2. **Failed** means `negative_rewards >= 2` **or** `reward_sum <= −0.5`.
3. Skip the episode if the ledger (D6) already has `(tenant, 'hindsight_replay', episode_id)` in a terminal state.
4. Insert a ledger row with `status = 'running'` and a lease, or skip it if another holder's lease is live.
5. `try_consume(tenant, "hindsight_replay", limit = 20/h)`. If it returns `false`, release the ledger row (delete the `running` row) and stop processing this tenant.
6. Build the `HindsightNoteRequest` with `knowledge::hindsight::replay::request_from_episode(&[TrajectoryRecord], &HashMap<String, MemoryEntry>)`:
   - `ErrorSignature { error_type: "memory_episode_failure", message_pattern: <negative-reward queries + reward reasoning, joined, ≤ 2 000 chars>, context_patterns: <sorted distinct reward_type names>, stack_patterns: [], embedding: None }`
   - `resolutions`: one per memory in the same episode that received a positive reward **after** the first negative reward (description is the memory content, ≤ 500 chars). The list may be empty.
   - `tags: ["replay", layer, reward types…]`
7. Generate the note with `HindsightNoteGenerator<LlmServiceClient>`, where `LlmServiceClient` is the new adapter from `Arc<dyn LlmService>` to `LlmClient` in `knowledge/src/context_architect/llm_adapter.rs` and is resolved per tenant through `TenantProviderRegistry`.
8. Upsert the `error_signatures` row (`id = "replay:" + hex(sha256(tenant ‖ episode_id))[..24]`), then `create_hindsight_note` (`note.id = "replay-note:" + same hash`).
9. Write the corrective memory to the episode principal's own `MemoryLayer::User` (a service principal's `MemoryLayer::Agent`, see the owner-scope rules in `add-hermes-memory-provider` D5) with `id = "corrective:" + same hash`, `content = note.content`, `importance_score = 0.6` and `metadata = {kind:"corrective", source_episode, hindsight_note_id, failed_memory_ids:[..]}`. Writing with a deterministic id means the provider `add` overwrites, so a retry is idempotent.
10. Set the ledger row to `status = 'done'` with `result_ref = corrective memory id`.

If the tenant has no LLM, the ledger row is set to `status = 'skipped'` with reason `llm_not_configured`. On an LLM error, the row is set to `status = 'failed'` with `attempts + 1`. The episode is retried on later runs until `attempts >= 3`, when it becomes `dead`.

### D4. Job 2: `memory_compaction` (interval 24 h), reversible

**Candidate selection** (per tenant, per layer in `[Session, Agent, User, Project]`): memories with `created_at < now − 7 d`, `importance_score < 0.5`, no `compacted_into`, and not themselves summaries. They are clustered greedily: seeds are taken in `(created_at, id)` order, and each seed's same-layer vector neighbours with `similarity >= 0.85` join its cluster. A cluster must have between 3 and 20 members, and each memory joins at most one cluster per run. At most 50 clusters are processed per tenant per run.

**Steps per cluster** (cluster key = `hex(sha256(tenant ‖ layer ‖ sorted member ids))[..32]`):
1. Insert a ledger row `(tenant, 'compaction', cluster_key)`, `status = 'running'`.
2. Consume a budget unit (`"compaction"`, 30/h).
3. `CompressionManager::compress` builds the summary. The id becomes deterministic: `"cmp_" + cluster_key` (a change from the random uuid). Its metadata gains `compressed_from` (existing), `compaction_version: 1`, `source_layer`, and `kind: "summary"`. The summary is embedded and stored with `provider.add` in the same layer.
4. `memory_compaction_members` rows are inserted with `ON CONFLICT DO NOTHING`.
5. Each source is marked with `metadata.compacted_into = summary_id` via `provider.update`.
6. The ledger row is set to `status = 'done'`.

If the process crashes between steps, the next run sees the ledger row (`running` with an expired lease, or `failed`) and re-executes. Every step is idempotent.

**Sources are retained, not deleted and not moved to cold tier.** They stay in the layer store, hidden from default search. The Qdrant provider's search adds `Condition::is_empty("compacted_into")` to its `must` filter, unless `filters["include_compacted"] == true`. Decay can still lower their importance; nothing archives or purges them because they are compacted. Cold tier was rejected for now: `ColdTierManager` has no per-id lookup (zoom-in would download a tenant's whole archive), its index lives in process memory, and it is not wired into the server. A follow-up can add a Postgres pointer table `(tenant_id, memory_id, s3_key)` and then offload sources older than N days.

DDL (`storage/migrations/043_memory_compaction.sql`):

```sql
CREATE TABLE IF NOT EXISTS memory_compaction_members (
    tenant_id    TEXT NOT NULL,
    summary_id   TEXT NOT NULL,
    source_id    TEXT NOT NULL,
    source_layer TEXT NOT NULL,
    position     INTEGER NOT NULL,
    created_at   BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, summary_id, source_id),
    UNIQUE (tenant_id, source_id)
);
ALTER TABLE memory_compaction_members ENABLE ROW LEVEL SECURITY;
CREATE POLICY mcm_tenant_isolation ON memory_compaction_members FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text);
```

**Zoom-in retrieval** (`memory/src/consolidation/compaction.rs::ZoomIn`, called from `MemoryManager::search_text_with_reasoning` after ranking):
- Trigger: a result has `metadata.kind == "summary"` **and** (its `metadata.score` < `zoom_in_threshold` (0.6) **or** the request sets `expand_compacted = true`).
- Action: load the members (`CompactionStore::members(ctx, summary_id)`, one indexed query). Fetch up to `zoom_in_max_sources` (10) sources with `provider.get` concurrently. Score each source against the query embedding with cosine similarity, using the stored vector, or re-embedding if it is absent. Insert sources that score ≥ the summary's score in place of the summary, ordered by score. Each inserted source gets `metadata.expanded_from = summary_id`. The summary stays in the list only if no source beats it.
- Bound: `zoom_in_timeout_ms` (50). On timeout the summary is returned unchanged and `memory_zoom_in_total{outcome="timeout"}` is incremented.

**Reversal:** `MemoryManager::uncompact(ctx, summary_id)` clears `compacted_into` on every member, deletes the member rows and the summary, and sets the ledger row to `status = 'reverted'`. A reverted cluster key is never compacted again.

**GDPR and deletion:** deleting a source memory, through `delete_from_layer` or the tenant cascade, must call `CompactionStore::on_source_deleted`. That deletes the summary, because it contains derived content, clears `compacted_into` on the remaining members, and deletes the membership rows. `storage/src/cascade.rs` deletes `memory_compaction_members` for the tenant.

`trigger_autonomous_optimization` no longer calls `CompressionManager`. Compaction runs only from the lifecycle job.

### D5. Job 3: `reward_proposal_drafting` (interval 6 h)
**Candidates** (per tenant, through `ProposalCandidateSource`; the default impl reads `memory_entries` under `with_tenant_context`):

```sql
SELECT id, content, memory_layer, importance_score FROM memory_entries
WHERE tenant_id = $1 AND memory_layer IN ('team','org') AND deleted_at IS NULL
  AND importance_score >= $2 ORDER BY importance_score DESC, id LIMIT $3
```

The defaults are a threshold of 0.85 and a limit of 20. *(Inferred:* this assumes `memory_entries` reflects the importance that `record_reward` writes through the provider. If that does not hold for a deployment, the trait lets the source change without touching the job.) Each candidate must also have `reward_stats(since = now − 30 d)` with `positive >= 3` and `negative == 0`, and no ledger row for `(tenant, 'reward_proposal', memory_id)` in any state. A memory is proposed at most once, ever.

**Steps:**
1. Insert the ledger row (`status = 'running'`, `subject_key = memory_id`) together with the **branch name decided now**: `governance/propose-memory-<sanitised memory id>-<yyyymmdd>`, stored in `result_ref`. If the insert conflicts, skip.
2. Resolve the tenant git provider: `TenantRepositoryResolver::resolve_git_provider(tenant)`, a new accessor that returns the binding's provider. If there is none, delete the ledger row (so the memory can be proposed once a provider exists), increment `consolidation_proposals_total{outcome="no_provider"}`, and continue.
3. Render a deterministic markdown draft (no LLM): title, memory content, layer, importance, reward evidence (counts and the latest 5 reward reasonings, ≤ 300 chars each), and source memory id. The path is `memory-proposals/<memory_id>.md`. The knowledge layer is `Team` for team memories and `Org` for org memories. `KnowledgeType::Pattern`, `KnowledgeStatus::Proposed`.
4. `PrProposalStorage::propose_on_branch(branch_name, tenant_id, layer, path, content, message)`, a new idempotent method: if the branch already exists it is reused; if the file content is identical the commit is skipped.
5. `PrProposalStorage::submit_once(&proposal, title, description)`, also new: it checks `list_open_prs` for an open PR whose head is the branch and reuses it if found.
6. Set the ledger row to `status = 'proposed'` with `pr_number`.

Human approval is the PR review and merge. The job never merges and never writes `KnowledgeStatus::Accepted`. When the PR is closed without merging, the existing governance webhook flow *(inferred: `PR Lifecycle Governance Events`)* may set the ledger row to `rejected`. Either way the memory is never re-proposed.

Rejected alternatives:
- **Routing through `HindsightPromoter::promote`.** It writes `KnowledgeStatus::Proposed` directly into the repository via `KnowledgeRepository::store`, not as a PR, and its threshold semantics (`success_count`) belong to resolutions. The governance PR path is what gives human approval.
- **Deduplicating by branch name or open PRs only.** The branch name embeds a date, and closed PRs disappear from `list_open_prs`. Only a durable ledger gives "never twice".
- **LLM-polished drafts.** These add cost and nondeterminism. They can be added later behind the same ledger.

### D6. Consolidation ledger and cursor (`storage/migrations/044_consolidation_ledger.sql`)

```sql
CREATE TABLE IF NOT EXISTS consolidation_ledger (
    tenant_id        TEXT NOT NULL,
    job_kind         TEXT NOT NULL CHECK (job_kind IN ('hindsight_replay','compaction','reward_proposal')),
    subject_key      TEXT NOT NULL,          -- episode_id | cluster_key | memory_id
    status           TEXT NOT NULL CHECK (status IN ('running','done','skipped','failed','dead','proposed','rejected','reverted')),
    attempts         INTEGER NOT NULL DEFAULT 0,
    lease_owner      TEXT,
    lease_expires_at TIMESTAMPTZ,
    result_ref       TEXT,                   -- corrective memory id | summary id | branch name
    pr_number        BIGINT,
    last_error       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_kind, subject_key)
);
CREATE INDEX IF NOT EXISTS idx_consolidation_ledger_status ON consolidation_ledger (job_kind, status, updated_at);
ALTER TABLE consolidation_ledger ENABLE ROW LEVEL SECURITY;
CREATE POLICY consolidation_ledger_tenant_isolation ON consolidation_ledger FOR ALL
    USING (tenant_id = current_setting('app.tenant_id', true)::text);

CREATE TABLE IF NOT EXISTS consolidation_cursor (   -- control plane, no RLS: holds tenant ids only
    job_kind        TEXT PRIMARY KEY,
    last_tenant_id  TEXT,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

Ledger access is tenant-scoped (`with_tenant_context`) because jobs iterate tenant by tenant. `try_begin` is an upsert. It inserts `running`, or takes over a `running` row whose lease has expired, or takes over a `failed` row whose `attempts < max_attempts`. Otherwise it returns `AlreadyHandled`.

```rust
// storage/src/consolidation_store.rs
pub enum BeginOutcome { Started { attempt: u32 }, AlreadyHandled(LedgerStatus), LeasedElsewhere }
#[async_trait]
pub trait ConsolidationLedger: Send + Sync {
    async fn try_begin(&self, ctx: &TenantContext, kind: JobKind, subject: &str, owner: &str,
                       lease: Duration, max_attempts: u32, result_ref: Option<&str>) -> Result<BeginOutcome, LedgerError>;
    async fn finish(&self, ctx: &TenantContext, kind: JobKind, subject: &str, owner: &str,
                    status: LedgerStatus, result_ref: Option<&str>, pr_number: Option<i64>, error: Option<&str>) -> Result<(), LedgerError>;
    async fn abandon(&self, ctx: &TenantContext, kind: JobKind, subject: &str, owner: &str) -> Result<(), LedgerError>; // deletes a 'running' row
    async fn get(&self, ctx: &TenantContext, kind: JobKind, subject: &str) -> Result<Option<LedgerRow>, LedgerError>;
}
#[async_trait]
pub trait CompactionStore: Send + Sync {
    async fn add_members(&self, ctx: &TenantContext, summary_id: &str, members: &[(String, MemoryLayer)]) -> Result<(), LedgerError>;
    async fn members(&self, ctx: &TenantContext, summary_id: &str) -> Result<Vec<(String, MemoryLayer)>, LedgerError>;
    async fn summary_of(&self, ctx: &TenantContext, source_id: &str) -> Result<Option<String>, LedgerError>;
    async fn remove_summary(&self, ctx: &TenantContext, summary_id: &str) -> Result<Vec<(String, MemoryLayer)>, LedgerError>;
}
#[async_trait]
pub trait ConsolidationCursor: Send + Sync {
    async fn tenants_from_cursor(&self, kind: JobKind, all: &[String]) -> Result<Vec<String>, LedgerError>; // rotate after last
    async fn advance(&self, kind: JobKind, tenant_id: &str) -> Result<(), LedgerError>;
}
```

Postgres implementations live in `storage/src/consolidation_store.rs`, with in-memory implementations for tests.

### D7. Job orchestration (`memory/src/consolidation/mod.rs`, `cli/src/server/consolidation_jobs.rs`)

```rust
pub struct JobDeadline(Instant);
impl JobDeadline { pub fn expired(&self) -> bool; }
pub struct JobReport { pub tenants_visited: u32, pub items_done: u32, pub items_skipped: u32,
                       pub items_failed: u32, pub budget_exhausted_tenants: u32, pub deadline_hit: bool }
#[async_trait]
pub trait ConsolidationJob: Send + Sync {
    fn kind(&self) -> JobKind;
    async fn run_for_tenant(&self, ctx: &TenantContext, deadline: &JobDeadline) -> Result<TenantReport, ConsolidationError>;
}
pub struct HindsightReplayJob { .. }     // memory/src/consolidation/replay.rs
pub struct CompactionJob { .. }          // memory/src/consolidation/compaction.rs
pub struct RewardProposalJob { .. }      // memory/src/consolidation/proposals.rs
/// Drives one job across tenants in cursor order until the deadline expires.
pub async fn run_job(job: &dyn ConsolidationJob, tenants: Vec<String>, cursor: &dyn ConsolidationCursor,
                     deadline: JobDeadline) -> JobReport;
```

`cli/src/server/consolidation_jobs.rs` builds the three jobs from `AppState` and registers them with `spawn_task_with_required_lock`. Each tenant gets a system context `TenantContext::new(tenant, UserId("system:consolidation"))`. A failure in one tenant is logged and counted, and the job moves on to the next tenant.

### D8. Configuration (env, `ConsolidationConfig::from_env()` in `memory/src/consolidation/mod.rs`, following `DecayConfig`)

| Key (env) | Default |
| --- | --- |
| `AETERNA_CONSOLIDATION_ENABLED` | `false` (master switch) |
| `AETERNA_HINDSIGHT_REPLAY_ENABLED` / `_INTERVAL_SECS` | `true` / 3600 |
| `AETERNA_HINDSIGHT_REPLAY_EPISODE_IDLE_SECS` | 1800 |
| `AETERNA_HINDSIGHT_REPLAY_LOOKBACK_SECS` | 604800 |
| `AETERNA_HINDSIGHT_REPLAY_MIN_NEGATIVE` / `_MAX_REWARD_SUM` | 2 / -0.5 |
| `AETERNA_HINDSIGHT_REPLAY_LLM_CALLS_PER_HOUR` | 20 |
| `AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS` | 3600 |
| `AETERNA_TRAJECTORY_RETENTION_DAYS` | 90 |
| `AETERNA_COMPACTION_ENABLED` / `_INTERVAL_SECS` | `true` / 86400 |
| `AETERNA_COMPACTION_MIN_AGE_SECS` | 604800 |
| `AETERNA_COMPACTION_MAX_IMPORTANCE` | 0.5 |
| `AETERNA_COMPACTION_SIMILARITY` | 0.85 |
| `AETERNA_COMPACTION_MIN_CLUSTER` / `_MAX_CLUSTER` | 3 / 20 |
| `AETERNA_COMPACTION_MAX_CLUSTERS_PER_TENANT` | 50 |
| `AETERNA_COMPACTION_LLM_CALLS_PER_HOUR` | 30 |
| `AETERNA_ZOOM_IN_THRESHOLD` / `_MAX_SOURCES` / `_TIMEOUT_MS` | 0.6 / 10 / 50 |
| `AETERNA_REWARD_PROPOSAL_ENABLED` / `_INTERVAL_SECS` | `true` / 21600 |
| `AETERNA_REWARD_PROPOSAL_MIN_IMPORTANCE` | 0.85 |
| `AETERNA_REWARD_PROPOSAL_MIN_POSITIVE` | 3 |
| `AETERNA_REWARD_PROPOSAL_LOOKBACK_SECS` | 2592000 |
| `AETERNA_REWARD_PROPOSAL_MAX_PER_TENANT` | 20 |
| `AETERNA_CONSOLIDATION_DEADLINE_FRACTION` | 0.8 |
| `AETERNA_CONSOLIDATION_LEASE_SECS` | 600 |

### D9. Metrics
`lifecycle_task_skipped_total{task, reason=no_lock|held_elsewhere}`, `lifecycle_task_duration_seconds{task}`, `lifecycle_task_deadline_hit_total{task}`, `consolidation_items_total{job, outcome=done|skipped|failed|dead|already_handled}`, `consolidation_budget_exhausted_total{job}`, `consolidation_proposals_total{outcome=proposed|no_provider|provider_error}`, `memory_compaction_sources_hidden_total`, `memory_zoom_in_total{outcome=expanded|kept_summary|timeout|error}`, `memory_zoom_in_latency_ms`, `memory_trajectory_record_failures_total`. No `tenant_id` labels.

## Multi-Replica Behaviour

| Concern | Mechanism |
| --- | --- |
| A job runs on more than one replica | The Redis `SET NX EX interval` lock is required. Without Redis the job does not run. |
| A run overlaps the next interval | The run stops at `0.8 × interval`. The lock TTL equals the interval. |
| The lock holder crashes mid-run | The lock expires at the end of the interval. Ledger `running` rows have a lease (600 s) and are taken over on a later run. All steps are idempotent (deterministic ids, `ON CONFLICT DO NOTHING`, PR reuse). |
| The same item is handled twice | `consolidation_ledger` primary key plus `try_begin`. Proposals are never retried after `proposed`, `rejected` or `done`. |
| Budget | `llm_job_budget` (Postgres, atomic). |
| Zoom-in on any replica | Membership is in Postgres and sources come from the shared layer store. There is no in-process state. |
| Trajectories | Postgres with RLS. The in-memory store is for tests and dev only. |

## Failure Modes

| Failure | Behaviour |
| --- | --- |
| Redis down | All three jobs skip, with a metric. User traffic is unaffected. |
| Postgres down | Jobs fail at the first ledger call, log, and stop. Trajectory recording fails are counted; user operations still succeed. Zoom-in fails, so the summary is returned unchanged. |
| LLM missing | Replay marks the episode `skipped`. Compaction skips the cluster (ledger `skipped`, retried only if the cluster key changes). |
| LLM error | Ledger `failed`, retried up to 3 attempts, then `dead`. |
| Git provider error | The proposal ledger row is set to `failed` with `attempts + 1`; the next run retries on the same stored branch name. `dead` after 3 attempts. |
| Source memory deleted after compaction | `on_source_deleted` removes the summary and un-hides the remaining sources. |
| Episode still active | The 30-minute idle rule excludes it. |

## Deviations

Differences between the sections above and the code as implemented for tasks §1 (storage) and §2 (knowledge). The code is authoritative.

### Storage (`storage/src/trajectory_store.rs`, `consolidation_store.rs`, migrations 042-044, `cascade.rs`)

- **Trait location and error types.** `TrajectoryStore`, `TrajectoryRecord`, `EpisodeSummary`, `RewardStats` and `TrajectoryError` live in `storage` as planned (D2). The ledger, compaction store and cursor share one error type, `LedgerError` (no separate `CompactionError` or `CursorError`).
- **`closed_episodes` semantics made precise.** The window is `since <= last_event_at < closed_before` (`since` inclusive). `last_event_at` is the newest event of the whole episode in any layer, so an episode with one recent event is not closed. `EpisodeSummary::layer` is the layer of the episode's most recent event, and the `layers` filter applies to it. `since`/`closed_before` are epoch seconds, as in D2. Results are oldest first.
- **`for_memory`** returns the most recent `limit` events, oldest first.
- **Write-side validation.** `record` rejects a record whose `tenant_id` differs from the context's tenant and a reward score outside `[-1, 1]` (`TrajectoryError::InvalidRecord`). `query_text` is truncated to 2 000 chars as in D2; `reasoning` is also truncated, to 4 000 chars, so the table cannot grow without bound.
- **Reward round trip.** Only `(reward_type, reward_score)` is a column. When Postgres rows are read back, `reward.reasoning` is the row's `reasoning`, `reward.agent_id` its `agent_id` and `reward.timestamp` its `created_at`. `MemoryManager::record_trajectory` should therefore store the reward's reasoning in the row's `reasoning`.
- **Ledger `attempts` counts attempts started.** A fresh row has `attempts = 1`. `try_begin` on a `failed` row, or on a `running` row with an expired lease, takes it over only while `attempts < max_attempts`; at the limit the row becomes `dead` and `AlreadyHandled(Dead)` is returned. D6 left "dead" to the caller; doing it in `try_begin` also stops a job that crashes its worker from retrying forever. `finish` fails with `LedgerError::LeaseLost` when the row is not `running` under the caller, and refuses `status = Running`.
- **`ConsolidationLedger::override_status` (added).** D6's four methods cannot move a `proposed` row to `rejected` (webhook) or a `done` compaction row to `reverted` (`uncompact`), because those have no lease owner. `override_status(ctx, kind, subject, status) -> Result<bool, LedgerError>` accepts only `Rejected` and `Reverted`, never on a `running` row.
- **`CompactionStore::add_members` is atomic.** If any source already belongs to a different summary the call fails with `LedgerError::SourceAlreadyCompacted(source_id)` and records nothing. Re-adding members of the same summary is a no-op. A concurrent race is caught by the `UNIQUE (tenant_id, source_id)` constraint and mapped to the same error.
- **Migrations.** The policies add `WITH CHECK` and are preceded by `DROP POLICY IF EXISTS`, because `storage/migrations/README.md` requires idempotent migrations and `CREATE POLICY` is not. Each migration grants the tables (and the `memory_trajectory_events` sequence) to `aeterna_app` when that role exists, because `storage/tests/rls_enforcement_test.rs` fails for any RLS table without a grant. Per-migration downgrade notes were added to the README.
- **Cascade.** `CONSOLIDATION_TENANT_TABLES` lists the three tenant tables; the purge deletes them in one transaction that sets `app.tenant_id`, because all three have RLS. `TenantPurgeReport` gained `consolidation_rows_deleted` (`#[serde(default)]`). `consolidation_cursor` is control plane and is not purged per tenant.
- **Cursor** ordering is by plain string comparison of tenant ids (sorted ascending, de-duplicated); a cursor naming a deleted tenant resumes at the next greater id.

### Knowledge (`knowledge/src/...`)

- **`GitProvider::file_blob_sha` (added, defaulted).** `propose_on_branch` must skip a commit whose content is already on the branch, and the trait had no way to read a file. The new method returns the git blob SHA of a path on a branch, with a default of `Ok(None)` ("unknown", so the caller commits); `GitHubProvider` implements it through its existing contents-API lookup. `propose_on_branch` compares against `git2::Oid::hash_object`. The test `MockGitProvider` now also returns `BranchExists` for a duplicate branch, like the GitHub provider.
- **`submit_once`** calls `list_open_prs(Some(branch))` and requires an exact head-branch match. It cannot see closed PRs; the ledger remains the durable "never twice" guard (D5).
- **`resolve_git_provider` returns `Ok(None)`** not only when there is no binding but also when the binding has no API access (`Local`, `GitRemote`, credential kind `None`/`SshKey`). Invalid bindings and credential failures are errors. Nothing is cached: the provider is built per call (once per tenant per job run).
- **`request_from_episode` details.** `context_patterns` and the reward-type tags come from the *negative* rewards. `error_signature_id` of a resolution is `replay:<hash>` and its id `replay:<hash>:<memory id>`. Resolutions are capped at 10 (`MAX_RESOLUTIONS`, best mean reward first) and are skipped when the memory is not in the `memories` map. The view mode is `Ax`. The hash is `sha256(tenant_id 0x00 episode_id)[..24]` (NUL separator so that `("a","bc")` and `("ab","c")` differ); `replay_signature_id`, `replay_note_id` and `corrective_memory_id` build the ids of D3 steps 8 and 9 and are exported from `knowledge::hindsight` for the memory layer.
- **`LlmServiceClient`** wraps the alias `DynLlmService = dyn LlmService<Error = Box<dyn Error + Send + Sync>>`. The system and user prompts are joined with `SYSTEM_USER_SEPARATOR`.

### Memory (`memory/src/trajectory.rs`, `manager.rs`, `pruning.rs`, `providers/`, `consolidation/`)

- **Trajectory API.** `MemoryManager::get_trajectories(ctx, memory_id)` now reads one memory's events (the store has no per-user query); `get_operation_count` counts the tenant's events (it was per user) and a store error skips the count-based optimisation trigger. `with_episode_window_secs` sets the D2 window. `record_reward` derives the episode from the entry's metadata *before* the reward update; `query_text` is not recorded (no query is known at reward time), so replay message patterns come from reward reasoning.
- **`CompressionManager::compress`** no longer writes inherited reward events for the summary: that write was a side effect that a retry would duplicate. The summary instead carries `source_rewards: {positive, negative}` read from the store. `PruningManager::evaluate` takes the tenant context; `prune` stays a documented no-op.
- **Qdrant filter.** The provider stores metadata as a JSON *string*, so a payload condition on `compacted_into` could not match. `entry_to_point` now also writes `compacted_into` as a top-level payload field, and the search filter adds `is_empty("compacted_into")` unless `include_compacted` is `true`. `MockProvider` mirrors this. Finding, not changed: the Qdrant provider does not persist `importance_score` (reads return `None`); compaction treats a missing importance as 0.5, which is not below the default 0.5 threshold, so on Qdrant nothing is compacted until importance is persisted.
- **Replay sink.** `PgHindsightNoteSink` does not delegate to `PostgresBackend::create_error_signature`/`create_hindsight_note`: the first inserts a random id, the second stores the error *type* as `error_signature_id` and both fail or duplicate on retry. It upserts both rows by the deterministic ids (`ON CONFLICT (id) DO UPDATE`) inside `with_tenant_context`. The tenant LLM is resolved before the budget is consumed (no LLM → `skipped` without spending budget); an episode without a negative reward is `skipped`. A rerun after a crash that happened after the LLM call generates the note again (one more budget unit); ids still converge.
- **Compaction order and repair.** Membership is recorded *before* the summary is stored (D4 lists the summary first), and each cluster first checks `summary_of` for its members. A member already in another summary (a crashed run whose cluster has since changed) triggers a repair of that summary: if the summary exists its sources are marked and its ledger row finished `done`; if not, its membership is deleted and its claim released. Candidates come from `list_all_from_layer` (one provider page, at most 1000 per layer) and clustering compares stored embeddings in process instead of issuing vector neighbour searches; memories without an embedding are not clustered.
- **Zoom-in API.** Existing search signatures are unchanged; `MemoryManager::search_text_with_options(.., SearchOptions { graph_mode, as_of, expand_compacted })` is new and `search_text_with_graph` delegates to it. Zoom-in runs after vector ranking and graph re-ranking, then the list is cut to `limit` again; the RLM path is not zoomed. The summary's score is `metadata.score`, else its importance. Compaction support is enabled with `MemoryManager::with_compaction(store, ledger, ZoomInConfig)`.
- **Uncompact and deletion.** `uncompact` returns `Ok(false)` when the summary has no membership. It updates the ledger first (`override_status(reverted)`, or `try_begin` + `finish(reverted)` when no row exists), so a running compaction of the cluster makes it fail before anything changes; membership is removed last so a retry converges. `on_source_deleted` also handles the deletion of a summary itself (its sources are un-hidden; its ledger row stays `done`, so that cluster is not compacted again). `delete_from_layer` propagates a failure of this cleanup after the provider delete; retrying the delete converges.
- **Proposals.** The tenant's sink is resolved once per run *before* any claim, so a tenant without a git provider never gets a ledger row (D5 inserts and deletes it). `GitProposalSinkResolver` takes the PR base branch as a parameter because `resolve_git_provider` does not expose the binding's branch. The candidate SQL compares `lower(memory_layer)`. Draft path: `memory-proposals/<sanitised id>.md`; branch: `governance/propose-memory-<sanitised id>-<yyyymmdd>`, read back from the ledger on takeover.
- **Configuration.** `ConsolidationConfig::from_lookup` backs `from_env` for tests; invalid values are logged and replaced by defaults; `max_cluster` is raised to `min_cluster` when lower. The per-tenant episode limit (50) is not an env key.
- **Dependencies.** `memory` now uses the workspace `sqlx` (the unused optional `sqlx 0.8` entry was removed) and `futures-util`.
- **Qdrant point ids (review round).** Qdrant accepts only UUIDs and unsigned integers as point ids. `QdrantProvider` sends ids that parse as UUIDs unchanged and maps any other id (`cmp_<hex>`, `corrective:<hash>`, numeric strings) to a deterministic UUIDv5 in a fixed namespace, in `add`, `get`, `delete` and `patch`. The logical id stays in the payload `id`, which reads return; `get` also checks it.
- **Replica race between rewards and compaction (fixed in the review round).** `MemoryProviderAdapter::patch(ctx, id, MemoryPatch)` (new, `mk_core`) changes only the named fields. Qdrant implements it with `set_payload`/`delete_payload` filtered by point id and tenant (atomic per point); `MockProvider` under its lock; the trait default is a get/update read-modify-write for other providers. Patchable metadata keys are `compacted_into`, `reward`, `reward_reasoning` (`PATCHABLE_METADATA_KEYS`); in Qdrant these and `importance_score` are top-level payload fields that are authoritative on read and are no longer kept in the serialised `metadata`. `record_reward` patches importance and reward fields; `mark_compacted` patches `compacted_into`; `unmark_compacted` removes it only while it still names the summary (conditional patch). Neither overwrites the other any more, and neither rewrites `user_id` (Qdrant `add` stamps it from the context). Points written before this change keep `reward` only inside `metadata`, which is now ignored on read; nothing was in production.
- **Repair of finished rows.** `repair()` on a summary whose ledger row is final no longer returns early: `done` with the summary stored re-marks every source (a lost mark self-heals); any final status with the summary missing deletes the membership; `reverted` is left to `uncompact`; `dead` with the summary stored is left as is (logged).
- **Failed apply releases membership.** When a compaction apply fails and the summary was not stored, the membership rows are deleted before the row is set `failed`, so a `failed`/`dead` compaction no longer blocks its sources.
- **Candidate paging.** `candidates()` reads the layer page by page (`LIST_PAGE_SIZE` 500) through the new `MemoryManager::list_page_from_layer` until the layer ends, 1 000 eligible memories (`MAX_CANDIDATES`) were found or 20 000 were read (`MAX_SCANNED`). `QdrantProvider::list` now filters by layer (it ignored the argument). Known limitation: eligibility (age, importance, not hidden) is still filtered in process, and if more than 1 000 eligible memories of a layer never form a cluster, the same first 1 000 (in point-id order) are considered every run.
- **User layer.** `User`-layer candidates are grouped by `metadata.user_id` before clustering (`compaction_groups`), so a summary never mixes users; the cluster key is unchanged (it hashes the member ids, which already differ). The summary is added with that user's context and carries their `user_id`.
- **Graph re-rank and hidden sources.** Graph-only hits hydrated during re-ranking are dropped when compacted, unless `include_compacted` is `true` (same rule as the vector search).
- **Optimisation trigger.** `add` no longer counts the tenant's trajectory events (`COUNT(*)` per add). It runs the optimisation with probability `1 / optimization_trigger_count` (random sample): no query, no shared counter, same average rate, same behaviour on every replica. The optimisation is not lock-protected (it was not before either) and is now best effort: its failure is logged and no longer fails the `add`. `TrajectoryStore::operation_count` stays for other callers.
- **Replay selection.** `TrajectoryStore::failed_closed_episodes(ctx, &FailedEpisodeQuery)` (new, with an in-process default) applies the failure rule (`negative >= min_negative OR sum <= max_reward_sum`) and a keyset cursor `(last_event_at, episode_id)` before the LIMIT, in both stores. The Postgres store also leaves out episodes whose `hindsight_replay` ledger row is `done`, `skipped` or `dead` (`NOT EXISTS` on `consolidation_ledger`); the in-memory store cannot see the ledger, so the job still tolerates finished episodes (`AlreadyHandled`). The job pages through at most 20 pages of `max_episodes` per run. The aggregation still groups all events of the tenant per page.
- **Proposal candidates.** `PgProposalCandidateSource` reads `memory_entries.importance_score`, which rewards never change (only device sync, backup import and decay write it), so the job found no reward-driven candidate. The server now uses `ProviderProposalCandidateSource`, which lists the `Team` and `Org` layer providers (where `record_reward` writes importance), skips hidden sources and summaries, and pages up to `MAX_SCANNED` per layer. With no provider registered for those layers it returns nothing, as before. The Postgres source stays available.
- **Known limitations (not fixed).** (L2) No per-item timeout inside a consolidation run: an item that outlives the 10-minute lease can be taken over by another run (duplicate LLM spend), and the original's `finish` then fails with `LeaseLost`, which aborts that tenant's run. (L3) The lifecycle lock TTL equals the interval and is never released, so on one replica a lock-required job can skip every other tick. (L8) A proposal PR is opened twice if a human closes it between `submit_once` and a failed `finish`; branch names of ids that sanitise to the same 64-character prefix collide on the same day.


### CLI lifecycle (`cli/src/server/lifecycle.rs`, `consolidation_jobs.rs`, `memory_api.rs`, `bootstrap.rs`)

- **Lock spawner.** `spawn_task_with_required_lock` keeps its signature (the graph tasks use it); `spawn_task_with_required_lock_and_deadline` adds the `JobDeadline` argument. Both use `run_required_lock_tick` over a `TaskLock` trait (Redis in production). Without Redis the loop still ticks and only increments `lifecycle_task_skipped_total{reason="no_lock"}`; the body never runs. A Redis error is a skip with `reason="lock_error"` (a third value beyond D9). The lock value is the pod id (`graph_linker_worker::owner_id`).
- **Task names** are `hindsight_replay`, `memory_compaction`, `reward_proposal_drafting`. The same pod id is the ledger lease owner.
- **Extra env flag** `AETERNA_REWARD_PROPOSAL_BASE_BRANCH` (default `main`): branch the proposal pull requests target.
- **Always on, independent of `AETERNA_CONSOLIDATION_ENABLED`:** the Postgres trajectory store, the episode window, compaction support (zoom-in, uncompact, summary cleanup on source delete) and the trajectory retention purge. Only the three job schedules follow the flags.
- **`uncompact` permission.** `MemoryManager::uncompact` checks `memory:add` on the summary's layer (after the membership lookup, so an unknown summary is a plain 404). The endpoint maps 403, 404, 409 (cluster in progress), 501 (compaction not configured).
- **Tenant purge** also deletes the tenant's `graph_link_jobs`, `llm_job_budget` and `graph_events` rows (same transaction as the consolidation tables, `CONSOLIDATION_TENANT_TABLES`). A projector still running for the purged tenant keeps its position; tenant ids are not reused.
- **Retention.** `TrajectoryRetention::purge_older_than` (storage) runs per tenant inside a tenant-scoped transaction, because the table has RLS.

### Fix round after the end-to-end product run

- **Episode selection by any layer (G1).** `closed_episodes` / `failed_closed_episodes` select an episode when *any* of its events is in `layers` (was: the layer of its most recent event). `EpisodeSummary::layer` is the layer of the most recent event in `layers`; `negative_rewards` and `reward_sum` count only rewards on events in `layers`; `events` and `last_event_at` still cover the whole episode. Reason: without a client session id an episode is "user x hour", so a project-layer write after a failed agent episode hid that failure from replay. Replay still builds the note from every event of the episode. Tests: `trajectory_store::tests::later_events_in_other_layers_do_not_hide_an_episode`, the `mixed` episode in `storage/tests/trajectory_store_integration.rs`, e2e `s6_failed_agent_episode_followed_by_project_activity_is_replayed`.
- **`expandCompacted: true` expands every summary into all its sources (G2).** D4 inserted only sources scoring at least as well as the summary, also for an explicit request, so a broad query (where the summary covers its sources well) got the summary back unexpanded although the API documented "expand every summary". Now an explicit request replaces every summary by all of its sources (up to `zoom_in_max_sources`, best first, tagged `expanded_from` and `score`; a source that cannot be scored gets 0), bounded by the timeout and then cut to `limit`. The automatic, score-based zoom-in of the default search is unchanged. API doc, spec and `docs/architecture/memory-consolidation.md` say the same. Tests: `a_high_score_summary_stays_unless_forced`, e2e `s6_expand_compacted_returns_the_replaced_memories`.
- **Caller metadata on add (G3).** `POST /api/v1/memory/add` dropped `metadata`, so clients could not send the `session_id` that D2 uses as the episode key. It is now stored (`MemoryManager::add_with_metadata`), and a `session_id` keys the episode. Keys the system writes or interprets itself are rejected with `400 reserved_metadata_key` (the manager refuses them too); they are listed once in `memory::providers::RESERVED_METADATA_KEYS` (identity, patchable, compaction, corrective, promotion and search-annotation keys). The codebase had no strip convention (the knowledge API rejects protected keys), so reject was chosen. Tests: `add_with_metadata_keeps_caller_metadata_and_refuses_reserved_keys`, `add_metadata_with_reserved_keys_is_a_400`, e2e `s1_add_keeps_client_metadata`.
- **Search threshold (G4) and NaN ordering.** `MemoryManager::search` ignored `threshold`. Hits whose `metadata.score` is below it are now dropped before the graph re-rank; a threshold of 0 or less (or NaN) keeps everything, and a hit without a score is kept. Importance sorts use a total order (non-finite importance ranks as 0) instead of `partial_cmp().unwrap()`, which panicked on NaN. Tests: `search_drops_hits_below_the_threshold`, `search_tolerates_nan_importance`, e2e `s1_search_honours_threshold`.
- **DELETE of an unknown or foreign id is 404.** `DELETE /api/v1/memory/{id}` returned success for an id the tenant does not own. The handler checks existence in the tenant's layer first (`MemoryManager::delete_existing_from_layer`) and answers `404 memory_not_found`. Tests: `delete_existing_reports_foreign_and_unknown_ids_as_missing`, e2e `s2` (cross-tenant DELETE).
- **RLM actions with lower-case layers.** `{"SearchLayer": {"layer": "project"}}` from the LLM failed to parse, so RLM fell back to standard search and recorded no reward. The `layer` field now accepts any letter case (serialisation unchanged). This, not Docker, was why `memory/tests/rlm_graph_integration` failed. Test: `search_layer_accepts_any_layer_case_and_rejects_unknown_layers`.
- **Storage fixes found by the integration run.** Migration `046` (governance notify trigger reads the row through `to_jsonb`), migration `047` (`scope_belongs_to_current_tenant` is `SECURITY DEFINER`, so governance RLS works for `aeterna_app`), `apply_all` records and skips applied migrations under an advisory lock, budget sums cast to `BIGINT`, sync upserts compare `source_owner` case-insensitively and write it in the column form (`admin`/`sync`). Applied migrations were not edited.
