//! Analysis of a run and its Markdown report.
//!
//! The report states the pass bar first, then verdicts, then the numbers,
//! then costs, warnings and what the run does not show.

use std::fmt::Write as _;

use serde::Serialize;

use crate::dataset::QuestionType;
use crate::metrics::{mean, percentile};
use crate::run::{Arm, QuestionOutcome, RunResults};
use crate::stats::{
    BOOTSTRAP_ITERATIONS, BOOTSTRAP_SEED, PASS_BAR, PairedCi, Verdict, paired_bootstrap, verdict,
};

/// Aggregates of one arm.
#[derive(Debug, Clone, Serialize)]
pub struct ArmSummary {
    pub arm: Arm,
    /// Questions with a retrieval result for this arm.
    pub searched: usize,
    /// Questions judged for this arm.
    pub judged: usize,
    pub accuracy: Option<f64>,
    pub accuracy_by_type: Vec<(QuestionType, usize, Option<f64>)>,
    pub recall: Option<f64>,
    pub recall_all: Option<f64>,
    pub ndcg: Option<f64>,
    pub context_tokens_mean: Option<f64>,
    pub latency_p50_ms: Option<f64>,
    pub latency_p95_ms: Option<f64>,
}

/// One graph arm against `vector`.
#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub arm: Arm,
    pub accuracy_pooled: Option<PairedCi>,
    pub accuracy_single_session: Option<PairedCi>,
    pub accuracy_all: Option<PairedCi>,
    pub recall_all_questions: Option<PairedCi>,
    pub verdict: Verdict,
    pub reason: String,
}

/// Analysis of a run.
#[derive(Debug, Clone, Serialize)]
pub struct Analysis {
    pub arms: Vec<ArmSummary>,
    pub comparisons: Vec<Comparison>,
}

fn usable(q: &QuestionOutcome) -> bool {
    q.error.is_none() && q.skipped.is_none()
}

fn summarize(results: &RunResults, arm: Arm) -> ArmSummary {
    let outs: Vec<_> = results
        .questions
        .iter()
        .filter(|q| usable(q))
        .filter_map(|q| q.arm(arm).map(|a| (q, a)))
        .filter(|(_, a)| a.latency_ms.is_some())
        .collect();
    let correct = |pred: &dyn Fn(&QuestionOutcome) -> bool| -> Vec<f64> {
        outs.iter()
            .filter(|(q, _)| pred(q))
            .filter_map(|(_, a)| a.correct.map(|c| f64::from(u8::from(c))))
            .collect()
    };
    let all = correct(&|_| true);
    let by_type = QuestionType::ALL
        .iter()
        .map(|t| {
            let v = correct(&|q| q.question_type == *t);
            (*t, v.len(), mean(&v))
        })
        .collect();
    let recall: Vec<f64> = outs.iter().filter_map(|(_, a)| a.recall).collect();
    let recall_all: Vec<f64> = outs
        .iter()
        .filter_map(|(_, a)| a.recall_all.map(|c| f64::from(u8::from(c))))
        .collect();
    let ndcg: Vec<f64> = outs.iter().filter_map(|(_, a)| a.ndcg).collect();
    let tokens: Vec<f64> = outs.iter().map(|(_, a)| a.context_tokens as f64).collect();
    let latency: Vec<f64> = outs.iter().filter_map(|(_, a)| a.latency_ms).collect();
    ArmSummary {
        arm,
        searched: outs.len(),
        judged: all.len(),
        accuracy: mean(&all),
        accuracy_by_type: by_type,
        recall: mean(&recall),
        recall_all: mean(&recall_all),
        ndcg: mean(&ndcg),
        context_tokens_mean: mean(&tokens),
        latency_p50_ms: percentile(&latency, 50.0),
        latency_p95_ms: percentile(&latency, 95.0),
    }
}

/// Paired values `(arm, vector)` over usable questions passing `pred`.
fn pairs(
    results: &RunResults,
    arm: Arm,
    pred: &dyn Fn(&QuestionOutcome) -> bool,
    value: &dyn Fn(&crate::run::ArmOutcome) -> Option<f64>,
) -> Option<PairedCi> {
    let (a, b): (Vec<f64>, Vec<f64>) = results
        .questions
        .iter()
        .filter(|q| usable(q) && pred(q))
        .filter_map(|q| Some((value(q.arm(arm)?)?, value(q.arm(Arm::Vector)?)?)))
        .unzip();
    paired_bootstrap(&a, &b, BOOTSTRAP_ITERATIONS, BOOTSTRAP_SEED)
}

/// Compute summaries, paired CIs and verdicts.
#[must_use]
pub fn analyze(results: &RunResults) -> Analysis {
    let arms: Vec<ArmSummary> = results
        .config
        .arms
        .iter()
        .map(|a| summarize(results, *a))
        .collect();
    let acc = |o: &crate::run::ArmOutcome| o.correct.map(|c| f64::from(u8::from(c)));
    let rec = |o: &crate::run::ArmOutcome| o.recall;
    let comparisons = results
        .config
        .arms
        .iter()
        .filter(|a| **a != Arm::Vector)
        .map(|arm| {
            let pooled = pairs(
                results,
                *arm,
                &|q| PASS_BAR.is_pooled(q.question_type),
                &acc,
            );
            let single = pairs(
                results,
                *arm,
                &|q| q.question_type.is_single_session(),
                &acc,
            );
            let (mut v, mut reason) = verdict(&PASS_BAR, pooled.as_ref(), single.as_ref());
            if results.config.dry_run {
                v = Verdict::Inconclusive;
                reason = "dry run: answers were not generated or judged".to_string();
            } else if let Some(abort) = &results.aborted {
                v = Verdict::Inconclusive;
                reason = format!("run stopped by a cost guard ({abort})");
            }
            Comparison {
                arm: *arm,
                accuracy_pooled: pooled,
                accuracy_single_session: single,
                accuracy_all: pairs(results, *arm, &|_| true, &acc),
                recall_all_questions: pairs(results, *arm, &|_| true, &rec),
                verdict: v,
                reason,
            }
        })
        .collect();
    Analysis { arms, comparisons }
}

fn pct(x: Option<f64>) -> String {
    x.map_or_else(|| "n/a".to_string(), |v| format!("{:.1}%", v * 100.0))
}

fn num(x: Option<f64>, digits: usize) -> String {
    x.map_or_else(|| "n/a".to_string(), |v| format!("{v:.digits$}"))
}

fn ci(c: Option<&PairedCi>) -> String {
    c.map_or_else(
        || "n/a".to_string(),
        |c| {
            format!(
                "{:+.1} [{:+.1}, {:+.1}] (n={})",
                c.mean_diff * 100.0,
                c.lower * 100.0,
                c.upper * 100.0,
                c.n
            )
        },
    )
}

/// Render the Markdown report (suitable for `$GITHUB_STEP_SUMMARY`).
#[must_use]
pub fn markdown(results: &RunResults, analysis: &Analysis) -> String {
    let mut md = String::new();
    let c = &results.config;
    let _ = writeln!(md, "# Aeterna memory value benchmark (LongMemEval)\n");
    if let Some(reason) = &results.aborted {
        let _ = writeln!(
            md,
            "> **ABORTED by cost guard: {reason}.** Everything below is partial.\n"
        );
    }
    if c.dry_run {
        let _ = writeln!(
            md,
            "> **Dry run:** retrieval metrics only; no answers were generated or judged.\n"
        );
    }
    let _ = writeln!(md, "## Pass bar\n\n{}\n", results.pass_bar_text);

    let _ = writeln!(md, "## Verdicts\n");
    let _ = writeln!(md, "| arm | verdict | reason |\n|---|---|---|");
    for cmp in &analysis.comparisons {
        let _ = writeln!(
            md,
            "| `{}` | **{}** | {} |",
            cmp.arm, cmp.verdict, cmp.reason
        );
    }
    if analysis.comparisons.is_empty() {
        let _ = writeln!(md, "| (no graph arm run) | | |");
    }

    let _ = writeln!(md, "\n## Run\n");
    let _ = writeln!(
        md,
        "- Dataset: `{}` file `{}` (sha256 `{}`), expected revision `{}`, licence {}; \
         {} questions in file, {} sampled (requested {}), seed `{:#x}`, stratified by type and \
         abstention.",
        results.dataset.name,
        results.dataset.file,
        results.dataset.sha256,
        results.dataset.expected_revision,
        results.dataset.license,
        results.dataset.questions_in_file,
        c.questions_sampled,
        c.questions_requested
            .map_or_else(|| "all".to_string(), |n| n.to_string()),
        c.seed
    );
    let _ = writeln!(
        md,
        "- Ingestion: one memory per {} into layer `{}`; session date prefixed to the content \
         (the add API takes no timestamp); fresh tenant per question.",
        c.granularity, c.layer
    );
    let _ = writeln!(
        md,
        "- Retrieval: top-k {} for every arm, threshold 0. Answer model `{}`, judge model `{}` \
         (LongMemEval judge prompts).",
        c.top_k, c.answer_model, c.judge_model
    );
    let _ = writeln!(
        md,
        "- Started {}, finished {}.",
        results.started_at, results.finished_at
    );

    let _ = writeln!(md, "\n## Results per arm\n");
    let _ = writeln!(
        md,
        "| arm | searched | judged | accuracy | recall@{k} | all-gold@{k} | nDCG@{k} | context tokens (≈, mean) | search p50 ms | search p95 ms |\n|---|---|---|---|---|---|---|---|---|---|",
        k = c.top_k
    );
    for a in &analysis.arms {
        let _ = writeln!(
            md,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            a.arm,
            a.searched,
            a.judged,
            pct(a.accuracy),
            num(a.recall, 3),
            pct(a.recall_all),
            num(a.ndcg, 3),
            num(a.context_tokens_mean, 0),
            num(a.latency_p50_ms, 0),
            num(a.latency_p95_ms, 0)
        );
    }

    let _ = writeln!(md, "\n### Accuracy by question type\n");
    let mut header = String::from("| type |");
    let mut sep = String::from("|---|");
    for a in &analysis.arms {
        let _ = write!(header, " `{}` |", a.arm);
        sep.push_str("---|");
    }
    let _ = writeln!(md, "{header}\n{sep}");
    for t in QuestionType::ALL {
        let mut row = format!("| {t} |");
        for a in &analysis.arms {
            let (n, acc) = a
                .accuracy_by_type
                .iter()
                .find(|(tt, _, _)| *tt == t)
                .map_or((0, None), |(_, n, acc)| (*n, *acc));
            let _ = write!(row, " {} (n={n}) |", pct(acc));
        }
        let _ = writeln!(md, "{row}");
    }

    let _ = writeln!(
        md,
        "\n## Paired differences against `vector` (points, 95% CI)\n"
    );
    let _ = writeln!(
        md,
        "| arm | accuracy, pooled multi-session + knowledge-update + temporal | accuracy, single-session | accuracy, all | recall@k, all (×100) |\n|---|---|---|---|---|"
    );
    for cmp in &analysis.comparisons {
        let _ = writeln!(
            md,
            "| `{}` | {} | {} | {} | {} |",
            cmp.arm,
            ci(cmp.accuracy_pooled.as_ref()),
            ci(cmp.accuracy_single_session.as_ref()),
            ci(cmp.accuracy_all.as_ref()),
            ci(cmp.recall_all_questions.as_ref())
        );
    }

    let u = &results.usage;
    let _ = writeln!(md, "\n## Cost\n");
    let _ = writeln!(
        md,
        "| spender | calls | input tokens | output tokens |\n|---|---|---|---|"
    );
    let row = |md: &mut String, who: &str, x: &crate::llm::Usage| {
        let _ = writeln!(
            md,
            "| {who} | {} | {} | {} |",
            x.calls, x.input_tokens, x.output_tokens
        );
    };
    row(&mut md, "answer model (bench)", &u.answer);
    row(&mut md, "judge model (bench)", &u.judge);
    if u.server_measured {
        row(&mut md, "server: ingestion + linking", &u.server_ingest);
        row(
            &mut md,
            "server: consolidation wait",
            &u.server_consolidation,
        );
    } else {
        let _ = writeln!(md, "| server | not measured | | |");
    }
    if let Some(info) = &results.consolidation {
        let _ = writeln!(
            md,
            "\nConsolidation: confirmed {}, waited {:.0}s, completed compaction passes after \
             all memories were eligible {}, passes cut short {}.",
            info.confirmed,
            info.waited_secs,
            info.completed_runs_after_ready,
            info.cut_short_runs_after_ready
        );
        let summaries: usize = results.questions.iter().map(|q| q.summaries).sum();
        let sources: usize = results.questions.iter().map(|q| q.compacted_sources).sum();
        let memories: usize = results.questions.iter().map(|q| q.memories).sum();
        let _ = writeln!(
            md,
            "Summaries created: {summaries}, replacing {sources} of {memories} memories."
        );
    }

    let _ = writeln!(md, "\n## Warnings\n");
    if results.warnings.is_empty() {
        let _ = writeln!(md, "None.");
    }
    for w in &results.warnings {
        let _ = writeln!(md, "- {w}");
    }

    let _ = writeln!(md, "\n## What this does not show\n");
    for line in DOES_NOT_SHOW {
        let _ = writeln!(md, "- {line}");
    }
    md
}

/// Fixed caveats printed in every report.
pub const DOES_NOT_SHOW: &[&str] = &[
    "That graph retrieval helps on other data. LongMemEval is synthetic chat history between \
     one user and an assistant; agent tool traces, documents and multi-user memory are not \
     tested.",
    "Anything about the default configuration. The benchmark server runs with RLM routing \
     disabled (it bypasses graphMode), the linker budget raised and the compaction importance \
     ceiling raised to 1.0; with defaults, compaction would not run on this data at all.",
    "Real time. Every memory is stored with its ingestion time, not the conversation date; the \
     date is only in the text. Time-aware retrieval (`asOf`) is not exercised.",
    "Small effects. With the default 60 questions a CI half-width of 10-15 points is typical; \
     INCONCLUSIVE is the expected verdict unless the effect is large. Use --questions all for \
     a decision.",
    "Judge truth. The judge is an LLM grading against LongMemEval's reference answers with \
     LongMemEval's prompts; it is not human-verified and the answer model may differ from the \
     ones in published LongMemEval results.",
    "Retrieval quality of the embedding model in production. CI embeds with a small local \
     model (bge-small-en-v1.5, 384 dimensions, inputs truncated at 512 tokens); a larger \
     model may change every arm.",
    "Cost or latency under load. Searches run a few at a time against one server; latency \
     percentiles include the HTTP round trip and say nothing about QPS.",
    "Why an arm won or lost. Per-question hits, answers and judge replies are in results.json \
     for that analysis.",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Usage;
    use crate::run::{ArmOutcome, ConfigEcho, DatasetInfo, UsageReport};

    fn arm(arm: Arm, correct: bool, recall: f64) -> ArmOutcome {
        ArmOutcome {
            arm,
            hits: vec![],
            recall: Some(recall),
            recall_all: Some(recall >= 1.0),
            ndcg: Some(recall),
            latency_ms: Some(10.0),
            context_tokens: 100,
            answer: Some("a".into()),
            judge_reply: Some(if correct { "yes" } else { "no" }.into()),
            correct: Some(correct),
            judge_unparseable: false,
            error: None,
        }
    }

    fn question(
        i: usize,
        t: QuestionType,
        graph_right: bool,
        vector_right: bool,
    ) -> QuestionOutcome {
        QuestionOutcome {
            question_id: format!("q{i}"),
            question_type: t,
            abstention: false,
            tenant: Some(format!("t{i}")),
            memories: 10,
            link_wait_secs: 0.0,
            link_timed_out: false,
            link_dead_jobs: 0,
            phase1_secs: 1.0,
            contaminated: false,
            summaries: 0,
            compacted_sources: 0,
            arms: vec![
                arm(Arm::Vector, vector_right, 0.5),
                arm(Arm::GraphPpr, graph_right, 1.0),
            ],
            error: None,
            skipped: None,
        }
    }

    fn results(questions: Vec<QuestionOutcome>, dry_run: bool) -> RunResults {
        RunResults {
            schema_version: 1,
            tool_version: "0",
            started_at: "s".into(),
            finished_at: "f".into(),
            dataset: DatasetInfo {
                name: "d",
                file: "f.json".into(),
                expected_revision: "r",
                sha256: "h".into(),
                license: "MIT",
                questions_in_file: questions.len(),
            },
            config: ConfigEcho {
                questions_requested: Some(questions.len()),
                questions_sampled: questions.len(),
                seed: 1,
                top_k: 10,
                arms: vec![Arm::Vector, Arm::GraphPpr],
                layer: "project".into(),
                granularity: "round",
                dry_run,
                answer_model: "a".into(),
                judge_model: "j".into(),
                max_llm_calls: None,
                max_input_tokens: None,
                compaction_min_age_secs: 1800,
                concurrency: 1,
            },
            pass_bar: PASS_BAR,
            pass_bar_text: PASS_BAR.describe(),
            questions,
            usage: UsageReport {
                answer: Usage {
                    calls: 1,
                    input_tokens: 2,
                    output_tokens: 3,
                },
                ..UsageReport::default()
            },
            consolidation: None,
            aborted: None,
            warnings: vec![],
        }
    }

    #[test]
    fn a_clear_win_passes_and_the_report_leads_with_the_bar() {
        let mut qs = Vec::new();
        for i in 0..40 {
            // Pooled: graph right on all, vector on half.
            qs.push(question(i, QuestionType::MultiSession, true, i % 2 == 0));
        }
        for i in 40..60 {
            qs.push(question(i, QuestionType::SingleSessionUser, true, true));
        }
        let r = results(qs, false);
        let a = analyze(&r);
        assert_eq!(
            a.comparisons[0].verdict,
            Verdict::Pass,
            "{}",
            a.comparisons[0].reason
        );
        assert_eq!(a.arms[1].accuracy, Some(1.0));
        assert_eq!(a.arms[0].accuracy, Some(40.0 / 60.0));
        let md = markdown(&r, &a);
        let bar = md.find("## Pass bar").expect("bar");
        let verdicts = md.find("## Verdicts").expect("verdicts");
        let numbers = md.find("## Results per arm").expect("numbers");
        assert!(bar < verdicts && verdicts < numbers);
        assert!(md.contains("**PASS**"));
        assert!(md.contains("## What this does not show"));
        assert!(md.contains("| single-session-user | 100.0% (n=20) | 100.0% (n=20) |"));
    }

    #[test]
    fn a_loss_fails_and_dry_runs_and_aborts_are_inconclusive() {
        let mut qs = Vec::new();
        for i in 0..40 {
            qs.push(question(i, QuestionType::TemporalReasoning, false, true));
        }
        for i in 40..60 {
            qs.push(question(
                i,
                QuestionType::SingleSessionAssistant,
                true,
                true,
            ));
        }
        let r = results(qs.clone(), false);
        assert_eq!(analyze(&r).comparisons[0].verdict, Verdict::Fail);
        let dry = results(qs.clone(), true);
        let a = analyze(&dry);
        assert_eq!(a.comparisons[0].verdict, Verdict::Inconclusive);
        assert!(markdown(&dry, &a).contains("Dry run"));
        let mut aborted = results(qs, false);
        aborted.aborted = Some("--max-llm-calls 5 reached".into());
        let a = analyze(&aborted);
        assert_eq!(a.comparisons[0].verdict, Verdict::Inconclusive);
        assert!(markdown(&aborted, &a).contains("ABORTED by cost guard"));
    }

    #[test]
    fn errored_and_skipped_questions_are_excluded() {
        let mut qs = vec![question(0, QuestionType::MultiSession, true, false)];
        let mut bad = question(1, QuestionType::MultiSession, true, false);
        bad.error = Some("boom".into());
        qs.push(bad);
        let mut skipped = question(2, QuestionType::MultiSession, true, false);
        skipped.skipped = Some("budget".into());
        qs.push(skipped);
        let r = results(qs, false);
        let a = analyze(&r);
        assert_eq!(a.arms[0].searched, 1);
        assert_eq!(a.comparisons[0].accuracy_all.map(|c| c.n), Some(1));
        assert!((r.error_fraction() - 0.5).abs() < 1e-12);
    }
}
