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
        (1900..=2300).contains(&f.a.nodes.len()),
        "nodes {}",
        f.a.nodes.len()
    );
    assert!(
        (7000..=9000).contains(&f.a.edges.len()),
        "edges {}",
        f.a.edges.len()
    );
    assert_eq!(f.a.queries.len(), 100);

    let a_ids = f.a.node_ids();
    assert_eq!(a_ids.len(), f.a.nodes.len(), "node ids unique");
    assert!(
        f.a.node_ids().is_disjoint(&f.b.node_ids()),
        "tenant ids must not collide"
    );
    for e in &f.a.edges {
        assert!(a_ids.contains(&e.source_id) && a_ids.contains(&e.target_id));
    }

    for q in &f.a.queries {
        let want = match q.category {
            Category::TwoHop | Category::HubNoise => Some(2),
            Category::ThreeHop => Some(3),
            Category::FourHop => Some(4),
            Category::Superseded => Some(1),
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

/// Full eval. Prints a markdown table; writes JSON to `$GRAPH_EVAL_JSON_PATH` if set.
#[tokio::test]
#[ignore = "full eval: loads ~2k nodes / ~8k edges and runs 300 retrievals"]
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
    for (damping, hops) in [(0.5, 3u8)] {
        let r = ppr(&store_inv, damping, hops, &fixture.a.tenant_id);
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
