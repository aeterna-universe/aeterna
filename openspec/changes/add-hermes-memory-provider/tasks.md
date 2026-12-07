# Tasks: add-hermes-memory-provider

Ownership and ordering:
- **§0 is a gate.** No task in §1–§6 starts until §0.3 is ticked with a recorded verdict. If the verdict is FAIL for every arm, stop. Archive this change as "not pursued", with the run link.
- **Prerequisite:** `add-temporal-associative-graph` §4 (`llm_job_budget`, `LlmJobBudget`) is merged before §2.4.
- **Auth owner** (`cli/src/server/{mod,service_tokens,service_token_validator}.rs`, token migration): §1. Parallel with §2.
- **Memory owner** (`memory/src/{manager,trajectory}.rs`, `memory/src/providers/*`, `memory/src/ingest/*`, `config/src/config.rs`): §2. §2.1 (scoped identity) comes before §2.2–§2.4. Must not run concurrently with other changes editing `memory/src/manager.rs`.
- **CLI owner** (`cli/src/server/{memory_api,sessions,bootstrap}.rs`): §3, after the matching §1/§2 task.
- **Plug-in owner** (`packages/hermes-plugin/`, CI workflows): §4 can start once §0 passes, against a fake server. §5 needs §1–§3.

Every task is test-first: write the failing test named in the task, then the code.

## 0. Gate: memory value benchmark

- [ ] 0.1 Run `.github/workflows/memory-benchmark.yml` with the defaults (60 questions, all four arms), following `docs/benchmarks/memory-value.md` "Running it".
- [ ] 0.2 Record in this file:
  - the run URL and the commit;
  - the verdict per graph arm (PASS / FAIL / INCONCLUSIVE);
  - the accuracy of `vector`;
  - the server p50/p95 search latency from `results.json`.
- [ ] 0.3 Record the decision:
  - **Proceed** (at least one arm PASS, or every arm INCONCLUSIVE with `vector` accuracy judged useful by the owner, with the reason written down) or **stop**.
  - Set the plug-in's default `graph_mode` (design D9) from the best passing arm, or `off`.
  - Set the default `recall_max_tokens` from the `top_k` used.

## 1. Auth: service tokens for memory clients (auth owner)

- [ ] 1.1 Migration `NNN_agent_token_bindings.sql` (next free number): add `bound_user_id TEXT`, `bound_project_ids TEXT[] NOT NULL DEFAULT '{}'` and `external_subjects BOOLEAN NOT NULL DEFAULT false` to `agents`. Test: the migration applies on the testcontainers Postgres used by `storage/tests`.
- [ ] 1.2 `MintServiceTokenRequest` gains `boundUserId`, `boundProjectIds` and `externalSubjects`. A token with any `memory:*` capability requires `boundUserId`, and that user must have a role in the tenant. Tests: 400 without `boundUserId`; 400 for a user outside the tenant.
- [ ] 1.3 `AETERNA_SERVICE_TOKEN_MAX_TTL_SECS` replaces the constant `MAX_EXPIRES_IN_SECONDS`. The default is unchanged (86 400) and the hard ceiling is 7 776 000. Tests: default; override; value above the ceiling is clamped, with a warning.
- [ ] 1.4 `ServicePrincipal` carries the bindings, read through `RevocationCache`. Test: a cached snapshot includes them, and revocation still wins within 60 s.
- [ ] 1.5 `authenticated_tenant_context` resolves a live service principal before the user pipeline. The result is `user_id` = bound user, or the `X-Aeterna-Subject` value, and `agent_id = Some(agent uuid)`.
  - A subject is accepted only if `external_subjects` is true and it matches `^ext:<this agent uuid>:[0-9a-f]{32}$`.
  - Tests: a service token now reaches the memory handlers (today: 401 `identity_not_provisioned`); a foreign-namespace subject is 403; a subject without the flag is 403.
- [ ] 1.6 Capability enforcement on memory routes:
  - `memory:read`: search, list, link-status, neighbours;
  - `memory:write`: add, ingest, feedback, uncompact, session end;
  - `memory:delete`: delete.
  
  User callers are unchanged. Test: a table-driven test over every memory route × capability.
- [ ] 1.7 Project binding: a `projectId` outside `bound_project_ids` is 403 `project_not_bound`. Test.
- [ ] 1.8 `GET /api/v1/auth/principal`: tenant (id, slug), user, agent (id, name), bound projects, capabilities, `expiresAt`. It works for user tokens too (no agent, no expiry). Tests for both token kinds.

## 2. Memory: server prerequisites (memory owner)

### 2.1 Scoped memory identity (design D5)
- [ ] 2.1.1 Add `project_id`, `team_id`, `org_id` and `session_id` to `RESERVED_METADATA_KEYS` (`memory/src/providers/mod.rs`). Test: add with these keys in caller metadata is rejected.
- [ ] 2.1.2 Add `MemoryScope { project_id, team_id, org_id, session_id }` and a resolver from project id to team and org (Postgres, `DashMap` with TTL). Tests: unknown project → error; cache TTL expiry re-reads.
- [ ] 2.1.3 Stamp the scope on write in `MemoryManager::add_with_metadata`. Test with the mock provider: the stored metadata carries all scope keys.
- [ ] 2.1.4 `search_filter` per layer (Agent → `agent_id`, User → `user_id`, Session → `session_id`, Project → `project_id`, Team → `team_id`, Org → `org_id`, Tenant → tenant only). A layer with a missing identifier is skipped. The filter is gated by `AETERNA_SCOPED_SEARCH` (default `false`). Tests assert the built Qdrant filter for each layer, and that it is unchanged with the flag off.
- [ ] 2.1.5 Proptest: for random (user, agent, project) triples within one tenant, no Agent/User/Session hit belongs to another owner (mock provider honouring the filter).

### 2.2 Session layer (design D6)
- [ ] 2.2.1 `RedisSessionProvider` in `memory/src/providers/redis_session.rs` implementing `MemoryProviderAdapter`. testcontainers Redis tests:
  - add/get/search/delete;
  - TTL refresh on write;
  - eviction above `AETERNA_SESSION_MAX_ENTRIES`;
  - tenant A cannot read tenant B's session;
  - a search without `session_id` returns nothing.
- [ ] 2.2.2 `plan_layer_providers` registers it when Redis is configured. Update `bootstrap.rs` tests `plan_layer_providers("mem")`: Session moves from `unregistered` to a Redis entry when Redis is configured, and stays unregistered otherwise.

### 2.3 Add with occurrence time and idempotency (design D8)
- [ ] 2.3.1 `MemoryManager::add_with_options(ctx, content, layer, metadata, AddOptions { occurred_at, idempotency_key, scope })`. `add_with_metadata` delegates to it. (The occurrence time is done as `MemoryManager::add_at`; the idempotency key is open.) Tests:
  - same key twice → same id, one stored entry;
  - `occurred_at` sets `created_at`, and `updated_at` is now;
  - more than 300 s in the future → error.
- [x] 2.3.2 The graph `valid_from` of the new node uses `occurred_at` (the linker's edges take the memory's `created_at`). Test with the in-memory graph store.

### 2.4 Ingest with fact extraction (design D7)
- [ ] 2.4.1 Migration `NNN_memory_ingest_ledger.sql` (RLS, `UNIQUE (tenant_id, idempotency_key)`, status, lease, attempts, fact ids). Add it to `storage/src/cascade.rs`. Extend the cascade test.
- [ ] 2.4.2 Define an `IngestLedger` trait with in-memory and Postgres impls. Tests:
  - state machine `pending → running → done | deferred | dead`;
  - an expired lease is reclaimable;
  - 3 concurrent claims → one owner (Postgres integration test).
- [ ] 2.4.3 `FactExtractor` in `memory/src/llm/fact_extractor.rs`: prompt, a JSON schema of at most 8 facts with `text`, `kind`, `layer` and `timestamp?`, strict parsing. Tests use the mock LLM: malformed JSON → error; facts beyond 8 dropped; unknown layer dropped.
- [ ] 2.4.4 `memory/src/ingest/mod.rs`: `ingest_turn` (steps 1–2) and `extract_pending` (steps 3–6). Tests:
  - deterministic fact ids (proptest);
  - near-duplicate → reward instead of add;
  - no LLM → `deferred`;
  - budget exhausted → `deferred` and no LLM call;
  - a crash between the fact writes and `done` → the re-run converges with the same ids.
- [ ] 2.4.5 Check whether the `PII Redaction` requirement is implemented on the add path. If it is, apply it to extracted facts. If it is not, record the gap in design.md and add a failing test marked `#[ignore]` with a reason. Do not implement redaction here.
- [ ] 2.4.6 Extraction worker on every replica: a `LifecycleManager` task that claims with `FOR UPDATE SKIP LOCKED`, so no singleton lock is needed. It is bounded per tick. Test with the in-memory ledger: two workers process disjoint rows.

### 2.5 Session outcome and feedback attribution (design D10)
- [ ] 2.5.1 `MemoryManager::record_session_outcome(ctx, session_id, outcome, score, reason)` records a trajectory event on `session:<id>` with `memory_id = "session:<id>"`. Tests:
  - `failure` → reward −1.0;
  - `unknown` → no event;
  - replay's `closed_episodes` sees a failed episode built only from this event plus ingested turns.
- [ ] 2.5.2 `record_reward` takes an optional episode override (session id). Test: a reward with `sessionId = B` on a memory created in session A lands on episode `session:B`.

### 2.6 Search latency contract (design D9)
- [ ] 2.6.1 `SearchOptions { strategy: Option<Strategy>, deadline: Option<Duration> }`. An explicit `graph_mode` or `Strategy::Standard` bypasses RLM. Tests: RLM-routable query + `graphMode` → `rlm_routing_decision{decision="standard"}`; without either flag the routing is unchanged.
- [ ] 2.6.2 Set the `default_rlm_enabled()` and `AETERNA_FEATURE_RLM` defaults to `false`. Update the config tests and `docs/benchmarks/memory-value.md` "Known product gaps".
- [ ] 2.6.3 Deadline: skip graph re-ranking and zoom-in when less than 30 % of the deadline remains, and return `degraded: ["graph"]` or `["zoom_in"]`. Tests with a slow mock graph store.

## 3. HTTP API (CLI owner)

- [ ] 3.1 `memory_api.rs`:
  - `projectId` and `sessionId` on search, add, list and feedback;
  - `timestamp` (done) and `idempotencyKey` on add;
  - `strategy` and `deadlineMs` on search;
  - `degraded` in the search response.
  
  Tests: request parsing and 400s for bad values (same style as `parse_graph_params` tests).
- [ ] 3.2 `POST /memory/ingest` → 202 `accepted|duplicate`. Tests: second call with the same key → `duplicate`; missing `sessionId` → 400.
- [ ] 3.3 `GET /memory/{id}/neighbors?layer&depth&asOf` (scope-checked, depth ≤ 2), listed in discovery. Tests: 404 outside scope; depth 3 → 400.
- [ ] 3.4 `sessions.rs`: `end` accepts `outcome`, `score` and `reason`, authenticates through `authenticated_tenant_context`, and calls 2.5.1. Tests: outcome parsing; `failure` records an event (in-memory trajectory store).
- [ ] 3.5 The discovery response lists `ingest`, `neighbors`, the new fields and `scopedSearch: <AETERNA_SCOPED_SEARCH>`. The plug-in's `doctor` reads this flag. Test.
- [ ] 3.6 Update the `memory_api` docs in `docs/` and the env keys in `AGENTS.md` (`AETERNA_SCOPED_SEARCH`, `AETERNA_SESSION_TTL_SECS`, `AETERNA_SESSION_MAX_ENTRIES`, `AETERNA_INGEST_DEDUP_SIMILARITY`, `AETERNA_SERVICE_TOKEN_MAX_TTL_SECS`).

## 4. Plug-in package (plug-in owner)

- [ ] 4.1 Determine the `requires_hermes` floor (design D15) from Hermes release notes. Record it in design.md, resolving the UNVERIFIED item. Create `packages/hermes-plugin/` with `pyproject.toml` (Apache-2.0, `httpx` with an upper bound, entry point `aeterna = "aeterna_hermes:register"`), `plugin.yaml` (name, version, license, `requires_hermes`, `python_dependencies`, hooks, tools) and the pytest config.
- [ ] 4.2 `identity.py`: the design D3 table. Tests:
  - every row;
  - longest-prefix project match;
  - the external-subject hash is stable and namespaced by agent;
  - `cwd` never appears in any outgoing payload.
- [ ] 4.3 `client.py`: `httpx.Client` with per-call timeouts, a circuit breaker (5 failures / 30 s), and the D13 error mapping. Tests against a local fake server: 401 → pause and one notice; 403 project → unresolved; 5xx → circuit.
- [ ] 4.4 `recall.py`: the prefetch cache, the 400 ms deadline, background warm-up, formatting and token budget, and exclusion of `hermes_builtin`. Tests:
  - cache hit within a turn;
  - deadline → `""` in < 450 ms against a server sleeping 2 s;
  - output ≤ 8 000 chars;
  - lines dropped from the bottom.
- [ ] 4.5 `ingest.py`: the bounded worker on `spawn_context_thread`, idempotency keys, retries, overflow drop, and a 5 s drain on shutdown. Tests:
  - `sync_turn` returns in < 5 ms;
  - the same turn gives the same key;
  - work runs inside the caller's `contextvars` context (assert a context variable set before `sync_turn` is visible in the worker).
- [ ] 4.6 `mirror.py`: the design D11 table, including batches and absent `previous_content`. Table-driven tests.
- [ ] 4.7 `provider.py`: the `MemoryProvider` subclass wiring every hook per the hook table. Covers `agent_context` suppression, the `agent_identity` check, the `handle_tool_call` assertions on `hermes_home`/`agent_identity`, and a new instance per `register`. Unit tests with a stub `MemoryManager`-like caller.
- [ ] 4.8 Tools (design D16) with JSON schemas matching `plugin.yaml`. Tests: schema ↔ manifest equality; URL credential masking in `aeterna_remember`; `aeterna_related` hidden without the endpoint.
- [ ] 4.9 `config_schema.py`, `get_config_schema` (only `server_url` and `AETERNA_TOKEN`), and `save_config` → `$HERMES_HOME/aeterna.json` via `utils.atomic_json_write`. `cli.py` provides `status|whoami|doctor` (doctor checks are in the design hook table). Tests: doctor exits non-zero on each failing check.
- [ ] 4.10 Hermes contract tests (design "Test strategy") against the floor version and the latest Hermes. Also run `hermes plugins validate … --install-deps` and `hermes plugins doctor`. This resolves the UNVERIFIED `subdir` import question.
- [ ] 4.11 `.github/workflows/hermes-plugin-ci.yml` (PR, path-filtered, modelled on `opencode-plugin-ci.yml`), running lint, unit tests and contract tests. Extend `version-consistency.yml` to `packages/hermes-plugin`.

## 5. End-to-end and isolation (after §1–§4)

- [ ] 5.1 `cli/tests/hermes_e2e.rs` on `cli/tests/e2e_support`, covering the design "Test strategy" e2e assertions. It is `#[ignore]` with a Docker reason, like the existing e2e tests.
- [ ] 5.2 Isolation suite: the design's isolation cases, including the test that pins "same user, different agents share the User layer".
- [ ] 5.3 Latency check: the prefetch p95 through the plug-in against the e2e server with `deadlineMs: 250`. Record the number; there is no CI threshold on shared runners.
- [ ] 5.4 Release: tag-driven build of the sdist and wheel in `release.yml` (artefacts only). PyPI publishing is decided by the owner at that point.

## 6. Docs and catalogue

- [ ] 6.1 `packages/hermes-plugin/README.md`: setup (mint command with bindings), the `aeterna.json` reference, exactly what data leaves the device, network calls (catalogue rule 13), the isolation consequences from design D3 verbatim, and the `checkpoint_required` incompatibility.
- [ ] 6.2 `docs/integrations/hermes.md`: operator guide (token per profile, scoped-search flag, TTL choice).
- [ ] 6.3 Catalogue PR to `NousResearch/hermes-agent` adding `plugin-catalog/aeterna.yaml`, with `repo`, the full 40-character `sha`, `subdir: packages/hermes-plugin/aeterna_hermes`, quoted `version`, `requires_hermes` and the disclosures. Submitted by a maintainer of this repository (catalogue rule 5).
