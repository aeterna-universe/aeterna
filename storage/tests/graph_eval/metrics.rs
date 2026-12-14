//! Pure metric functions and aggregation. No store or retriever dependency.

use std::collections::{BTreeMap, HashSet};

use super::fixture::Category;

/// Fraction of relevant ids found in the top `k`. Returns 0.0 if `relevant` is empty.
pub fn recall_at_k(ranked: &[String], relevant: &HashSet<String>, k: usize) -> f64 {
    if relevant.is_empty() {
        return 0.0;
    }
    let hits = ranked
        .iter()
        .take(k)
        .filter(|id| relevant.contains(*id))
        .count();
    hits as f64 / relevant.len() as f64
}

/// Relevant hits in the top `k` divided by `k` (fixed denominator, so a
/// short result list is penalised and one relevant item caps P@10 at 0.1).
pub fn precision_at_k(ranked: &[String], relevant: &HashSet<String>, k: usize) -> f64 {
    if k == 0 {
        return 0.0;
    }
    let hits = ranked
        .iter()
        .take(k)
        .filter(|id| relevant.contains(*id))
        .count();
    hits as f64 / k as f64
}

/// 1 / rank of the first relevant id (1-based); 0.0 if none is returned.
pub fn reciprocal_rank(ranked: &[String], relevant: &HashSet<String>) -> f64 {
    ranked
        .iter()
        .position(|id| relevant.contains(id))
        .map_or(0.0, |p| 1.0 / (p as f64 + 1.0))
}

/// Number of ids in the top `k` that are in the stale set.
pub fn stale_hits_at_k(ranked: &[String], stale: &HashSet<String>, k: usize) -> usize {
    ranked
        .iter()
        .take(k)
        .filter(|id| stale.contains(*id))
        .count()
}

/// Nearest-rank percentile (`p` in 0..=100) of unsorted samples; 0 if empty.
pub fn percentile(samples: &[u64], p: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Per-query measurements.
#[derive(Debug, Clone)]
pub struct QueryOutcome {
    pub category: Category,
    pub recall5: f64,
    pub recall10: f64,
    pub recall20: f64,
    pub precision10: f64,
    pub rr: f64,
    pub stale_hits10: usize,
    /// Number of results considered for the stale rate (top 10 only).
    pub returned10: usize,
    pub latency_us: u64,
}

impl QueryOutcome {
    pub fn score(
        category: Category,
        ranked: &[String],
        relevant: &HashSet<String>,
        stale: &HashSet<String>,
        latency_us: u64,
    ) -> Self {
        QueryOutcome {
            category,
            recall5: recall_at_k(ranked, relevant, 5),
            recall10: recall_at_k(ranked, relevant, 10),
            recall20: recall_at_k(ranked, relevant, 20),
            precision10: precision_at_k(ranked, relevant, 10),
            rr: reciprocal_rank(ranked, relevant),
            stale_hits10: stale_hits_at_k(ranked, stale, 10),
            returned10: ranked.len().min(10),
            latency_us,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CategoryMetrics {
    pub queries: usize,
    pub recall5: f64,
    pub recall10: f64,
    pub recall20: f64,
    pub precision10: f64,
    pub mrr: f64,
    /// Pooled: stale results in top 10 / results in top 10, over the category.
    pub stale_hit_rate: f64,
    pub p50_us: u64,
    pub p95_us: u64,
}

pub fn aggregate(outcomes: &[&QueryOutcome]) -> CategoryMetrics {
    let n = outcomes.len();
    if n == 0 {
        return CategoryMetrics::default();
    }
    let mean = |f: fn(&QueryOutcome) -> f64| outcomes.iter().map(|o| f(o)).sum::<f64>() / n as f64;
    let stale: usize = outcomes.iter().map(|o| o.stale_hits10).sum();
    let returned: usize = outcomes.iter().map(|o| o.returned10).sum();
    let lat: Vec<u64> = outcomes.iter().map(|o| o.latency_us).collect();
    CategoryMetrics {
        queries: n,
        recall5: mean(|o| o.recall5),
        recall10: mean(|o| o.recall10),
        recall20: mean(|o| o.recall20),
        precision10: mean(|o| o.precision10),
        mrr: mean(|o| o.rr),
        stale_hit_rate: if returned == 0 {
            0.0
        } else {
            stale as f64 / returned as f64
        },
        p50_us: percentile(&lat, 50.0),
        p95_us: percentile(&lat, 95.0),
    }
}

/// Metrics per category (in `Category::ALL` order) plus an overall row.
pub fn summarize(
    outcomes: &[QueryOutcome],
) -> (BTreeMap<Category, CategoryMetrics>, CategoryMetrics) {
    let mut per = BTreeMap::new();
    for cat in Category::ALL {
        let sel: Vec<&QueryOutcome> = outcomes.iter().filter(|o| o.category == cat).collect();
        per.insert(cat, aggregate(&sel));
    }
    let all: Vec<&QueryOutcome> = outcomes.iter().collect();
    (per, aggregate(&all))
}
