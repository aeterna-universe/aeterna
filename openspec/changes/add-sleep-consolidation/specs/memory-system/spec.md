## ADDED Requirements

### Requirement: Durable Memory Trajectories
Memory operations and reward signals SHALL be recorded as trajectory events in a shared, tenant-isolated store (PostgreSQL with RLS), not in process memory. Each event SHALL carry tenant, user, optional agent, episode id, memory id, layer, operation and optional reward. A failure to record SHALL be counted and SHALL NOT fail the user operation.

#### Scenario: Reward visible from every replica
- **WHEN** a reward for memory M is recorded through replica A
- **THEN** `reward_stats(M)` queried through replica B SHALL include it

#### Scenario: Recording failure tolerated
- **WHEN** the trajectory store is unavailable during `record_reward`
- **THEN** the importance update SHALL still succeed
- **AND** `memory_trajectory_record_failures_total` SHALL increase

### Requirement: Deterministic Episode Identification
The episode id of a trajectory event SHALL be `session:<session_id>` when the memory metadata has a `session_id`. Otherwise it SHALL be the agent id, or else the user id, combined with a fixed time-window bucket. The same inputs SHALL always yield the same episode id.

#### Scenario: Session id takes precedence
- **WHEN** a memory with metadata `session_id = s1` is rewarded by an agent
- **THEN** the event's episode id SHALL be `session:s1`

### Requirement: Reversible Memory Compaction
Periodic compaction SHALL summarise clusters of old, low-importance, highly similar memories into one summary memory with a deterministic id and a `compressed_from` list. Source memories SHALL be retained and only hidden from default search via `compacted_into`. Membership SHALL be stored in a shared tenant-isolated table. Compaction SHALL NOT run on the request path.

#### Scenario: Sources hidden, not deleted
- **WHEN** compaction summarises memories S1, S2 and S3 into summary C
- **THEN** default search SHALL NOT return S1, S2 or S3
- **AND** `get` on S1 SHALL still return its full content with `compacted_into = C`

#### Scenario: Idempotent after crash
- **WHEN** a compaction run stops after writing the summary but before marking the sources, and runs again
- **THEN** exactly one summary with id `cmp_<cluster_key>` SHALL exist and all sources SHALL be marked

### Requirement: Compaction Zoom-In Retrieval
When a search result is a compaction summary whose score is below the zoom-in threshold, the system SHALL load the summary's sources, score them against the query, and return sources that score at least as well as the summary in its place, tagged `expanded_from`. Zoom-in SHALL be bounded by a source cap, the request limit and a timeout.

#### Scenario: Low-confidence summary expanded
- **WHEN** summary C scores 0.4, below the 0.6 threshold, and its source S2 scores 0.7 against the query
- **THEN** the results SHALL contain S2 with `metadata.expanded_from = C`

#### Scenario: Zoom-in timeout
- **WHEN** fetching sources exceeds the zoom-in timeout
- **THEN** the summary SHALL be returned unchanged and `memory_zoom_in_total{outcome="timeout"}` SHALL increase

### Requirement: Explicit Expansion of Compacted Memories
When the request asks to expand compacted memories (`expandCompacted: true`), the system SHALL replace every summary in the results by all of its sources, tagged `expanded_from`, whatever their score, up to the source cap and the request limit.

#### Scenario: Explicit expansion of a well-scoring summary
- **WHEN** summary C scores 0.9 for a broad query and the request sets `expandCompacted: true`
- **THEN** the results SHALL contain every source of C (up to the source cap and the request limit) with `metadata.expanded_from = C`, and SHALL NOT contain C

### Requirement: Compaction Reversal and Deletion Safety
The system SHALL provide `uncompact(summary_id)`, which un-hides every source, deletes the summary and its membership rows, and marks the cluster as reverted so it is never compacted again. Deleting any source memory SHALL delete the summary derived from it and un-hide the remaining sources.

#### Scenario: Uncompact restores sources
- **WHEN** `uncompact(C)` is called
- **THEN** S1, S2 and S3 SHALL appear in default search again and C SHALL no longer exist

#### Scenario: Source deletion removes derived summary
- **WHEN** source S1 of summary C is deleted
- **THEN** C SHALL be deleted and S2 and S3 SHALL appear in default search
