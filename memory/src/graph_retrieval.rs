//! Graph-aware re-ranking of vector search hits (design D12/D13 of
//! `add-temporal-associative-graph`).
//!
//! The vector hits are the *anchors*. [`GraphRetriever::rerank`] loads a
//! bounded, tenant-scoped, temporally filtered subgraph around them and
//!
//! * `ppr`: runs personalized PageRank from the anchors and fuses it with
//!   vector similarity (`final = λ·ppr_norm + (1−λ)·vec_sim`), demoting
//!   memories that a currently valid `supersedes` edge replaced;
//! * `fixed_depth`: ranks the nodes within two hops by (hop distance, edge
//!   weight, id), the baseline the eval harness compares against;
//! * `off`: returns the anchors unchanged.
//!
//! The request never fails because of the graph: on a timeout, a graph error
//! or when no anchor is in the graph, the anchors come back unchanged with
//! [`GraphRerank::fallback`] set.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use config::{GraphRetrievalDefaultMode, PprConfig};
use mk_core::types::{MemoryLayer, TenantContext};
use serde::{Deserialize, Serialize};
use storage::graph::{EdgeRelation, GraphStore, Subgraph, SubgraphBounds, TemporalFilter};
use storage::graph_ppr::{PprParams, RelationWeights, personalized_pagerank};
use storage::observability::graph_metrics;
use thiserror::Error;

/// How graph structure influences ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GraphRetrievalMode {
    /// Vector order only (today's behaviour).
    Off,
    /// Rank nodes within two hops by distance and edge weight.
    FixedDepth,
    /// Rank graph nodes by how many vector anchors reach them within the hop
    /// limit, then by summed hop distance (default; see design D19).
    #[default]
    AnchorIntersection,
    /// Personalized PageRank fused with vector similarity (opt-in).
    Ppr,
}

impl GraphRetrievalMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::FixedDepth => "fixed_depth",
            Self::AnchorIntersection => "anchor_intersection",
            Self::Ppr => "ppr",
        }
    }
}

impl std::str::FromStr for GraphRetrievalMode {
    type Err = GraphRetrievalError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "fixed_depth" => Ok(Self::FixedDepth),
            "anchor_intersection" | "anchor-intersection" => Ok(Self::AnchorIntersection),
            "ppr" => Ok(Self::Ppr),
            _ => Err(GraphRetrievalError::InvalidMode(s.to_string())),
        }
    }
}

impl From<GraphRetrievalDefaultMode> for GraphRetrievalMode {
    fn from(m: GraphRetrievalDefaultMode) -> Self {
        match m {
            GraphRetrievalDefaultMode::Off => Self::Off,
            GraphRetrievalDefaultMode::AnchorIntersection => Self::AnchorIntersection,
            GraphRetrievalDefaultMode::Ppr => Self::Ppr,
        }
    }
}

/// Errors that make a rerank request itself invalid (graph failures are
/// reported as a fallback instead).
#[derive(Debug, Error)]
pub enum GraphRetrievalError {
    #[error(
        "invalid graph retrieval mode '{0}' (expected off, fixed_depth, anchor_intersection or ppr)"
    )]
    InvalidMode(String),
    #[error("invalid ppr configuration: {0}")]
    InvalidConfig(String),
}

/// A memory with its retrieval score.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredMemoryRef {
    pub memory_id: String,
    /// `None` for memories reached only through the graph; the caller finds
    /// the layer when it hydrates them.
    pub layer: Option<MemoryLayer>,
    /// Vector similarity in `[0, 1]` for anchors; the fused score on output.
    pub score: f64,
}

/// Graph facts about a returned memory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemoryGraphAnnotations {
    /// Memories that replaced this one via a currently valid `supersedes`.
    pub superseded_by: Vec<String>,
    pub conflicts_with: Vec<String>,
}

/// Why the graph result was not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    Timeout,
    GraphError,
    PprError,
    NoSeeds,
}

impl FallbackReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::GraphError | Self::PprError => "error",
            Self::NoSeeds => "no_seeds",
        }
    }
}

/// Result of [`GraphRetriever::rerank`].
#[derive(Debug, Clone, PartialEq)]
pub struct GraphRerank {
    pub items: Vec<ScoredMemoryRef>,
    pub annotations: HashMap<String, MemoryGraphAnnotations>,
    pub fallback: Option<FallbackReason>,
}

type RetrievalGraph =
    Arc<dyn GraphStore<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>;

/// Floor for seed weights so a zero-similarity anchor is still a seed.
const MIN_SEED_WEIGHT: f64 = 1e-6;
/// Hop limit of `fixed_depth` (same node set as `find_related(hops = 2)`).
const FIXED_DEPTH_HOPS: u32 = 2;

/// Re-ranks vector hits with graph structure.
pub struct GraphRetriever {
    graph: RetrievalGraph,
    config: PprConfig,
}

fn sorted_unique(anchors: &[ScoredMemoryRef]) -> Vec<ScoredMemoryRef> {
    let mut best: HashMap<&str, &ScoredMemoryRef> = HashMap::new();
    for a in anchors {
        if !a.score.is_finite() {
            continue;
        }
        best.entry(a.memory_id.as_str())
            .and_modify(|cur| {
                if a.score > cur.score {
                    *cur = a;
                }
            })
            .or_insert(a);
    }
    let mut out: Vec<ScoredMemoryRef> = best.into_values().cloned().collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });
    out
}

fn unchanged(
    base: &[ScoredMemoryRef],
    limit: usize,
    fallback: Option<FallbackReason>,
) -> GraphRerank {
    GraphRerank {
        items: base.iter().take(limit).cloned().collect(),
        annotations: HashMap::new(),
        fallback,
    }
}

/// `supersedes` / `conflicts_with` facts from the loaded edges.
fn annotate(sub: &Subgraph) -> HashMap<String, MemoryGraphAnnotations> {
    let mut out: HashMap<String, MemoryGraphAnnotations> = HashMap::new();
    for e in &sub.edges {
        let (Some(src), Some(dst)) = (
            sub.node_ids.get(e.src as usize),
            sub.node_ids.get(e.dst as usize),
        ) else {
            continue;
        };
        match e.relation {
            EdgeRelation::Supersedes => {
                out.entry(dst.clone())
                    .or_default()
                    .superseded_by
                    .push(src.clone());
            }
            EdgeRelation::ConflictsWith => {
                out.entry(dst.clone())
                    .or_default()
                    .conflicts_with
                    .push(src.clone());
                out.entry(src.clone())
                    .or_default()
                    .conflicts_with
                    .push(dst.clone());
            }
            _ => {}
        }
    }
    for a in out.values_mut() {
        a.superseded_by.sort();
        a.superseded_by.dedup();
        a.conflicts_with.sort();
        a.conflicts_with.dedup();
    }
    out
}

fn restrict(
    mut all: HashMap<String, MemoryGraphAnnotations>,
    items: &[ScoredMemoryRef],
) -> HashMap<String, MemoryGraphAnnotations> {
    items
        .iter()
        .filter_map(|i| all.remove(&i.memory_id).map(|a| (i.memory_id.clone(), a)))
        .collect()
}

impl GraphRetriever {
    pub fn new(graph: RetrievalGraph, config: PprConfig) -> Self {
        Self { graph, config }
    }

    fn params(&self) -> Result<PprParams, GraphRetrievalError> {
        let p = PprParams {
            damping: self.config.damping,
            max_iterations: self.config.max_iterations,
            tolerance: self.config.tolerance,
            relation_weights: RelationWeights(self.config.relation_weights.clone()),
        };
        p.validate()
            .map_err(|e| GraphRetrievalError::InvalidConfig(e.to_string()))?;
        Ok(p)
    }

    fn bounds(&self, hops: u32) -> SubgraphBounds {
        SubgraphBounds {
            max_hops: u8::try_from(hops).unwrap_or(4),
            max_nodes: self.config.max_nodes as usize,
            max_edges: self.config.max_edges as usize,
        }
    }

    /// Re-rank `anchors` and return at most `limit` items, including
    /// memories reached only through the graph.
    ///
    /// # Errors
    /// [`GraphRetrievalError::InvalidConfig`] for out-of-range PPR settings.
    /// Graph failures and timeouts never error: they return the anchors
    /// unchanged with `fallback` set.
    pub async fn rerank(
        &self,
        ctx: &TenantContext,
        anchors: &[ScoredMemoryRef],
        limit: usize,
        mode: GraphRetrievalMode,
        at: TemporalFilter,
    ) -> Result<GraphRerank, GraphRetrievalError> {
        let base = sorted_unique(anchors);
        if mode == GraphRetrievalMode::Off || limit == 0 || base.is_empty() {
            return Ok(unchanged(&base, limit, None));
        }
        let params = if mode == GraphRetrievalMode::Ppr {
            Some(self.params()?)
        } else {
            None
        };
        let hops = match mode {
            GraphRetrievalMode::FixedDepth => FIXED_DEPTH_HOPS.min(self.config.max_hops),
            _ => self.config.max_hops,
        };
        let seeds: Vec<ScoredMemoryRef> = base
            .iter()
            .take(self.config.anchors as usize)
            .cloned()
            .collect();

        let started = Instant::now();
        let budget = Duration::from_millis(self.config.timeout_ms);
        let work = self.run(
            ctx,
            &base,
            &seeds,
            limit,
            mode,
            params,
            self.bounds(hops),
            at,
        );
        let result = match tokio::time::timeout(budget, work).await {
            Ok(r) => r,
            Err(_) => Err(FallbackReason::Timeout),
        };
        graph_metrics::record_ppr_latency_ms("total", started.elapsed().as_secs_f64() * 1e3);
        Ok(match result {
            Ok(r) => r,
            Err(reason) => {
                graph_metrics::record_ppr_fallback(reason.as_str());
                tracing::debug!(
                    reason = reason.as_str(),
                    "graph rerank fell back to vector order"
                );
                unchanged(&base, limit, Some(reason))
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        ctx: &TenantContext,
        base: &[ScoredMemoryRef],
        seeds: &[ScoredMemoryRef],
        limit: usize,
        mode: GraphRetrievalMode,
        params: Option<PprParams>,
        bounds: SubgraphBounds,
        at: TemporalFilter,
    ) -> Result<GraphRerank, FallbackReason> {
        let seed_ids: Vec<String> = seeds.iter().map(|s| s.memory_id.clone()).collect();
        let sub = self
            .graph
            .load_subgraph(ctx.clone(), &seed_ids, bounds, at)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "graph subgraph load failed");
                FallbackReason::GraphError
            })?;
        let dense_seeds: Vec<(u32, f64)> = seeds
            .iter()
            .filter_map(|s| {
                sub.index_of(&s.memory_id)
                    .map(|i| (i, s.score.clamp(0.0, 1.0).max(MIN_SEED_WEIGHT)))
            })
            .collect();
        if dense_seeds.is_empty() {
            return Err(FallbackReason::NoSeeds);
        }
        match mode {
            GraphRetrievalMode::Ppr => {
                let params = params.ok_or(FallbackReason::PprError)?;
                self.rank_ppr(base, limit, sub, dense_seeds, params).await
            }
            GraphRetrievalMode::AnchorIntersection => {
                self.rank_intersection(base, limit, sub, dense_seeds, seeds.len())
                    .await
            }
            GraphRetrievalMode::FixedDepth => Ok(rank_fixed_depth(base, limit, &sub, &dense_seeds)),
            GraphRetrievalMode::Off => Ok(unchanged(base, limit, None)),
        }
    }

    async fn rank_ppr(
        &self,
        base: &[ScoredMemoryRef],
        limit: usize,
        sub: Subgraph,
        dense_seeds: Vec<(u32, f64)>,
        params: PprParams,
    ) -> Result<GraphRerank, FallbackReason> {
        let iterate = Instant::now();
        let (sub, result) = tokio::task::spawn_blocking(move || {
            personalized_pagerank(&sub, &dense_seeds, &params).map(|r| (sub, r))
        })
        .await
        .map_err(|_| FallbackReason::PprError)?
        .map_err(|e| {
            tracing::warn!(error = %e, "personalized pagerank failed");
            FallbackReason::PprError
        })?;
        graph_metrics::record_ppr_latency_ms("iterate", iterate.elapsed().as_secs_f64() * 1e3);
        graph_metrics::record_ppr_iterations(result.iterations);

        let max = result.scores.iter().copied().fold(0.0_f64, f64::max);
        let norm: Vec<f64> = result
            .scores
            .iter()
            .map(|x| if max > 0.0 { x / max } else { 0.0 })
            .collect();
        Ok(self.fuse(base, limit, &sub, &norm))
    }

    /// Multi-anchor intersection (design D19): one in-memory BFS per anchor
    /// over the already loaded subgraph; nodes are ranked by (anchors that
    /// reach them desc, summed hop distance asc, id asc). A node reached by a
    /// single anchor is eligible only when there is a single anchor.
    async fn rank_intersection(
        &self,
        base: &[ScoredMemoryRef],
        limit: usize,
        sub: Subgraph,
        dense_seeds: Vec<(u32, f64)>,
        anchor_count: usize,
    ) -> Result<GraphRerank, FallbackReason> {
        let hops = self.config.max_hops;
        let iterate = Instant::now();
        let (sub, norm) = tokio::task::spawn_blocking(move || {
            let norm = intersection_scores(&sub, &dense_seeds, anchor_count, hops);
            (sub, norm)
        })
        .await
        .map_err(|_| FallbackReason::PprError)?;
        graph_metrics::record_ppr_latency_ms("iterate", iterate.elapsed().as_secs_f64() * 1e3);
        Ok(self.fuse(base, limit, &sub, &norm))
    }

    /// `final = λ·graph_norm + (1−λ)·vec_sim`, superseded memories demoted,
    /// sorted by score then id. `graph_norm` is indexed like `sub.node_ids`.
    fn fuse(
        &self,
        base: &[ScoredMemoryRef],
        limit: usize,
        sub: &Subgraph,
        graph_norm: &[f64],
    ) -> GraphRerank {
        let lambda = self.config.fusion_lambda;
        let anchor_by_id: HashMap<&str, &ScoredMemoryRef> =
            base.iter().map(|a| (a.memory_id.as_str(), a)).collect();
        let all_annotations = annotate(sub);

        let mut fused: BTreeMap<String, ScoredMemoryRef> = BTreeMap::new();
        for (i, id) in sub.node_ids.iter().enumerate() {
            let norm = graph_norm.get(i).copied().unwrap_or(0.0);
            let anchor = anchor_by_id.get(id.as_str());
            if norm <= 0.0 && anchor.is_none() {
                continue;
            }
            let vec_sim = anchor.map_or(0.0, |a| a.score.clamp(0.0, 1.0));
            let mut score = lambda * norm + (1.0 - lambda) * vec_sim;
            if all_annotations
                .get(id)
                .is_some_and(|a| !a.superseded_by.is_empty())
            {
                score *= self.config.superseded_penalty;
            }
            fused.insert(
                id.clone(),
                ScoredMemoryRef {
                    memory_id: id.clone(),
                    layer: anchor.and_then(|a| a.layer),
                    score,
                },
            );
        }
        // Anchors that are not graph nodes keep their vector contribution.
        for a in base {
            fused
                .entry(a.memory_id.clone())
                .or_insert_with(|| ScoredMemoryRef {
                    memory_id: a.memory_id.clone(),
                    layer: a.layer,
                    score: (1.0 - lambda) * a.score.clamp(0.0, 1.0),
                });
        }
        let mut items: Vec<ScoredMemoryRef> = fused.into_values().collect();
        items.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.memory_id.cmp(&b.memory_id))
        });
        items.truncate(limit);
        let annotations = restrict(all_annotations, &items);
        GraphRerank {
            items,
            annotations,
            fallback: None,
        }
    }
}

/// Per-node score in `[0, 1)` for [`GraphRetrievalMode::AnchorIntersection`],
/// indexed like `sub.node_ids`; `0.0` for anchors and ineligible nodes.
/// Monotone in (anchors reaching the node, desc; summed distance, asc):
/// `(count + 1/(1 + sum_dist)) / (anchors + 1)`.
fn intersection_scores(
    sub: &Subgraph,
    dense_seeds: &[(u32, f64)],
    anchor_count: usize,
    max_hops: u32,
) -> Vec<f64> {
    let n = sub.node_ids.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in &sub.edges {
        let (s, d) = (e.src as usize, e.dst as usize);
        if s < n && d < n && s != d && e.weight > 0.0 {
            adj[s].push(d);
            adj[d].push(s);
        }
    }
    let seed_set: std::collections::HashSet<usize> =
        dense_seeds.iter().map(|(i, _)| *i as usize).collect();
    let mut count = vec![0usize; n];
    let mut sum = vec![0usize; n];
    for &(seed, _) in dense_seeds {
        let seed = seed as usize;
        let mut dist: Vec<Option<u32>> = vec![None; n];
        dist[seed] = Some(0);
        let mut queue = VecDeque::from([seed]);
        while let Some(u) = queue.pop_front() {
            let du = dist[u].unwrap_or(0);
            if du >= max_hops {
                continue;
            }
            for &v in &adj[u] {
                if dist[v].is_none() {
                    dist[v] = Some(du + 1);
                    queue.push_back(v);
                }
            }
        }
        for (v, d) in dist.iter().enumerate() {
            if let Some(d) = d
                && *d > 0
                && !seed_set.contains(&v)
            {
                count[v] += 1;
                sum[v] += *d as usize;
            }
        }
    }
    let denom = anchor_count.max(1) as f64 + 1.0;
    (0..n)
        .map(|v| {
            let eligible = count[v] >= 2 || (anchor_count == 1 && count[v] == 1);
            if eligible {
                (count[v] as f64 + 1.0 / (1.0 + sum[v] as f64)) / denom
            } else {
                0.0
            }
        })
        .collect()
}

/// Anchors first (their own order), then graph-reached nodes by
/// (hop distance asc, edge weight desc, id asc).
fn rank_fixed_depth(
    base: &[ScoredMemoryRef],
    limit: usize,
    sub: &Subgraph,
    dense_seeds: &[(u32, f64)],
) -> GraphRerank {
    let n = sub.node_ids.len();
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for e in &sub.edges {
        let (s, d) = (e.src as usize, e.dst as usize);
        if s < n && d < n && s != d {
            adj[s].push((d, e.weight));
            adj[d].push((s, e.weight));
        }
    }
    let mut hop: Vec<Option<u32>> = vec![None; n];
    let mut weight = vec![0.0_f64; n];
    let mut queue = VecDeque::new();
    for (i, _) in dense_seeds {
        let i = *i as usize;
        hop[i] = Some(0);
        queue.push_back(i);
    }
    while let Some(u) = queue.pop_front() {
        let hu = hop[u].unwrap_or(0);
        if hu >= FIXED_DEPTH_HOPS {
            continue;
        }
        for &(v, w) in &adj[u] {
            match hop[v] {
                None => {
                    hop[v] = Some(hu + 1);
                    weight[v] = w;
                    queue.push_back(v);
                }
                Some(hv) if hv == hu + 1 && w > weight[v] => weight[v] = w,
                _ => {}
            }
        }
    }
    let anchor_ids: std::collections::HashSet<&str> =
        base.iter().map(|a| a.memory_id.as_str()).collect();
    let mut reached: Vec<(u32, f64, &str)> = sub
        .node_ids
        .iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let h = hop[i]?;
            (h > 0 && !anchor_ids.contains(id.as_str())).then_some((h, weight[i], id.as_str()))
        })
        .collect();
    reached.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(b.2))
    });

    let floor = base.last().map_or(0.5, |a| a.score.clamp(0.0, 1.0));
    let total = reached.len() as f64 + 1.0;
    let mut items: Vec<ScoredMemoryRef> = base.to_vec();
    for (rank, (_, _, id)) in reached.iter().enumerate() {
        items.push(ScoredMemoryRef {
            memory_id: (*id).to_string(),
            layer: None,
            score: floor * (total - rank as f64 - 1.0) / total * 0.99,
        });
    }
    items.truncate(limit);
    let annotations = restrict(annotate(sub), &items);
    GraphRerank {
        items,
        annotations,
        fallback: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mk_core::types::{TenantId, UserId};
    use storage::graph::{EdgeInvalidation, GraphEdge, GraphNode, UnsupportedOperation};
    use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};

    type BoxErr = Box<dyn std::error::Error + Send + Sync>;
    const TENANT: &str = "t-ret";

    fn ctx() -> TenantContext {
        TenantContext::new(
            TenantId::new(TENANT.to_string()).expect("tenant"),
            UserId::new("u".to_string()).expect("user"),
        )
    }

    async fn store(nodes: &[&str], edges: &[(&str, &str, EdgeRelation)]) -> Arc<DuckDbGraphStore> {
        let s = Arc::new(DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store"));
        for id in nodes {
            s.add_node(
                ctx(),
                GraphNode {
                    id: (*id).to_string(),
                    label: "memory".to_string(),
                    // Tenant layer: visible to every caller of the tenant.
                    properties: serde_json::json!({"layer": "Tenant"}),
                    tenant_id: TENANT.to_string(),
                    memory_id: Some((*id).to_string()),
                },
            )
            .await
            .expect("node");
        }
        for (i, (a, b, r)) in edges.iter().enumerate() {
            s.add_edge(
                ctx(),
                GraphEdge::new(format!("e{i}"), *a, *b, r.clone(), TENANT),
            )
            .await
            .expect("edge");
        }
        s
    }

    fn anchor(id: &str, score: f64) -> ScoredMemoryRef {
        ScoredMemoryRef {
            memory_id: id.to_string(),
            layer: Some(MemoryLayer::Project),
            score,
        }
    }

    fn retriever(graph: RetrievalGraph, tweak: impl FnOnce(&mut PprConfig)) -> GraphRetriever {
        // Generous timeout so a loaded CI machine does not trigger the fallback.
        let mut cfg = PprConfig {
            timeout_ms: 10_000,
            ..PprConfig::default()
        };
        tweak(&mut cfg);
        GraphRetriever::new(graph, cfg)
    }

    fn order(r: &GraphRerank) -> Vec<&str> {
        r.items.iter().map(|i| i.memory_id.as_str()).collect()
    }

    #[test]
    fn mode_parses_and_maps_config_default() {
        assert_eq!(
            "ppr".parse::<GraphRetrievalMode>().ok(),
            Some(GraphRetrievalMode::Ppr)
        );
        assert_eq!(
            "fixed_depth".parse::<GraphRetrievalMode>().ok(),
            Some(GraphRetrievalMode::FixedDepth)
        );
        assert!("bogus".parse::<GraphRetrievalMode>().is_err());
        assert_eq!(
            GraphRetrievalMode::from(GraphRetrievalDefaultMode::Off),
            GraphRetrievalMode::Off
        );
        assert_eq!(
            GraphRetrievalMode::default(),
            GraphRetrievalMode::AnchorIntersection
        );
        assert_eq!(
            "anchor_intersection".parse::<GraphRetrievalMode>().ok(),
            Some(GraphRetrievalMode::AnchorIntersection)
        );
        assert_eq!(
            GraphRetrievalMode::from(GraphRetrievalDefaultMode::AnchorIntersection),
            GraphRetrievalMode::AnchorIntersection
        );
    }

    #[tokio::test]
    async fn off_returns_anchors_unchanged() {
        let g = store(&["a", "b"], &[("a", "b", EdgeRelation::RelatedTo)]).await;
        let r = retriever(g, |_| {});
        let out = r
            .rerank(
                &ctx(),
                &[anchor("a", 0.9), anchor("z", 0.5)],
                5,
                GraphRetrievalMode::Off,
                TemporalFilter::current(),
            )
            .await
            .expect("rerank");
        assert_eq!(order(&out), vec!["a", "z"]);
        assert!(out.fallback.is_none());
    }

    #[tokio::test]
    async fn ppr_surfaces_a_two_hop_memory_that_is_not_a_vector_hit() {
        // gold is two hops from the only strong anchor and absent from the vector hits.
        let g = store(
            &["a", "b", "gold", "d"],
            &[
                ("a", "b", EdgeRelation::DependsOn),
                ("b", "gold", EdgeRelation::DependsOn),
            ],
        )
        .await;
        let r = retriever(g, |_| {});
        let anchors = [anchor("a", 0.9), anchor("d", 0.05)];
        let off = r
            .rerank(
                &ctx(),
                &anchors,
                3,
                GraphRetrievalMode::Off,
                TemporalFilter::current(),
            )
            .await
            .expect("off");
        assert!(!order(&off).contains(&"gold"));

        let out = r
            .rerank(
                &ctx(),
                &anchors,
                3,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("ppr");
        assert!(out.fallback.is_none());
        assert!(order(&out).contains(&"gold"), "got {:?}", order(&out));
        assert_eq!(order(&out)[0], "a");
        let gold = out
            .items
            .iter()
            .find(|i| i.memory_id == "gold")
            .expect("gold");
        assert!(gold.layer.is_none(), "graph-only memories carry no layer");
    }

    #[tokio::test]
    async fn superseded_memory_is_demoted_and_annotated() {
        let g = store(
            &["old", "new", "other"],
            &[("new", "old", EdgeRelation::Supersedes)],
        )
        .await;
        let anchors = [anchor("old", 0.9), anchor("other", 0.2)];
        let with_penalty = retriever(g.clone(), |c| c.superseded_penalty = 0.1)
            .rerank(
                &ctx(),
                &anchors,
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("penalised");
        let no_penalty = retriever(g, |c| c.superseded_penalty = 1.0)
            .rerank(
                &ctx(),
                &anchors,
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("plain");

        let score = |r: &GraphRerank, id: &str| {
            r.items
                .iter()
                .find(|i| i.memory_id == id)
                .map(|i| i.score)
                .unwrap_or(f64::NAN)
        };
        assert!(score(&with_penalty, "old") < score(&no_penalty, "old") * 0.2);
        assert_eq!(
            with_penalty
                .annotations
                .get("old")
                .map(|a| a.superseded_by.clone()),
            Some(vec!["new".to_string()])
        );
        let pos = |r: &GraphRerank, id: &str| order(r).iter().position(|x| *x == id);
        assert!(pos(&with_penalty, "new") < pos(&with_penalty, "old"));
    }

    #[tokio::test]
    async fn invalidated_supersedes_edge_no_longer_demotes_when_as_of_before() {
        let g = store(&["old", "new"], &[("new", "old", EdgeRelation::Supersedes)]).await;
        // Make the supersedes edge start in the future relative to the as-of query.
        let r = retriever(g, |_| {});
        let past = chrono::Utc::now() - chrono::Duration::days(3650);
        let out = r
            .rerank(
                &ctx(),
                &[anchor("old", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::as_of(past),
            )
            .await
            .expect("as_of");
        assert!(
            out.annotations
                .get("old")
                .is_none_or(|a| a.superseded_by.is_empty())
        );
    }

    #[tokio::test]
    async fn conflicts_are_annotated_both_ways_without_spreading_activation() {
        let g = store(&["a", "b"], &[("a", "b", EdgeRelation::ConflictsWith)]).await;
        let out = retriever(g, |_| {})
            .rerank(
                &ctx(),
                &[anchor("a", 0.9), anchor("b", 0.8)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("ppr");
        assert_eq!(out.annotations["a"].conflicts_with, vec!["b".to_string()]);
        assert_eq!(out.annotations["b"].conflicts_with, vec!["a".to_string()]);
        // Not penalised: scores follow vector order.
        assert_eq!(order(&out), vec!["a", "b"]);
    }

    #[tokio::test]
    async fn fixed_depth_ranks_by_hop_then_weight_and_stops_at_two_hops() {
        let g = store(
            &["a", "n1", "n2", "m1", "far"],
            &[
                ("a", "n1", EdgeRelation::RelatedTo),
                ("a", "n2", EdgeRelation::RelatedTo),
                ("n1", "m1", EdgeRelation::RelatedTo),
                ("m1", "far", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let out = retriever(g, |_| {})
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                10,
                GraphRetrievalMode::FixedDepth,
                TemporalFilter::current(),
            )
            .await
            .expect("fixed");
        assert_eq!(
            order(&out),
            vec!["a", "n1", "n2", "m1"],
            "3 hops away is excluded"
        );
        assert!(out.items.windows(2).all(|w| w[0].score >= w[1].score));
    }

    struct StubGraph {
        inner: Arc<DuckDbGraphStore>,
        delay: Duration,
        fail: bool,
    }

    #[async_trait]
    impl GraphStore for StubGraph {
        type Error = BoxErr;
        async fn add_node(&self, c: TenantContext, n: GraphNode) -> Result<(), BoxErr> {
            self.inner.add_node(c, n).await
        }
        async fn add_edge(&self, c: TenantContext, e: GraphEdge) -> Result<(), BoxErr> {
            self.inner.add_edge(c, e).await
        }
        async fn invalidate_edges(
            &self,
            c: TenantContext,
            i: EdgeInvalidation,
        ) -> Result<usize, BoxErr> {
            self.inner.invalidate_edges(c, i).await
        }
        async fn get_neighbors(
            &self,
            c: TenantContext,
            id: &str,
            at: TemporalFilter,
        ) -> Result<Vec<(GraphEdge, GraphNode)>, BoxErr> {
            self.inner.get_neighbors(c, id, at).await
        }
        async fn find_path(
            &self,
            c: TenantContext,
            s: &str,
            e: &str,
            d: usize,
            at: TemporalFilter,
        ) -> Result<Vec<GraphEdge>, BoxErr> {
            self.inner.find_path(c, s, e, d, at).await
        }
        async fn load_subgraph(
            &self,
            c: TenantContext,
            seeds: &[String],
            b: SubgraphBounds,
            at: TemporalFilter,
        ) -> Result<Subgraph, BoxErr> {
            tokio::time::sleep(self.delay).await;
            if self.fail {
                return Err(Box::new(UnsupportedOperation("load_subgraph")));
            }
            self.inner.load_subgraph(c, seeds, b, at).await
        }
        async fn search_nodes(
            &self,
            c: TenantContext,
            q: &str,
            l: usize,
        ) -> Result<Vec<GraphNode>, BoxErr> {
            self.inner.search_nodes(c, q, l).await
        }
        async fn soft_delete_nodes_by_source_memory_id(
            &self,
            c: TenantContext,
            id: &str,
        ) -> Result<usize, BoxErr> {
            GraphStore::soft_delete_nodes_by_source_memory_id(&*self.inner, c, id).await
        }
    }

    #[tokio::test]
    async fn timeout_returns_the_anchors_unchanged_with_a_fallback() {
        let inner = store(&["a", "b"], &[("a", "b", EdgeRelation::RelatedTo)]).await;
        let slow: RetrievalGraph = Arc::new(StubGraph {
            inner,
            delay: Duration::from_millis(500),
            fail: false,
        });
        let r = retriever(slow, |c| c.timeout_ms = 20);
        let anchors = [anchor("a", 0.9), anchor("z", 0.4)];
        let out = r
            .rerank(
                &ctx(),
                &anchors,
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("never errors");
        assert_eq!(out.fallback, Some(FallbackReason::Timeout));
        assert_eq!(order(&out), vec!["a", "z"]);
        assert_eq!(out.items[0].score, 0.9);
    }

    #[tokio::test]
    async fn graph_errors_and_missing_seeds_fall_back() {
        let inner = store(&["a"], &[]).await;
        let failing: RetrievalGraph = Arc::new(StubGraph {
            inner: inner.clone(),
            delay: Duration::ZERO,
            fail: true,
        });
        let out = retriever(failing, |_| {})
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("rerank");
        assert_eq!(out.fallback, Some(FallbackReason::GraphError));

        let out = retriever(inner, |_| {})
            .rerank(
                &ctx(),
                &[anchor("not-in-graph", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("rerank");
        assert_eq!(out.fallback, Some(FallbackReason::NoSeeds));
        assert_eq!(order(&out), vec!["not-in-graph"]);
    }

    #[tokio::test]
    async fn invalid_ppr_config_is_an_error_not_a_fallback() {
        let g = store(&["a"], &[]).await;
        let err = retriever(g, |c| c.damping = 5.0)
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect_err("invalid");
        assert!(matches!(err, GraphRetrievalError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn ranking_is_deterministic_and_tenant_scoped() {
        let g = store(
            &["a", "b", "c"],
            &[
                ("a", "b", EdgeRelation::RelatedTo),
                ("a", "c", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let r = retriever(g.clone(), |_| {});
        let run = || async {
            r.rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("ppr")
        };
        let (x, y) = (run().await, run().await);
        assert_eq!(x, y);

        // Another tenant sees none of these edges: its anchor has no graph.
        let other = TenantContext::new(
            TenantId::new("someone-else".to_string()).expect("tenant"),
            UserId::new("u".to_string()).expect("user"),
        );
        let out = r
            .rerank(
                &other,
                &[anchor("a", 0.9)],
                5,
                GraphRetrievalMode::Ppr,
                TemporalFilter::current(),
            )
            .await
            .expect("other tenant");
        assert!(out.fallback.is_some() || order(&out) == vec!["a"]);
    }

    const INTERSECT: GraphRetrievalMode = GraphRetrievalMode::AnchorIntersection;

    #[tokio::test]
    async fn intersection_surfaces_the_memory_reached_from_every_anchor() {
        // gold is two hops from both anchors; decoys hang off one anchor each.
        let g = store(
            &["s1", "s2", "m1", "m2", "gold", "d1", "d2"],
            &[
                ("s1", "m1", EdgeRelation::RelatedTo),
                ("m1", "gold", EdgeRelation::RelatedTo),
                ("s2", "m2", EdgeRelation::RelatedTo),
                ("m2", "gold", EdgeRelation::RelatedTo),
                ("s1", "d1", EdgeRelation::RelatedTo),
                ("s2", "d2", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let r = retriever(g, |c| c.max_hops = 2);
        let anchors = [anchor("s1", 0.9), anchor("s2", 0.8)];
        let off = r
            .rerank(
                &ctx(),
                &anchors,
                3,
                GraphRetrievalMode::Off,
                TemporalFilter::current(),
            )
            .await
            .expect("off");
        assert!(!order(&off).contains(&"gold"));

        let out = r
            .rerank(&ctx(), &anchors, 3, INTERSECT, TemporalFilter::current())
            .await
            .expect("intersection");
        assert!(out.fallback.is_none());
        assert!(order(&out).contains(&"gold"), "got {:?}", order(&out));
        let all = r
            .rerank(&ctx(), &anchors, 20, INTERSECT, TemporalFilter::current())
            .await
            .expect("all");
        for decoy in ["d1", "d2", "m1", "m2"] {
            assert!(
                !order(&all).contains(&decoy),
                "{decoy} is reached by one of two anchors and must not be eligible"
            );
        }
        let gold = out
            .items
            .iter()
            .find(|i| i.memory_id == "gold")
            .expect("gold");
        assert!(gold.layer.is_none());
    }

    #[tokio::test]
    async fn intersection_ranks_nodes_reached_by_more_anchors_first() {
        let g = store(
            &["a1", "a2", "a3", "x", "y", "z"],
            &[
                ("a1", "x", EdgeRelation::RelatedTo),
                ("a2", "x", EdgeRelation::RelatedTo),
                ("a3", "x", EdgeRelation::RelatedTo),
                ("a1", "y", EdgeRelation::RelatedTo),
                ("a2", "y", EdgeRelation::RelatedTo),
                ("a3", "z", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let out = retriever(g, |c| c.max_hops = 1)
            .rerank(
                &ctx(),
                &[anchor("a1", 0.1), anchor("a2", 0.1), anchor("a3", 0.1)],
                10,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("intersection");
        let o = order(&out);
        let pos = |id: &str| o.iter().position(|x| *x == id);
        assert!(
            pos("x") < pos("y"),
            "reached by 3 beats reached by 2: {o:?}"
        );
        assert!(pos("y").is_some());
        assert!(
            pos("z").is_none(),
            "reached by 1 of 3 anchors is not eligible"
        );
    }

    #[tokio::test]
    async fn intersection_with_one_anchor_ranks_by_distance() {
        let g = store(
            &["a", "n1", "n2", "n3", "far"],
            &[
                ("a", "n1", EdgeRelation::RelatedTo),
                ("n1", "n2", EdgeRelation::RelatedTo),
                ("n2", "n3", EdgeRelation::RelatedTo),
                ("n3", "far", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let out = retriever(g, |_| {})
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                10,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("single");
        assert_eq!(order(&out), vec!["a", "n1", "n2", "n3"], "max_hops = 3");
    }

    #[tokio::test]
    async fn intersection_demotes_and_annotates_superseded_memories() {
        let g = store(
            &["old", "new", "other"],
            &[("new", "old", EdgeRelation::Supersedes)],
        )
        .await;
        let out = retriever(g, |c| c.superseded_penalty = 0.1)
            .rerank(
                &ctx(),
                &[anchor("old", 0.9)],
                5,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("intersection");
        assert_eq!(order(&out), vec!["new", "old"]);
        assert_eq!(
            out.annotations["old"].superseded_by,
            vec!["new".to_string()]
        );
    }

    #[tokio::test]
    async fn intersection_is_deterministic() {
        let g = store(
            &["a", "b", "c", "d"],
            &[
                ("a", "c", EdgeRelation::RelatedTo),
                ("b", "c", EdgeRelation::RelatedTo),
                ("a", "d", EdgeRelation::RelatedTo),
                ("b", "d", EdgeRelation::RelatedTo),
            ],
        )
        .await;
        let r = retriever(g, |_| {});
        let run = || async {
            r.rerank(
                &ctx(),
                &[anchor("a", 0.5), anchor("b", 0.5)],
                10,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("intersection")
        };
        let (x, y) = (run().await, run().await);
        assert_eq!(x, y);
        assert_eq!(order(&x)[..2], ["c", "d"], "equal scores tie-break by id");
    }

    #[tokio::test]
    async fn intersection_timeout_and_errors_fall_back() {
        let inner = store(&["a", "b"], &[("a", "b", EdgeRelation::RelatedTo)]).await;
        let slow: RetrievalGraph = Arc::new(StubGraph {
            inner: inner.clone(),
            delay: Duration::from_millis(500),
            fail: false,
        });
        let out = retriever(slow, |c| c.timeout_ms = 20)
            .rerank(
                &ctx(),
                &[anchor("a", 0.9), anchor("z", 0.4)],
                5,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("never errors");
        assert_eq!(out.fallback, Some(FallbackReason::Timeout));
        assert_eq!(order(&out), vec!["a", "z"]);

        let failing: RetrievalGraph = Arc::new(StubGraph {
            inner,
            delay: Duration::ZERO,
            fail: true,
        });
        let out = retriever(failing, |_| {})
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                5,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("rerank");
        assert_eq!(out.fallback, Some(FallbackReason::GraphError));
    }

    #[tokio::test]
    async fn intersection_ignores_invalid_ppr_settings() {
        // damping only matters to PPR.
        let g = store(&["a"], &[]).await;
        let out = retriever(g, |c| c.damping = 5.0)
            .rerank(
                &ctx(),
                &[anchor("a", 0.9)],
                5,
                INTERSECT,
                TemporalFilter::current(),
            )
            .await
            .expect("not a ppr request");
        assert_eq!(order(&out), vec!["a"]);
    }
}
