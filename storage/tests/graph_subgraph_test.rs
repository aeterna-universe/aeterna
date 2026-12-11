//! Task 3.3/3.4: bounded subgraph loading and PPR metrics.

use chrono::{Duration, Utc};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use mk_core::types::{TenantContext, TenantId, UserId};
use serde_json::json;
use storage::graph::{
    EdgeInvalidation, EdgeRelation, GraphEdge, GraphNode, GraphStore, Subgraph, SubgraphBounds,
    TemporalFilter,
};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore, GraphError};
use storage::graph_ppr::{PprParams, personalized_pagerank};

fn ctx(t: &str) -> TenantContext {
    TenantContext::new(
        TenantId::new(t.to_string()).unwrap(),
        UserId::new("u".to_string()).unwrap(),
    )
}

fn store() -> DuckDbGraphStore {
    DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap()
}

async fn add_nodes(s: &DuckDbGraphStore, t: &str, ids: &[&str]) {
    for id in ids {
        s.add_node(
            ctx(t),
            GraphNode {
                id: (*id).to_string(),
                label: (*id).to_string(),
                properties: json!({}),
                tenant_id: t.to_string(),
                memory_id: None,
            },
        )
        .await
        .unwrap();
    }
}

async fn add_edge(
    store: &DuckDbGraphStore,
    tenant: &str,
    id: &str,
    from: &str,
    to: &str,
    weight: f64,
) {
    let mut edge = GraphEdge::new(id, from, to, EdgeRelation::RelatedTo, tenant);
    edge.weight = weight;
    edge.valid_from = Some(Utc::now() - Duration::days(30));
    store.add_edge(ctx(tenant), edge).await.unwrap();
}

fn bounds(max_hops: u8, max_nodes: usize, max_edges: usize) -> SubgraphBounds {
    SubgraphBounds {
        max_hops,
        max_nodes,
        max_edges,
    }
}

fn load(s: &DuckDbGraphStore, t: &str, seeds: &[&str], b: SubgraphBounds) -> Subgraph {
    let seeds: Vec<String> = seeds.iter().map(|x| (*x).to_string()).collect();
    s.load_subgraph_sync(&ctx(t), &seeds, b, TemporalFilter::current())
        .unwrap()
}

/// Star: seed `s` linked to `n01..n10` with weight = index / 10.
async fn star(t: &str) -> DuckDbGraphStore {
    let s = store();
    add_nodes(&s, t, &["s"]).await;
    for i in 1..=10 {
        let id = format!("n{i:02}");
        add_nodes(&s, t, &[id.as_str()]).await;
        add_edge(&s, t, &format!("e{i:02}"), "s", &id, f64::from(i) / 10.0).await;
    }
    s
}

#[tokio::test]
async fn node_bound_admits_heaviest_neighbours_and_flags_truncation() {
    let t = "sub-star";
    let s = star(t).await;
    let g = load(&s, t, &["s"], bounds(1, 4, 100));
    assert_eq!(g.node_ids, vec!["n08", "n09", "n10", "s"]);
    assert_eq!(g.edges.len(), 3);
    assert!(g.truncated);

    let full = load(&s, t, &["s"], bounds(1, 11, 100));
    assert_eq!(full.node_ids.len(), 11);
    assert_eq!(full.edges.len(), 10);
    assert!(!full.truncated);
}

#[tokio::test]
async fn edge_bound_is_exact_and_keeps_heaviest_edges() {
    let t = "sub-edges";
    let s = star(t).await;
    let g = load(&s, t, &["s"], bounds(1, 100, 2));
    assert_eq!(g.edges.len(), 2);
    assert!(g.truncated);
    let weights: Vec<f64> = g.edges.iter().map(|e| e.weight).collect();
    assert!(
        weights.contains(&1.0) && weights.contains(&0.9),
        "{weights:?}"
    );
}

#[tokio::test]
async fn hop_bound_limits_depth() {
    let t = "sub-chain";
    let s = store();
    add_nodes(&s, t, &["a", "b", "c", "d", "e"]).await;
    for (id, x, y) in [
        ("ab", "a", "b"),
        ("bc", "b", "c"),
        ("cd", "c", "d"),
        ("de", "d", "e"),
    ] {
        add_edge(&s, t, id, x, y, 1.0).await;
    }
    let g = load(&s, t, &["a"], bounds(2, 100, 100));
    assert_eq!(g.node_ids, vec!["a", "b", "c"]);
    assert_eq!(g.edges.len(), 2);
    assert!(!g.truncated);
    // Seeds that are not live nodes are ignored.
    assert!(
        load(&s, t, &["missing"], bounds(2, 100, 100))
            .node_ids
            .is_empty()
    );
}

#[tokio::test]
async fn temporal_filter_and_zero_weight_are_applied() {
    let t = "sub-temporal";
    let s = store();
    add_nodes(&s, t, &["a", "b", "c", "z"]).await;
    add_edge(&s, t, "ab", "a", "b", 1.0).await;
    add_edge(&s, t, "ac", "a", "c", 1.0).await;
    add_edge(&s, t, "az", "a", "z", 0.0).await;
    let cut = Utc::now() - Duration::days(1);
    s.invalidate_edges(
        ctx(t),
        EdgeInvalidation {
            edge_ids: vec!["ac".into()],
            invalid_at: cut,
            invalidated_by: None,
        },
    )
    .await
    .unwrap();

    let now = load(&s, t, &["a"], bounds(2, 100, 100));
    assert_eq!(now.node_ids, vec!["a", "b"]);

    let before = s
        .load_subgraph_sync(
            &ctx(t),
            &["a".to_string()],
            bounds(2, 100, 100),
            TemporalFilter::as_of(cut - Duration::days(1)),
        )
        .unwrap();
    assert_eq!(before.node_ids, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn another_tenants_edges_are_never_loaded() {
    let s = store();
    add_nodes(&s, "tenant-a", &["a1", "a2"]).await;
    add_nodes(&s, "tenant-b", &["b1", "b2"]).await;
    add_edge(&s, "tenant-a", "ea", "a1", "a2", 1.0).await;
    add_edge(&s, "tenant-b", "eb", "b1", "b2", 1.0).await;
    {
        // Rows that no API path can create, written directly: an edge of
        // tenant B touching A's node, and one of A pointing at B's node.
        let handle = s.db_handle();
        let conn = handle.lock();
        conn.execute_batch(
            "INSERT INTO memory_edges (id, source_id, target_id, relation, properties, tenant_id) \
             VALUES ('x1', 'a1', 'b1', 'related_to', '{}', 'tenant-b'), \
                    ('x2', 'a1', 'b2', 'related_to', '{}', 'tenant-a')",
        )
        .unwrap();
    }
    let g = load(&s, "tenant-a", &["a1", "b1"], bounds(3, 100, 100));
    assert_eq!(g.node_ids, vec!["a1", "a2"]);
    assert_eq!(g.edges.len(), 1);
}

#[tokio::test]
async fn results_are_identical_across_runs_and_insertion_orders() {
    let t = "sub-det";
    let ids: Vec<String> = (0..30).map(|i| format!("n{i:02}")).collect();
    let edges: Vec<(String, usize, usize, f64)> = (0..60)
        .map(|i| {
            (
                format!("e{i:02}"),
                i % 30,
                (i * 7 + 3) % 30,
                0.1 + (i % 5) as f64 * 0.2,
            )
        })
        .filter(|(_, a, b, _)| a != b)
        .collect();
    let build = |reverse: bool| {
        let ids = ids.clone();
        let mut edges = edges.clone();
        async move {
            let s = store();
            let mut nodes: Vec<&str> = ids.iter().map(String::as_str).collect();
            if reverse {
                nodes.reverse();
                edges.reverse();
            }
            add_nodes(&s, t, &nodes).await;
            for (id, a, b, w) in &edges {
                add_edge(&s, t, id, &ids[*a], &ids[*b], *w).await;
            }
            s
        }
    };
    let s1 = build(false).await;
    let s2 = build(true).await;
    let b = bounds(3, 12, 20);
    let g1 = load(&s1, t, &["n00", "n05"], b);
    let g2 = load(&s1, t, &["n05", "n00"], b);
    let g3 = load(&s2, t, &["n00", "n05"], b);
    assert_eq!(g1, g2);
    assert_eq!(g1, g3);
    assert!(g1.node_ids.len() <= 12 && g1.edges.len() <= 20);
}

#[tokio::test]
async fn bounds_above_ceilings_are_rejected() {
    let s = store();
    for b in [
        bounds(5, 10, 10),
        bounds(3, 20_001, 10),
        bounds(3, 10, 200_001),
    ] {
        let err = s
            .load_subgraph_sync(&ctx("t"), &["a".to_string()], b, TemporalFilter::current())
            .unwrap_err();
        assert!(matches!(err, GraphError::InvalidBounds(_)), "{err:?}");
    }
}

#[tokio::test]
async fn trait_load_then_ppr_ranks_by_proximity_and_records_metrics() {
    let tenant = "sub-ppr";
    let st = store();
    add_nodes(&st, tenant, &["a", "b", "c"]).await;
    add_edge(&st, tenant, "ab", "a", "b", 1.0).await;
    add_edge(&st, tenant, "bc", "b", "c", 1.0).await;

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let g = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        let g = GraphStore::load_subgraph(
            &st,
            ctx(tenant),
            &["a".to_string()],
            SubgraphBounds::default(),
            TemporalFilter::current(),
        )
        .await
        .unwrap();
        let seed = g.index_of("a").unwrap();
        let ranks = personalized_pagerank(&g, &[(seed, 1.0)], &PprParams::default()).unwrap();
        let score = |id: &str| ranks.scores[g.index_of(id).unwrap() as usize];
        assert!(score("a") > score("b") && score("b") > score("c"));
        g
    };
    assert_eq!(g.node_ids.len(), 3);

    let names: Vec<(String, DebugValue)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(k, _, _, v)| (k.key().name().to_string(), v))
        .collect();
    for metric in [
        "graph_ppr_latency_ms",
        "graph_ppr_subgraph_nodes",
        "graph_ppr_subgraph_edges",
        "graph_ppr_iterations",
    ] {
        assert!(
            names.iter().any(|(n, _)| n == metric),
            "{metric} missing from {:?}",
            names.iter().map(|(n, _)| n).collect::<Vec<_>>()
        );
    }
}
