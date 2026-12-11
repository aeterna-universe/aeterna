use crate::tools::Tool;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use storage::tool_graph::{EdgeDirection, ToolGraphEdge, ToolGraphStore, edge_id};

/// The store the graph tools read and write: shared by every replica in a
/// server ([`storage::tool_graph::PgToolGraphStore`]).
pub type GraphStoreHandle = Arc<dyn ToolGraphStore>;

/// Deepest traversal a tool performs, whatever `max_depth` asks for (the
/// schemas' maximum). Each level is one store query.
const MAX_TRAVERSAL_DEPTH: usize = 10;

/// Most nodes a traversal or path search visits before it stops.
const MAX_VISITED_NODES: usize = 10_000;

fn edge_json(edge: &ToolGraphEdge) -> Value {
    json!({
        "edge_id": edge.id,
        "source_id": edge.source_id,
        "target_id": edge.target_id,
        "edge_type": edge.edge_type,
        "properties": edge.properties,
        "confidence": edge.confidence
    })
}

/// The tenant a graph tool acts in: the caller's, as the server resolved it
/// ([`crate::tools::caller_context`], or the `tenantContext` the dispatcher
/// injects). A `tenant_id` argument is never read.
fn graph_tenant(params: &Value) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let payload = params
        .get("tenantContext")
        .or_else(|| params.get("tenant_context"))
        .and_then(|v| serde_json::from_value::<mk_core::types::TenantContext>(v.clone()).ok());
    crate::tools::caller_context(payload)
        .map(|ctx| ctx.tenant_id.as_str().to_string())
        .ok_or_else(|| "graph tools need the caller's tenant context".into())
}

/// A storage failure, logged in full and reported without its details.
fn storage_failure<E: std::fmt::Display>(err: E) -> Box<dyn std::error::Error + Send + Sync> {
    tracing::error!(error = %err, "graph tool storage failure");
    "graph query failed".into()
}

#[derive(Clone)]
pub struct GraphLinkTool {
    store: GraphStoreHandle,
}

impl GraphLinkTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphLinkTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Developer
    }

    fn name(&self) -> &str {
        "graph_link"
    }

    fn description(&self) -> &str {
        "Create or replace an edge between two nodes in the knowledge graph."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "source_id": {
                    "type": "string",
                    "description": "Source node identifier"
                },
                "target_id": {
                    "type": "string",
                    "description": "Target node identifier"
                },
                "edge_type": {
                    "type": "string",
                    "description": "Type of relationship (e.g. implements, violates, related_to)"
                },
                "confidence": {
                    "type": "number",
                    "description": "Confidence score (0.0 to 1.0, default: 1.0)",
                    "minimum": 0.0,
                    "maximum": 1.0
                },
                "properties": {
                    "type": "object",
                    "description": "Optional JSON properties for the edge"
                }
            },
            "required": ["source_id", "target_id", "edge_type"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let source_id = params["source_id"]
            .as_str()
            .ok_or("source_id is required")?
            .to_string();
        let target_id = params["target_id"]
            .as_str()
            .ok_or("target_id is required")?
            .to_string();
        let edge_type = params["edge_type"]
            .as_str()
            .ok_or("edge_type is required")?
            .to_string();
        let confidence = params["confidence"].as_f64().unwrap_or(1.0);
        let properties = params.get("properties").cloned().unwrap_or(json!({}));
        let tenant_id = graph_tenant(&params)?;

        let id = edge_id(&tenant_id, &edge_type, &source_id, &target_id);
        self.store
            .upsert_edge(
                &tenant_id,
                ToolGraphEdge {
                    id: id.clone(),
                    source_id,
                    target_id,
                    edge_type,
                    properties,
                    confidence,
                },
            )
            .await
            .map_err(storage_failure)?;

        Ok(json!({
            "success": true,
            "edge_id": id
        }))
    }
}

#[derive(Clone)]
pub struct GraphUnlinkTool {
    store: GraphStoreHandle,
}

impl GraphUnlinkTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphUnlinkTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Developer
    }

    fn name(&self) -> &str {
        "graph_unlink"
    }

    fn description(&self) -> &str {
        "Remove an edge from the knowledge graph by edge ID or by source/target pair."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "edge_id": {
                    "type": "string",
                    "description": "Specific edge ID to remove"
                },
                "source_id": {
                    "type": "string",
                    "description": "Source node ID (used with target_id)"
                },
                "target_id": {
                    "type": "string",
                    "description": "Target node ID (used with source_id)"
                }
            }
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let edge_id = params["edge_id"].as_str();
        let source_id = params["source_id"].as_str();
        let target_id = params["target_id"].as_str();
        let tenant_id = graph_tenant(&params)?;

        let removed = if let Some(edge_id) = edge_id {
            self.store.delete_edge(&tenant_id, edge_id).await
        } else if let (Some(source_id), Some(target_id)) = (source_id, target_id) {
            self.store
                .delete_edges_between(&tenant_id, source_id, target_id)
                .await
        } else {
            return Err("edge_id or source_id+target_id required".into());
        }
        .map_err(storage_failure)?;

        Ok(json!({
            "success": true,
            "removed": removed
        }))
    }
}

#[derive(Clone)]
pub struct GraphTraverseTool {
    store: GraphStoreHandle,
}

impl GraphTraverseTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphTraverseTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_traverse"
    }

    fn description(&self) -> &str {
        "Traverse the knowledge graph from a starting node using BFS, \
         optionally filtering by edge types and direction."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Starting node identifier"
                },
                "edge_types": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional edge type filter"
                },
                "direction": {
                    "type": "string",
                    "enum": ["outgoing", "incoming", "both"],
                    "description": "Traversal direction (default: both)"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum BFS depth (default: 3)",
                    "minimum": 1,
                    "maximum": 10
                }
            },
            "required": ["node_id"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let node_id = params["node_id"]
            .as_str()
            .ok_or("node_id is required")?
            .to_string();
        let edge_types: Option<Vec<String>> = params
            .get("edge_types")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let direction = match params["direction"].as_str().unwrap_or("both") {
            "outgoing" => Some(EdgeDirection::Outgoing),
            "incoming" => Some(EdgeDirection::Incoming),
            "both" => Some(EdgeDirection::Both),
            _ => None,
        };
        let max_depth =
            (params["max_depth"].as_u64().unwrap_or(3) as usize).min(MAX_TRAVERSAL_DEPTH);
        let tenant_id = graph_tenant(&params)?;

        let mut visited: HashSet<String> = HashSet::from([node_id.clone()]);
        let mut frontier: Vec<String> = vec![node_id];
        let mut nodes: Vec<Value> = Vec::new();
        let mut edges: Vec<Value> = Vec::new();

        // Breadth first, one store query per level.
        for depth in 0..max_depth {
            let Some(direction) = direction else { break };
            if frontier.is_empty() || visited.len() >= MAX_VISITED_NODES {
                break;
            }
            let level = self
                .store
                .edges_of(&tenant_id, &frontier, direction, edge_types.as_deref())
                .await
                .map_err(storage_failure)?;
            let mut next: Vec<String> = Vec::new();
            for current in &frontier {
                for edge in &level {
                    let outgoing =
                        direction != EdgeDirection::Incoming && edge.source_id == *current;
                    let incoming =
                        direction != EdgeDirection::Outgoing && edge.target_id == *current;
                    if !outgoing && !incoming {
                        continue;
                    }
                    edges.push(edge_json(edge));
                    let neighbor = if edge.source_id == *current {
                        &edge.target_id
                    } else {
                        &edge.source_id
                    };
                    if visited.insert(neighbor.clone()) {
                        nodes.push(json!({ "node_id": neighbor, "depth": depth + 1 }));
                        next.push(neighbor.clone());
                    }
                }
            }
            frontier = next;
        }

        Ok(json!({
            "success": true,
            "nodes": nodes,
            "edges": edges
        }))
    }
}

#[derive(Clone)]
pub struct GraphFindPathTool {
    store: GraphStoreHandle,
}

impl GraphFindPathTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphFindPathTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_find_path"
    }

    fn description(&self) -> &str {
        "Find the shortest path between two nodes in the knowledge graph using BFS."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "start_id": {
                    "type": "string",
                    "description": "Starting node identifier"
                },
                "end_id": {
                    "type": "string",
                    "description": "Target node identifier"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum search depth (default: 5)",
                    "minimum": 1,
                    "maximum": 20
                }
            },
            "required": ["start_id", "end_id"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let start_id = params["start_id"]
            .as_str()
            .ok_or("start_id is required")?
            .to_string();
        let end_id = params["end_id"]
            .as_str()
            .ok_or("end_id is required")?
            .to_string();
        let max_depth =
            (params["max_depth"].as_u64().unwrap_or(5) as usize).min(MAX_TRAVERSAL_DEPTH);
        let tenant_id = graph_tenant(&params)?;

        let mut visited: HashSet<String> = HashSet::from([start_id.clone()]);
        let mut parent: HashMap<String, String> = HashMap::new();
        let mut frontier: Vec<String> = vec![start_id.clone()];
        let mut found = start_id == end_id;

        // Breadth first over undirected edges, one store query per level.
        for _ in 0..max_depth {
            if found || frontier.is_empty() || visited.len() >= MAX_VISITED_NODES {
                break;
            }
            let level = self
                .store
                .edges_of(&tenant_id, &frontier, EdgeDirection::Both, None)
                .await
                .map_err(storage_failure)?;
            let mut next: Vec<String> = Vec::new();
            for current in &frontier {
                for edge in &level {
                    let neighbor = if edge.source_id == *current {
                        &edge.target_id
                    } else if edge.target_id == *current {
                        &edge.source_id
                    } else {
                        continue;
                    };
                    if visited.insert(neighbor.clone()) {
                        parent.insert(neighbor.clone(), current.clone());
                        next.push(neighbor.clone());
                    }
                }
            }
            found = visited.contains(&end_id);
            frontier = next;
        }

        if !found {
            return Ok(json!({
                "success": true,
                "path": [],
                "length": 0
            }));
        }
        let mut path = vec![end_id.clone()];
        let mut current = end_id;
        while current != start_id {
            let Some(previous) = parent.get(&current) else {
                break;
            };
            path.push(previous.clone());
            current = previous.clone();
        }
        path.reverse();
        let length = path.len();
        Ok(json!({
            "success": true,
            "path": path,
            "length": length
        }))
    }
}

#[derive(Clone)]
pub struct GraphViolationsTool {
    store: GraphStoreHandle,
}

impl GraphViolationsTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphViolationsTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_violations"
    }

    fn description(&self) -> &str {
        "Find all violation edges in the knowledge graph, optionally filtered by node type."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "node_type": {
                    "type": "string",
                    "description": "Optional filter by source node type"
                }
            }
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let tenant_id = graph_tenant(&params)?;

        let violations: Vec<Value> = self
            .store
            .edges_of_type(&tenant_id, "violates")
            .await
            .map_err(storage_failure)?
            .iter()
            .map(|edge| {
                json!({
                    "edge_id": edge.id,
                    "source_id": edge.source_id,
                    "target_id": edge.target_id,
                    "properties": edge.properties,
                    "confidence": edge.confidence
                })
            })
            .collect();

        Ok(json!({
            "success": true,
            "violations": violations
        }))
    }
}

#[derive(Clone)]
pub struct GraphImplementationsTool {
    store: GraphStoreHandle,
}

impl GraphImplementationsTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphImplementationsTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_implementations"
    }

    fn description(&self) -> &str {
        "Find all nodes that implement a given knowledge item via 'implements' edges."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "knowledge_id": {
                    "type": "string",
                    "description": "Knowledge node identifier to find implementations for"
                }
            },
            "required": ["knowledge_id"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let knowledge_id = params["knowledge_id"]
            .as_str()
            .ok_or("knowledge_id is required")?
            .to_string();
        let tenant_id = graph_tenant(&params)?;

        let implementations: Vec<Value> = self
            .store
            .edges_of(
                &tenant_id,
                &[knowledge_id],
                EdgeDirection::Incoming,
                Some(&["implements".to_string()]),
            )
            .await
            .map_err(storage_failure)?
            .iter()
            .map(|edge| json!({ "edge_id": edge.id, "node_id": edge.source_id }))
            .collect();

        Ok(json!({
            "success": true,
            "implementations": implementations
        }))
    }
}

#[derive(Clone)]
pub struct GraphContextTool {
    store: GraphStoreHandle,
}

impl GraphContextTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphContextTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_context"
    }

    fn description(&self) -> &str {
        "Get the knowledge graph context for a given file path, including \
         the file node and all related edges."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "File path to look up in the graph"
                }
            },
            "required": ["file_path"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let file_path = params["file_path"]
            .as_str()
            .ok_or("file_path is required")?
            .to_string();
        let tenant_id = graph_tenant(&params)?;

        let node = self
            .store
            .find_node(&tenant_id, "code_file", &file_path)
            .await
            .map_err(storage_failure)?;
        let related: Vec<Value> = match &node {
            Some(node) => self
                .store
                .edges_of(
                    &tenant_id,
                    std::slice::from_ref(&node.id),
                    EdgeDirection::Both,
                    None,
                )
                .await
                .map_err(storage_failure)?
                .iter()
                .map(edge_json)
                .collect(),
            None => Vec::new(),
        };
        let file_node = node.map(|node| {
            json!({
                "id": node.id,
                "node_type": node.node_type,
                "label": node.label,
                "properties": node.properties
            })
        });

        Ok(json!({
            "success": true,
            "file_node": file_node,
            "related": related
        }))
    }
}

#[derive(Clone)]
pub struct GraphRelatedTool {
    store: GraphStoreHandle,
}

impl GraphRelatedTool {
    pub fn new(store: GraphStoreHandle) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for GraphRelatedTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "graph_related"
    }

    fn description(&self) -> &str {
        "Find nodes related to a given node via 'related_to' edges, \
         filtered by confidence threshold."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Node identifier to find related nodes for"
                },
                "threshold": {
                    "type": "number",
                    "description": "Minimum confidence threshold (default: 0.85)",
                    "minimum": 0.0,
                    "maximum": 1.0
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results (default: 10)",
                    "minimum": 1,
                    "maximum": 100
                }
            },
            "required": ["node_id"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let node_id = params["node_id"]
            .as_str()
            .ok_or("node_id is required")?
            .to_string();
        let threshold = params["threshold"].as_f64().unwrap_or(0.85);
        let max_results = params["max_results"].as_u64().unwrap_or(10) as usize;
        let tenant_id = graph_tenant(&params)?;

        let mut edges = self
            .store
            .edges_of(
                &tenant_id,
                &[node_id],
                EdgeDirection::Outgoing,
                Some(&["related_to".to_string()]),
            )
            .await
            .map_err(storage_failure)?;
        edges.retain(|edge| edge.confidence >= threshold);
        edges.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
        let related: Vec<Value> = edges
            .iter()
            .take(max_results)
            .map(|edge| json!({ "node_id": edge.target_id, "score": edge.confidence }))
            .collect();

        Ok(json!({
            "success": true,
            "related": related
        }))
    }
}

#[cfg(test)]
mod tests {
    /// A serialised caller context of tenant `tenant`, as the dispatcher
    /// injects it.
    fn tctx(tenant: &str) -> Value {
        serde_json::to_value(mk_core::types::TenantContext::new(
            mk_core::types::TenantId::new(tenant.to_string()).expect("tenant"),
            mk_core::types::UserId::new("u".to_string()).expect("user"),
        ))
        .expect("context")
    }

    #[tokio::test]
    async fn a_tenant_id_argument_is_ignored() {
        let db = test_db();
        GraphLinkTool::new(db.clone())
            .call(json!({
                "source_id": "a", "target_id": "b", "edge_type": "depends_on",
                "tenantContext": tctx("victim")
            }))
            .await
            .unwrap();
        let result = GraphTraverseTool::new(db)
            .call(json!({
                "node_id": "a", "tenant_id": "victim",
                "tenantContext": tctx("attacker")
            }))
            .await
            .unwrap();
        assert!(
            !result.to_string().contains("\"b\""),
            "the attacker reached the victim's edge: {result}"
        );
    }

    /// A store whose every operation fails.
    struct FailingStore;

    fn failure<T>() -> Result<T, storage::tool_graph::ToolGraphError> {
        Err(storage::tool_graph::ToolGraphError::MissingTenant)
    }

    #[async_trait]
    impl ToolGraphStore for FailingStore {
        async fn upsert_edge(
            &self,
            _: &str,
            _: ToolGraphEdge,
        ) -> Result<(), storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn delete_edge(
            &self,
            _: &str,
            _: &str,
        ) -> Result<u64, storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn delete_edges_between(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<u64, storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn edges_of(
            &self,
            _: &str,
            _: &[String],
            _: EdgeDirection,
            _: Option<&[String]>,
        ) -> Result<Vec<ToolGraphEdge>, storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn edges_of_type(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<ToolGraphEdge>, storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn upsert_node(
            &self,
            _: &str,
            _: storage::tool_graph::ToolGraphNode,
        ) -> Result<(), storage::tool_graph::ToolGraphError> {
            failure()
        }
        async fn find_node(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<storage::tool_graph::ToolGraphNode>, storage::tool_graph::ToolGraphError>
        {
            failure()
        }
        async fn purge_tenant(&self, _: &str) -> Result<u64, storage::tool_graph::ToolGraphError> {
            failure()
        }
    }

    #[tokio::test]
    async fn storage_errors_are_not_passed_through() {
        let err = GraphViolationsTool::new(Arc::new(FailingStore))
            .call(json!({ "tenantContext": tctx("t") }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "graph query failed");
    }

    use super::*;

    fn test_db() -> GraphStoreHandle {
        Arc::new(storage::tool_graph::InMemoryToolGraphStore::new())
    }

    #[test]
    fn test_graph_link_tool_name() {
        let db = test_db();
        let tool = GraphLinkTool::new(db);
        assert_eq!(tool.name(), "graph_link");
        assert!(!tool.description().is_empty());
        let schema = tool.input_schema();
        assert_eq!(schema["type"], "object");
    }

    #[test]
    fn test_graph_unlink_tool_name() {
        let db = test_db();
        let tool = GraphUnlinkTool::new(db);
        assert_eq!(tool.name(), "graph_unlink");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_traverse_tool_name() {
        let db = test_db();
        let tool = GraphTraverseTool::new(db);
        assert_eq!(tool.name(), "graph_traverse");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_find_path_tool_name() {
        let db = test_db();
        let tool = GraphFindPathTool::new(db);
        assert_eq!(tool.name(), "graph_find_path");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_violations_tool_name() {
        let db = test_db();
        let tool = GraphViolationsTool::new(db);
        assert_eq!(tool.name(), "graph_violations");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_implementations_tool_name() {
        let db = test_db();
        let tool = GraphImplementationsTool::new(db);
        assert_eq!(tool.name(), "graph_implementations");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_context_tool_name() {
        let db = test_db();
        let tool = GraphContextTool::new(db);
        assert_eq!(tool.name(), "graph_context");
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn test_graph_related_tool_name() {
        let db = test_db();
        let tool = GraphRelatedTool::new(db);
        assert_eq!(tool.name(), "graph_related");
        assert!(!tool.description().is_empty());
    }

    /// The multi-replica rule: each replica has its own tool instances; an
    /// edge linked through one replica's `graph_link` is traversed through
    /// another replica's `graph_traverse`, and a tenant reads only its own
    /// edges. (The tools hold the shared store, never a database of their
    /// own.)
    #[tokio::test]
    async fn an_edge_linked_on_one_replica_is_traversed_on_another() {
        let shared = test_db();
        let replica_a_link = GraphLinkTool::new(shared.clone());
        let replica_b_traverse = GraphTraverseTool::new(shared.clone());
        let result = replica_a_link
            .call(json!({
                "source_id": "a", "target_id": "b", "edge_type": "violates",
                "tenantContext": tctx("t1")
            }))
            .await
            .expect("link");
        assert_eq!(result["success"], true);
        assert_eq!(result["edge_id"], "t1:violates:a:b");
        let mine = replica_b_traverse
            .call(json!({"node_id": "a", "tenantContext": tctx("t1")}))
            .await
            .expect("traverse");
        assert!(mine.to_string().contains("\"b\""), "{mine}");
        let theirs = replica_b_traverse
            .call(json!({"node_id": "a", "tenantContext": tctx("t2")}))
            .await
            .expect("traverse");
        assert!(!theirs.to_string().contains("\"b\""), "{theirs}");
        let violations = GraphViolationsTool::new(shared.clone())
            .call(json!({"tenantContext": tctx("t1")}))
            .await
            .expect("violations");
        assert!(violations.to_string().contains("\"a\""), "{violations}");
        let removed = GraphUnlinkTool::new(shared)
            .call(json!({"edge_id": "t1:violates:a:b", "tenantContext": tctx("t1")}))
            .await
            .expect("unlink");
        assert_eq!(removed["removed"], 1);
        let after = replica_b_traverse
            .call(json!({"node_id": "a", "tenantContext": tctx("t1")}))
            .await
            .expect("traverse");
        assert_eq!(after["edges"].as_array().unwrap().len(), 0, "{after}");
    }

    async fn link(store: &GraphStoreHandle, source: &str, target: &str, edge_type: &str, c: f64) {
        GraphLinkTool::new(store.clone())
            .call(json!({
                "source_id": source, "target_id": target, "edge_type": edge_type,
                "confidence": c, "tenantContext": tctx("test")
            }))
            .await
            .expect("link");
    }

    #[tokio::test]
    async fn traverse_follows_direction_depth_and_edge_types() {
        let store = test_db();
        link(&store, "a", "b", "calls", 1.0).await;
        link(&store, "b", "c", "calls", 1.0).await;
        link(&store, "c", "d", "calls", 1.0).await;
        link(&store, "x", "a", "implements", 1.0).await;
        let traverse = GraphTraverseTool::new(store);
        let ids = |v: &Value| -> Vec<(String, u64)> {
            v["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| {
                    (
                        n["node_id"].as_str().unwrap().to_string(),
                        n["depth"].as_u64().unwrap(),
                    )
                })
                .collect()
        };
        let node = |id: &str, depth: u64| (id.to_string(), depth);

        let out = traverse
            .call(
                json!({"node_id": "a", "direction": "outgoing", "max_depth": 2,
                         "tenantContext": tctx("test")}),
            )
            .await
            .unwrap();
        assert_eq!(ids(&out), vec![node("b", 1), node("c", 2)]);
        assert_eq!(out["edges"].as_array().unwrap().len(), 2);

        let incoming = traverse
            .call(json!({"node_id": "a", "direction": "incoming",
                         "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(ids(&incoming), vec![node("x", 1)]);

        let typed = traverse
            .call(json!({"node_id": "a", "edge_types": ["implements"],
                         "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(ids(&typed), vec![node("x", 1)]);

        // An unknown direction matches nothing; depth is capped.
        let unknown = traverse
            .call(json!({"node_id": "a", "direction": "sideways",
                         "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert!(ids(&unknown).is_empty());
        let deep = traverse
            .call(
                json!({"node_id": "a", "direction": "outgoing", "max_depth": 1_000_000,
                         "tenantContext": tctx("test")}),
            )
            .await
            .unwrap();
        assert_eq!(ids(&deep), vec![node("b", 1), node("c", 2), node("d", 3)]);
    }

    #[tokio::test]
    async fn find_path_returns_the_shortest_path_within_max_depth() {
        let store = test_db();
        link(&store, "a", "b", "calls", 1.0).await;
        link(&store, "b", "c", "calls", 1.0).await;
        link(&store, "c", "d", "calls", 1.0).await;
        link(&store, "a", "c", "calls", 1.0).await;
        let find = GraphFindPathTool::new(store);
        let found = find
            .call(json!({"start_id": "a", "end_id": "d", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(found["path"], json!(["a", "c", "d"]));
        assert_eq!(found["length"], 3);
        // Edges are followed in both directions.
        let back = find
            .call(json!({"start_id": "d", "end_id": "a", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(back["path"], json!(["d", "c", "a"]));
        let too_far = find
            .call(json!({"start_id": "a", "end_id": "d", "max_depth": 1,
                         "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(too_far["length"], 0);
        let same = find
            .call(json!({"start_id": "a", "end_id": "a", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(same["path"], json!(["a"]));
    }

    #[tokio::test]
    async fn implementations_related_and_context_read_the_store() {
        let store = test_db();
        link(&store, "code-1", "adr-1", "implements", 1.0).await;
        link(&store, "code-2", "adr-1", "implements", 1.0).await;
        link(&store, "n", "low", "related_to", 0.5).await;
        link(&store, "n", "mid", "related_to", 0.9).await;
        link(&store, "n", "top", "related_to", 0.99).await;

        let implementations = GraphImplementationsTool::new(store.clone())
            .call(json!({"knowledge_id": "adr-1", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        let nodes: Vec<&str> = implementations["implementations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["node_id"].as_str().unwrap())
            .collect();
        assert_eq!(nodes, vec!["code-1", "code-2"]);

        let related = GraphRelatedTool::new(store.clone())
            .call(json!({"node_id": "n", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        let nodes: Vec<&str> = related["related"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["node_id"].as_str().unwrap())
            .collect();
        assert_eq!(nodes, vec!["top", "mid"], "above the threshold, best first");
        let one = GraphRelatedTool::new(store.clone())
            .call(json!({"node_id": "n", "threshold": 0.0, "max_results": 1,
                         "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(one["related"].as_array().unwrap().len(), 1);

        store
            .upsert_node(
                "test",
                storage::tool_graph::ToolGraphNode {
                    id: "code-1".to_string(),
                    node_type: "code_file".to_string(),
                    label: "src/main.rs".to_string(),
                    properties: json!({}),
                },
            )
            .await
            .unwrap();
        let context = GraphContextTool::new(store)
            .call(json!({"file_path": "src/main.rs", "tenantContext": tctx("test")}))
            .await
            .unwrap();
        assert_eq!(context["file_node"]["id"], "code-1");
        assert_eq!(context["related"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unlink_needs_an_edge_id_or_both_endpoints() {
        let err = GraphUnlinkTool::new(test_db())
            .call(json!({"source_id": "a", "tenantContext": tctx("test")}))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "edge_id or source_id+target_id required");
    }

    #[tokio::test]
    async fn test_graph_link_and_unlink() {
        let db = test_db();

        let link = GraphLinkTool::new(db.clone());
        let result = link
            .call(json!({
                "source_id": "node_a",
                "target_id": "node_b",
                "edge_type": "depends_on",
                "confidence": 0.95,
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert!(result["edge_id"].as_str().unwrap().contains("depends_on"));

        let unlink = GraphUnlinkTool::new(db);
        let result = unlink
            .call(json!({
                "source_id": "node_a",
                "target_id": "node_b",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
    }

    #[tokio::test]
    async fn test_graph_traverse_empty() {
        let db = test_db();
        let tool = GraphTraverseTool::new(db);
        let result = tool
            .call(json!({
                "node_id": "nonexistent",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["nodes"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_graph_find_path_no_path() {
        let db = test_db();
        let tool = GraphFindPathTool::new(db);
        let result = tool
            .call(json!({
                "start_id": "a",
                "end_id": "z",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["length"], 0);
    }

    #[tokio::test]
    async fn test_graph_violations_empty() {
        let db = test_db();
        let tool = GraphViolationsTool::new(db);
        let result = tool
            .call(json!({ "tenantContext": tctx("test") }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["violations"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_graph_implementations_empty() {
        let db = test_db();
        let tool = GraphImplementationsTool::new(db);
        let result = tool
            .call(json!({
                "knowledge_id": "k1",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["implementations"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_graph_context_no_file() {
        let db = test_db();
        let tool = GraphContextTool::new(db);
        let result = tool
            .call(json!({
                "file_path": "src/main.rs",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert!(result["file_node"].is_null());
    }

    #[tokio::test]
    async fn test_graph_related_empty() {
        let db = test_db();
        let tool = GraphRelatedTool::new(db);
        let result = tool
            .call(json!({
                "node_id": "n1",
                "tenantContext": tctx("test")
            }))
            .await
            .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["related"].as_array().unwrap().len(), 0);
    }
}
