//! `aeterna-bench` command line. See `docs/benchmarks/memory-value.md`.

use std::path::PathBuf;
use std::time::Duration;

use aeterna_bench::run::{Arm, RunConfig};
use aeterna_bench::{api, report, run, sample, stats};
use anyhow::{Context, bail};
use clap::Parser;

/// Does graph-aware retrieval answer better than vector search? Runs
/// LongMemEval questions against a running Aeterna server.
#[derive(Debug, Parser)]
#[command(name = "aeterna-bench", version)]
struct Cli {
    /// Base URL of the Aeterna server.
    #[arg(
        long,
        env = "AETERNA_BENCH_SERVER_URL",
        default_value = "http://127.0.0.1:8080"
    )]
    server_url: String,
    /// Prometheus endpoint of the server (server LLM usage, compaction passes).
    #[arg(long, env = "AETERNA_BENCH_METRICS_URL")]
    metrics_url: Option<String>,
    /// The server's `AETERNA_PLUGIN_AUTH_JWT_SECRET`, used to mint a token.
    #[arg(long, env = "AETERNA_PLUGIN_AUTH_JWT_SECRET", hide_env_values = true)]
    jwt_secret: String,
    /// Login of the bootstrapped platform admin (`AETERNA_ADMIN_BOOTSTRAP_PROVIDER_SUBJECT`).
    #[arg(long, env = "AETERNA_BENCH_ADMIN_LOGIN", default_value = "bench-admin")]
    admin_login: String,
    /// LongMemEval file (`longmemeval_s_cleaned.json`).
    #[arg(long)]
    dataset: PathBuf,
    /// Number of questions (stratified sample) or `all`.
    #[arg(long, default_value = "60")]
    questions: String,
    /// Sampling seed.
    #[arg(long, default_value_t = sample::DEFAULT_SEED)]
    seed: u64,
    /// Hits per search, the same for every arm.
    #[arg(long, default_value_t = 10)]
    top_k: usize,
    /// Comma-separated arms; `vector` is always included.
    #[arg(
        long,
        default_value = "vector,graph_intersection,graph_ppr,graph_ppr_consolidated"
    )]
    arms: String,
    /// Memory layer to write to and search.
    #[arg(long, default_value = "project")]
    layer: String,
    /// Questions processed at the same time in phase 1 and 3.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Retrieval metrics only: no answer or judge calls.
    #[arg(long)]
    dry_run: bool,
    /// Answer model.
    #[arg(long, default_value = "claude-haiku-5-5")]
    answer_model: String,
    /// Judge model (stronger than the answer model).
    #[arg(long, default_value = "claude-sonnet-5-5")]
    judge_model: String,
    /// Anthropic API base URL override (tests).
    #[arg(long, env = "AETERNA_BENCH_ANTHROPIC_BASE_URL")]
    anthropic_base_url: Option<String>,
    /// Maximum output tokens of the answer model.
    #[arg(long, default_value_t = 2048)]
    answer_max_tokens: u32,
    /// Maximum output tokens of the judge model.
    #[arg(long, default_value_t = 1024)]
    judge_max_tokens: u32,
    /// Stop after this many LLM calls (bench + server).
    #[arg(long)]
    max_llm_calls: Option<u64>,
    /// Stop after this many LLM input tokens (bench + server).
    #[arg(long)]
    max_input_tokens: Option<u64>,
    /// Seconds to wait for linking of one question's memories.
    #[arg(long, default_value_t = 1800)]
    link_timeout_secs: u64,
    /// The server's `AETERNA_COMPACTION_MIN_AGE_SECS` (must match).
    #[arg(long, default_value_t = 1800)]
    compaction_min_age_secs: u64,
    /// Seconds to wait for two compaction passes after memories are eligible.
    #[arg(long, default_value_t = 3600)]
    consolidation_timeout_secs: u64,
    /// Poll interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    poll_ms: u64,
    /// Tenant slug prefix (a random suffix is added).
    #[arg(long, default_value = "bench")]
    tenant_prefix: String,
    /// Output directory for `results.json` and `report.md`.
    #[arg(long, default_value = "bench-results")]
    out_dir: PathBuf,
}

fn questions_arg(text: &str) -> anyhow::Result<Option<usize>> {
    if text.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    let n: usize = text
        .parse()
        .with_context(|| format!("--questions must be a number or `all`, got {text:?}"))?;
    if n == 0 {
        bail!("--questions must be at least 1");
    }
    Ok(Some(n))
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    match real_main().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("aeterna-bench: error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn real_main() -> anyhow::Result<std::process::ExitCode> {
    let cli = Cli::parse();
    // The pass bar goes out before anything is measured.
    println!("{}\n", stats::PASS_BAR.describe());

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let config = RunConfig {
        server_url: cli.server_url,
        metrics_url: cli.metrics_url,
        token: api::mint_token(&cli.jwt_secret, &cli.admin_login, 7 * 24 * 3600)?,
        dataset: cli.dataset,
        questions: questions_arg(&cli.questions)?,
        seed: cli.seed,
        top_k: cli.top_k,
        arms: Arm::parse_list(&cli.arms)?,
        layer: cli.layer,
        concurrency: cli.concurrency,
        dry_run: cli.dry_run,
        answer_model: cli.answer_model,
        judge_model: cli.judge_model,
        anthropic_api_key: std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|k| !k.is_empty()),
        anthropic_base_url: cli.anthropic_base_url,
        answer_max_tokens: cli.answer_max_tokens,
        judge_max_tokens: cli.judge_max_tokens,
        max_llm_calls: cli.max_llm_calls,
        max_input_tokens: cli.max_input_tokens,
        link_timeout: Duration::from_secs(cli.link_timeout_secs),
        compaction_min_age: Duration::from_secs(cli.compaction_min_age_secs),
        consolidation_timeout: Duration::from_secs(cli.consolidation_timeout_secs),
        tenant_prefix: format!("{}-{}", cli.tenant_prefix, &suffix[..8]),
        poll_interval: Duration::from_millis(cli.poll_ms.max(50)),
    };

    let results = run::run(config).await?;
    let analysis = report::analyze(&results);
    let markdown = report::markdown(&results, &analysis);

    std::fs::create_dir_all(&cli.out_dir)
        .with_context(|| format!("create {}", cli.out_dir.display()))?;
    let json = serde_json::json!({ "results": &results, "analysis": &analysis });
    let json_path = cli.out_dir.join("results.json");
    std::fs::write(&json_path, serde_json::to_vec_pretty(&json)?)
        .with_context(|| format!("write {}", json_path.display()))?;
    let md_path = cli.out_dir.join("report.md");
    std::fs::write(&md_path, &markdown).with_context(|| format!("write {}", md_path.display()))?;
    println!("{markdown}");
    eprintln!(
        "aeterna-bench: wrote {} and {}",
        json_path.display(),
        md_path.display()
    );

    let errors = results.error_fraction();
    if errors > run::MAX_ERROR_FRACTION {
        eprintln!(
            "aeterna-bench: {:.0}% of questions failed on infrastructure errors (limit {:.0}%)",
            errors * 100.0,
            run::MAX_ERROR_FRACTION * 100.0
        );
        return Ok(std::process::ExitCode::FAILURE);
    }
    // The verdict never decides the exit code.
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_accepts_numbers_and_all() {
        assert_eq!(questions_arg("all").expect("all"), None);
        assert_eq!(questions_arg("ALL").expect("all"), None);
        assert_eq!(questions_arg("60").expect("60"), Some(60));
        assert!(questions_arg("0").is_err());
        assert!(questions_arg("many").is_err());
    }

    #[test]
    fn the_command_line_parses() {
        let cli = Cli::try_parse_from([
            "aeterna-bench",
            "--jwt-secret",
            "s",
            "--dataset",
            "d.json",
            "--dry-run",
        ])
        .expect("parse");
        assert_eq!(cli.top_k, 10);
        assert_eq!(cli.questions, "60");
        assert!(cli.dry_run);
    }
}
