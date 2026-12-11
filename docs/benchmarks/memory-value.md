# Memory value benchmark (LongMemEval)

**Question:** does graph-aware retrieval — and graph retrieval after
consolidation — give better *answers* than plain vector search?

The harness (`bench/`, binary `aeterna-bench`) is built so that it can say
"no" as clearly as "yes": the pass bar is fixed in code and printed before any
result, every arm is compared with the same baseline on the same questions,
and every report ends with what the run does *not* show.

> **Status.** The harness, its unit tests and an end-to-end smoke test against
> a real server (stub models, fixture data) run in this repository. The GitHub
> workflow `.github/workflows/memory-benchmark.yml` has been validated
> (`actionlint`, YAML parse) but has **not yet been executed**; the first real
> run will be the first contact with the live Anthropic API, the TEI image and
> the full dataset.

## Method

| Item | Choice |
| --- | --- |
| Dataset | [LongMemEval](https://github.com/xiaowu0162/LongMemEval) cleaned, `longmemeval_s_cleaned.json`, Hugging Face `xiaowu0162/longmemeval-cleaned` at commit `98d7416c24c778c2fee6e6f3006e7a073259d48f` (MIT). Not vendored; downloaded by the workflow. The SHA-256 of the file used is recorded in every report. |
| Sample | `--questions N` (default 60) stratified by question type × abstention, proportional with largest remainder and at least one per stratum, seeded SplitMix64 (deterministic across platforms); `--questions all` = 500. |
| Isolation | One fresh tenant per question; each question's haystack is ingested only into its tenant. |
| Granularity | One memory per **round**: a user turn plus the assistant replies that follow it. Content is `Session date: <date>` followed by the turns. `timestamp`: the session date as RFC 3339 (UTC). Metadata: `session_id`, `session_date`, `round`, `question_id`. |
| Linking | After ingestion the bench polls `GET /api/v1/memory/link-status?projectId=<its project>` until `open == 0` and `total >=` memories added (timeout: `--link-timeout-secs`). The route counts only link jobs of memories visible in the scope it names. |
| Arms | `vector` (`graphMode=off`, the baseline), `graph_intersection` (`anchor_intersection`), `graph_ppr` (`ppr`), `graph_ppr_consolidated` (`ppr` after compaction). Same `top_k` (default 10) and threshold 0 for all. |
| Answering | Answer model (default `claude-haiku-5-5`) sees only the retrieved memories, the question and the question date. |
| Judging | Judge model (default `claude-sonnet-5-5`) with LongMemEval's own judge prompts (per type and for abstention, word for word). The verdict is the reply's first word if that is `yes` or `no`, otherwise the last non-empty line if it holds only `yes` or `no` (the judge sometimes reasons first); anything else is scored incorrect and counted in the warnings (upstream counts any reply containing "yes"). |
| Retrieval metrics | Session-level recall@k (share of evidence sessions found), all-evidence@k, nDCG@k (binary relevance over the ranked distinct sessions); abstention questions have no evidence sessions and are left out of these. A compaction summary counts for the sessions of the sources it replaced (read from `POST /memory/list`, `metadata.compacted_into`). |
| Other measures | Context tokens (characters / 4, approximate, same for every arm), search latency p50/p95 (HTTP round trip), bench and server LLM calls and tokens. |
| Statistics | Paired percentile bootstrap of the per-question difference to `vector`, 10 000 resamples, fixed seed, 95 % CI. |

### Pass bar (fixed in `bench/src/stats.rs`)

For each graph arm against `vector`, on answer accuracy:

- **PASS**: the CI of the accuracy difference on pooled multi-session +
  knowledge-update + temporal-reasoning questions lies entirely above 0
  points, **and** the CI lower bound on single-session questions is at least
  −5 points (graph retrieval must not cost much where one session suffices).
- **FAIL**: the pooled CI lies entirely at or below 0, or the single-session
  CI lies entirely below −5.
- **INCONCLUSIVE**: otherwise — including fewer than 10 paired questions in
  either group, a dry run, or a run stopped by a cost guard.

The exit code is 0 whatever the verdict; it is 1 only when the run itself
failed (cannot start, or more than 10 % of questions failed on
infrastructure errors).

### Phases and consolidation

1. **Phase 1** (`--concurrency` questions at a time): tenant, ingestion,
   linking wait, one search per non-consolidated arm, answer and judge.
2. **Phase 2** (only with `graph_ppr_consolidated`): wait until the last
   memory is older than the compaction minimum age, then until
   `consolidation_runs_total{job="compaction",complete="true"}` has risen by
   two, so that one full pass started after every memory was eligible.
3. **Phase 3**: `ppr` search again, answer and judge.

Phase-1 searches must happen before a question's memories reach the
compaction minimum age (`AETERNA_COMPACTION_MIN_AGE_SECS`, passed to the bench
as `--compaction-min-age-secs`), otherwise the non-consolidated arms could
already see summaries. Questions where that was not the case are flagged
"contaminated" in the report. The workflow uses 1800 s.

### Server configuration the benchmark depends on

The benchmark server is **not** the default configuration; the report says so.

| Setting | Value | Why |
| --- | --- | --- |
| `MK_RLM_ENABLED` | `false` | RLM routing (on by default) sends complex queries to an executor that ignores `graphMode`, which would blur the arms. |
| `GR_LINKER_LLM_CALLS_PER_HOUR` | `1000000` | The default (120 per tenant per hour) would leave most memories unlinked within the run. |
| `AETERNA_COMPACTION_MAX_IMPORTANCE` | `1.0` | The add API sets no importance; a missing importance counts as 0.5 and the default ceiling is 0.5 (exclusive), so by default nothing would ever be compacted. |
| `AETERNA_COMPACTION_LLM_CALLS_PER_HOUR` | `100000` | Default 30 would summarise a handful of clusters. |
| `AETERNA_LLM_PROVIDER=anthropic`, `AETERNA_EMBEDDING_PROVIDER=openai` with `AETERNA_OPENAI_BASE_URL` at TEI and `AETERNA_OPENAI_EMBEDDING_DIMENSION=384` | | Server LLM work on Claude; embeddings from a local `BAAI/bge-small-en-v1.5` (pinned revision) served by Text Embeddings Inference `cpu-1.10.1`, inputs truncated at 512 tokens. |

## Running it

### In GitHub Actions (manual only)

1. Add the repository secret `ANTHROPIC_API_KEY` (Settings → Secrets and
   variables → Actions). The workflow fails fast without it and never prints
   it.
2. Actions → **Memory value benchmark (manual)** → *Run workflow*. Inputs:
   `questions` (default 60), `top_k`, `arms`, `answer_model`, `judge_model`,
   `max_input_tokens`.
3. The Markdown report appears as the job summary; `results.json`,
   `report.md` and the server log are uploaded as the
   `memory-benchmark-results` artifact.

### Locally

Start Postgres, Redis, Qdrant and an embedding endpoint, run migrations, start
`aeterna serve` with the settings above (see the workflow's *Start the server*
step for the full list), then:

```bash
cargo build --release -p aeterna-bench
export ANTHROPIC_API_KEY=...                       # or use --dry-run
export AETERNA_PLUGIN_AUTH_JWT_SECRET=...           # same value as the server
./target/release/aeterna-bench \
  --server-url http://127.0.0.1:8080 \
  --metrics-url http://127.0.0.1:9090/metrics \
  --admin-login <AETERNA_ADMIN_BOOTSTRAP_PROVIDER_SUBJECT of the server> \
  --dataset /path/to/longmemeval_s_cleaned.json \
  --questions 60 --compaction-min-age-secs 1800 \
  --max-input-tokens 100000000 --out-dir bench-results
```

`--dry-run` skips answering and judging (retrieval metrics only; the server
still makes linker and compaction calls). `--max-llm-calls` and
`--max-input-tokens` count the bench's own calls **and** the server's (read
from `llm_requests_total` / `llm_tokens_total` on the metrics endpoint); when
one is reached the run stops, writes a partial report marked ABORTED and
exits 0. The server may keep linking or compacting what was already ingested.

### Tests

```bash
cargo test -p aeterna-bench                    # loader, sampler, metrics, bootstrap, prompts, report
cargo test -p aeterna --test bench_smoke -- --ignored --nocapture   # needs Docker
```

The smoke test starts Postgres 16, Redis 7 and Qdrant 1.12 containers and the
real server with `AETERNA_LLM_PROVIDER=anthropic`, all models served by an
in-process stub, and runs every arm over the invented fixture
`bench/fixtures/longmemeval_tiny.json`, then a run that trips the call guard.

## Cost estimate (default run: 60 questions, 4 arms)

Prices: Haiku 5.5 $0.10 / $0.50 per million input / output tokens (prompts up
to 100K tokens), Sonnet 5.5 $2 / $10. Token counts are estimates from the
dataset's size (about 115K tokens and 40–50 sessions per history) and the
server's prompt caps. The first live run (2 questions, 2026-12-11) measured
the linker at about 1 900 calls and 3.06M input tokens per question, 12 times
the linker row below, because it then sent one prompt per neighbour (about
eight per memory); the linker now sends one prompt per job, which should
bring it back near the row below. Re-measure before relying on these figures.

| Spender | Arithmetic | Cost |
| --- | --- | --- |
| Linker (server, Haiku) | ≈ 250 rounds × 60 questions = 15 000 calls; each prompt ≤ 12 000 characters of memories ≈ 3.4K tokens → ≤ 51M input tokens × $0.10/M; output ≈ 15 000 × 300 = 4.5M × $0.50/M | ≤ $5.1 + ≈ $2.3 |
| Compaction (server, Haiku) | ≤ 50 clusters × 2 passes × 60 tenants = 6 000 calls × ≈ 3K tokens = 18M × $0.10/M; output 6 000 × 300 × $0.50/M | ≤ $1.8 + $0.9 |
| Answers (bench, Haiku) | 240 calls × ≈ 5K tokens = 1.2M × $0.10/M; output ≈ 0.12M × $0.50/M | ≈ $0.2 |
| Judge (bench, Sonnet) | 240 calls × ≈ 0.7K tokens = 0.17M × $2/M; output ≤ 240 × 200 × $10/M | ≈ $0.8 |
| **Total** | | **≈ $8–11** |

The workflow's default `max_input_tokens` (100M) caps input spend at about
$10 at Haiku prices. Wall time is dominated by linking (≈ 15 000 calls at
concurrency 8) plus the 30-minute compaction age and two 10-minute passes:
an estimated 3–4 hours including the build. `--questions all` (≈ 125 000
linker calls) does not fit the 6-hour limit of hosted runners; use a larger
runner or a local run.

## Known product gaps this benchmark works around

- **Time-aware retrieval is not tested.** Each memory is added with its
  session time as `timestamp` (the dataset's dates, read as UTC), so its
  creation time and its graph edges' valid-from are the session's; but no arm
  queries with `asOf`, and the answer prompt reads only the content, which
  therefore still starts with `Session date: <date>`.
- **RLM routing ignores `graphMode`** and is on by default.
- **Compaction never runs with defaults** on memories without importance
  (see the table above).
- **Link-job enqueue is asynchronous**, so `total` in `/memory/link-status`
  can lag the adds briefly; the bench waits for `total >= added`.
- The OpenAI LLM provider records no token metrics (the Anthropic provider
  does), so server cost is only measured with `AETERNA_LLM_PROVIDER=anthropic`.

## What a result does not show

Every report lists these; in short: other kinds of data than one-user chat
histories; the default configuration; real time; small effects (with 60
questions a CI half-width of 10–15 points is typical, so INCONCLUSIVE is the
expected verdict unless the effect is large); judge truth (LLM judge, not
human-verified); production embedding quality; cost or latency under load; and
*why* an arm won or lost (per-question hits, answers and judge replies are in
`results.json`).
