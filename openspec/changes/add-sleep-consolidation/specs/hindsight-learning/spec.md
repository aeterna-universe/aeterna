## ADDED Requirements

### Requirement: Failed Episode Replay
A periodic job SHALL find closed Session and Agent episodes that failed, defined as at least 2 negative rewards or a reward sum of at most -0.5, with no events for at least the idle period. For each such episode it SHALL generate a hindsight note with the existing hindsight note generator using the tenant's LLM, and store the note with its error signature.

#### Scenario: Failed episode produces a note
- **WHEN** a closed Session episode has 3 negative rewards
- **THEN** one hindsight note and one error signature with ids derived from the tenant and episode id SHALL be stored

#### Scenario: Active episode ignored
- **WHEN** an episode's last event is more recent than the idle period
- **THEN** the replay job SHALL NOT process it

### Requirement: Corrective Memories from Replay
Each replayed episode SHALL produce exactly one corrective memory in the episode principal's own User layer (a service principal's Agent layer), written through that principal's context. The memory SHALL have a deterministic id and metadata linking the source episode, the hindsight note and the failed memory ids. Resolutions SHALL be drawn only from memories that were rewarded positively after the episode's first negative reward.

#### Scenario: Corrective memory written once
- **WHEN** the replay job processes the same failed episode in two runs
- **THEN** exactly one corrective memory SHALL exist for that episode

### Requirement: Replay Budget and Idempotency
Replay SHALL consume one unit of the tenant's background LLM budget per note and SHALL stop processing a tenant when the budget is exhausted. A durable ledger keyed by tenant, job and episode SHALL ensure that an episode is processed at most once to completion, with at most 3 attempts on failure.

#### Scenario: Budget exhausted
- **WHEN** the tenant's hourly replay budget is used up
- **THEN** no LLM call SHALL be made and the episode SHALL remain eligible for a later run

#### Scenario: Tenant without LLM
- **WHEN** the tenant has no resolvable LLM
- **THEN** the episode SHALL be recorded as `skipped` and SHALL NOT be retried
