//! Graph retrieval-quality eval harness.
//!
//! Fast tests: fixture determinism and metric correctness.
//! Full eval (no Docker, network or LLM; ~2k nodes / ~8k edges in-memory DuckDB):
//!
//! ```text
//! GRAPH_EVAL_JSON_PATH=/tmp/eval.json \
//!   cargo test -p storage --test graph_retrieval_eval -- --ignored --nocapture
//! ```

mod graph_eval;

use std::collections::HashSet;

use graph_eval::fixture::{Category, Fixture, bfs_distance};
use graph_eval::metrics::{
    QueryOutcome, percentile, precision_at_k, recall_at_k, reciprocal_rank, stale_hits_at_k,
    summarize,
};
use graph_eval::report::{RetrieverReport, to_json, to_markdown};
use graph_eval::retriever::{FindRelatedRetriever, PprRetriever, Retriever};
use graph_eval::runner;
use storage::graph::SubgraphBounds;
use storage::graph_ppr::PprParams;

const FIXTURE_SEED: u64 = 0x00AE_7E12_4A00_0001;

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

fn set(v: &[&str]) -> HashSet<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

/// FNV-1a over a canonical rendering of the first `n` nodes, edges and queries.
fn digest(g: &graph_eval::fixture::TenantGraph, nodes: usize, edges: usize, queries: usize) -> u64 {
    let mut text = String::new();
    for n in &g.nodes[..nodes] {
        text.push_str(&format!("N|{}|{}|{}\n", n.id, n.label, n.properties));
    }
    for e in &g.edges[..edges] {
        text.push_str(&format!(
            "E|{}|{}|{}|{}|{}\n",
            e.id, e.source_id, e.target_id, e.relation, e.properties
        ));
    }
    for q in &g.queries[..queries] {
        let mut rel: Vec<_> = q.relevant.iter().cloned().collect();
        let mut stale: Vec<_> = q.stale.iter().cloned().collect();
        rel.sort();
        stale.sort();
        text.push_str(&format!(
            "Q|{}|{}|{:?}|{:?}|{:?}\n",
            q.id,
            q.category.as_str(),
            q.seeds,
            rel,
            stale
        ));
    }
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Digests of the fixture as generated before the multi-anchor categories
/// existed (tenant A: first 2096 nodes, 7940 edges, 100 queries; tenant B whole).
/// The multi-anchor structures must only ever be appended.
#[test]
fn legacy_fixture_is_byte_identical() {
    let f = Fixture::generate(FIXTURE_SEED);
    assert_eq!(digest(&f.a, 2096, 7940, 100), 0x04ca_bb2e_980c_0317);
    assert_eq!(
        digest(&f.b, f.b.nodes.len(), f.b.edges.len(), f.b.queries.len()),
        0x12e9_c392_3726_aac5
    );
    assert_eq!(
        (f.b.nodes.len(), f.b.edges.len(), f.b.queries.len()),
        (430, 1288, 20)
    );
}

#[test]
fn fixture_is_deterministic() {
    let a = Fixture::generate(FIXTURE_SEED);
    let b = Fixture::generate(FIXTURE_SEED);
    assert_eq!(a, b);
    assert_ne!(a, Fixture::generate(FIXTURE_SEED + 1));
}

#[test]
fn fixture_shape_and_ground_truth() {
    let f = Fixture::generate(FIXTURE_SEED);
    assert!(
        (2300..=3500).contains(&f.a.nodes.len()),
        "nodes {}",
        f.a.nodes.len()
    );
    assert!(
        (8000..=10000).contains(&f.a.edges.len()),
        "edges {}",
        f.a.edges.len()
    );
    assert_eq!(f.a.queries.len(), 160);

    let a_ids = f.a.node_ids();
    assert_eq!(a_ids.len(), f.a.nodes.len(), "node ids unique");
    assert!(
        f.a.node_ids().is_disjoint(&f.b.node_ids()),
        "tenant ids must not collide"
    );
    for e in &f.a.edges {
        assert!(a_ids.contains(&e.source_id) && a_ids.contains(&e.target_id));
    }

    for q in f.a.queries.iter().filter(|q| q.seeds.len() == 1) {
        let want = match q.category {
            Category::TwoHop | Category::HubNoise => Some(2),
            Category::ThreeHop => Some(3),
            Category::FourHop => Some(4),
            Category::Superseded => Some(1),
            _ => unreachable!("multi-anchor queries have several seeds"),
        };
        for rel in &q.relevant {
            assert_eq!(
                bfs_distance(&f.a.edges, &q.seeds[0], rel),
                want,
                "planted distance for {}",
                q.id
            );
        }
        for stale in &q.stale {
            assert_eq!(bfs_distance(&f.a.edges, &q.seeds[0], stale), Some(1));
        }
    }

    let mut per_cat = std::collections::HashMap::new();
    for q in &f.a.queries {
        *per_cat.entry(q.category).or_insert(0) += 1;
    }
    assert!(Category::ALL.iter().all(|c| per_cat[c] == 20));

    // Hubs really are high degree.
    let mut deg = std::collections::HashMap::new();
    for e in &f.a.edges {
        *deg.entry(e.source_id.as_str()).or_insert(0usize) += 1;
        *deg.entry(e.target_id.as_str()).or_insert(0usize) += 1;
    }
    assert!(deg.values().filter(|d| **d >= 250).count() >= 6);
}

/// Independent ground-truth check for the multi-anchor categories: BFS from
/// every seed (hub nodes are not traversable and never answers) must put the
/// planted answer at exactly `seed_hops[i]` from seed i, and no other
/// non-seed node may lie within `seed_hops[i]` of every seed.
#[test]
fn multi_anchor_ground_truth_is_unique() {
    use graph_eval::fixture::bfs_distances_avoiding;
    let f = Fixture::generate(FIXTURE_SEED);
    let hubs: HashSet<String> =
        f.a.nodes
            .iter()
            .filter(|n| n.label == "Hub")
            .map(|n| n.id.clone())
            .collect();
    let mut per_cat = std::collections::HashMap::new();
    for q in f.a.queries.iter().filter(|q| q.seeds.len() > 1) {
        *per_cat.entry(q.category).or_insert(0usize) += 1;
        let want_seeds = if q.category == Category::MultiAnchor3 {
            3
        } else {
            2
        };
        assert_eq!(q.seeds.len(), want_seeds, "{}", q.id);
        assert_eq!(q.seed_hops.len(), want_seeds);
        assert_eq!(q.relevant.len(), 1);
        let dists: Vec<_> = q
            .seeds
            .iter()
            .map(|s| bfs_distances_avoiding(&f.a.edges, s, &hubs))
            .collect();
        let answer = q.relevant.iter().next().expect("answer");
        for (d, &hops) in dists.iter().zip(&q.seed_hops) {
            assert_eq!(d.get(answer), Some(&hops), "planted distance for {}", q.id);
        }
        if q.category == Category::MultiAnchor3 {
            let mut h = q.seed_hops.clone();
            h.sort_unstable();
            assert_eq!(h, vec![1, 2, 3], "mixed distances {}", q.id);
        } else {
            assert_eq!(q.seed_hops, vec![2, 2]);
        }
        let seeds: HashSet<&String> = q.seeds.iter().collect();
        let within_all: Vec<&String> =
            f.a.nodes
                .iter()
                .map(|n| &n.id)
                .filter(|id| !seeds.contains(id) && !hubs.contains(*id))
                .filter(|id| {
                    dists
                        .iter()
                        .zip(&q.seed_hops)
                        .all(|(d, &h)| d.get(*id).is_some_and(|x| *x <= h))
                })
                .collect();
        assert_eq!(within_all, vec![answer], "answer not unique for {}", q.id);
        if q.category == Category::MultiAnchorHub {
            // Every seed really touches one shared hub.
            let touched: Vec<HashSet<&String>> = q
                .seeds
                .iter()
                .map(|s| {
                    f.a.edges
                        .iter()
                        .filter(|e| &e.source_id == s && hubs.contains(&e.target_id))
                        .map(|e| &e.target_id)
                        .collect()
                })
                .collect();
            assert_eq!(touched[0].len(), 1);
            assert_eq!(touched[0], touched[1], "shared hub {}", q.id);
        }
        // Each seed has its own noise neighbours (4 bg nodes).
        for s in &q.seeds {
            let noise =
                f.a.edges
                    .iter()
                    .filter(|e| &e.source_id == s && e.properties["kind"] == "noise")
                    .count();
            assert_eq!(noise, 4, "{}", q.id);
        }
    }
    for c in [
        Category::MultiAnchor2,
        Category::MultiAnchor3,
        Category::MultiAnchorHub,
    ] {
        assert_eq!(per_cat[&c], 20);
    }
}

#[test]
fn superseded_facts_encode_recency() {
    let f = Fixture::generate(FIXTURE_SEED);
    let q =
        f.a.queries
            .iter()
            .find(|q| q.category == Category::Superseded)
            .expect("query");
    let seed = &q.seeds[0];
    let new = q.relevant.iter().next().expect("new");
    let old = q.stale.iter().next().expect("old");
    let edge_to = |t: &String| {
        f.a.edges
            .iter()
            .find(|e| &e.source_id == seed && &e.target_id == t && e.relation == "works_at")
            .expect("edge")
    };
    let (ne, oe) = (edge_to(new), edge_to(old));
    assert_eq!(oe.properties["fact_seq"], 1);
    assert_eq!(ne.properties["fact_seq"], 2);
    assert_eq!(ne.properties["supersedes"], oe.id.as_str());
}

#[test]
fn metrics_hand_computed() {
    let ranked = ids(&["a", "b", "c", "d", "e", "f"]);
    let rel = set(&["c", "f", "zz"]);
    // top5 has c only -> 1/3; top10 has c,f -> 2/3
    assert!((recall_at_k(&ranked, &rel, 5) - 1.0 / 3.0).abs() < 1e-12);
    assert!((recall_at_k(&ranked, &rel, 10) - 2.0 / 3.0).abs() < 1e-12);
    assert!((precision_at_k(&ranked, &rel, 10) - 0.2).abs() < 1e-12);
    assert!((precision_at_k(&ranked, &rel, 3) - 1.0 / 3.0).abs() < 1e-12);
    assert!((reciprocal_rank(&ranked, &rel) - 1.0 / 3.0).abs() < 1e-12);
    assert_eq!(reciprocal_rank(&ranked, &set(&["nope"])), 0.0);
    assert_eq!(recall_at_k(&ranked, &HashSet::new(), 5), 0.0);
    assert_eq!(stale_hits_at_k(&ranked, &set(&["b", "f"]), 5), 1);
    assert_eq!(stale_hits_at_k(&ranked, &set(&["b", "f"]), 10), 2);
}

#[test]
fn percentile_nearest_rank() {
    let s: Vec<u64> = (1..=10).collect();
    assert_eq!(percentile(&s, 50.0), 5);
    assert_eq!(percentile(&s, 95.0), 10);
    assert_eq!(percentile(&[7], 95.0), 7);
    assert_eq!(percentile(&[], 50.0), 0);
}

#[test]
fn aggregation_and_stale_rate_are_pooled() {
    let rel = set(&["r"]);
    let stale = set(&["s"]);
    // q1: relevant at rank 1, 2 results, no stale. q2: stale at rank 1 of 2 results, relevant missing.
    let o1 = QueryOutcome::score(Category::Superseded, &ids(&["r", "x"]), &rel, &stale, 100);
    let o2 = QueryOutcome::score(Category::Superseded, &ids(&["s", "y"]), &rel, &stale, 300);
    let o3 = QueryOutcome::score(Category::TwoHop, &ids(&["y"]), &rel, &stale, 50);
    let (per, overall) = summarize(&[o1, o2, o3]);
    let sup = &per[&Category::Superseded];
    assert_eq!(sup.queries, 2);
    assert!((sup.recall5 - 0.5).abs() < 1e-12);
    assert!((sup.mrr - 0.5).abs() < 1e-12);
    assert!((sup.stale_hit_rate - 0.25).abs() < 1e-12);
    assert_eq!(sup.p50_us, 100);
    assert_eq!(sup.p95_us, 300);
    assert_eq!(per[&Category::FourHop].queries, 0);
    assert_eq!(overall.queries, 3);
    assert!((overall.stale_hit_rate - 0.2).abs() < 1e-12);
}

/// Smoke test on a hand-sized graph: the baseline ranks by hop and stays in-tenant.
#[tokio::test]
async fn baseline_retriever_ranks_by_hop_on_tiny_graph() {
    use graph_eval::fixture::{FxEdge, FxNode, TenantGraph};
    let node = |id: &str| FxNode {
        id: id.into(),
        label: "N".into(),
        properties: serde_json::json!({}),
    };
    let edge = |i: &str, s: &str, t: &str| FxEdge {
        id: i.into(),
        source_id: s.into(),
        target_id: t.into(),
        relation: "r".into(),
        properties: serde_json::json!({}),
    };
    let g = TenantGraph {
        tenant_id: "tiny-a".into(),
        nodes: vec![node("s"), node("z1"), node("a2"), node("m3")],
        edges: vec![
            edge("e1", "s", "z1"),
            edge("e2", "z1", "a2"),
            edge("e3", "a2", "m3"),
        ],
        queries: vec![],
    };
    let store = runner::new_store().expect("store");
    runner::load_tenant(&store, &g).await.expect("load");
    let r = FindRelatedRetriever {
        store: store.clone(),
        ctx: runner::ctx("tiny-a").expect("ctx"),
        hops: 2,
    };
    let out = r.retrieve(&ids(&["s"]), 10).expect("retrieve");
    assert_eq!(out, ids(&["z1", "a2"]));
    let r3 = FindRelatedRetriever {
        store,
        ctx: runner::ctx("tiny-a").expect("ctx"),
        hops: 3,
    };
    assert_eq!(
        r3.retrieve(&ids(&["s"]), 2).expect("retrieve"),
        ids(&["z1", "a2"])
    );
}

/// Multi-seed baseline: nodes reached by more seeds rank first, then smaller
/// summed hop distance, then id. Single-seed behaviour is covered above.
#[tokio::test]
async fn baseline_multi_seed_ranks_by_coverage_then_distance() {
    use graph_eval::fixture::{FxEdge, FxNode, TenantGraph};
    let node = |id: &str| FxNode {
        id: id.into(),
        label: "N".into(),
        properties: serde_json::json!({}),
    };
    let edge = |i: &str, s: &str, t: &str| FxEdge {
        id: i.into(),
        source_id: s.into(),
        target_id: t.into(),
        relation: "r".into(),
        properties: serde_json::json!({}),
    };
    // s1 - n1 - both - n2 - s2 ; s1 - solo1 ; s2 - near (near also hangs off n2)
    let g = TenantGraph {
        tenant_id: "tiny-multi".into(),
        nodes: ["s1", "s2", "n1", "n2", "both", "solo1", "near"]
            .iter()
            .map(|i| node(i))
            .collect(),
        edges: vec![
            edge("e1", "s1", "n1"),
            edge("e2", "n1", "both"),
            edge("e3", "both", "n2"),
            edge("e4", "n2", "s2"),
            edge("e5", "s1", "solo1"),
            edge("e6", "s2", "near"),
        ],
        queries: vec![],
    };
    let store = runner::new_store().expect("store");
    runner::load_tenant(&store, &g).await.expect("load");
    let r = FindRelatedRetriever {
        store,
        ctx: runner::ctx("tiny-multi").expect("ctx"),
        hops: 2,
    };
    // both: 2+2 seeds=2; n1: s1@1,s2@3(out of depth) -> 1 seed; n2: 1 seed (s2@1,
    // s1@3 out of depth). Covered-by-two comes first; then single-seed nodes by
    // summed distance (dist 1) then id.
    let out = r.retrieve(&ids(&["s1", "s2"]), 10).expect("retrieve");
    assert_eq!(out, ids(&["both", "n1", "n2", "near", "solo1"]));
}

/// Full eval. Prints a markdown table; writes JSON to `$GRAPH_EVAL_JSON_PATH` if set.
#[tokio::test]
#[ignore = "full eval: loads ~2k nodes / ~8k edges and runs ~160 queries per retriever arm"]
async fn run_full_eval() {
    let fixture = Fixture::generate(FIXTURE_SEED);
    let store = runner::new_store().expect("store");
    runner::load_tenant(&store, &fixture.a)
        .await
        .expect("load A");
    runner::load_tenant(&store, &fixture.b)
        .await
        .expect("load B");

    let mut reports = Vec::new();
    for hops in [1usize, 2, 3] {
        let r = FindRelatedRetriever {
            store: store.clone(),
            ctx: runner::ctx(&fixture.a.tenant_id).expect("ctx"),
            hops,
        };
        let res = runner::run(&r, &fixture.a);
        reports.push(RetrieverReport {
            name: r.name(),
            outcomes: res.outcomes,
            cross_tenant_hits: res.cross_tenant_hits,
            errors: res.errors,
        });
    }

    // PPR (D12). The first arm uses the design defaults; the others vary
    // damping and max_hops within the D12 ranges and are reported as such.
    let ppr_arms = [(0.5, 3u8), (0.5, 4u8), (0.85, 3u8), (0.85, 4u8)];
    let ppr = |store: &std::sync::Arc<storage::graph_duckdb::DuckDbGraphStore>,
               damping: f64,
               hops: u8,
               ctx_tenant: &str| PprRetriever {
        store: store.clone(),
        ctx: runner::ctx(ctx_tenant).expect("ctx"),
        bounds: SubgraphBounds {
            max_hops: hops,
            ..SubgraphBounds::default()
        },
        params: PprParams {
            damping,
            ..PprParams::default()
        },
    };
    for (damping, hops) in ppr_arms {
        let r = ppr(&store, damping, hops, &fixture.a.tenant_id);
        let res = runner::run(&r, &fixture.a);
        reports.push(RetrieverReport {
            name: r.name(),
            outcomes: res.outcomes,
            cross_tenant_hits: res.cross_tenant_hits,
            errors: res.errors,
        });
    }

    // Separate, clearly labelled arm: the loader converts the fixture's
    // `supersedes` annotations into `invalidate_edges` (what the linker does),
    // on a second store. Not used for the gate comparison above.
    let store_inv = runner::new_store().expect("store");
    runner::load_tenant(&store_inv, &fixture.a)
        .await
        .expect("load A");
    let invalidated = runner::invalidate_superseded(&store_inv, &fixture.a)
        .await
        .expect("invalidate");
    {
        let r = ppr(&store_inv, 0.5, 3, &fixture.a.tenant_id);
        let res = runner::run(&r, &fixture.a);
        reports.push(RetrieverReport {
            name: format!("{} [supersedes->invalidate_edges]", r.name()),
            outcomes: res.outcomes,
            cross_tenant_hits: res.cross_tenant_hits,
            errors: res.errors,
        });
    }
    let fr_inv = FindRelatedRetriever {
        store: store_inv.clone(),
        ctx: runner::ctx(&fixture.a.tenant_id).expect("ctx"),
        hops: 2,
    };
    let res = runner::run(&fr_inv, &fixture.a);
    reports.push(RetrieverReport {
        name: format!("{} [supersedes->invalidate_edges]", fr_inv.name()),
        outcomes: res.outcomes,
        cross_tenant_hits: res.cross_tenant_hits,
        errors: res.errors,
    });

    // PPR must stay inside the tenant too.
    let ppr_b = ppr(&store, 0.5, 3, &fixture.b.tenant_id);
    let ppr_b_res = runner::run(&ppr_b, &fixture.b);
    let ppr_cross = runner::run(&ppr(&store, 0.5, 3, &fixture.a.tenant_id), &fixture.b);

    // Tenant B queried through tenant B's context must stay inside B.
    let rb = FindRelatedRetriever {
        store: store.clone(),
        ctx: runner::ctx(&fixture.b.tenant_id).expect("ctx"),
        hops: 2,
    };
    let b_res = runner::run(&rb, &fixture.b);
    // Tenant A's context asked about tenant B's seeds must return nothing.
    let ra = FindRelatedRetriever {
        store: store.clone(),
        ctx: runner::ctx(&fixture.a.tenant_id).expect("ctx"),
        hops: 2,
    };
    let cross = runner::run(&ra, &fixture.b);
    let probe = runner::probe_id_collision().await.expect("probe");

    let notes = serde_json::json!({
        "fixture_seed": FIXTURE_SEED,
        "nodes_a": fixture.a.nodes.len(),
        "edges_a": fixture.a.edges.len(),
        "nodes_b": fixture.b.nodes.len(),
        "edges_b": fixture.b.edges.len(),
        "tenant_b_self_leaks": b_res.cross_tenant_hits,
        "tenant_a_ctx_on_b_seeds_returned_ids": cross.cross_tenant_hits
            + cross.outcomes.iter().map(|o| o.returned10).sum::<usize>(),
        "id_collision_probe": probe,
        "edges_invalidated_in_supersedes_arm": invalidated,
        "ppr_tenant_b_self_leaks": ppr_b_res.cross_tenant_hits,
        "ppr_tenant_a_ctx_on_b_seeds_returned_ids": ppr_cross.cross_tenant_hits
            + ppr_cross.outcomes.iter().map(|o| o.returned10).sum::<usize>(),
    });

    let md = to_markdown(&reports);
    println!("{md}");
    println!("{}", serde_json::to_string_pretty(&notes).expect("notes"));
    if let Ok(path) = std::env::var("GRAPH_EVAL_JSON_PATH") {
        let json = to_json(&reports, notes);
        std::fs::write(&path, serde_json::to_string_pretty(&json).expect("json"))
            .expect("write json");
        std::fs::write(path.replace(".json", ".md"), &md).expect("write md");
    }
    assert!(
        reports
            .iter()
            .all(|r| r.cross_tenant_hits == 0 && r.errors == 0)
    );
    assert_eq!(b_res.cross_tenant_hits, 0);
    assert_eq!(ppr_b_res.cross_tenant_hits, 0);
    assert_eq!(
        ppr_cross
            .outcomes
            .iter()
            .map(|o| o.returned10)
            .sum::<usize>(),
        0
    );
}

/// The PPR retriever ranks by proximity on the tiny graph and stays in-tenant.
#[tokio::test]
async fn ppr_retriever_ranks_by_proximity_on_tiny_graph() {
    use graph_eval::fixture::{FxEdge, FxNode, TenantGraph};
    let node = |id: &str| FxNode {
        id: id.into(),
        label: "N".into(),
        properties: serde_json::json!({}),
    };
    let edge = |i: &str, s: &str, t: &str| FxEdge {
        id: i.into(),
        source_id: s.into(),
        target_id: t.into(),
        relation: "related_to".into(),
        properties: serde_json::json!({}),
    };
    let g = TenantGraph {
        tenant_id: "tiny-ppr".into(),
        nodes: vec![node("s"), node("z1"), node("a2"), node("m3")],
        edges: vec![
            edge("e1", "s", "z1"),
            edge("e2", "z1", "a2"),
            edge("e3", "a2", "m3"),
        ],
        queries: vec![],
    };
    let store = runner::new_store().expect("store");
    runner::load_tenant(&store, &g).await.expect("load");
    let r = PprRetriever {
        store: store.clone(),
        ctx: runner::ctx("tiny-ppr").expect("ctx"),
        bounds: SubgraphBounds::default(),
        params: PprParams::default(),
    };
    assert_eq!(
        r.retrieve(&ids(&["s"]), 10).expect("retrieve"),
        ids(&["z1", "a2", "m3"])
    );
    let other = PprRetriever {
        store,
        ctx: runner::ctx("tiny-other").expect("ctx"),
        bounds: SubgraphBounds::default(),
        params: PprParams::default(),
    };
    assert!(
        other
            .retrieve(&ids(&["s"]), 10)
            .expect("retrieve")
            .is_empty()
    );
}
