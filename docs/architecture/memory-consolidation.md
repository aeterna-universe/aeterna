# Memory Consolidation

Consolidation is the set of periodic jobs that turn recorded memory activity into
corrective notes, shorter summaries and reviewable proposals. It runs on the
existing `LifecycleManager`. It does not add a daemon.

Sources: `memory/src/trajectory.rs`, `memory/src/consolidation/` (`mod.rs`,
`replay.rs`, `compaction.rs`, `proposals.rs`), `cli/src/server/consolidation_jobs.rs`,
`storage/src/trajectory_store.rs`, `storage/src/consolidation_store.rs`, and
migrations `042`–`044`.

## Overview

| Part                     | Purpose                                                                                  |
| ------------------------ | ---------------------------------------------------------------------------------------- |
| Durable trajectories     | Postgres record of every memory operation and reward, grouped into episodes.             |
| `hindsight_replay`       | Turns failed episodes into a hindsight note and a corrective memory. Hourly.             |
| `memory_compaction`      | Replaces clusters of old, low-importance memories with a summary. Reversible. Daily.    |
| `reward_proposal_drafting` | Drafts a knowledge proposal (a pull request) for highly rewarded team and org memories. 6-hourly. |
| Consolidation ledger     | Postgres state machine that makes each job item run at most once to completion.          |

Compaction hides source memories rather than deleting them. Proposals never merge
a pull request. Human review is the pull request review.

## Scheduling and the required lock

Each job is registered with `LifecycleManager::spawn_task_with_required_lock_and_deadline`
(`cli/src/server/lifecycle.rs`).

- The job is tried on every tick. A tick acquires `SET aeterna:lifecycle:<task> <pod_id> NX EX <interval>`.
  The holder runs the job. Other replicas skip the tick.
- **Redis is required.** Without Redis the job body never runs. The tick
  increments `lifecycle_task_skipped_total{reason="no_lock"}`. A Redis error is
  counted as `reason="lock_error"`. A held lock is counted as `reason="held_elsewhere"`.
- Each run gets a `JobDeadline` of `deadline_fraction × interval` (default `0.8`).
  Jobs check the deadline between tenants and between items. A job that stops at
  the deadline resumes from a cursor on the next run.
- Task names: `hindsight_replay`, `memory_compaction`, `reward_proposal_drafting`.
  The pod id is the lock value and the ledger lease owner.
- The master switch `AETERNA_CONSOLIDATION_ENABLED` (default `false`) and the
  per-job flags decide which tasks are registered. A job runs only when both are on.

Rejected alternative: running the jobs unlocked when Redis is absent. That would
multiply LLM calls and pull requests by the replica count.

## Durable trajectories

Table `memory_trajectory_events` (migration `042`) has row-level security on
`tenant_id`. It is written by `MemoryManager::record_trajectory`. It is always on,
independent of `AETERNA_CONSOLIDATION_ENABLED`.

- Each event records tenant, user, agent, episode, memory id, layer, operation,
  reward type and score, `query_text`, `reasoning` and `created_at`.
- A reward score outside `[-1, 1]` is rejected (`InvalidRecord`). `query_text` is
  truncated to 2 000 characters and `reasoning` to 4 000.
- A recording failure is logged and counted in `memory_trajectory_record_failures_total`.
  The user operation still succeeds.
- Retention: `TrajectoryRetention::purge_older_than` runs daily, per tenant, inside a
  tenant-scoped transaction. It deletes events older than `AETERNA_TRAJECTORY_RETENTION_DAYS`.

### Episode id

`episode_id_for` in `memory/src/trajectory.rs` picks the first rule that applies:

1. The request's session (`sessionId`), else a string `session_id` in the memory's
   metadata: `session:<user_id>:<session_id>`.
2. The context has an agent id: `agent:<user_id>:<agent_id>:<floor(created_at / window)>`.
3. Otherwise: `user:<user_id>:<floor(created_at / window)>`.

Every id names its principal (`%` and `:` in the parts are escaped), so one user
cannot add events to another's episode, or have it marked replayed, by reusing a
session id. The window is `AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS` (default `3600`).

## Job 1: hindsight_replay

Interval: `AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS` (default 3600).

For each tenant, the job:

1. Reads closed episodes in the `session` and `agent` layers. An episode is closed when
   its newest event (in any layer) is older than the idle time (default 1800 s) and
   newer than the lookback (default 7 days). At most 50 episodes per tenant per run.
2. Marks an episode failed when it has at least `MIN_NEGATIVE` (default 2) negative
   rewards, or when its reward sum is at or below `MAX_REWARD_SUM` (default -0.5).
3. Skips the episode if its ledger row is already terminal.
4. Resolves the tenant LLM. If there is none, the row becomes `skipped`
   (`llm_not_configured`) and no budget is spent.
5. Consumes one unit of `hindsight_replay` budget (`LLM_CALLS_PER_HOUR`, default 20).
   If the budget is exhausted, the job releases the row and stops that tenant.
6. Builds a `HindsightNoteRequest` from the episode. The error signature type is
   `memory_episode_failure`. Resolutions are the memories that received a positive
   reward after the first negative one (capped at 10).
7. Generates the note with the tenant LLM through `LlmServiceClient`.
8. Upserts the error signature and the hindsight note with deterministic ids
   (see [Deterministic ids](#deterministic-ids)).
9. Writes a corrective memory to the owner's own User layer (a service
   principal's Agent layer) with importance `0.6` and
   `metadata.kind = "corrective"`. The episode's owner is the principal (user,
   and agent) of its earliest negative reward, with at most the rated memory's
   session (private to that user) and never the project, team or org of the
   memory it rated: rating another project's shared memory cannot put a note
   into that project. Only that principal's events and the memories visible to
   the owner go into the prompt, and the corrective memory is written as the
   owner. The feedback reasoning and memory content go into the prompt only
   inside escaped `<untrusted_data>` blocks with an instruction that they are
   data (`mk_core::untrusted`); this is a mitigation against prompt injection,
   not a guarantee, and isolation does not rely on it.
   The write uses a deterministic id, so a retry overwrites instead of duplicating.
10. Sets the ledger row to `done` with the corrective memory id as `result_ref`.

On an LLM error the row becomes `failed` and is retried. After three attempts it
becomes `dead`.

## Job 2: memory_compaction (reversible)

Interval: `AETERNA_COMPACTION_INTERVAL_SECS` (default 86400).

### Candidate selection

Per tenant, per layer (`session`, `agent`, `user`, `project`). A memory is a
candidate when all of these hold:

- It was stored more than `AETERNA_COMPACTION_MIN_AGE_SECS` ago (default 604800):
  the later of its `created_at` and its `ingested_at` metadata (the time the
  server stored it), so a memory added with a backdated `timestamp` still waits.
- Its `importance_score` is below `AETERNA_COMPACTION_MAX_IMPORTANCE` (default 0.5).
- It has no `compacted_into` and is not itself a summary.

Clusters never mix owners: candidates are grouped by owner (user and agent
for private layers, the project for the Project layer, and so on; see
[Memory visibility](overview.md#memory-visibility-owner-scope)) and the
summary is written as that owner, so it is visible exactly where its sources
were. `uncompact` of a summary the caller cannot see is `404`.

Candidates come from one provider page (at most 1000 per layer). Clustering is
greedy, in `(created_at, id)` order. A seed's same-layer neighbours with cosine
similarity at or above `AETERNA_COMPACTION_SIMILARITY` (default 0.85) join its
cluster. A cluster has between `AETERNA_COMPACTION_MIN_CLUSTER` (default 3) and
`AETERNA_COMPACTION_MAX_CLUSTER` (default 20) members. Each memory joins at most one
cluster per run. At most `AETERNA_COMPACTION_MAX_CLUSTERS_PER_TENANT` (default 50)
clusters are processed per tenant per run.

### Steps per cluster

1. Insert the ledger row `(tenant, compaction, cluster_key)` with status `running`.
2. Consume one `compaction` budget unit (`AETERNA_COMPACTION_LLM_CALLS_PER_HOUR`, default 30).
3. Build the summary with `CompressionManager::compress`. Its id is `cmp_<cluster_key>`.
   Metadata gains `compaction_version: 1`, `source_layer` and `kind: "summary"`.
   The sources' content goes into the prompt only inside escaped
   `<untrusted_data>` blocks (a mitigation against prompt injection; the
   cluster has one owner, so a prompt never mixes owners).
4. Record membership in `memory_compaction_members` (`ON CONFLICT DO NOTHING`).
5. Mark each source with `metadata.compacted_into = <summary id>`.
6. Set the ledger row to `done`.

Membership is recorded before the summary is stored. A member that already belongs
to a different summary (left by a crashed run) triggers a repair of that summary.

### Sources are retained

Sources are not deleted and not moved to the cold tier. They stay in their layer,
hidden from default search. The Qdrant provider adds `is_empty("compacted_into")`
to its search filter unless the caller passes `filters.include_compacted = true`.
`compacted_into` is also written as a top-level payload field.

Cold tier was rejected for this change. `ColdTierManager` has no per-id lookup, its
index is in process memory, and it is not wired into the server.

### Zoom-in

`MemoryManager::search_text_with_options` runs zoom-in after vector ranking and
graph re-ranking, then cuts the list to `limit` again.

- Default search (automatic zoom-in): a result with `metadata.kind = "summary"` whose
  score is below `AETERNA_ZOOM_IN_THRESHOLD` (default 0.6). Load the members, fetch up
  to `AETERNA_ZOOM_IN_MAX_SOURCES` (default 10) sources, score them against the query,
  and insert those that score at or above the summary's score in place of the summary.
  The summary stays when no source beats it.
- `expandCompacted: true`: **every** summary in the results is replaced by all of its
  sources (up to `AETERNA_ZOOM_IN_MAX_SOURCES`), whatever their score.
- In both cases inserted sources are ordered best first and carry
  `metadata.expanded_from = <summary id>` and `metadata.score`, and the expanded list is
  cut to the request's `limit` again, so sources can be cut off by `limit`.
- Bound: `AETERNA_ZOOM_IN_TIMEOUT_MS` (default 50) per summary. On timeout or error the summary is returned
  unchanged and `memory_zoom_in_total{outcome="timeout"}` is incremented.

The RLM search path does not run zoom-in.

### Uncompact

`POST /api/v1/memory/{id}/uncompact`, where `{id}` is the summary id.

- Clears `compacted_into` on each member, removes the membership rows and deletes the
  summary.
- Sets the ledger row to `reverted`. A reverted cluster key is never compacted again.
- Requires `memory:add` on the summary's layer.

| Status | Code                        | Meaning                                                    |
| ------ | --------------------------- | ---------------------------------------------------------- |
| 200    |                             | Reverted. Sources are visible again.                       |
| 403    | `permission_denied`         | Caller lacks `memory:add` on the summary's layer.          |
| 404    | `summary_not_found`         | No membership exists for this summary id.                  |
| 409    | `compaction_in_progress`    | The cluster is running. Nothing changed; retry later.      |
| 501    | `compaction_not_configured` | Compaction support is not wired.                           |

`uncompact` updates the ledger first, so a running compaction of the same cluster
fails before anything changes.

### Source deletion

Deleting a source memory calls `CompactionStore::on_source_deleted`. The summary is
deleted, because it contains derived content. The other members are un-hidden. The
ledger row stays `done`, so the cluster is not compacted again.

## Job 3: reward_proposal_drafting (human approval)

Interval: `AETERNA_REWARD_PROPOSAL_INTERVAL_SECS` (default 21600).

### Candidates

Per tenant, from `memory_entries`, layers `team` and `org`, with
`importance_score >= AETERNA_REWARD_PROPOSAL_MIN_IMPORTANCE` (default 0.85), highest
importance first. At most `AETERNA_REWARD_PROPOSAL_MAX_PER_TENANT` (default 20).

A candidate qualifies when:

- Its reward statistics over `AETERNA_REWARD_PROPOSAL_LOOKBACK_SECS` (default 30 days)
  have at least `AETERNA_REWARD_PROPOSAL_MIN_POSITIVE` (default 3) positive rewards
  and no negative reward.
- It has no ledger row for `reward_proposal` in any state. A memory is proposed at
  most once.

Only Team and Org memories are sources. The job itself refuses any other layer
(`consolidation_items_total{job="reward_proposal",outcome="private_source"}`), whatever the candidate source
returns: agent, user and session memories are private to their owner and project
memories to their project, and a merged proposal is readable tenant-wide.

### Steps

1. Insert the ledger row (`running`) with the branch name in `result_ref`. The branch
   is `governance/propose-memory-<sanitised memory id>-<yyyymmdd>`.
2. Resolve the tenant git provider. If there is none, delete the ledger row, so the
   memory can be proposed once a provider exists. Count `consolidation_proposals_total{outcome="no_provider"}`.
   The resolver runs once per tenant before any claim.
3. Render a deterministic markdown draft (no LLM): title, content, layer, importance,
   reward evidence (counts and the latest five reasons), the source memory id, and
   the scopes the proposal widens: `source_scope` (`team:<team id>` or
   `org:<org id>`, from the memory's owner ids) and `target_scope`
   (`tenant:<tenant>/<layer>`), in the front matter and as a "Scope" section. The
   pull request description states both scopes too, and that merging widens who can
   read the content.
   Path: `memory-proposals/<sanitised id>.md`. Kind `Pattern`, status `Proposed`.
4. Commit to the branch with `propose_on_branch`. The branch is reused if it exists,
   and the commit is skipped if the content is identical (by git blob SHA).
5. Open or reuse the pull request with `submit_once`. It reuses an open pull request
   whose head is the branch. It cannot see closed pull requests.
6. Set the ledger row to `proposed` with `pr_number`.

The job never merges and never writes `Accepted`. If the pull request is closed
without merging, the governance webhook may set the ledger row to `rejected`. The
memory is never proposed again either way.

## Ledger state machine

Table `consolidation_ledger` (migration `044`), primary key `(tenant_id, job_kind, subject_key)`,
with row-level security. `subject_key` is an episode id, a cluster key or a memory id.

```
             try_begin (new row)
  (none) ───────────────────────► running ──finish──► done | skipped | failed | proposed
                                    │                   │
                abandon (delete)    │                   │ failed: try_begin again
                                    ▼                   │ while attempts < 3
                                 (none)                 ▼
                                                      dead      (attempts >= 3)

  running with expired lease ──try_begin──► running (attempts + 1), or dead at the limit
  proposed ──override_status(rejected)──► rejected     (PR closed without merge)
  done (compaction) ──override_status(reverted)──► reverted   (uncompact)
```

Rules:

- `try_begin` is an upsert. It inserts `running`, or takes over a `running` row
  with an expired lease, or takes over a `failed` row, while `attempts < 3`. At the
  limit it returns `AlreadyHandled(Dead)`.
- `attempts` counts attempts started. A fresh row has `attempts = 1`.
- `finish` fails with `LeaseLost` when the row is no longer `running` under the
  caller's owner. It refuses `running` as a target status.
- `override_status` accepts only `rejected` and `reverted`, and never on a `running` row.
- `abandon` deletes a `running` row (used when a budget unit is refused).

### Deterministic ids

| Object                    | Id formula                                                             |
| ------------------------- | ---------------------------------------------------------------------- |
| Replay hash               | `hex(sha256(tenant_id 0x00 episode_id))`, truncated to 24 characters   |
| Error signature           | `replay:<replay hash>`                                                 |
| Hindsight note            | `replay-note:<replay hash>`                                            |
| Corrective memory         | `corrective:<replay hash>`                                             |
| Compaction cluster key    | `hex(sha256(tenant_id 0x00 layer 0x00 sorted, de-duplicated member ids))`, truncated to 32 characters |
| Summary                   | `cmp_<cluster key>`                                                    |
| Proposal branch           | `governance/propose-memory-<sanitised memory id>-<yyyymmdd>`           |

Re-running a job item produces the same ids, so retries converge.

## Configuration

All keys are read in `ConsolidationConfig::from_env` (`memory/src/consolidation/mod.rs`).
An invalid value is logged and replaced by its default.

| Key (env)                                        | Default   | Description                                                  |
| ------------------------------------------------ | --------- | ------------------------------------------------------------ |
| `AETERNA_CONSOLIDATION_ENABLED`                  | `false`   | Master switch for the three job schedules                    |
| `AETERNA_CONSOLIDATION_DEADLINE_FRACTION`        | `0.8`     | Share of the interval a run may use                          |
| `AETERNA_CONSOLIDATION_LEASE_SECS`               | `600`     | Ledger lease length                                          |
| `AETERNA_HINDSIGHT_REPLAY_ENABLED`               | `true`    | Enables `hindsight_replay`                                   |
| `AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS`         | `3600`    | Replay interval                                              |
| `AETERNA_HINDSIGHT_REPLAY_EPISODE_IDLE_SECS`     | `1800`    | Idle time before an episode counts as closed                 |
| `AETERNA_HINDSIGHT_REPLAY_LOOKBACK_SECS`         | `604800`  | How far back episodes are read                               |
| `AETERNA_HINDSIGHT_REPLAY_MIN_NEGATIVE`          | `2`       | Negative rewards that mark an episode failed                 |
| `AETERNA_HINDSIGHT_REPLAY_MAX_REWARD_SUM`        | `-0.5`    | Reward sum at or below which an episode counts as failed     |
| `AETERNA_HINDSIGHT_REPLAY_LLM_CALLS_PER_HOUR`    | `20`      | Replay LLM budget per tenant per hour                        |
| `AETERNA_TRAJECTORY_EPISODE_WINDOW_SECS`         | `3600`    | Window for agent and user episode ids                        |
| `AETERNA_TRAJECTORY_RETENTION_DAYS`              | `90`      | Trajectory retention                                         |
| `AETERNA_COMPACTION_ENABLED`                     | `true`    | Enables `memory_compaction`                                  |
| `AETERNA_COMPACTION_INTERVAL_SECS`               | `86400`   | Compaction interval                                          |
| `AETERNA_COMPACTION_MIN_AGE_SECS`                | `604800`  | Minimum age of a candidate                                   |
| `AETERNA_COMPACTION_MAX_IMPORTANCE`              | `0.5`     | Importance below which a memory is a candidate               |
| `AETERNA_COMPACTION_SIMILARITY`                  | `0.85`    | Neighbour similarity threshold                               |
| `AETERNA_COMPACTION_MIN_CLUSTER`                 | `3`       | Minimum cluster size                                         |
| `AETERNA_COMPACTION_MAX_CLUSTER`                 | `20`      | Maximum cluster size                                         |
| `AETERNA_COMPACTION_MAX_CLUSTERS_PER_TENANT`     | `50`      | Clusters processed per tenant per run                        |
| `AETERNA_COMPACTION_LLM_CALLS_PER_HOUR`          | `30`      | Compaction LLM budget per tenant per hour                    |
| `AETERNA_ZOOM_IN_THRESHOLD`                      | `0.6`     | Summary score below which zoom-in runs                       |
| `AETERNA_ZOOM_IN_MAX_SOURCES`                    | `10`      | Sources fetched per zoom-in                                  |
| `AETERNA_ZOOM_IN_TIMEOUT_MS`                     | `50`      | Zoom-in time bound                                           |
| `AETERNA_REWARD_PROPOSAL_ENABLED`                | `true`    | Enables `reward_proposal_drafting`                           |
| `AETERNA_REWARD_PROPOSAL_INTERVAL_SECS`          | `21600`   | Proposal interval                                            |
| `AETERNA_REWARD_PROPOSAL_MIN_IMPORTANCE`         | `0.85`    | Minimum importance for a candidate                           |
| `AETERNA_REWARD_PROPOSAL_MIN_POSITIVE`           | `3`       | Positive rewards required                                    |
| `AETERNA_REWARD_PROPOSAL_LOOKBACK_SECS`          | `2592000` | Reward lookback                                              |
| `AETERNA_REWARD_PROPOSAL_MAX_PER_TENANT`         | `20`      | Candidates per tenant per run                                |
| `AETERNA_REWARD_PROPOSAL_BASE_BRANCH`            | `main`    | Branch the proposal pull requests target                     |

## Metrics

Metric labels never carry `tenant_id`.

| Metric                                                          | Type      | Description                                                              |
| --------------------------------------------------------------- | --------- | ------------------------------------------------------------------------ |
| `lifecycle_task_skipped_total{task, reason}`                    | Counter   | Ticks that did not run the body: `no_lock`, `held_elsewhere`, `lock_error` |
| `lifecycle_task_duration_seconds{task}`                         | Histogram | Wall time of a lock-required task body                                   |
| `lifecycle_task_deadline_hit_total{task}`                       | Counter   | Runs stopped by the job deadline                                         |
| `consolidation_items_total{job, outcome}`                       | Counter   | Items by outcome: `done`, `skipped`, `failed`, `already_handled`         |
| `consolidation_budget_exhausted_total{job}`                     | Counter   | Items stopped by the LLM budget                                          |
| `consolidation_runs_total{job, complete}`                       | Counter   | Runs; `complete="true"` when every tenant was visited before the deadline |
| `consolidation_proposals_total{outcome}`                        | Counter   | Proposals: `proposed`, `no_provider`, `provider_error`                   |
| `memory_compaction_sources_hidden_total`                        | Counter   | Sources marked as compacted                                              |
| `memory_zoom_in_total{outcome}`                                 | Counter   | Zoom-in: `expanded`, `kept_summary`, `timeout`, `error`                  |
| `memory_zoom_in_latency_ms`                                     | Histogram | Zoom-in latency                                                          |
| `memory_trajectory_record_failures_total`                       | Counter   | Trajectory writes that failed (the user operation still succeeds)        |

## Multi-replica behaviour

| Concern                                  | Mechanism                                                                                                  |
| ---------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| A job runs on several replicas           | Redis `SET NX EX <interval>` lock. Without Redis the job does not run.                                      |
| A run overlaps the next interval         | The run stops at `deadline_fraction × interval`. The lock TTL equals the interval.                         |
| The lock holder crashes mid-run          | The lock expires at the end of the interval. Ledger `running` rows are taken over after the lease expires. Every step is idempotent. |
| The same item is handled twice           | The ledger primary key and `try_begin`. Proposals are never retried after `proposed`, `rejected` or `done`. |
| Budget                                   | `llm_job_budget` in Postgres, consumed atomically.                                                          |
| Zoom-in on any replica                   | Membership is in Postgres and sources come from the shared layer store. No in-process state.                |
| Trajectories                             | Postgres with row-level security. The in-memory store is for tests and single-process development only.     |

## Failure modes

| Failure                                  | Behaviour                                                                                                   |
| ---------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Redis down                               | All three jobs skip and count `no_lock` or `lock_error`. User traffic is unaffected.                        |
| Postgres down                            | Jobs fail at the first ledger call, log and stop. Trajectory write failures are counted. Zoom-in returns the summary unchanged. |
| LLM missing                              | Replay marks the episode `skipped`. Compaction marks the cluster `skipped`.                                 |
| LLM error                                | Ledger `failed`. Retried up to three attempts, then `dead`.                                                 |
| Git provider error                       | The proposal row becomes `failed`. The next run retries on the same stored branch name.                    |
| Source deleted after compaction           | `on_source_deleted` removes the summary and un-hides the remaining sources.                                 |
| Episode still active                     | The idle rule excludes it.                                                                                  |

## Known limitations

- **Replica race on source marking.** Marking a source (read the entry, set
  `compacted_into`, provider update) is a read-modify-write of the whole entry, as is
  `record_reward`. A reward recorded on a source during the compaction job can lose
  either the importance update or the mark. A lost mark leaves the source visible next
  to its summary until `uncompact` or a source delete. Fixing this needs a partial
  update (payload patch) on `MemoryProviderAdapter`.
- **Qdrant does not persist importance.** The Qdrant provider does not store
  `importance_score`, so reads return none. Compaction treats a missing importance as
  `0.5`, which is not below the default threshold. On Qdrant nothing is compacted
  until importance is persisted.
- **Candidate and clustering limits.** Candidates come from one provider page of at
  most 1000 per layer. Clustering uses stored embeddings. Memories without an
  embedding are not clustered. The per-tenant limit of 50 clusters is not an env key.
- **Replay crash after the LLM call.** A crash after the LLM call but before the ledger
  update regenerates the note on the next run, using one more budget unit. The ids
  still converge.
- **Replay message patterns.** `query_text` is not recorded for reward events (no query
  is known at reward time). Replay message patterns therefore come from reward reasoning.
- **Episode ids are heuristic.** Without a session id, episode grouping uses the
  agent or user and the time window.
- **Proposals publish shared memories.** A proposed team or org memory becomes
  a pull request against the tenant knowledge repository, readable tenant-wide
  once merged. This is reviewed, and the draft and pull request state the source
  and target scope, but it does cross the memory's scope. The pull request itself
  is visible to everyone with access to the knowledge repository before review.
- **Proposal de-duplication.** `submit_once` cannot see closed pull requests. The ledger
  is the only "never twice" guard.
- **Zoom-in scope.** The RLM search path does not run zoom-in.
- **Cold tier not used.** Sources stay in their layer store. Storage is not reduced by
  compaction.
