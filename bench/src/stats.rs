//! Paired bootstrap confidence intervals and the pass bar.
//!
//! The pass bar is fixed here, in code, and printed before any result so it
//! cannot be tuned after looking at the numbers.

use serde::Serialize;

use crate::dataset::QuestionType;
use crate::sample::SplitMix64;

/// Bootstrap resamples.
pub const BOOTSTRAP_ITERATIONS: usize = 10_000;
/// Bootstrap seed (fixed so the same results give the same intervals).
pub const BOOTSTRAP_SEED: u64 = 0x00b0_07c1_5eed_2026;
/// Two-sided confidence level.
pub const CONFIDENCE: f64 = 0.95;

/// The pre-registered pass bar for a graph arm against `vector`, on answer
/// accuracy (judged correct = 1, else 0), paired per question.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PassBar {
    /// Question types pooled for the "graph should help" test.
    pub pooled_types: [QuestionType; 3],
    /// The pooled accuracy-difference CI must lie entirely above this
    /// (percentage points / 100).
    pub pooled_lower_bound_above: f64,
    /// On single-session questions, the CI lower bound must be at least this
    /// (a non-inferiority margin, percentage points / 100).
    pub single_session_lower_bound_at_least: f64,
    /// Fewer paired questions than this in either group: INCONCLUSIVE.
    pub min_pairs_per_group: usize,
}

pub const PASS_BAR: PassBar = PassBar {
    pooled_types: [
        QuestionType::MultiSession,
        QuestionType::KnowledgeUpdate,
        QuestionType::TemporalReasoning,
    ],
    pooled_lower_bound_above: 0.0,
    single_session_lower_bound_at_least: -0.05,
    min_pairs_per_group: 10,
};

impl PassBar {
    /// Human-readable statement, printed before results.
    #[must_use]
    pub fn describe(&self) -> String {
        let types: Vec<&str> = self.pooled_types.iter().map(|t| t.as_str()).collect();
        format!(
            "Pass bar (fixed in code before any result; per graph arm, against `vector`, \
             answer accuracy, paired per question, {:.0}% paired bootstrap CI, {} resamples, \
             seed {:#x}):\n\
             - PASS when the accuracy-difference CI on pooled {} questions lies entirely \
             above {:+.0} points AND the CI lower bound on single-session questions is at \
             least {:+.0} points.\n\
             - FAIL when the pooled CI lies entirely at or below {:+.0} points, OR the \
             single-session CI lies entirely below {:+.0} points.\n\
             - INCONCLUSIVE otherwise, including fewer than {} paired questions in either \
             group, a dry run (no accuracy), or a run stopped by a cost guard.",
            CONFIDENCE * 100.0,
            BOOTSTRAP_ITERATIONS,
            BOOTSTRAP_SEED,
            types.join(" + "),
            self.pooled_lower_bound_above * 100.0,
            self.single_session_lower_bound_at_least * 100.0,
            self.pooled_lower_bound_above * 100.0,
            self.single_session_lower_bound_at_least * 100.0,
            self.min_pairs_per_group,
        )
    }

    /// Whether a question type belongs to the pooled group.
    #[must_use]
    pub fn is_pooled(&self, t: QuestionType) -> bool {
        self.pooled_types.contains(&t)
    }
}

/// A paired difference `mean(arm - baseline)` with its bootstrap CI.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PairedCi {
    pub n: usize,
    pub mean_diff: f64,
    pub lower: f64,
    pub upper: f64,
}

/// Paired percentile bootstrap of `mean(a[i] - b[i])`. `None` when there are
/// no pairs or the lengths differ.
#[must_use]
pub fn paired_bootstrap(a: &[f64], b: &[f64], iterations: usize, seed: u64) -> Option<PairedCi> {
    if a.is_empty() || a.len() != b.len() || iterations == 0 {
        return None;
    }
    let diffs: Vec<f64> = a.iter().zip(b).map(|(x, y)| x - y).collect();
    let n = diffs.len();
    let mean_diff = diffs.iter().sum::<f64>() / n as f64;
    let mut rng = SplitMix64::new(seed);
    let mut means = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += diffs[rng.below(n)];
        }
        means.push(sum / n as f64);
    }
    means.sort_by(f64::total_cmp);
    let alpha = (1.0 - CONFIDENCE) / 2.0;
    let at = |q: f64| -> f64 {
        // Index of the q-quantile among `iterations` sorted values.
        let idx = ((q * iterations as f64).floor() as usize).min(iterations - 1);
        means[idx]
    };
    Some(PairedCi {
        n,
        mean_diff,
        lower: at(alpha),
        upper: at(1.0 - alpha),
    })
}

/// Outcome of the pass bar for one arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Inconclusive => "INCONCLUSIVE",
        })
    }
}

/// Apply the pass bar to the pooled and single-session CIs. Returns the
/// verdict and the reason in words.
#[must_use]
pub fn verdict(
    bar: &PassBar,
    pooled: Option<&PairedCi>,
    single: Option<&PairedCi>,
) -> (Verdict, String) {
    let (Some(p), Some(s)) = (pooled, single) else {
        return (
            Verdict::Inconclusive,
            "no paired accuracy for one of the groups".to_string(),
        );
    };
    let pts = |x: f64| format!("{:+.1}", x * 100.0);
    if p.n < bar.min_pairs_per_group || s.n < bar.min_pairs_per_group {
        return (
            Verdict::Inconclusive,
            format!(
                "too few paired questions (pooled {}, single-session {}; need {} each)",
                p.n, s.n, bar.min_pairs_per_group
            ),
        );
    }
    if p.upper <= bar.pooled_lower_bound_above {
        return (
            Verdict::Fail,
            format!(
                "pooled CI [{}, {}] lies at or below {} points",
                pts(p.lower),
                pts(p.upper),
                pts(bar.pooled_lower_bound_above)
            ),
        );
    }
    if s.upper < bar.single_session_lower_bound_at_least {
        return (
            Verdict::Fail,
            format!(
                "single-session CI [{}, {}] lies below {} points",
                pts(s.lower),
                pts(s.upper),
                pts(bar.single_session_lower_bound_at_least)
            ),
        );
    }
    if p.lower > bar.pooled_lower_bound_above && s.lower >= bar.single_session_lower_bound_at_least
    {
        return (
            Verdict::Pass,
            format!(
                "pooled CI [{}, {}] above {} and single-session lower bound {} >= {}",
                pts(p.lower),
                pts(p.upper),
                pts(bar.pooled_lower_bound_above),
                pts(s.lower),
                pts(bar.single_session_lower_bound_at_least)
            ),
        );
    }
    (
        Verdict::Inconclusive,
        format!(
            "pooled CI [{}, {}], single-session CI [{}, {}]: neither bar is met nor clearly missed",
            pts(p.lower),
            pts(p.upper),
            pts(s.lower),
            pts(s.upper)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ci(n: usize, lower: f64, upper: f64) -> PairedCi {
        PairedCi {
            n,
            mean_diff: (lower + upper) / 2.0,
            lower,
            upper,
        }
    }

    #[test]
    fn identical_arms_have_a_zero_width_interval() {
        let a = [1.0, 0.0, 1.0, 1.0];
        let r = paired_bootstrap(&a, &a, 1000, 1).expect("ci");
        assert_eq!((r.n, r.mean_diff, r.lower, r.upper), (4, 0.0, 0.0, 0.0));
    }

    #[test]
    fn a_constant_difference_is_recovered_exactly() {
        let a = [1.0; 20];
        let b = [0.0; 20];
        let r = paired_bootstrap(&a, &b, 1000, 1).expect("ci");
        assert!((r.lower - 1.0).abs() < 1e-12 && (r.upper - 1.0).abs() < 1e-12);
    }

    #[test]
    fn bootstrap_is_seeded_and_brackets_the_mean() {
        // 60 pairs: arm right on 40, baseline on 30 (10 discordant in favour).
        let a: Vec<f64> = (0..60).map(|i| f64::from(u8::from(i < 40))).collect();
        let b: Vec<f64> = (0..60).map(|i| f64::from(u8::from(i < 30))).collect();
        let r1 = paired_bootstrap(&a, &b, BOOTSTRAP_ITERATIONS, BOOTSTRAP_SEED).expect("ci");
        let r2 = paired_bootstrap(&a, &b, BOOTSTRAP_ITERATIONS, BOOTSTRAP_SEED).expect("ci");
        assert_eq!(r1, r2);
        assert!((r1.mean_diff - 10.0 / 60.0).abs() < 1e-12);
        assert!(r1.lower > 0.05 && r1.lower < r1.mean_diff, "{r1:?}");
        assert!(r1.upper > r1.mean_diff && r1.upper < 0.30, "{r1:?}");
        assert!(paired_bootstrap(&a, &b[..3], 10, 1).is_none());
        assert!(paired_bootstrap(&[], &[], 10, 1).is_none());
    }

    #[test]
    fn verdicts_follow_the_pass_bar() {
        let bar = PASS_BAR;
        let v = |p: PairedCi, s: PairedCi| verdict(&bar, Some(&p), Some(&s)).0;
        assert_eq!(v(ci(30, 0.02, 0.2), ci(30, -0.04, 0.05)), Verdict::Pass);
        // Lower bound exactly at the margin still passes; exactly 0 pooled does not.
        assert_eq!(v(ci(30, 0.02, 0.2), ci(30, -0.05, 0.05)), Verdict::Pass);
        assert_eq!(
            v(ci(30, 0.0, 0.2), ci(30, 0.0, 0.05)),
            Verdict::Inconclusive
        );
        assert_eq!(
            v(ci(30, 0.02, 0.2), ci(30, -0.08, 0.05)),
            Verdict::Inconclusive
        );
        assert_eq!(v(ci(30, -0.1, 0.0), ci(30, 0.0, 0.1)), Verdict::Fail);
        assert_eq!(v(ci(30, 0.02, 0.2), ci(30, -0.2, -0.06)), Verdict::Fail);
        assert_eq!(v(ci(5, 0.02, 0.2), ci(30, 0.0, 0.1)), Verdict::Inconclusive);
        // A tiny sample never fails either: a zero-width CI from one pair proves nothing.
        assert_eq!(v(ci(1, 0.0, 0.0), ci(30, 0.0, 0.1)), Verdict::Inconclusive);
        assert_eq!(
            verdict(&bar, None, Some(&ci(30, 0.0, 0.1))).0,
            Verdict::Inconclusive
        );
        assert!(bar.describe().contains("PASS when"));
        assert!(bar.is_pooled(QuestionType::TemporalReasoning));
        assert!(!bar.is_pooled(QuestionType::SingleSessionUser));
    }
}
