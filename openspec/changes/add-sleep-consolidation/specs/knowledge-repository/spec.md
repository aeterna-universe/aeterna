## ADDED Requirements

### Requirement: Reward-Threshold Memory Proposals
A periodic job SHALL draft a knowledge proposal for each Team or Org memory whose importance is at least the threshold (default 0.85) and which has at least 3 positive and no negative rewards in the lookback window. The draft SHALL be submitted as a governance pull request through PR-backed proposal storage with status `proposed`. The job SHALL NOT merge or accept the proposal; human approval is required.

#### Scenario: Eligible memory proposed
- **WHEN** an Org memory has importance 0.9 and 4 positive rewards in 30 days
- **THEN** exactly one governance pull request SHALL be opened containing the memory content and reward evidence
- **AND** the knowledge entry status SHALL be `proposed`

#### Scenario: Insufficient evidence
- **WHEN** a Team memory has importance 0.95 but only 2 positive rewards
- **THEN** no proposal SHALL be drafted

### Requirement: Proposal Deduplication
A durable ledger keyed by tenant and memory id SHALL ensure that a memory is proposed at most once, whatever the outcome of the pull request. The branch name SHALL be chosen and stored before the branch is created. Retries SHALL reuse that branch and any existing open pull request.

#### Scenario: Never proposed twice
- **WHEN** the job runs again after a memory's proposal PR was closed without merging
- **THEN** no new branch or pull request SHALL be created for that memory

#### Scenario: Crash after branch creation
- **WHEN** the job stops after creating the branch and is retried on a later day
- **THEN** the retry SHALL reuse the stored branch name and open at most one pull request

### Requirement: Idempotent PR Proposal Operations
PR-backed proposal storage SHALL offer branch-explicit operations: proposing on an existing branch SHALL NOT fail or duplicate an identical commit, and submitting SHALL return an existing open pull request for the same head branch instead of creating another.

#### Scenario: Submit reuses open PR
- **WHEN** `submit_once` is called for a branch that already has an open pull request
- **THEN** it SHALL return that pull request and SHALL NOT create a new one
