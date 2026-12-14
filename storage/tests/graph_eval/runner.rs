//! Loads a fixture into an in-memory DuckDB store and runs retrievers.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;
use storage::graph::TemporalFilter;

use mk_core::types::{TenantContext, TenantId, UserId};
use serde_json::json;
use storage::graph::{GraphEdge, GraphNode, GraphStore};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};

use super::fixture::TenantGraph;
use super::metrics::QueryOutcome;
use super::retriever::Retriever;

/// Cutoff handed to every retriever; the largest metric cutoff.
pub const RETRIEVE_K: usize = 20;

pub fn new_store() -> Result<Arc<DuckDbGraphStore>, String> {
    let config = DuckDbGraphConfig {
        path: ":memory:".to_string(),
        ..Default::default()
    };
    DuckDbGraphStore::new(config)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

pub fn ctx(tenant: &str) -> Result<TenantContext, String> {
    let tenant_id = TenantId::from_str(tenant).map_err(|e| format!("{e:?}"))?;
    let user_id = UserId::from_str("eval-user").map_err(|e| format!("{e:?}"))?;
    Ok(TenantContext::new(tenant_id, user_id))
}

pub async fn load_tenant(store: &DuckDbGraphStore, graph: &TenantGraph) -> Result<(), String> {
    let c = ctx(&graph.tenant_id)?;
    for n in &graph.nodes {
        store
            .add_node(
                c.clone(),
                GraphNode {
                    id: n.id.clone(),
                    label: n.label.clone(),
                    properties: n.properties.clone(),
                    tenant_id: graph.tenant_id.clone(),
                    memory_id: None,
                },
            )
            .await
            .map_err(|e| format!("add_node {}: {e}", n.id))?;
    }
    for e in &graph.edges {
        store
            .add_edge(
                c.clone(),
                GraphEdge {
                    properties: e.properties.clone(),
                    ..GraphEdge::new(
                        e.id.clone(),
                        e.source_id.clone(),
                        e.target_id.clone(),
                        e.relation.clone().to_lowercase().parse().unwrap(),
                        graph.tenant_id.clone(),
                    )
                },
            )
            .await
            .map_err(|e2| format!("add_edge {}: {e2}", e.id))?;
    }
    Ok(())
}

/// Separate eval arm, not the default loader: turn the fixture's
/// `properties.supersedes = <old edge id>` annotations into
/// `invalidate_edges(old, invalidated_by = new edge id)`, i.e. what the
/// write-time linker is specified to do. Returns the number of invalidated edges.
pub async fn invalidate_superseded(
    store: &DuckDbGraphStore,
    graph: &TenantGraph,
) -> Result<usize, String> {
    use storage::graph::EdgeInvalidation;
    let c = ctx(&graph.tenant_id)?;
    let at = chrono::Utc::now();
    let mut total = 0;
    for e in &graph.edges {
        let Some(old) = e.properties.get("supersedes").and_then(|v| v.as_str()) else {
            continue;
        };
        total += store
            .invalidate_edges(
                c.clone(),
                EdgeInvalidation {
                    edge_ids: vec![old.to_string()],
                    invalid_at: at,
                    invalidated_by: Some(e.id.clone()),
                },
            )
            .await
            .map_err(|err| format!("invalidate {old}: {err}"))?;
    }
    Ok(total)
}

pub struct RunResult {
    pub outcomes: Vec<QueryOutcome>,
    /// Returned ids that are not nodes of the queried tenant.
    pub cross_tenant_hits: usize,
    pub errors: usize,
}

pub fn run(retriever: &dyn Retriever, graph: &TenantGraph) -> RunResult {
    let own = graph.node_ids();
    let mut outcomes = Vec::new();
    let mut cross = 0;
    let mut errors = 0;
    for q in &graph.queries {
        let start = Instant::now();
        let result = retriever.retrieve(&q.seeds, RETRIEVE_K);
        let latency_us = start.elapsed().as_micros() as u64;
        let ranked = result.unwrap_or_else(|_| {
            errors += 1;
            Vec::new()
        });
        cross += ranked.iter().filter(|id| !own.contains(*id)).count();
        outcomes.push(QueryOutcome::score(
            q.category,
            &ranked,
            &q.relevant,
            &q.stale,
            latency_us,
        ));
    }
    RunResult {
        outcomes,
        cross_tenant_hits: cross,
        errors,
    }
}

/// Probe what happens when a second tenant reuses a node id. Node ids are a
/// global primary key in `memory_nodes`, so true overlapping ids cannot be
/// represented; this records the observed behaviour for the report.
pub async fn probe_id_collision() -> Result<Vec<String>, String> {
    let store = new_store()?;
    let (a, b) = (ctx("probe-a")?, ctx("probe-b")?);
    let node = |id: &str, label: &str, t: &str| GraphNode {
        id: id.to_string(),
        label: label.to_string(),
        properties: json!({}),
        tenant_id: t.to_string(),
        memory_id: None,
    };
    let mut notes = Vec::new();
    store
        .add_node(a.clone(), node("shared", "OriginalLabel", "probe-a"))
        .await
        .map_err(|e| e.to_string())?;
    store
        .add_node(a.clone(), node("a-leaf", "Leaf", "probe-a"))
        .await
        .map_err(|e| e.to_string())?;
    store
        .add_edge(
            a.clone(),
            GraphEdge::new("a-e1", "a-leaf", "shared", "r".parse().unwrap(), "probe-a"),
        )
        .await
        .map_err(|e| e.to_string())?;

    let b_add = store
        .add_node(b.clone(), node("shared", "HijackedLabel", "probe-b"))
        .await;
    notes.push(format!(
        "tenant B add_node with A's id: {}",
        if b_add.is_ok() {
            "accepted (upsert)"
        } else {
            "rejected"
        }
    ));

    let seen: HashSet<String> = store
        .find_related(a.clone(), "a-leaf", 1, TemporalFilter::current())
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(_, n)| n.label)
        .collect();
    notes.push(format!("tenant A now sees label(s) for its node: {seen:?}"));

    store
        .add_node(b.clone(), node("b-leaf", "Leaf", "probe-b"))
        .await
        .map_err(|e| e.to_string())?;
    let b_edge = store
        .add_edge(
            b.clone(),
            GraphEdge::new("b-e1", "b-leaf", "shared", "r".parse().unwrap(), "probe-b"),
        )
        .await;
    notes.push(format!(
        "tenant B edge to the shared id: {}",
        if b_edge.is_ok() {
            "accepted"
        } else {
            "rejected (node belongs to other tenant)"
        }
    ));
    Ok(notes)
}
