//! Owner scope (design D5) on memory-graph reads.
//!
//! A memory node carries its memory's layer and owner ids
//! (`properties.layer`, `properties.owner`). A caller sees a memory node only
//! when it may see the memory, an edge only when it sees both endpoints, and
//! a path only when it sees every node on it. A hidden node behaves exactly
//! like a node that does not exist.

use chrono::{Duration, Utc};
use mk_core::types::{MemoryScope, TenantContext, TenantId, UserId};
use serde_json::json;
use storage::graph::{
    EdgeRelation, GraphEdge, GraphNode, GraphStore, SubgraphBounds, TemporalFilter,
};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};

const TENANT: &str = "tenant-a";

fn ctx(user: &str, project: Option<&str>) -> TenantContext {
    let mut c = TenantContext::new(
        TenantId::new(TENANT.to_string()).expect("tenant"),
        UserId::new(user.to_string()).expect("user"),
    );
    c.scope.project_id = project.map(str::to_string);
    c
}

fn system() -> TenantContext {
    let mut c = ctx("system", None);
    c.scope = MemoryScope::all_owners();
    c
}

fn memory_node(id: &str, layer: &str, owner: serde_json::Value) -> GraphNode {
    GraphNode {
        id: id.to_string(),
        label: "memory".to_string(),
        properties: json!({"layer": layer, "content_hash": format!("hash-{id}"), "owner": owner}),
        tenant_id: TENANT.to_string(),
        memory_id: Some(id.to_string()),
    }
}

async fn edge(s: &DuckDbGraphStore, id: &str, from: &str, to: &str) {
    let mut e = GraphEdge::new(id, from, to, EdgeRelation::RelatedTo, TENANT);
    e.valid_from = Some(Utc::now() - Duration::days(1));
    e.properties = json!({"rationale": format!("why {from} relates to {to}")});
    s.add_edge(system(), e).await.expect("edge");
}

/// `a` and `c` are project-x memories, `b` a project-y memory, `u` user-b's
/// private memory, `t` a tenant memory, `legacy` a project memory written
/// before owner stamping. Edges: a->b->c (only through b), a->t, t->u,
/// a->legacy.
async fn seeded() -> DuckDbGraphStore {
    let s = DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store");
    let px = json!({"user_id": "user-a", "project_id": "px", "team_id": "t1", "org_id": "o1"});
    let py = json!({"user_id": "user-b", "project_id": "py", "team_id": "t1", "org_id": "o1"});
    for node in [
        memory_node("a", "Project", px.clone()),
        memory_node("b", "Project", py),
        memory_node("c", "Project", px),
        memory_node("u", "User", json!({"user_id": "user-b"})),
        memory_node("t", "Tenant", json!({"user_id": "user-b"})),
        GraphNode {
            properties: json!({"layer": "Project", "content_hash": "hash-legacy"}),
            ..memory_node("legacy", "Project", json!({}))
        },
    ] {
        s.add_node(system(), node).await.expect("node");
    }
    edge(&s, "ab", "a", "b").await;
    edge(&s, "bc", "b", "c").await;
    edge(&s, "at", "a", "t").await;
    edge(&s, "tu", "t", "u").await;
    edge(&s, "al", "a", "legacy").await;
    s
}

fn ids(nodes: &[GraphNode]) -> Vec<String> {
    let mut v: Vec<String> = nodes.iter().map(|n| n.id.clone()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn search_returns_only_nodes_of_visible_memories() {
    let s = seeded().await;
    let found = s
        .search_nodes(ctx("user-a", Some("px")), "hash", 50)
        .await
        .expect("search");
    assert_eq!(ids(&found), ["a", "c", "t"]);
    let found = s
        .search_nodes(ctx("user-b", None), "hash", 50)
        .await
        .expect("search");
    assert_eq!(ids(&found), ["t", "u"], "no project: no project node");
    let all = s.search_nodes(system(), "hash", 50).await.expect("search");
    assert_eq!(all.len(), 6, "system jobs see every owner");
}

#[tokio::test]
async fn neighbours_hide_invisible_nodes_and_their_edges() {
    let s = seeded().await;
    let at = TemporalFilter::current();
    let a = s
        .get_neighbors(ctx("user-a", Some("px")), "a", at)
        .await
        .expect("neighbours");
    let seen: Vec<&str> = a.iter().map(|(_, n)| n.id.as_str()).collect();
    assert_eq!(seen, ["t"], "b (project y) and legacy are hidden");
    // From a visible node, the hidden neighbour's edge is not returned.
    let t = s
        .get_neighbors(ctx("user-a", Some("px")), "t", at)
        .await
        .expect("neighbours");
    assert!(t.iter().all(|(e, n)| n.id != "u" && e.id != "tu"), "{t:?}");
    // A hidden start node is indistinguishable from an unknown one.
    for start in ["b", "u", "no-such-node"] {
        let got = s
            .get_neighbors(ctx("user-a", Some("px")), start, at)
            .await
            .expect("neighbours of a hidden node are not an error");
        assert!(got.is_empty(), "{start}: {got:?}");
    }
}

#[tokio::test]
async fn paths_never_cross_a_hidden_node() {
    let s = seeded().await;
    let at = TemporalFilter::current();
    let px = ctx("user-a", Some("px"));
    let through_b = s
        .find_path(px.clone(), "a", "c", 5, at)
        .await
        .expect("path");
    assert!(
        through_b.is_empty(),
        "a->b->c goes through project y: {through_b:?}"
    );
    let all = s.find_path(system(), "a", "c", 5, at).await.expect("path");
    assert_eq!(all.len(), 2);
    let visible = s
        .find_path(px.clone(), "a", "t", 5, at)
        .await
        .expect("path");
    assert_eq!(visible.len(), 1);
    // A hidden or unknown end gives the same answer as no path.
    for end in ["u", "b", "no-such-node"] {
        let got = s
            .find_path(px.clone(), "a", end, 5, at)
            .await
            .expect("no error for a hidden end");
        assert!(got.is_empty(), "{end}");
    }
}

#[tokio::test]
async fn subgraphs_admit_only_visible_nodes() {
    let s = seeded().await;
    let bounds = SubgraphBounds {
        max_hops: 3,
        max_nodes: 50,
        max_edges: 50,
    };
    let sub = s
        .load_subgraph(
            ctx("user-a", Some("px")),
            &["a".to_string(), "b".to_string()],
            bounds,
            TemporalFilter::current(),
        )
        .await
        .expect("subgraph");
    assert_eq!(sub.node_ids, ["a", "t"]);
    assert_eq!(sub.edges.len(), 1);
}

#[tokio::test]
async fn nodes_without_a_source_memory_are_not_owner_scoped() {
    let s = DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("store");
    for id in ["x", "y"] {
        s.add_node(
            system(),
            GraphNode {
                id: id.to_string(),
                label: "entity".to_string(),
                properties: json!({}),
                tenant_id: TENANT.to_string(),
                memory_id: None,
            },
        )
        .await
        .expect("node");
    }
    edge(&s, "xy", "x", "y").await;
    let got = s
        .get_neighbors(ctx("user-a", None), "x", TemporalFilter::current())
        .await
        .expect("neighbours");
    assert_eq!(got.len(), 1);
}
