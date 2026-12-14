//! Orchestration of a benchmark run.
//!
//! **Phase 1** (per question, `--concurrency` questions at a time): create a
//! fresh tenant, add one memory per round (with `session_id`, `session_date`,
//! `round` in metadata), wait until the graph linker has processed every
//! memory (`GET /memory/link-status`), then search once per non-consolidated
//! arm, then answer and judge.
//!
//! **Phase 2** (only with `graph_ppr_consolidated`): wait until every memory
//! is older than the server's compaction minimum age and two further
//! compaction passes have completed (`consolidation_runs_total`), so that a
//! full pass started after the last memory became eligible.
//!
//! **Phase 3**: search each tenant again with `graphMode=ppr`; summary hits
//! are mapped to the sessions of the sources they replaced.
//!
//! Phase-1 searches must finish before the question's memories reach the
//! compaction minimum age, or the non-consolidated arms could already see
//! summaries; questions where that was not the case are flagged
//! "contaminated" in the report.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;

use crate::BenchError;
use crate::api::{self, Hit, Server};
use crate::chunk;
use crate::dataset::{self, Question, QuestionType};
use crate::llm::{BenchModel, Budget, Usage};
use crate::metrics;
use crate::prompts::{self, JudgeVerdict};
use crate::sample;
use crate::stats::{PASS_BAR, PassBar};

/// Schema version of `results.json`.
pub const RESULTS_SCHEMA_VERSION: u32 = 1;
/// More than this fraction of questions failing on infrastructure errors
/// makes the run itself an error (exit code 1).
pub const MAX_ERROR_FRACTION: f64 = 0.1;
/// Page size used to read a tenant's memories for summary membership.
pub const LIST_LIMIT: usize = 1000;

/// A retrieval configuration under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    /// Plain vector search (`graphMode=off`): the baseline.
    Vector,
    /// Graph expansion restricted to the intersection of anchor
    /// neighbourhoods (`graphMode=anchor_intersection`).
    GraphIntersection,
    /// Personalized PageRank over the memory graph (`graphMode=ppr`).
    GraphPpr,
    /// `graphMode=ppr` after compaction has summarised clusters.
    GraphPprConsolidated,
}

impl Arm {
    pub const ALL: [Arm; 4] = [
        Arm::Vector,
        Arm::GraphIntersection,
        Arm::GraphPpr,
        Arm::GraphPprConsolidated,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Arm::Vector => "vector",
            Arm::GraphIntersection => "graph_intersection",
            Arm::GraphPpr => "graph_ppr",
            Arm::GraphPprConsolidated => "graph_ppr_consolidated",
        }
    }

    /// `graphMode` sent to `/memory/search`.
    #[must_use]
    pub fn graph_mode(self) -> &'static str {
        match self {
            Arm::Vector => "off",
            Arm::GraphIntersection => "anchor_intersection",
            Arm::GraphPpr | Arm::GraphPprConsolidated => "ppr",
        }
    }

    /// Parse a comma-separated list; `vector` is always included (it is the
    /// baseline every other arm is compared with).
    pub fn parse_list(text: &str) -> Result<Vec<Arm>, BenchError> {
        let mut arms = vec![Arm::Vector];
        for part in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let arm = Arm::ALL
                .into_iter()
                .find(|a| a.as_str() == part)
                .ok_or_else(|| {
                    BenchError::Config(format!(
                        "unknown arm {part:?}; expected one of vector, graph_intersection, \
                         graph_ppr, graph_ppr_consolidated"
                    ))
                })?;
            if !arms.contains(&arm) {
                arms.push(arm);
            }
        }
        arms.sort();
        Ok(arms)
    }
}

impl std::fmt::Display for Arm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failed polls in a row that the link wait tolerates before the question
/// fails: a server that stops answering for a minute or two under linker
/// load should not cost the question.
pub const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 5;

/// Counts consecutive failures of a polling loop. Only server errors are
/// retried; anything else, a cost guard above all, passes through at once.
///
/// ```
/// use aeterna_bench::BenchError;
/// use aeterna_bench::run::PollErrors;
/// let mut polls = PollErrors::default();
/// let down = Err::<u32, _>(BenchError::Server("unreachable".into()));
/// assert!(matches!(polls.check(down), Ok(None))); // retry
/// assert!(matches!(polls.check(Ok(3)), Ok(Some(3))));
/// ```
#[derive(Debug, Default)]
pub struct PollErrors {
    consecutive: u32,
}

impl PollErrors {
    /// Record one poll: `Ok(Some(value))` on success, `Ok(None)` when a
    /// server error should be retried, `Err` when it is not retryable or
    /// [`MAX_CONSECUTIVE_POLL_ERRORS`] were reached in a row.
    ///
    /// # Errors
    ///
    /// The poll's own error, as described above.
    pub fn check<T>(&mut self, result: Result<T, BenchError>) -> Result<Option<T>, BenchError> {
        match result {
            Ok(value) => {
                self.consecutive = 0;
                Ok(Some(value))
            }
            Err(BenchError::Server(msg)) => {
                self.consecutive += 1;
                if self.consecutive >= MAX_CONSECUTIVE_POLL_ERRORS {
                    return Err(BenchError::Server(msg));
                }
                tracing::warn!(attempt = self.consecutive, error = %msg, "poll failed; retrying");
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }
}

/// Run configuration (from the command line).
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub server_url: String,
    /// Prometheus endpoint of the server; needed for the cost guards on
    /// server usage and for `graph_ppr_consolidated`.
    pub metrics_url: Option<String>,
    pub token: String,
    pub dataset: PathBuf,
    /// `None`: every question.
    pub questions: Option<usize>,
    pub seed: u64,
    pub top_k: usize,
    pub arms: Vec<Arm>,
    pub layer: String,
    pub concurrency: usize,
    pub dry_run: bool,
    pub answer_model: String,
    pub judge_model: String,
    pub anthropic_api_key: Option<String>,
    pub anthropic_base_url: Option<String>,
    pub answer_max_tokens: u32,
    pub judge_max_tokens: u32,
    pub max_llm_calls: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub link_timeout: Duration,
    /// Must equal the server's `AETERNA_COMPACTION_MIN_AGE_SECS`.
    pub compaction_min_age: Duration,
    pub consolidation_timeout: Duration,
    pub tenant_prefix: String,
    pub poll_interval: Duration,
}

/// One retrieved item as recorded in the results.
#[derive(Debug, Clone, Serialize)]
pub struct HitRecord {
    pub id: String,
    pub sessions: Vec<String>,
    pub summary: bool,
}

/// One arm on one question.
#[derive(Debug, Clone, Serialize)]
pub struct ArmOutcome {
    pub arm: Arm,
    pub hits: Vec<HitRecord>,
    pub recall: Option<f64>,
    pub recall_all: Option<bool>,
    pub ndcg: Option<f64>,
    pub latency_ms: Option<f64>,
    /// Approximate tokens (chars / 4) of the retrieved context.
    pub context_tokens: usize,
    pub answer: Option<String>,
    pub judge_reply: Option<String>,
    pub correct: Option<bool>,
    pub judge_unparseable: bool,
    pub error: Option<String>,
}

impl ArmOutcome {
    fn new(arm: Arm) -> Self {
        Self {
            arm,
            hits: Vec::new(),
            recall: None,
            recall_all: None,
            ndcg: None,
            latency_ms: None,
            context_tokens: 0,
            answer: None,
            judge_reply: None,
            correct: None,
            judge_unparseable: false,
            error: None,
        }
    }
}

/// One question.
#[derive(Debug, Clone, Serialize)]
pub struct QuestionOutcome {
    pub question_id: String,
    pub question_type: QuestionType,
    pub abstention: bool,
    pub tenant: Option<String>,
    pub memories: usize,
    pub link_wait_secs: f64,
    pub link_timed_out: bool,
    pub link_dead_jobs: u64,
    /// First add to last phase-1 search.
    pub phase1_secs: f64,
    /// Phase-1 searches ran after the first memory could have been compacted.
    pub contaminated: bool,
    pub summaries: usize,
    pub compacted_sources: usize,
    pub arms: Vec<ArmOutcome>,
    /// Infrastructure error that stopped this question.
    pub error: Option<String>,
    /// Not run (cost guard).
    pub skipped: Option<String>,
}

impl QuestionOutcome {
    #[must_use]
    pub fn arm(&self, arm: Arm) -> Option<&ArmOutcome> {
        self.arms.iter().find(|a| a.arm == arm)
    }
}

/// Dataset identity.
#[derive(Debug, Clone, Serialize)]
pub struct DatasetInfo {
    pub name: &'static str,
    pub file: String,
    pub expected_revision: &'static str,
    pub sha256: String,
    pub license: &'static str,
    pub questions_in_file: usize,
}

/// Configuration echoed into the results.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigEcho {
    pub questions_requested: Option<usize>,
    pub questions_sampled: usize,
    pub seed: u64,
    pub top_k: usize,
    pub arms: Vec<Arm>,
    pub layer: String,
    pub granularity: &'static str,
    pub dry_run: bool,
    pub answer_model: String,
    pub judge_model: String,
    pub max_llm_calls: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub compaction_min_age_secs: u64,
    pub concurrency: usize,
}

/// LLM usage, split by who spent it.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct UsageReport {
    pub answer: Usage,
    pub judge: Usage,
    /// Server LLM usage while ingesting and linking (phase 1).
    pub server_ingest: Usage,
    /// Server LLM usage while waiting for consolidation (phase 2) and after.
    pub server_consolidation: Usage,
    /// Whether server usage could be read (needs `--metrics-url`).
    pub server_measured: bool,
}

/// What phase 2 observed.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConsolidationInfo {
    pub confirmed: bool,
    pub waited_secs: f64,
    pub completed_runs_after_ready: u64,
    pub cut_short_runs_after_ready: u64,
}

/// Everything a run produced; serialised as `results.json`.
#[derive(Debug, Clone, Serialize)]
pub struct RunResults {
    pub schema_version: u32,
    pub tool_version: &'static str,
    pub started_at: String,
    pub finished_at: String,
    pub dataset: DatasetInfo,
    pub config: ConfigEcho,
    pub pass_bar: PassBar,
    pub pass_bar_text: String,
    pub questions: Vec<QuestionOutcome>,
    pub usage: UsageReport,
    pub consolidation: Option<ConsolidationInfo>,
    pub aborted: Option<String>,
    pub warnings: Vec<String>,
}

impl RunResults {
    /// Fraction of attempted questions that failed on infrastructure errors.
    #[must_use]
    pub fn error_fraction(&self) -> f64 {
        let attempted = self
            .questions
            .iter()
            .filter(|q| q.skipped.is_none())
            .count();
        if attempted == 0 {
            return 0.0;
        }
        let failed = self.questions.iter().filter(|q| q.error.is_some()).count();
        failed as f64 / attempted as f64
    }
}

struct Ctx {
    config: RunConfig,
    server: Server,
    http: reqwest::Client,
    budget: Budget,
    answer: Option<BenchModel>,
    judge: Option<BenchModel>,
    server_baseline: Usage,
    done: AtomicUsize,
    total: usize,
}

impl Ctx {
    /// Refresh server usage from metrics; `Err` when a guard trips.
    async fn refresh_server_usage(&self) -> Result<Option<Usage>, BenchError> {
        let Some(url) = &self.config.metrics_url else {
            return Ok(None);
        };
        let text = api::scrape(&self.http, url).await?;
        let usage = api::server_llm_usage(&text).minus(self.server_baseline);
        self.budget.set_server(usage)?;
        Ok(Some(usage))
    }

    fn phase1_arms(&self) -> Vec<Arm> {
        self.config
            .arms
            .iter()
            .copied()
            .filter(|a| *a != Arm::GraphPprConsolidated)
            .collect()
    }
}

/// Load, sample and run. Always returns results unless the run could not
/// start (bad dataset, unreachable metrics endpoint, missing API key).
pub async fn run(config: RunConfig) -> Result<RunResults, BenchError> {
    let started_at = chrono::Utc::now().to_rfc3339();
    let (all, sha256) = dataset::load(&config.dataset)?;
    let picked = sample::stratified(&all, config.questions, config.seed);
    let questions: Vec<Question> = picked.iter().map(|i| all[*i].clone()).collect();
    let mut warnings = Vec::new();

    let wants_consolidated = config.arms.contains(&Arm::GraphPprConsolidated);
    if wants_consolidated && config.metrics_url.is_none() {
        return Err(BenchError::Config(
            "graph_ppr_consolidated needs --metrics-url to observe compaction passes".into(),
        ));
    }
    if config.top_k == 0 || config.concurrency == 0 {
        return Err(BenchError::Config(
            "--top-k and --concurrency must be > 0".into(),
        ));
    }
    let (answer, judge) = if config.dry_run {
        (None, None)
    } else {
        let key = config.anthropic_api_key.clone().ok_or_else(|| {
            BenchError::Config(
                "ANTHROPIC_API_KEY is not set (use --dry-run for recall only)".into(),
            )
        })?;
        let base = config.anthropic_base_url.as_deref();
        (
            Some(BenchModel::new(
                key.clone(),
                &config.answer_model,
                base,
                crate::llm::Role::Answer,
                config.answer_max_tokens,
            )?),
            Some(BenchModel::new(
                key,
                &config.judge_model,
                base,
                crate::llm::Role::Judge,
                config.judge_max_tokens,
            )?),
        )
    };
    if config.metrics_url.is_none() {
        warnings.push(
            "no --metrics-url: server LLM calls and tokens were not measured and the cost \
             guards cover the benchmark's own calls only"
                .to_string(),
        );
    }

    let http = reqwest::Client::new();
    let server_baseline = match &config.metrics_url {
        Some(url) => api::server_llm_usage(&api::scrape(&http, url).await?),
        None => Usage::default(),
    };
    let server = Server::new(&config.server_url, config.token.clone())?;
    let ctx = Arc::new(Ctx {
        budget: Budget::new(config.max_llm_calls, config.max_input_tokens),
        config: config.clone(),
        server,
        http,
        answer,
        judge,
        server_baseline,
        done: AtomicUsize::new(0),
        total: questions.len(),
    });

    tracing::info!(questions = questions.len(), arms = ?config.arms, "phase 1: ingest, link, search");
    let mut outcomes: Vec<(usize, QuestionOutcome, Option<Instant>)> =
        futures_util::stream::iter(questions.iter().enumerate())
            .map(|(i, q)| {
                let ctx = Arc::clone(&ctx);
                async move {
                    let (outcome, last_add) = phase1(&ctx, i, q).await;
                    (i, outcome, last_add)
                }
            })
            .buffer_unordered(config.concurrency)
            .collect()
            .await;
    outcomes.sort_by_key(|(i, _, _)| *i);
    let last_add = outcomes.iter().filter_map(|(_, _, t)| *t).max();
    let mut outcomes: Vec<QuestionOutcome> = outcomes.into_iter().map(|(_, o, _)| o).collect();

    let server_after_ingest = match ctx.refresh_server_usage().await {
        Ok(u) => u,
        Err(BenchError::Budget(_)) => Some(ctx.budget.snapshot().2),
        Err(e) => {
            warnings.push(format!("could not read server metrics after phase 1: {e}"));
            None
        }
    };

    let mut consolidation = None;
    if wants_consolidated && ctx.budget.exhausted().is_none() {
        match last_add {
            Some(last_add) => {
                let info = phase2(&ctx, last_add).await;
                if info.confirmed {
                    tracing::info!("phase 3: consolidated search");
                    phase3(&ctx, &questions, &mut outcomes).await;
                } else {
                    warnings.push(format!(
                        "graph_ppr_consolidated not run: two completed compaction passes were \
                         not observed within {}s",
                        config.consolidation_timeout.as_secs()
                    ));
                }
                consolidation = Some(info);
            }
            None => warnings.push("graph_ppr_consolidated not run: nothing was ingested".into()),
        }
    }

    let server_total = match ctx.refresh_server_usage().await {
        Ok(u) => u,
        Err(BenchError::Budget(_)) => Some(ctx.budget.snapshot().2),
        Err(e) => {
            warnings.push(format!("could not read server metrics at the end: {e}"));
            server_after_ingest
        }
    };
    let (answer_usage, judge_usage, _) = ctx.budget.snapshot();
    let ingest = server_after_ingest.unwrap_or_default();
    let usage = UsageReport {
        answer: answer_usage,
        judge: judge_usage,
        server_ingest: ingest,
        server_consolidation: server_total.unwrap_or_default().minus(ingest),
        server_measured: server_total.is_some(),
    };

    collect_warnings(&outcomes, &config, &mut warnings);
    let aborted = ctx.budget.exhausted();
    if let Some(reason) = &aborted {
        warnings.push(format!(
            "ABORTED by cost guard: {reason}. Results are partial; the server may still be \
             linking or compacting what was already ingested."
        ));
    }

    Ok(RunResults {
        schema_version: RESULTS_SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION"),
        started_at,
        finished_at: chrono::Utc::now().to_rfc3339(),
        dataset: DatasetInfo {
            name: dataset::DATASET_NAME,
            file: config
                .dataset
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default(),
            expected_revision: dataset::DATASET_REVISION,
            sha256,
            license: dataset::DATASET_LICENSE,
            questions_in_file: all.len(),
        },
        config: ConfigEcho {
            questions_requested: config.questions,
            questions_sampled: questions.len(),
            seed: config.seed,
            top_k: config.top_k,
            arms: config.arms.clone(),
            layer: config.layer.clone(),
            granularity: "round (one user turn plus the assistant replies that follow it)",
            dry_run: config.dry_run,
            answer_model: config.answer_model.clone(),
            judge_model: config.judge_model.clone(),
            max_llm_calls: config.max_llm_calls,
            max_input_tokens: config.max_input_tokens,
            compaction_min_age_secs: config.compaction_min_age.as_secs(),
            concurrency: config.concurrency,
        },
        pass_bar: PASS_BAR,
        pass_bar_text: PASS_BAR.describe(),
        questions: outcomes,
        usage,
        consolidation,
        aborted,
        warnings,
    })
}

fn collect_warnings(outcomes: &[QuestionOutcome], config: &RunConfig, warnings: &mut Vec<String>) {
    let count = |f: &dyn Fn(&QuestionOutcome) -> bool| outcomes.iter().filter(|q| f(q)).count();
    let n = count(&|q| q.link_timed_out);
    if n > 0 {
        warnings.push(format!(
            "{n} question(s) were searched before linking finished (link timeout {}s)",
            config.link_timeout.as_secs()
        ));
    }
    let n = count(&|q| q.contaminated);
    if n > 0 {
        warnings.push(format!(
            "{n} question(s) were searched in phase 1 after their first memory reached the \
             compaction minimum age ({}s); their non-consolidated arms may include summaries",
            config.compaction_min_age.as_secs()
        ));
    }
    let n = count(&|q| q.link_dead_jobs > 0);
    if n > 0 {
        warnings.push(format!(
            "{n} question(s) had dead link jobs (memories never linked)"
        ));
    }
    let n = count(&|q| q.error.is_some());
    if n > 0 {
        warnings.push(format!(
            "{n} question(s) failed on infrastructure errors and are excluded"
        ));
    }
    let n: usize = outcomes
        .iter()
        .flat_map(|q| &q.arms)
        .filter(|a| a.judge_unparseable)
        .count();
    if n > 0 {
        warnings.push(format!(
            "{n} judge repl(ies) were neither yes nor no; scored incorrect"
        ));
    }
    let n = count(&|q| q.memories >= LIST_LIMIT);
    if n > 0 && config.arms.contains(&Arm::GraphPprConsolidated) {
        warnings.push(format!(
            "{n} question(s) have at least {LIST_LIMIT} memories; summary membership was read \
             from the first {LIST_LIMIT} only"
        ));
    }
}

fn skipped(q: &Question, reason: String) -> QuestionOutcome {
    QuestionOutcome {
        question_id: q.question_id.clone(),
        question_type: q.question_type,
        abstention: q.is_abstention(),
        tenant: None,
        memories: 0,
        link_wait_secs: 0.0,
        link_timed_out: false,
        link_dead_jobs: 0,
        phase1_secs: 0.0,
        contaminated: false,
        summaries: 0,
        compacted_sources: 0,
        arms: Vec::new(),
        error: None,
        skipped: Some(reason),
    }
}

fn tenant_slug(prefix: &str, index: usize) -> String {
    format!("{prefix}-q{index:04}")
}

async fn phase1(ctx: &Ctx, index: usize, q: &Question) -> (QuestionOutcome, Option<Instant>) {
    if let Some(reason) = ctx.budget.exhausted() {
        return (skipped(q, reason), None);
    }
    let mut out = skipped(q, String::new());
    out.skipped = None;
    let slug = tenant_slug(&ctx.config.tenant_prefix, index);
    let result = ingest_and_search(ctx, q, &slug, &mut out).await;
    let last_add = match result {
        Ok(t) => t,
        Err(BenchError::Budget(reason)) => {
            if out.arms.is_empty() {
                out.skipped = Some(reason);
            }
            None
        }
        Err(e) => {
            out.error = Some(e.to_string());
            None
        }
    };
    let done = ctx.done.fetch_add(1, Ordering::SeqCst) + 1;
    tracing::info!(
        question = %q.question_id,
        done,
        total = ctx.total,
        memories = out.memories,
        error = ?out.error,
        "phase 1 question finished"
    );
    (out, last_add)
}

async fn ingest_and_search(
    ctx: &Ctx,
    q: &Question,
    slug: &str,
    out: &mut QuestionOutcome,
) -> Result<Option<Instant>, BenchError> {
    ctx.refresh_server_usage().await?;
    ctx.server.create_tenant(slug).await?;
    out.tenant = Some(slug.to_string());

    let chunks = chunk::rounds(q);
    let first_add = Instant::now();
    for c in &chunks {
        let metadata = json!({
            "session_id": c.session_id,
            "session_date": c.session_date,
            "round": c.round,
            "question_id": q.question_id,
        });
        ctx.server
            .add(
                slug,
                &ctx.config.layer,
                &c.content,
                metadata,
                c.timestamp.as_deref(),
            )
            .await?;
        out.memories += 1;
    }
    let last_add = Instant::now();

    let link_started = Instant::now();
    let mut polls = PollErrors::default();
    loop {
        let Some(status) = polls.check(ctx.server.link_status(slug).await)? else {
            if link_started.elapsed() >= ctx.config.link_timeout {
                out.link_timed_out = true;
                break;
            }
            tokio::time::sleep(ctx.config.poll_interval).await;
            continue;
        };
        if !status.linker_enabled {
            break;
        }
        if status.open == 0 && status.total >= out.memories as u64 {
            out.link_dead_jobs = status.dead;
            break;
        }
        if link_started.elapsed() >= ctx.config.link_timeout {
            out.link_timed_out = true;
            out.link_dead_jobs = status.dead;
            break;
        }
        polls.check(ctx.refresh_server_usage().await)?;
        tokio::time::sleep(ctx.config.poll_interval).await;
    }
    out.link_wait_secs = link_started.elapsed().as_secs_f64();

    let mut contexts: Vec<(Arm, Vec<String>)> = Vec::new();
    for arm in ctx.phase1_arms() {
        let mut outcome = ArmOutcome::new(arm);
        match search(ctx, slug, q, arm, &HashMap::new()).await {
            Ok((hits, latency, texts)) => {
                score(&mut outcome, q, hits, ctx.config.top_k);
                outcome.latency_ms = Some(latency.as_secs_f64() * 1000.0);
                outcome.context_tokens = texts.iter().map(|t| metrics::approx_tokens(t)).sum();
                contexts.push((arm, texts));
            }
            Err(e) => outcome.error = Some(e.to_string()),
        }
        out.arms.push(outcome);
    }
    out.phase1_secs = first_add.elapsed().as_secs_f64();
    out.contaminated = first_add.elapsed() >= ctx.config.compaction_min_age;

    for (arm, texts) in contexts {
        if let Some(outcome) = out.arms.iter_mut().find(|a| a.arm == arm) {
            answer_and_judge(ctx, q, &texts, outcome).await?;
        }
    }
    Ok(Some(last_add))
}

/// Search one arm. `members` maps summary ids to the sessions of their
/// sources (empty outside phase 3).
async fn search(
    ctx: &Ctx,
    tenant: &str,
    q: &Question,
    arm: Arm,
    members: &HashMap<String, Vec<String>>,
) -> Result<(Vec<HitRecord>, Duration, Vec<String>), BenchError> {
    let body = json!({
        "query": q.question,
        "limit": ctx.config.top_k,
        "threshold": 0.0,
        "graphMode": arm.graph_mode(),
    });
    let (hits, latency) = ctx.server.search(tenant, &body).await?;
    let records = hits
        .iter()
        .map(|h| HitRecord {
            id: h.id.clone(),
            sessions: hit_sessions(h, members),
            summary: h.is_summary(),
        })
        .collect();
    let texts = hits.into_iter().map(|h| h.content).collect();
    Ok((records, latency, texts))
}

fn hit_sessions(hit: &Hit, members: &HashMap<String, Vec<String>>) -> Vec<String> {
    if let Some(s) = hit.meta_str("session_id") {
        return vec![s.to_string()];
    }
    members.get(&hit.id).cloned().unwrap_or_default()
}

fn score(outcome: &mut ArmOutcome, q: &Question, hits: Vec<HitRecord>, k: usize) {
    if !q.is_abstention() {
        let sessions: Vec<Vec<String>> = hits.iter().map(|h| h.sessions.clone()).collect();
        outcome.recall = metrics::recall_at_k(&sessions, &q.answer_session_ids, k);
        outcome.recall_all = metrics::recall_all_at_k(&sessions, &q.answer_session_ids, k);
        outcome.ndcg = metrics::ndcg_at_k(&sessions, &q.answer_session_ids, k);
    }
    outcome.hits = hits;
}

async fn answer_and_judge(
    ctx: &Ctx,
    q: &Question,
    memories: &[String],
    outcome: &mut ArmOutcome,
) -> Result<(), BenchError> {
    let (Some(answer_model), Some(judge_model)) = (&ctx.answer, &ctx.judge) else {
        return Ok(());
    };
    let prompt = prompts::answer_prompt(q, memories);
    let answer = match answer_model
        .ask(&ctx.budget, Some(prompts::ANSWER_SYSTEM), &prompt)
        .await
    {
        Ok(a) => a,
        Err(BenchError::Budget(r)) => return Err(BenchError::Budget(r)),
        Err(e) => {
            outcome.error = Some(format!("answer: {e}"));
            return Ok(());
        }
    };
    let judge = judge_prompt_reply(ctx, judge_model, q, &answer).await;
    outcome.answer = Some(answer);
    match judge {
        Ok(reply) => {
            let verdict = prompts::parse_judge(&reply);
            outcome.correct = Some(verdict == JudgeVerdict::Yes);
            outcome.judge_unparseable = verdict == JudgeVerdict::Unparseable;
            outcome.judge_reply = Some(reply);
        }
        Err(BenchError::Budget(r)) => return Err(BenchError::Budget(r)),
        Err(e) => outcome.error = Some(format!("judge: {e}")),
    }
    Ok(())
}

async fn judge_prompt_reply(
    ctx: &Ctx,
    judge: &BenchModel,
    q: &Question,
    answer: &str,
) -> Result<String, BenchError> {
    judge
        .ask(&ctx.budget, None, &prompts::judge_prompt(q, answer))
        .await
}

async fn phase2(ctx: &Ctx, last_add: Instant) -> ConsolidationInfo {
    let started = Instant::now();
    let mut info = ConsolidationInfo::default();
    let Some(url) = ctx.config.metrics_url.clone() else {
        return info;
    };
    let ready_at = last_add + ctx.config.compaction_min_age + Duration::from_secs(1);
    let deadline = Instant::now().max(ready_at) + ctx.config.consolidation_timeout;
    tracing::info!(
        wait_secs = ready_at.saturating_duration_since(Instant::now()).as_secs(),
        "phase 2: waiting until every memory reaches the compaction minimum age"
    );
    while Instant::now() < ready_at {
        if ctx.refresh_server_usage().await.is_err() {
            info.waited_secs = started.elapsed().as_secs_f64();
            return info;
        }
        let left = ready_at.saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(Duration::from_secs(10))).await;
    }
    let read = |text: &str| api::consolidation_runs(text, "compaction");
    let Ok(text) = api::scrape(&ctx.http, &url).await else {
        info.waited_secs = started.elapsed().as_secs_f64();
        return info;
    };
    let (done0, cut0) = read(&text);
    tracing::info!(
        completed_runs = done0,
        "phase 2: waiting for two completed compaction passes"
    );
    loop {
        if let Ok(text) = api::scrape(&ctx.http, &url).await {
            let (done, cut) = read(&text);
            info.completed_runs_after_ready = done.saturating_sub(done0);
            info.cut_short_runs_after_ready = cut.saturating_sub(cut0);
            if info.completed_runs_after_ready >= 2 {
                info.confirmed = true;
                break;
            }
        }
        if ctx.refresh_server_usage().await.is_err() || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(ctx.config.poll_interval.max(Duration::from_secs(1))).await;
    }
    info.waited_secs = started.elapsed().as_secs_f64();
    info
}

async fn phase3(ctx: &Arc<Ctx>, questions: &[Question], outcomes: &mut [QuestionOutcome]) {
    let jobs: Vec<(usize, Question, String)> = outcomes
        .iter()
        .enumerate()
        .filter(|(_, o)| o.error.is_none() && o.skipped.is_none())
        .filter_map(|(i, o)| o.tenant.clone().map(|t| (i, questions[i].clone(), t)))
        .collect();
    let results: Vec<(usize, Result<(ArmOutcome, usize, usize), BenchError>)> =
        futures_util::stream::iter(jobs)
            .map(|(i, q, tenant)| {
                let ctx = Arc::clone(ctx);
                async move { (i, consolidated(&ctx, &q, &tenant).await) }
            })
            .buffer_unordered(ctx.config.concurrency)
            .collect()
            .await;
    for (i, result) in results {
        let out = &mut outcomes[i];
        match result {
            Ok((arm, summaries, sources)) => {
                out.summaries = summaries;
                out.compacted_sources = sources;
                out.arms.push(arm);
            }
            Err(e) => {
                let mut arm = ArmOutcome::new(Arm::GraphPprConsolidated);
                arm.error = Some(e.to_string());
                out.arms.push(arm);
            }
        }
    }
}

async fn consolidated(
    ctx: &Ctx,
    q: &Question,
    tenant: &str,
) -> Result<(ArmOutcome, usize, usize), BenchError> {
    let listed = ctx
        .server
        .list(tenant, &ctx.config.layer, LIST_LIMIT)
        .await?;
    let mut members: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let order: HashMap<&str, usize> = q
        .haystack_session_ids
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let mut summaries = 0;
    let mut sources = 0;
    for item in &listed {
        if item.is_summary() {
            summaries += 1;
        }
        if let (Some(summary), Some(session)) =
            (item.meta_str("compacted_into"), item.meta_str("session_id"))
        {
            sources += 1;
            let pos = order.get(session).copied().unwrap_or(usize::MAX);
            members
                .entry(summary.to_string())
                .or_default()
                .push((pos, session.to_string()));
        }
    }
    let members: HashMap<String, Vec<String>> = members
        .into_iter()
        .map(|(k, mut v)| {
            v.sort();
            v.dedup();
            (k, v.into_iter().map(|(_, s)| s).collect())
        })
        .collect();

    let mut outcome = ArmOutcome::new(Arm::GraphPprConsolidated);
    let (hits, latency, texts) =
        search(ctx, tenant, q, Arm::GraphPprConsolidated, &members).await?;
    score(&mut outcome, q, hits, ctx.config.top_k);
    outcome.latency_ms = Some(latency.as_secs_f64() * 1000.0);
    outcome.context_tokens = texts.iter().map(|t| metrics::approx_tokens(t)).sum();
    match answer_and_judge(ctx, q, &texts, &mut outcome).await {
        Ok(()) | Err(BenchError::Budget(_)) => {}
        Err(e) => outcome.error = Some(e.to_string()),
    }
    Ok((outcome, summaries, sources))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arms_parse_with_vector_always_present() {
        assert_eq!(
            Arm::parse_list("graph_ppr, graph_intersection,graph_ppr").expect("parse"),
            vec![Arm::Vector, Arm::GraphIntersection, Arm::GraphPpr]
        );
        assert_eq!(Arm::parse_list("").expect("parse"), vec![Arm::Vector]);
        assert!(Arm::parse_list("graph").is_err());
        assert_eq!(Arm::GraphPprConsolidated.graph_mode(), "ppr");
        assert_eq!(Arm::Vector.graph_mode(), "off");
    }

    #[test]
    fn summary_hits_map_to_their_sources_sessions() {
        let members: HashMap<String, Vec<String>> = [(
            "cmp_1".to_string(),
            vec!["s1".to_string(), "s2".to_string()],
        )]
        .into();
        let hit = |id: &str, meta: serde_json::Value| Hit {
            id: id.to_string(),
            content: String::new(),
            metadata: meta
                .as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
        };
        assert_eq!(
            hit_sessions(&hit("m", json!({"session_id": "s9"})), &members),
            vec!["s9"]
        );
        assert_eq!(
            hit_sessions(&hit("cmp_1", json!({"kind": "summary"})), &members),
            vec!["s1", "s2"]
        );
        assert!(hit_sessions(&hit("cmp_2", json!({})), &members).is_empty());
    }

    #[test]
    fn a_briefly_unreachable_server_is_retried_but_not_forever() {
        let down = || Err::<u32, _>(BenchError::Server("error sending request".into()));
        let mut polls = PollErrors::default();
        for _ in 1..MAX_CONSECUTIVE_POLL_ERRORS {
            assert!(matches!(polls.check(down()), Ok(None)));
        }
        // A success resets the count.
        assert!(matches!(polls.check(Ok(7)), Ok(Some(7))));
        for _ in 1..MAX_CONSECUTIVE_POLL_ERRORS {
            assert!(matches!(polls.check(down()), Ok(None)));
        }
        assert!(matches!(polls.check(down()), Err(BenchError::Server(_))));
    }

    #[test]
    fn a_cost_guard_is_never_retried() {
        let mut polls = PollErrors::default();
        let r = polls.check(Err::<(), _>(BenchError::Budget("max input tokens".into())));
        assert!(matches!(r, Err(BenchError::Budget(_))));
    }

    #[test]
    fn tenant_slugs_are_kebab_case() {
        assert_eq!(tenant_slug("bench-1a2b", 7), "bench-1a2b-q0007");
    }
}
