//! Personalized PageRank over a bounded [`Subgraph`] (design D12).
//!
//! A pure function with no I/O: the subgraph is loaded by
//! [`crate::graph::GraphStore::load_subgraph`], then
//! [`personalized_pagerank`] runs a deterministic power iteration.
//!
//! ```
//! use storage::graph::{EdgeRelation, Subgraph, SubgraphEdge};
//! use storage::graph_ppr::{PprParams, personalized_pagerank};
//!
//! let g = Subgraph {
//!     node_ids: vec!["a".into(), "b".into(), "c".into()],
//!     edges: vec![
//!         SubgraphEdge { src: 0, dst: 1, relation: EdgeRelation::RelatedTo, weight: 1.0 },
//!         SubgraphEdge { src: 1, dst: 2, relation: EdgeRelation::RelatedTo, weight: 1.0 },
//!     ],
//!     truncated: false,
//! };
//! let r = personalized_pagerank(&g, &[(0, 1.0)], &PprParams::default()).unwrap();
//! assert!(r.scores[0] > r.scores[1] && r.scores[1] > r.scores[2]);
//! ```

use crate::graph::{EdgeRelation, Subgraph};
use crate::observability::graph_metrics;
use std::collections::BTreeMap;
use std::time::Instant;
use thiserror::Error;

/// Allowed damping range (D12/D14).
pub const DAMPING_RANGE: std::ops::RangeInclusive<f64> = 0.05..=0.95;
/// Hard ceiling on iterations (D12).
pub const MAX_ITERATIONS_CEILING: u32 = 100;

/// Errors from [`personalized_pagerank`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PprError {
    /// No seed, or all seed weights are zero.
    #[error("personalized pagerank needs at least one seed with positive weight")]
    EmptySeeds,
    /// A seed index is out of range or its weight is negative or not finite.
    #[error("invalid seed: {0}")]
    InvalidSeed(String),
    /// Parameters outside the allowed ranges.
    #[error("invalid ppr parameters: {0}")]
    InvalidParams(String),
}

/// Multiplier per canonical relation name; custom relations use `"custom"`.
/// A relation missing from the map has multiplier `0.0`.
#[derive(Debug, Clone, PartialEq)]
pub struct RelationWeights(pub BTreeMap<String, f64>);

impl Default for RelationWeights {
    /// The D12 defaults. `conflicts_with` spreads no activation.
    fn default() -> Self {
        let pairs = [
            ("related_to", 1.0),
            ("references", 0.8),
            ("depends_on", 1.0),
            ("caused_by", 1.0),
            ("specializes", 0.8),
            ("promotes_to", 0.6),
            ("supersedes", 0.5),
            ("conflicts_with", 0.0),
            ("custom", 0.5),
        ];
        Self(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

impl RelationWeights {
    /// Multiplier for `relation` (`0.0` when unknown).
    #[must_use]
    pub fn multiplier(&self, relation: &EdgeRelation) -> f64 {
        self.0.get(relation.weight_key()).copied().unwrap_or(0.0)
    }
}

/// Power-iteration parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct PprParams {
    /// Probability of following an edge (`d`); `1 - d` teleports to the seeds.
    pub damping: f64,
    pub max_iterations: u32,
    /// Stop when the L1 change between iterations is below this.
    pub tolerance: f64,
    pub relation_weights: RelationWeights,
}

impl Default for PprParams {
    fn default() -> Self {
        Self {
            damping: 0.5,
            max_iterations: 30,
            tolerance: 1e-6,
            relation_weights: RelationWeights::default(),
        }
    }
}

impl PprParams {
    /// Check the D12 ranges.
    ///
    /// # Errors
    /// [`PprError::InvalidParams`] when a value is out of range.
    pub fn validate(&self) -> Result<(), PprError> {
        if !DAMPING_RANGE.contains(&self.damping) {
            return Err(PprError::InvalidParams(format!(
                "damping {} outside [0.05, 0.95]",
                self.damping
            )));
        }
        if self.max_iterations == 0 || self.max_iterations > MAX_ITERATIONS_CEILING {
            return Err(PprError::InvalidParams(format!(
                "max_iterations {} outside 1..={MAX_ITERATIONS_CEILING}",
                self.max_iterations
            )));
        }
        if !(self.tolerance.is_finite() && self.tolerance > 0.0) {
            return Err(PprError::InvalidParams(
                "tolerance must be finite and > 0".to_string(),
            ));
        }
        if let Some((k, v)) = self
            .relation_weights
            .0
            .iter()
            .find(|(_, v)| !(v.is_finite() && **v >= 0.0))
        {
            return Err(PprError::InvalidParams(format!(
                "relation weight {k} = {v} must be finite and >= 0"
            )));
        }
        Ok(())
    }
}

/// Scores indexed like `Subgraph::node_ids`.
#[derive(Debug, Clone, PartialEq)]
pub struct PprResult {
    pub scores: Vec<f64>,
    pub iterations: u32,
    pub converged: bool,
}

/// Incoming transitions per node in CSR form: for node `v`,
/// `sources[offsets[v]..offsets[v+1]]` with matching `weights`, sorted by
/// `(source, weight bits)`, so accumulation order never depends on the order
/// edges were supplied in.
struct Transitions {
    offsets: Vec<usize>,
    sources: Vec<u32>,
    weights: Vec<f64>,
    out_weight: Vec<f64>,
}

fn build_transitions(g: &Subgraph, p: &PprParams) -> Result<Transitions, PprError> {
    let n = g.node_ids.len();
    let mut incoming: Vec<Vec<(u32, f64)>> = vec![Vec::new(); n];
    for e in &g.edges {
        let (src, dst) = (e.src as usize, e.dst as usize);
        if src >= n || dst >= n {
            return Err(PprError::InvalidParams(format!(
                "edge endpoint out of range ({}, {}) for {n} nodes",
                e.src, e.dst
            )));
        }
        let weight = e.weight * p.relation_weights.multiplier(&e.relation);
        if !(weight.is_finite() && weight > 0.0) {
            continue;
        }
        // Undirected: one transition each way; a self-loop counts once.
        incoming[dst].push((e.src, weight));
        if src != dst {
            incoming[src].push((e.dst, weight));
        }
    }
    let mut offsets = Vec::with_capacity(n + 1);
    let mut sources = Vec::new();
    let mut weights = Vec::new();
    offsets.push(0);
    for list in &mut incoming {
        list.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.to_bits().cmp(&b.1.to_bits())));
        for &(u, w) in list.iter() {
            sources.push(u);
            weights.push(w);
        }
        offsets.push(sources.len());
    }
    // Out-weight of u = sum of the weights of transitions leaving u. Summed in
    // (target, source-sorted) order, which is also input-order independent.
    let mut out_weight = vec![0.0; n];
    for v in 0..n {
        for i in offsets[v]..offsets[v + 1] {
            out_weight[sources[i] as usize] += weights[i];
        }
    }
    Ok(Transitions {
        offsets,
        sources,
        weights,
        out_weight,
    })
}

fn personalization(n: usize, seeds: &[(u32, f64)]) -> Result<Vec<f64>, PprError> {
    if seeds.is_empty() {
        return Err(PprError::EmptySeeds);
    }
    let mut sorted = seeds.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.to_bits().cmp(&b.1.to_bits())));
    let mut s = vec![0.0; n];
    for (idx, w) in sorted {
        if idx as usize >= n {
            return Err(PprError::InvalidSeed(format!(
                "index {idx} out of range for {n} nodes"
            )));
        }
        if !(w.is_finite() && w >= 0.0) {
            return Err(PprError::InvalidSeed(format!("weight {w} for index {idx}")));
        }
        s[idx as usize] += w;
    }
    let total: f64 = s.iter().sum();
    if total <= 0.0 {
        return Err(PprError::EmptySeeds);
    }
    for v in &mut s {
        *v /= total;
    }
    Ok(s)
}

/// Personalized PageRank (D12): `r ← (1−d)·s + d·(Wᵀr + dangling·s)`, where
/// `W` is the row-normalised undirected transition matrix with edge weight ×
/// relation multiplier, and `dangling` is the mass on nodes without outgoing
/// weight, returned to the personalization vector `s`. Stops when the L1
/// change is below `tolerance` or after `max_iterations`.
///
/// `seeds` are `(dense node index, non-negative weight)`; weights are
/// L1-normalised. The result is bitwise deterministic and independent of the
/// order of `g.edges` and `seeds`.
///
/// # Errors
/// [`PprError::EmptySeeds`] for no seeds or all-zero weights,
/// [`PprError::InvalidSeed`] for an out-of-range index or a bad weight,
/// [`PprError::InvalidParams`] for parameters outside the D12 ranges.
pub fn personalized_pagerank(
    g: &Subgraph,
    seeds: &[(u32, f64)],
    p: &PprParams,
) -> Result<PprResult, PprError> {
    let started = Instant::now();
    p.validate()?;
    let n = g.node_ids.len();
    let personal = personalization(n, seeds)?;
    let trans = build_transitions(g, p)?;
    let damping = p.damping;

    let mut rank = personal.clone();
    let mut next = vec![0.0; n];
    let mut iterations = 0;
    let mut converged = false;
    while iterations < p.max_iterations {
        iterations += 1;
        let dangling: f64 = (0..n)
            .filter(|&node| trans.out_weight[node] <= 0.0)
            .map(|node| rank[node])
            .sum();
        let mut delta = 0.0;
        for node in 0..n {
            let mut acc = 0.0;
            for slot in trans.offsets[node]..trans.offsets[node + 1] {
                let from = trans.sources[slot] as usize;
                acc += rank[from] * trans.weights[slot] / trans.out_weight[from];
            }
            next[node] =
                (1.0 - damping) * personal[node] + damping * (acc + dangling * personal[node]);
            delta += (next[node] - rank[node]).abs();
        }
        std::mem::swap(&mut rank, &mut next);
        if delta < p.tolerance {
            converged = true;
            break;
        }
    }
    graph_metrics::record_ppr_iterations(iterations);
    graph_metrics::record_ppr_latency_ms("iterate", started.elapsed().as_secs_f64() * 1e3);
    Ok(PprResult {
        scores: rank,
        iterations,
        converged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::SubgraphEdge;
    use proptest::prelude::*;

    fn graph(n: usize, edges: &[(u32, u32, EdgeRelation, f64)]) -> Subgraph {
        Subgraph {
            node_ids: (0..n).map(|i| format!("n{i:04}")).collect(),
            edges: edges
                .iter()
                .map(|(s, d, r, w)| SubgraphEdge {
                    src: *s,
                    dst: *d,
                    relation: r.clone(),
                    weight: *w,
                })
                .collect(),
            truncated: false,
        }
    }

    fn path3() -> Subgraph {
        graph(
            3,
            &[
                (0, 1, EdgeRelation::RelatedTo, 1.0),
                (1, 2, EdgeRelation::DependsOn, 1.0),
            ],
        )
    }

    #[test]
    fn seed_ranks_first_and_score_decreases_with_distance() {
        let r = personalized_pagerank(&path3(), &[(0, 1.0)], &PprParams::default()).unwrap();
        assert!(r.scores[0] > r.scores[1], "{:?}", r.scores);
        assert!(r.scores[1] > r.scores[2], "{:?}", r.scores);
        assert!(r.converged);
    }

    #[test]
    fn scores_sum_to_one() {
        let r =
            personalized_pagerank(&path3(), &[(0, 2.0), (2, 1.0)], &PprParams::default()).unwrap();
        let sum: f64 = r.scores.iter().sum();
        assert!((sum - 1.0).abs() < 1e-9, "{sum}");
    }

    #[test]
    fn dangling_mass_returns_to_seeds() {
        // Node 0 (seed) is isolated: all its mass is dangling and returns to it.
        let g = graph(3, &[(1, 2, EdgeRelation::RelatedTo, 1.0)]);
        let r = personalized_pagerank(&g, &[(0, 1.0)], &PprParams::default()).unwrap();
        assert!((r.scores[0] - 1.0).abs() < 1e-12, "{:?}", r.scores);
        assert_eq!(r.scores[1], 0.0);
        assert_eq!(r.scores[2], 0.0);
    }

    #[test]
    fn conflicts_with_carries_no_mass() {
        let g = graph(
            3,
            &[
                (0, 1, EdgeRelation::ConflictsWith, 1.0),
                (0, 2, EdgeRelation::RelatedTo, 1.0),
            ],
        );
        let r = personalized_pagerank(&g, &[(0, 1.0)], &PprParams::default()).unwrap();
        assert_eq!(r.scores[1], 0.0);
        assert!(r.scores[2] > 0.0);
    }

    #[test]
    fn identical_inputs_give_bitwise_identical_outputs() {
        let g = path3();
        let a = personalized_pagerank(&g, &[(0, 1.0), (2, 0.5)], &PprParams::default()).unwrap();
        let b = personalized_pagerank(&g, &[(2, 0.5), (0, 1.0)], &PprParams::default()).unwrap();
        let bits = |r: &PprResult| r.scores.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&a), bits(&b));
        assert_eq!(a.iterations, b.iterations);
    }

    #[test]
    fn empty_or_zero_seeds_are_errors() {
        let g = path3();
        let p = PprParams::default();
        assert_eq!(
            personalized_pagerank(&g, &[], &p),
            Err(PprError::EmptySeeds)
        );
        assert_eq!(
            personalized_pagerank(&g, &[(0, 0.0)], &p),
            Err(PprError::EmptySeeds)
        );
        assert!(matches!(
            personalized_pagerank(&g, &[(9, 1.0)], &p),
            Err(PprError::InvalidSeed(_))
        ));
        assert!(matches!(
            personalized_pagerank(&g, &[(0, f64::NAN)], &p),
            Err(PprError::InvalidSeed(_))
        ));
    }

    #[test]
    fn params_outside_d12_ranges_are_rejected() {
        let g = path3();
        for p in [
            PprParams {
                damping: 0.99,
                ..PprParams::default()
            },
            PprParams {
                damping: 0.01,
                ..PprParams::default()
            },
            PprParams {
                max_iterations: 101,
                ..PprParams::default()
            },
            PprParams {
                max_iterations: 0,
                ..PprParams::default()
            },
            PprParams {
                tolerance: 0.0,
                ..PprParams::default()
            },
        ] {
            assert!(matches!(
                personalized_pagerank(&g, &[(0, 1.0)], &p),
                Err(PprError::InvalidParams(_))
            ));
        }
    }

    #[test]
    fn custom_relations_use_the_custom_multiplier() {
        let w = RelationWeights::default();
        let custom: EdgeRelation = "works_at".parse().unwrap();
        assert_eq!(w.multiplier(&custom), 0.5);
        assert_eq!(w.multiplier(&EdgeRelation::Supersedes), 0.5);
        assert_eq!(w.multiplier(&EdgeRelation::ConflictsWith), 0.0);
    }

    fn relation_strategy() -> impl Strategy<Value = EdgeRelation> {
        prop_oneof![
            Just(EdgeRelation::RelatedTo),
            Just(EdgeRelation::References),
            Just(EdgeRelation::DependsOn),
            Just(EdgeRelation::Supersedes),
            Just(EdgeRelation::ConflictsWith),
            Just(EdgeRelation::Specializes),
        ]
    }

    fn graph_strategy() -> impl Strategy<Value = (usize, Vec<(u32, u32, EdgeRelation, f64)>)> {
        (1usize..=200).prop_flat_map(|n| {
            let bound = u32::try_from(n).unwrap_or(u32::MAX);
            let edge = (0..bound, 0..bound, relation_strategy(), 0.0f64..5.0);
            (Just(n), proptest::collection::vec(edge, 0..600))
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn scores_are_a_distribution_and_converge(
            (n, edges) in graph_strategy(),
            seed_count in 1usize..5,
            damping in 0.05f64..=0.85,
        ) {
            let g = graph(n, &edges);
            let seeds: Vec<(u32, f64)> = (0..seed_count)
                .map(|i| (u32::try_from(i * 7 % n).unwrap_or(0), 1.0 + i as f64))
                .collect();
            let p = PprParams { damping, max_iterations: 100, ..PprParams::default() };
            let r = personalized_pagerank(&g, &seeds, &p).unwrap();
            prop_assert!(r.scores.iter().all(|&x| x >= 0.0));
            let sum: f64 = r.scores.iter().sum();
            prop_assert!((sum - 1.0).abs() < 1e-9, "sum {}", sum);
            prop_assert!(r.converged, "not converged in {} iterations", r.iterations);
        }

        #[test]
        fn result_is_invariant_to_edge_order(
            (n, edges) in graph_strategy(),
            rotate in 0usize..600,
        ) {
            let g = graph(n, &edges);
            let mut permuted = edges.clone();
            permuted.reverse();
            if !permuted.is_empty() {
                let k = rotate % permuted.len();
                permuted.rotate_left(k);
            }
            let h = graph(n, &permuted);
            let p = PprParams::default();
            let a = personalized_pagerank(&g, &[(0, 1.0)], &p).unwrap();
            let b = personalized_pagerank(&h, &[(0, 1.0)], &p).unwrap();
            let bits = |r: &PprResult| r.scores.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
            prop_assert_eq!(bits(&a), bits(&b));
        }
    }
}
