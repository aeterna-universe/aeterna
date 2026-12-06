## ADDED Requirements

### Requirement: Required-Lock Lifecycle Tasks
Lifecycle tasks that call an LLM or open pull requests SHALL run only while holding the Redis distributed lock for that task. When Redis is unavailable they SHALL NOT run, and every skipped tick SHALL be counted with reason `no_lock`. Each run SHALL stop at a deadline of a configured fraction (default 0.8) of the task interval.

#### Scenario: No Redis, no run
- **WHEN** the server runs with three replicas and no Redis connection
- **THEN** none of the consolidation jobs SHALL execute on any replica
- **AND** `lifecycle_task_skipped_total{reason="no_lock"}` SHALL increase

#### Scenario: Single runner per interval
- **WHEN** three replicas tick the same consolidation task in the same interval with Redis available
- **THEN** exactly one replica SHALL execute it

#### Scenario: Deadline respected
- **WHEN** a run is still processing tenants at 80% of its interval
- **THEN** it SHALL stop before the next tenant and resume from the stored cursor on the next run

### Requirement: Sleep Consolidation Jobs
The existing lifecycle manager SHALL schedule `hindsight_replay` (hourly), `memory_compaction` (daily) and `reward_proposal_drafting` (every 6 hours) on fixed intervals, with no idle-window trigger. The jobs SHALL be disabled unless the consolidation master switch is enabled. Each job SHALL iterate tenants from a shared round-robin cursor and isolate per-tenant failures.

#### Scenario: Disabled by default
- **WHEN** the consolidation master switch is not set
- **THEN** the lifecycle manager SHALL NOT register the consolidation jobs

#### Scenario: Tenant failure isolated
- **WHEN** processing tenant A fails during a run
- **THEN** the job SHALL log the failure and continue with the next tenant
