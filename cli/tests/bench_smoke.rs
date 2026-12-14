//! End-to-end smoke test of the value benchmark (`aeterna-bench`): the real
//! `aeterna serve` binary against real Postgres 16, Redis 7 and Qdrant 1.12
//! containers, with the server's LLM provider set to `anthropic` and the
//! benchmark's answer and judge models all pointed at the in-process stub
//! (Anthropic Messages wire format) and 384-dimension stub embeddings — the
//! same wiring as `.github/workflows/memory-benchmark.yml`, minus the real
//! models.
//!
//! The stub's "answer model" echoes the retrieved context and its judge says
//! yes when the gold answer appears in it, so accuracy here measures the
//! plumbing, not a model.
//!
//! Run with: `cargo test -p aeterna --test bench_smoke -- --ignored --nocapture`

mod e2e_support;

use std::time::Duration;

use aeterna_bench::run::{Arm, RunConfig};
use aeterna_bench::stats::Verdict;
use aeterna_bench::{api, report, run};
use e2e_support::*;

const DIM: usize = 384;
const MIN_AGE_SECS: u64 = 3;

fn fixture() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/fixtures/longmemeval_tiny.json")
}

fn bench_server_opts(stub: &Stub) -> ServerOpts {
    let extra: Vec<(&str, String)> = vec![
        ("AETERNA_LLM_PROVIDER", "anthropic".into()),
        ("ANTHROPIC_API_KEY", "sk-ant-e2e-stub".into()),
        ("AETERNA_ANTHROPIC_BASE_URL", stub.root_url.clone()),
        ("AETERNA_ANTHROPIC_MODEL", "stub-haiku".into()),
        ("AETERNA_EMBEDDING_PROVIDER", "openai".into()),
        ("AETERNA_OPENAI_EMBEDDING_MODEL", "stub-bge-small".into()),
        ("AETERNA_OPENAI_EMBEDDING_DIMENSION", DIM.to_string()),
        ("MK_RLM_ENABLED", "false".into()),
        ("GR_LINKER_LLM_CALLS_PER_HOUR", "100000".into()),
        ("GR_LINKER_CONCURRENCY", "4".into()),
        // Stub embeddings of unrelated rounds are far apart; let the linker
        // see neighbours so that it calls the (stub) model.
        ("GR_LINKER_MIN_SIMILARITY", "0.05".into()),
        ("AETERNA_CONSOLIDATION_ENABLED", "true".into()),
        ("AETERNA_COMPACTION_INTERVAL_SECS", "2".into()),
        ("AETERNA_COMPACTION_MIN_AGE_SECS", MIN_AGE_SECS.to_string()),
        ("AETERNA_COMPACTION_MAX_IMPORTANCE", "1.0".into()),
        // Stub embeddings are bags of hashed tokens: lower the bar so the
        // tiny fixture forms clusters and the summary mapping is exercised.
        ("AETERNA_COMPACTION_SIMILARITY", "0.3".into()),
        ("AETERNA_COMPACTION_LLM_CALLS_PER_HOUR", "100000".into()),
        ("AETERNA_HINDSIGHT_REPLAY_ENABLED", "false".into()),
        ("AETERNA_REWARD_PROPOSAL_ENABLED", "false".into()),
    ];
    ServerOpts {
        no_redis: false,
        extra_env: extra.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    }
}

fn config(server: &Server, stub: &Stub, prefix: &str) -> RunConfig {
    RunConfig {
        server_url: server.base.clone(),
        metrics_url: Some(server.metrics_url.clone()),
        token: api::mint_token(JWT_SECRET, ADMIN_LOGIN, 3600).expect("token"),
        dataset: fixture(),
        questions: None,
        seed: 1,
        top_k: 3,
        arms: Arm::ALL.to_vec(),
        layer: "project".into(),
        concurrency: 2,
        dry_run: false,
        answer_model: "stub-answer".into(),
        judge_model: "stub-judge".into(),
        anthropic_api_key: Some("sk-ant-e2e-stub".into()),
        anthropic_base_url: Some(stub.root_url.clone()),
        answer_max_tokens: 256,
        judge_max_tokens: 64,
        max_llm_calls: None,
        max_input_tokens: None,
        link_timeout: Duration::from_mins(2),
        compaction_min_age: Duration::from_secs(MIN_AGE_SECS),
        consolidation_timeout: Duration::from_mins(2),
        tenant_prefix: prefix.into(),
        poll_interval: Duration::from_millis(200),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn bench_runs_end_to_end_against_a_real_server() {
    let env = Env::new_with_dim("bench_smoke", DIM).await;
    env.stub.set_link_rules(vec![
        LinkRule {
            subject: "tomato",
            target: "tomato",
            relation: "relates_to",
        },
        LinkRule {
            subject: "Northwind",
            target: "Contoso",
            relation: "supersedes",
        },
    ]);
    let server = env.server("server", &bench_server_opts(&env.stub)).await;

    // Full run: every arm, every fixture question.
    let results = run::run(config(&server, &env.stub, "smoke-full"))
        .await
        .expect("run");
    let analysis = report::analyze(&results);
    let markdown = report::markdown(&results, &analysis);
    eprintln!("{markdown}");

    assert!(results.aborted.is_none(), "{:?}", results.aborted);
    assert_eq!(results.questions.len(), 7);
    for q in &results.questions {
        assert!(q.error.is_none(), "{}: {:?}", q.question_id, q.error);
        assert!(!q.link_timed_out, "{} link timeout", q.question_id);
        assert!(q.memories > 0);
        for arm in Arm::ALL {
            let a = q
                .arm(arm)
                .unwrap_or_else(|| panic!("{} lacks {arm}", q.question_id));
            assert!(a.error.is_none(), "{} {arm}: {:?}", q.question_id, a.error);
            assert!(a.correct.is_some(), "{} {arm} not judged", q.question_id);
            assert!(!a.judge_unparseable);
            assert_eq!(a.recall.is_some(), !q.abstention);
        }
    }
    // The fixture is small enough that top-3 vector search finds the
    // evidence for most questions; the stub judge then says yes.
    let vector = analysis
        .arms
        .iter()
        .find(|a| a.arm == Arm::Vector)
        .expect("vector summary");
    assert!(vector.recall.unwrap_or(0.0) > 0.5, "{vector:?}");
    assert!(vector.accuracy.unwrap_or(0.0) > 0.5, "{vector:?}");

    // Server-side LLM work went through the Anthropic provider and was
    // measured from its metrics.
    assert!(results.usage.server_measured);
    assert!(
        results.usage.server_ingest.calls > 0,
        "linker calls: {:?}",
        results.usage
    );
    assert!(results.usage.server_ingest.input_tokens > 0);
    assert_eq!(results.usage.answer.calls, 28, "7 questions x 4 arms");
    assert_eq!(results.usage.judge.calls, 28);
    assert_eq!(env.stub.count(PromptKind::BenchAnswer), 28);
    assert_eq!(env.stub.count(PromptKind::BenchJudge), 28);
    assert!(env.stub.count(PromptKind::Link) > 0);

    let consolidation = results.consolidation.clone().expect("phase 2 ran");
    assert!(consolidation.confirmed, "{consolidation:?}");
    let summaries: usize = results.questions.iter().map(|q| q.summaries).sum();
    let sources: usize = results.questions.iter().map(|q| q.compacted_sources).sum();
    eprintln!("summaries {summaries}, compacted sources {sources}");
    assert!(summaries > 0, "compaction produced no summary");
    // Summary hits are mapped back to sessions.
    let summary_hits: Vec<_> = results
        .questions
        .iter()
        .filter_map(|q| q.arm(Arm::GraphPprConsolidated))
        .flat_map(|a| a.hits.iter().filter(|h| h.summary))
        .collect();
    for h in &summary_hits {
        assert!(
            !h.sessions.is_empty(),
            "summary {} mapped to no session",
            h.id
        );
    }

    // Seven questions cannot meet the pass bar's minimum sample.
    for c in &analysis.comparisons {
        assert_eq!(c.verdict, Verdict::Inconclusive, "{}", c.reason);
    }
    assert!(markdown.find("## Pass bar") < markdown.find("## Results per arm"));
    assert!(markdown.contains("## What this does not show"));
    let json = serde_json::json!({"results": &results, "analysis": &analysis});
    assert!(
        serde_json::to_string(&json)
            .expect("json")
            .contains("graph_ppr_consolidated")
    );

    // Cost guard: one bench call allowed, the run stops cleanly with a
    // partial report.
    let mut guarded = config(&server, &env.stub, "smoke-guard");
    guarded.arms = vec![Arm::Vector];
    guarded.questions = Some(2);
    guarded.max_llm_calls = Some(1);
    let partial = run::run(guarded).await.expect("guarded run");
    assert!(partial.aborted.is_some(), "guard did not trip");
    let analysis = report::analyze(&partial);
    assert!(report::markdown(&partial, &analysis).contains("ABORTED by cost guard"));
    assert!(partial.usage.answer.calls + partial.usage.judge.calls <= 1);

    drop(server);
    env.teardown().await;
}
