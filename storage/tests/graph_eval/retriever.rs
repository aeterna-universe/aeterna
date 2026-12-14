//! The retriever abstraction and the `find_related` baseline.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use storage::graph::{SubgraphBounds, TemporalFilter};
use storage::graph_ppr::{PprParams, personalized_pagerank};

use mk_core::types::TenantContext;
use storage::graph_duckdb::DuckDbGraphStore;

/// A ranked retriever over a graph. Kept deliberately small so PPR and other
/// strategies can be dropped in; metrics code never sees anything else.
pub trait Retriever {
    fn name(&self) -> String;

    /// Return at most `k` node ids ranked best-first. Seeds are excluded.
    fn retrieve(&self, seeds: &[String], k: usize) -> Result<Vec<String>, String>;
}

/// Baseline: `DuckDbGraphStore::find_related` at a fixed hop depth.
///
/// `find_related` returns unranked `(edge, node)` rows and does not expose the
/// recursion depth, so hop distance is recovered by a multi-source BFS over the
/// returned edges (which always include a shortest path to every returned
/// node). Deterministic ranking:
///
/// 1. hop distance ascending;
/// 2. best weight of an edge reaching the node from hop - 1, descending
///    (all weights are 1.0 today: the `GraphStore` trait cannot set weight);
/// 3. node id ascending (content-blind but stable).
///
/// Multi-seed adaptation (two or more seeds): `find_related` is run once per
/// seed (the store API is single-source), hop distances are recovered per seed
/// as above, then every non-seed candidate is ranked by
/// (number of seeds that reached it, descending;
///  sum of its hop distances over those seeds, ascending;
///  node id ascending).
/// This is the natural "intersect the neighbourhoods" use of the baseline, so
/// a node reached by every anchor outranks any node reached by fewer. The
/// single-seed behaviour is the original ranking above, unchanged. Latency
/// includes all per-seed calls.
pub struct FindRelatedRetriever {
    pub store: Arc<DuckDbGraphStore>,
    pub ctx: TenantContext,
    pub hops: usize,
}

impl Retriever for FindRelatedRetriever {
    fn name(&self) -> String {
        format!("find_related(depth={})", self.hops)
    }

    fn retrieve(&self, seeds: &[String], k: usize) -> Result<Vec<String>, String> {
        if seeds.len() > 1 {
            return self.retrieve_multi(seeds, k);
        }
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        // adjacency: node -> [(neighbour, weight)]
        let mut adj: HashMap<String, Vec<(String, f64)>> = HashMap::new();
        let mut candidates: HashSet<String> = HashSet::new();
        for seed in seeds {
            let rows = self
                .store
                .find_related(self.ctx.clone(), seed, self.hops, TemporalFilter::current())
                .map_err(|e| e.to_string())?;
            for (edge, node) in rows {
                adj.entry(edge.source_id.clone())
                    .or_default()
                    .push((edge.target_id.clone(), edge.weight));
                adj.entry(edge.target_id.clone())
                    .or_default()
                    .push((edge.source_id.clone(), edge.weight));
                candidates.insert(node.id);
            }
        }

        let mut dist: HashMap<&str, usize> = seeds.iter().map(|s| (s.as_str(), 0)).collect();
        let mut queue: VecDeque<&str> = seeds.iter().map(String::as_str).collect();
        while let Some(cur) = queue.pop_front() {
            let d = dist[cur];
            if d >= self.hops {
                continue;
            }
            for (n, _) in adj.get(cur).map(Vec::as_slice).unwrap_or(&[]) {
                if !dist.contains_key(n.as_str()) {
                    dist.insert(n.as_str(), d + 1);
                    queue.push_back(n.as_str());
                }
            }
        }

        let mut ranked: Vec<(usize, f64, &str)> = candidates
            .iter()
            .filter(|id| !seed_set.contains(id.as_str()))
            .filter_map(|id| {
                let d = *dist.get(id.as_str())?;
                let best_w = adj
                    .get(id.as_str())
                    .into_iter()
                    .flatten()
                    .filter(|(n, _)| dist.get(n.as_str()).is_some_and(|nd| *nd + 1 == d))
                    .map(|(_, w)| *w)
                    .fold(f64::NEG_INFINITY, f64::max);
                Some((d, best_w, id.as_str()))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| a.2.cmp(b.2))
        });
        Ok(ranked
            .into_iter()
            .take(k)
            .map(|(_, _, id)| id.to_string())
            .collect())
    }
}

impl FindRelatedRetriever {
    /// Per-seed hop distances (BFS over the rows `find_related` returned).
    fn seed_distances(&self, seed: &str) -> Result<HashMap<String, usize>, String> {
        let rows = self
            .store
            .find_related(self.ctx.clone(), seed, self.hops, TemporalFilter::current())
            .map_err(|e| e.to_string())?;
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for (edge, _) in &rows {
            adj.entry(&edge.source_id)
                .or_default()
                .push(&edge.target_id);
            adj.entry(&edge.target_id)
                .or_default()
                .push(&edge.source_id);
        }
        let mut dist: HashMap<&str, usize> = HashMap::from([(seed, 0)]);
        let mut queue = VecDeque::from([seed]);
        while let Some(cur) = queue.pop_front() {
            let d = dist[cur];
            if d >= self.hops {
                continue;
            }
            for &n in adj.get(cur).map(Vec::as_slice).unwrap_or(&[]) {
                if !dist.contains_key(n) {
                    dist.insert(n, d + 1);
                    queue.push_back(n);
                }
            }
        }
        // Only nodes `find_related` actually returned count as reached.
        let returned: HashSet<&str> = rows.iter().map(|(_, n)| n.id.as_str()).collect();
        Ok(dist
            .into_iter()
            .filter(|(id, _)| returned.contains(id))
            .map(|(id, d)| (id.to_string(), d))
            .collect())
    }

    fn retrieve_multi(&self, seeds: &[String], k: usize) -> Result<Vec<String>, String> {
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        // node -> (seeds that reached it, summed hop distance)
        let mut agg: HashMap<String, (usize, usize)> = HashMap::new();
        for seed in seeds {
            for (id, d) in self.seed_distances(seed)? {
                if seed_set.contains(id.as_str()) {
                    continue;
                }
                let e = agg.entry(id).or_insert((0, 0));
                e.0 += 1;
                e.1 += d;
            }
        }
        let mut ranked: Vec<(usize, usize, String)> =
            agg.into_iter().map(|(id, (c, s))| (c, s, id)).collect();
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        Ok(ranked.into_iter().take(k).map(|(_, _, id)| id).collect())
    }
}

/// Personalized PageRank (design D12): `load_subgraph` around the seeds with
/// the current-validity filter, then `personalized_pagerank` seeded uniformly
/// from the query seeds. Ranking: score descending, node id ascending; seeds
/// and zero-score nodes are excluded.
pub struct PprRetriever {
    pub store: Arc<DuckDbGraphStore>,
    pub ctx: TenantContext,
    pub bounds: SubgraphBounds,
    pub params: PprParams,
}

impl Retriever for PprRetriever {
    fn name(&self) -> String {
        format!(
            "ppr(damping={}, max_hops={}, max_nodes={}, max_edges={}, iters={})",
            self.params.damping,
            self.bounds.max_hops,
            self.bounds.max_nodes,
            self.bounds.max_edges,
            self.params.max_iterations
        )
    }

    fn retrieve(&self, seeds: &[String], k: usize) -> Result<Vec<String>, String> {
        let g = self
            .store
            .load_subgraph_sync(&self.ctx, seeds, self.bounds, TemporalFilter::current())
            .map_err(|e| e.to_string())?;
        let seed_idx: Vec<(u32, f64)> = seeds
            .iter()
            .filter_map(|s| g.index_of(s).map(|i| (i, 1.0)))
            .collect();
        if seed_idx.is_empty() {
            return Ok(Vec::new());
        }
        let r = personalized_pagerank(&g, &seed_idx, &self.params).map_err(|e| e.to_string())?;
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        let mut ranked: Vec<(f64, &str)> = g
            .node_ids
            .iter()
            .zip(r.scores.iter())
            .filter(|(id, score)| !seed_set.contains(id.as_str()) && **score > 0.0)
            .map(|(id, score)| (*score, id.as_str()))
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        Ok(ranked
            .into_iter()
            .take(k)
            .map(|(_, id)| id.to_string())
            .collect())
    }
}
