//! Retrieval metrics at session level.
//!
//! LongMemEval labels evidence by *session* (`answer_session_ids`), while the
//! server returns memories (rounds, or summaries covering several rounds).
//! Each hit is mapped to the session(s) it came from; the ranked hit list is
//! flattened into a ranked list of distinct sessions (first occurrence wins)
//! and scored against the gold sessions with binary relevance.

use std::collections::HashSet;

/// Ranked distinct sessions from ranked hits (each hit may cover several
/// sessions, e.g. a compaction summary). Only the first `k` hits count.
#[must_use]
pub fn ranked_sessions(hits: &[Vec<String>], k: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for sessions in hits.iter().take(k) {
        for s in sessions {
            if seen.insert(s.as_str()) {
                out.push(s.clone());
            }
        }
    }
    out
}

/// Fraction of gold sessions found among the first `k` hits; `None` when
/// there is no gold session (abstention questions).
#[must_use]
pub fn recall_at_k(hits: &[Vec<String>], gold: &[String], k: usize) -> Option<f64> {
    let gold: HashSet<&str> = gold.iter().map(String::as_str).collect();
    if gold.is_empty() {
        return None;
    }
    let found = ranked_sessions(hits, k)
        .iter()
        .filter(|s| gold.contains(s.as_str()))
        .count();
    Some(ratio(found, gold.len()))
}

/// Whether *every* gold session is among the first `k` hits.
#[must_use]
pub fn recall_all_at_k(hits: &[Vec<String>], gold: &[String], k: usize) -> Option<bool> {
    recall_at_k(hits, gold, k).map(|r| (r - 1.0).abs() < f64::EPSILON)
}

/// nDCG over the ranked distinct sessions of the first `k` hits, binary
/// relevance; the ideal ranking puts `min(|gold|, k)` gold sessions first.
#[must_use]
pub fn ndcg_at_k(hits: &[Vec<String>], gold: &[String], k: usize) -> Option<f64> {
    let gold: HashSet<&str> = gold.iter().map(String::as_str).collect();
    if gold.is_empty() || k == 0 {
        return None;
    }
    let dcg: f64 = ranked_sessions(hits, k)
        .iter()
        .enumerate()
        .filter(|(_, s)| gold.contains(s.as_str()))
        .map(|(i, _)| discount(i))
        .sum();
    let idcg: f64 = (0..gold.len().min(k)).map(discount).sum();
    Some(dcg / idcg)
}

fn discount(rank0: usize) -> f64 {
    1.0 / ((rank0 as f64) + 2.0).log2()
}

fn ratio(a: usize, b: usize) -> f64 {
    a as f64 / b as f64
}

/// Nearest-rank percentile (`p` in `0..=100`) of unsorted values.
#[must_use]
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * v.len() as f64).ceil();
    // `rank` is in 0..=len; clamp to a valid index.
    let idx = (rank.max(1.0) as usize).min(v.len()) - 1;
    Some(v[idx])
}

/// Arithmetic mean; `None` for no values.
#[must_use]
pub fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        None
    } else {
        Some(values.iter().sum::<f64>() / values.len() as f64)
    }
}

/// Approximate token count of text (characters / 4, rounded up). Used for
/// "context tokens" so that every arm is measured the same way without a
/// tokenizer call; it is reported as approximate.
#[must_use]
pub fn approx_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(list: &[&[&str]]) -> Vec<Vec<String>> {
        list.iter()
            .map(|h| h.iter().map(|s| (*s).to_string()).collect())
            .collect()
    }

    fn gold(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn recall_counts_distinct_gold_sessions_in_the_first_k_hits() {
        let h = hits(&[&["a"], &["x"], &["a"], &["b"]]);
        assert_eq!(recall_at_k(&h, &gold(&["a", "b"]), 4), Some(1.0));
        assert_eq!(recall_at_k(&h, &gold(&["a", "b"]), 3), Some(0.5));
        assert_eq!(recall_at_k(&h, &gold(&["c"]), 4), Some(0.0));
        assert_eq!(recall_at_k(&h, &gold(&[]), 4), None);
        assert_eq!(recall_all_at_k(&h, &gold(&["a", "b"]), 4), Some(true));
        assert_eq!(recall_all_at_k(&h, &gold(&["a", "b"]), 3), Some(false));
    }

    #[test]
    fn a_summary_hit_covers_all_its_sessions() {
        let h = hits(&[&["x"], &["a", "b"]]);
        assert_eq!(recall_at_k(&h, &gold(&["a", "b"]), 2), Some(1.0));
        assert_eq!(ranked_sessions(&h, 2), gold(&["x", "a", "b"]));
    }

    #[test]
    fn ndcg_on_known_rankings() {
        // Perfect ranking.
        let h = hits(&[&["a"], &["b"], &["x"]]);
        assert!((ndcg_at_k(&h, &gold(&["a", "b"]), 3).unwrap_or(0.0) - 1.0).abs() < 1e-12);
        // Gold at rank 2 only: (1/log2 3) / 1.
        let h = hits(&[&["x"], &["a"]]);
        let expected = 1.0 / 3f64.log2();
        assert!((ndcg_at_k(&h, &gold(&["a"]), 2).unwrap_or(0.0) - expected).abs() < 1e-12);
        // Duplicate session hits do not inflate the score.
        let h = hits(&[&["x"], &["a"], &["a"]]);
        assert!((ndcg_at_k(&h, &gold(&["a"]), 3).unwrap_or(0.0) - expected).abs() < 1e-12);
        // Two gold, one found at rank 1: 1 / (1 + 1/log2 3).
        let h = hits(&[&["a"], &["x"]]);
        let expected = 1.0 / (1.0 + 1.0 / 3f64.log2());
        assert!((ndcg_at_k(&h, &gold(&["a", "b"]), 2).unwrap_or(0.0) - expected).abs() < 1e-12);
        assert_eq!(ndcg_at_k(&h, &gold(&[]), 2), None);
        assert_eq!(ndcg_at_k(&hits(&[]), &gold(&["a"]), 3), Some(0.0));
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), Some(5.0));
        assert_eq!(percentile(&v, 95.0), Some(10.0));
        assert_eq!(percentile(&v, 0.0), Some(1.0));
        assert_eq!(percentile(&[3.0, 1.0, 2.0], 100.0), Some(3.0));
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(mean(&[1.0, 2.0]), Some(1.5));
        assert_eq!(mean(&[]), None);
        assert_eq!(approx_tokens("abcde"), 2);
    }
}
