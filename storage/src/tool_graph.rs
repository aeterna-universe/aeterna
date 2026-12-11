//! The knowledge/code graph the MCP graph tools read and write
//! (`graph_link`, `graph_unlink`, `graph_traverse`, `graph_find_path`,
//! `graph_violations`, `graph_implementations`, `graph_context`,
//! `graph_related`).
//!
//! * [`ToolGraphStore`]: the operations the tools need.
//! * [`PgToolGraphStore`]: Postgres (`tool_graph_edges`, `tool_graph_nodes`,
//!   migration 068), shared by every replica. An edge one replica links is
//!   read by every other replica at once.
//! * [`InMemoryToolGraphStore`]: one process only, for tests.
//!
//! Every operation names the tenant, every row carries it, and the Postgres
//! tables have row-level security on `app.tenant_id` as well.

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sqlx::{Pool, Postgres, Row};
use std::collections::BTreeMap;
use thiserror::Error;

/// Errors of a [`ToolGraphStore`].
#[derive(Debug, Error)]
pub enum ToolGraphError {
    /// The database refused or failed the operation.
    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
    /// A tenant id is required for every operation.
    #[error("Tenant ID is required")]
    MissingTenant,
}

/// An edge of the tool graph.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolGraphEdge {
    /// See [`edge_id`].
    pub id: String,
    pub source_id: String,
    pub target_id: String,
    pub edge_type: String,
    pub properties: Value,
    pub confidence: f64,
}

/// A node of the tool graph.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolGraphNode {
    pub id: String,
    pub node_type: String,
    pub label: String,
    pub properties: Value,
}

/// Which edges of a node [`ToolGraphStore::edges_of`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeDirection {
    /// Edges whose source is the node.
    Outgoing,
    /// Edges whose target is the node.
    Incoming,
    /// Both.
    Both,
}

impl EdgeDirection {
    fn outgoing(self) -> bool {
        matches!(self, Self::Outgoing | Self::Both)
    }

    fn incoming(self) -> bool {
        matches!(self, Self::Incoming | Self::Both)
    }
}

/// Escape `:` (the separator) and `%` in one component of an edge id.
fn escape_component(component: &str) -> String {
    component.replace('%', "%25").replace(':', "%3A")
}

/// The id of the edge of `edge_type` from `source_id` to `target_id` in
/// `tenant_id`: `tenant:type:source:target`. Linking the same triple again
/// replaces the edge. A `:` or `%` inside a component is percent-escaped, so
/// two different edges never share an id.
///
/// ```
/// use storage::tool_graph::edge_id;
/// assert_eq!(edge_id("t", "implements", "a", "b"), "t:implements:a:b");
/// assert_ne!(edge_id("t", "x:y", "a", "b"), edge_id("t", "x", "y:a", "b"));
/// ```
#[must_use]
pub fn edge_id(tenant_id: &str, edge_type: &str, source_id: &str, target_id: &str) -> String {
    format!(
        "{}:{}:{}:{}",
        escape_component(tenant_id),
        escape_component(edge_type),
        escape_component(source_id),
        escape_component(target_id)
    )
}

/// The tool graph, per tenant.
#[async_trait]
pub trait ToolGraphStore: Send + Sync {
    /// Create the edge, or replace the stored edge with the same id.
    async fn upsert_edge(&self, tenant_id: &str, edge: ToolGraphEdge)
    -> Result<(), ToolGraphError>;

    /// Delete the edge with `edge_id`; the number of edges removed.
    async fn delete_edge(&self, tenant_id: &str, edge_id: &str) -> Result<u64, ToolGraphError>;

    /// Delete every edge from `source_id` to `target_id`, of any type; the
    /// number of edges removed.
    async fn delete_edges_between(
        &self,
        tenant_id: &str,
        source_id: &str,
        target_id: &str,
    ) -> Result<u64, ToolGraphError>;

    /// The edges of any of `node_ids` in `direction`, of the `edge_types`
    /// given (any type when `None`), by id, each edge once. One call serves
    /// a whole breadth-first frontier.
    async fn edges_of(
        &self,
        tenant_id: &str,
        node_ids: &[String],
        direction: EdgeDirection,
        edge_types: Option<&[String]>,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError>;

    /// Every edge of `edge_type` in the tenant, by id.
    async fn edges_of_type(
        &self,
        tenant_id: &str,
        edge_type: &str,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError>;

    /// Create the node, or replace the stored node with the same id.
    async fn upsert_node(&self, tenant_id: &str, node: ToolGraphNode)
    -> Result<(), ToolGraphError>;

    /// The node of `node_type` labelled `label`, if any (the lowest id when
    /// several match).
    async fn find_node(
        &self,
        tenant_id: &str,
        node_type: &str,
        label: &str,
    ) -> Result<Option<ToolGraphNode>, ToolGraphError>;

    /// Delete every node and edge of the tenant; the number of rows removed.
    async fn purge_tenant(&self, tenant_id: &str) -> Result<u64, ToolGraphError>;
}

fn require_tenant(tenant_id: &str) -> Result<(), ToolGraphError> {
    if tenant_id.is_empty() {
        Err(ToolGraphError::MissingTenant)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Postgres
// ---------------------------------------------------------------------------

/// Postgres-backed tool graph, shared by every replica.
pub struct PgToolGraphStore {
    pool: Pool<Postgres>,
}

const EDGE_COLUMNS: &str = "id, source_id, target_id, edge_type, properties, confidence";

fn edge_from_row(row: &sqlx::postgres::PgRow) -> Result<ToolGraphEdge, sqlx::Error> {
    Ok(ToolGraphEdge {
        id: row.try_get("id")?,
        source_id: row.try_get("source_id")?,
        target_id: row.try_get("target_id")?,
        edge_type: row.try_get("edge_type")?,
        properties: row.try_get("properties")?,
        confidence: row.try_get("confidence")?,
    })
}

impl PgToolGraphStore {
    /// A store on `pool`.
    #[must_use]
    pub fn new(pool: Pool<Postgres>) -> Self {
        Self { pool }
    }

    /// A transaction scoped to `tenant_id` for row-level security.
    async fn tenant_tx(
        &self,
        tenant_id: &str,
    ) -> Result<sqlx::Transaction<'_, Postgres>, ToolGraphError> {
        require_tenant(tenant_id)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_id)
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }
}

#[async_trait]
impl ToolGraphStore for PgToolGraphStore {
    async fn upsert_edge(
        &self,
        tenant_id: &str,
        edge: ToolGraphEdge,
    ) -> Result<(), ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        sqlx::query(
            "INSERT INTO tool_graph_edges \
                 (tenant_id, id, source_id, target_id, edge_type, properties, confidence) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (tenant_id, id) DO UPDATE SET \
                 source_id = EXCLUDED.source_id, target_id = EXCLUDED.target_id, \
                 edge_type = EXCLUDED.edge_type, properties = EXCLUDED.properties, \
                 confidence = EXCLUDED.confidence, updated_at = now()",
        )
        .bind(tenant_id)
        .bind(&edge.id)
        .bind(&edge.source_id)
        .bind(&edge.target_id)
        .bind(&edge.edge_type)
        .bind(&edge.properties)
        .bind(edge.confidence)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delete_edge(&self, tenant_id: &str, edge_id: &str) -> Result<u64, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let removed = sqlx::query("DELETE FROM tool_graph_edges WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id)
            .bind(edge_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(removed)
    }

    async fn delete_edges_between(
        &self,
        tenant_id: &str,
        source_id: &str,
        target_id: &str,
    ) -> Result<u64, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let removed = sqlx::query(
            "DELETE FROM tool_graph_edges \
              WHERE tenant_id = $1 AND source_id = $2 AND target_id = $3",
        )
        .bind(tenant_id)
        .bind(source_id)
        .bind(target_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(removed)
    }

    async fn edges_of(
        &self,
        tenant_id: &str,
        node_ids: &[String],
        direction: EdgeDirection,
        edge_types: Option<&[String]>,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let sql = format!(
            "SELECT {EDGE_COLUMNS} FROM tool_graph_edges \
              WHERE tenant_id = $1 \
                AND (($3 AND source_id = ANY($2)) OR ($4 AND target_id = ANY($2))) \
                AND ($5::text[] IS NULL OR edge_type = ANY($5)) \
              ORDER BY id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(tenant_id)
            .bind(node_ids)
            .bind(direction.outgoing())
            .bind(direction.incoming())
            .bind(edge_types)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.iter().map(edge_from_row).collect::<Result<_, _>>()?)
    }

    async fn edges_of_type(
        &self,
        tenant_id: &str,
        edge_type: &str,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let sql = format!(
            "SELECT {EDGE_COLUMNS} FROM tool_graph_edges \
              WHERE tenant_id = $1 AND edge_type = $2 ORDER BY id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(tenant_id)
            .bind(edge_type)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.iter().map(edge_from_row).collect::<Result<_, _>>()?)
    }

    async fn upsert_node(
        &self,
        tenant_id: &str,
        node: ToolGraphNode,
    ) -> Result<(), ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        sqlx::query(
            "INSERT INTO tool_graph_nodes (tenant_id, id, node_type, label, properties) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (tenant_id, id) DO UPDATE SET \
                 node_type = EXCLUDED.node_type, label = EXCLUDED.label, \
                 properties = EXCLUDED.properties, updated_at = now()",
        )
        .bind(tenant_id)
        .bind(&node.id)
        .bind(&node.node_type)
        .bind(&node.label)
        .bind(&node.properties)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn find_node(
        &self,
        tenant_id: &str,
        node_type: &str,
        label: &str,
    ) -> Result<Option<ToolGraphNode>, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let row = sqlx::query(
            "SELECT id, node_type, label, properties FROM tool_graph_nodes \
              WHERE tenant_id = $1 AND node_type = $2 AND label = $3 ORDER BY id LIMIT 1",
        )
        .bind(tenant_id)
        .bind(node_type)
        .bind(label)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|row| {
            Ok(ToolGraphNode {
                id: row.try_get("id")?,
                node_type: row.try_get("node_type")?,
                label: row.try_get("label")?,
                properties: row.try_get("properties")?,
            })
        })
        .transpose()
        .map_err(ToolGraphError::Db)
    }

    async fn purge_tenant(&self, tenant_id: &str) -> Result<u64, ToolGraphError> {
        let mut tx = self.tenant_tx(tenant_id).await?;
        let mut removed = 0;
        for sql in [
            "DELETE FROM tool_graph_edges WHERE tenant_id = $1",
            "DELETE FROM tool_graph_nodes WHERE tenant_id = $1",
        ] {
            removed += sqlx::query(sql)
                .bind(tenant_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit().await?;
        Ok(removed)
    }
}

// ---------------------------------------------------------------------------
// In memory
// ---------------------------------------------------------------------------

/// A tool graph held in this process: tests only. A server with more than
/// one replica must use [`PgToolGraphStore`].
#[derive(Default)]
pub struct InMemoryToolGraphStore {
    edges: Mutex<BTreeMap<(String, String), ToolGraphEdge>>,
    nodes: Mutex<BTreeMap<(String, String), ToolGraphNode>>,
}

impl InMemoryToolGraphStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ToolGraphStore for InMemoryToolGraphStore {
    async fn upsert_edge(
        &self,
        tenant_id: &str,
        edge: ToolGraphEdge,
    ) -> Result<(), ToolGraphError> {
        require_tenant(tenant_id)?;
        self.edges
            .lock()
            .insert((tenant_id.to_string(), edge.id.clone()), edge);
        Ok(())
    }

    async fn delete_edge(&self, tenant_id: &str, edge_id: &str) -> Result<u64, ToolGraphError> {
        require_tenant(tenant_id)?;
        let removed = self
            .edges
            .lock()
            .remove(&(tenant_id.to_string(), edge_id.to_string()));
        Ok(u64::from(removed.is_some()))
    }

    async fn delete_edges_between(
        &self,
        tenant_id: &str,
        source_id: &str,
        target_id: &str,
    ) -> Result<u64, ToolGraphError> {
        require_tenant(tenant_id)?;
        let mut edges = self.edges.lock();
        let before = edges.len();
        edges.retain(|(tenant, _), e| {
            !(tenant == tenant_id && e.source_id == source_id && e.target_id == target_id)
        });
        Ok((before - edges.len()) as u64)
    }

    async fn edges_of(
        &self,
        tenant_id: &str,
        node_ids: &[String],
        direction: EdgeDirection,
        edge_types: Option<&[String]>,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError> {
        require_tenant(tenant_id)?;
        Ok(self
            .edges
            .lock()
            .iter()
            .filter(|((tenant, _), e)| {
                tenant == tenant_id
                    && ((direction.outgoing() && node_ids.contains(&e.source_id))
                        || (direction.incoming() && node_ids.contains(&e.target_id)))
                    && edge_types.is_none_or(|types| types.contains(&e.edge_type))
            })
            .map(|(_, e)| e.clone())
            .collect())
    }

    async fn edges_of_type(
        &self,
        tenant_id: &str,
        edge_type: &str,
    ) -> Result<Vec<ToolGraphEdge>, ToolGraphError> {
        require_tenant(tenant_id)?;
        Ok(self
            .edges
            .lock()
            .iter()
            .filter(|((tenant, _), e)| tenant == tenant_id && e.edge_type == edge_type)
            .map(|(_, e)| e.clone())
            .collect())
    }

    async fn upsert_node(
        &self,
        tenant_id: &str,
        node: ToolGraphNode,
    ) -> Result<(), ToolGraphError> {
        require_tenant(tenant_id)?;
        self.nodes
            .lock()
            .insert((tenant_id.to_string(), node.id.clone()), node);
        Ok(())
    }

    async fn find_node(
        &self,
        tenant_id: &str,
        node_type: &str,
        label: &str,
    ) -> Result<Option<ToolGraphNode>, ToolGraphError> {
        require_tenant(tenant_id)?;
        Ok(self
            .nodes
            .lock()
            .iter()
            .find(|((tenant, _), n)| {
                tenant == tenant_id && n.node_type == node_type && n.label == label
            })
            .map(|(_, n)| n.clone()))
    }

    async fn purge_tenant(&self, tenant_id: &str) -> Result<u64, ToolGraphError> {
        require_tenant(tenant_id)?;
        let mut removed = 0;
        {
            let mut edges = self.edges.lock();
            let before = edges.len();
            edges.retain(|(tenant, _), _| tenant != tenant_id);
            removed += before - edges.len();
        }
        {
            let mut nodes = self.nodes.lock();
            let before = nodes.len();
            nodes.retain(|(tenant, _), _| tenant != tenant_id);
            removed += before - nodes.len();
        }
        Ok(removed as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    fn edge(tenant: &str, edge_type: &str, source: &str, target: &str) -> ToolGraphEdge {
        ToolGraphEdge {
            id: edge_id(tenant, edge_type, source, target),
            source_id: source.to_string(),
            target_id: target.to_string(),
            edge_type: edge_type.to_string(),
            properties: json!({}),
            confidence: 1.0,
        }
    }

    #[test]
    fn edge_ids_are_the_plain_triple_and_never_collide() {
        assert_eq!(edge_id("t", "implements", "a", "b"), "t:implements:a:b");
        assert_ne!(edge_id("t", "x:y", "a", "b"), edge_id("t", "x", "y:a", "b"));
        assert_ne!(
            edge_id("t", "x%3Ay", "a", "b"),
            edge_id("t", "x:y", "a", "b")
        );
    }

    /// The behaviour every implementation must have, run against each.
    async fn contract(store: Arc<dyn ToolGraphStore>, t1: &str, t2: &str) {
        store
            .upsert_edge(t1, edge(t1, "implements", "a", "b"))
            .await
            .unwrap();
        store
            .upsert_edge(t1, edge(t1, "violates", "a", "c"))
            .await
            .unwrap();
        store
            .upsert_edge(t1, edge(t1, "related_to", "d", "a"))
            .await
            .unwrap();
        store
            .upsert_edge(t2, edge(t2, "implements", "a", "z"))
            .await
            .unwrap();

        let targets = |edges: Vec<ToolGraphEdge>| -> Vec<(String, String)> {
            edges
                .into_iter()
                .map(|e| (e.source_id, e.target_id))
                .collect()
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());

        // Direction, and one tenant never reads another's edges.
        let out = store
            .edges_of(t1, &ids(&["a"]), EdgeDirection::Outgoing, None)
            .await
            .unwrap();
        assert_eq!(targets(out), vec![pair("a", "b"), pair("a", "c")]);
        let incoming = store
            .edges_of(t1, &ids(&["a"]), EdgeDirection::Incoming, None)
            .await
            .unwrap();
        assert_eq!(targets(incoming), vec![pair("d", "a")]);
        assert_eq!(
            store
                .edges_of(t1, &ids(&["a"]), EdgeDirection::Both, None)
                .await
                .unwrap()
                .len(),
            3
        );
        let theirs = store
            .edges_of(t2, &ids(&["a"]), EdgeDirection::Both, None)
            .await
            .unwrap();
        assert_eq!(targets(theirs), vec![pair("a", "z")]);

        // Type filters.
        let only = store
            .edges_of(
                t1,
                &ids(&["a"]),
                EdgeDirection::Both,
                Some(&["violates".to_string()]),
            )
            .await
            .unwrap();
        assert_eq!(targets(only), vec![pair("a", "c")]);
        assert_eq!(
            store.edges_of_type(t1, "implements").await.unwrap().len(),
            1
        );
        assert!(
            store
                .edges_of_type(t2, "violates")
                .await
                .unwrap()
                .is_empty()
        );

        // Linking the same triple again replaces the edge.
        let mut again = edge(t1, "implements", "a", "b");
        again.confidence = 0.5;
        again.properties = json!({"why": "second"});
        store.upsert_edge(t1, again).await.unwrap();
        let stored = store.edges_of_type(t1, "implements").await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!((stored[0].confidence - 0.5).abs() < f64::EPSILON);
        assert_eq!(stored[0].properties, json!({"why": "second"}));

        // A self-loop is one edge, also when both directions are asked for.
        store
            .upsert_edge(t1, edge(t1, "related_to", "s", "s"))
            .await
            .unwrap();
        assert_eq!(
            store
                .edges_of(t1, &ids(&["s"]), EdgeDirection::Both, None)
                .await
                .unwrap()
                .len(),
            1
        );

        // A whole frontier in one call, each edge once.
        let frontier = store
            .edges_of(t1, &ids(&["a", "d", "s"]), EdgeDirection::Both, None)
            .await
            .unwrap();
        assert_eq!(frontier.len(), 4, "{frontier:?}");
        assert!(
            store
                .edges_of(t1, &[], EdgeDirection::Both, None)
                .await
                .unwrap()
                .is_empty()
        );

        // Deletes stay in the tenant.
        let other_id = edge_id(t2, "implements", "a", "z");
        assert_eq!(store.delete_edge(t1, &other_id).await.unwrap(), 0);
        assert_eq!(store.delete_edges_between(t1, "a", "z").await.unwrap(), 0);
        assert_eq!(
            store
                .delete_edge(t1, &edge_id(t1, "violates", "a", "c"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(store.delete_edges_between(t1, "a", "b").await.unwrap(), 1);
        assert_eq!(
            store.edges_of_type(t2, "implements").await.unwrap().len(),
            1
        );

        // Nodes.
        let node = ToolGraphNode {
            id: "n1".to_string(),
            node_type: "code_file".to_string(),
            label: "src/lib.rs".to_string(),
            properties: json!({"language": "rust"}),
        };
        store.upsert_node(t1, node.clone()).await.unwrap();
        assert_eq!(
            store
                .find_node(t1, "code_file", "src/lib.rs")
                .await
                .unwrap(),
            Some(node)
        );
        assert_eq!(
            store
                .find_node(t2, "code_file", "src/lib.rs")
                .await
                .unwrap(),
            None
        );

        // A purge removes the tenant's rows only.
        assert!(store.purge_tenant(t1).await.unwrap() >= 3);
        assert!(
            store
                .edges_of(t1, &ids(&["a"]), EdgeDirection::Both, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.edges_of_type(t2, "implements").await.unwrap().len(),
            1
        );
        store.purge_tenant(t2).await.unwrap();

        assert!(matches!(
            store.edges_of_type("", "implements").await,
            Err(ToolGraphError::MissingTenant)
        ));
    }

    #[tokio::test]
    async fn the_in_memory_store_meets_the_contract() {
        contract(Arc::new(InMemoryToolGraphStore::new()), "t1", "t2").await;
    }

    #[tokio::test]
    async fn the_postgres_store_meets_the_contract() {
        let Some(fx) = testing::postgres().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = sqlx::PgPool::connect(fx.url()).await.expect("pool");
        let (t1, t2) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        contract(Arc::new(PgToolGraphStore::new(pool)), &t1, &t2).await;
    }

    /// The multi-replica rule: an edge linked through one replica's store is
    /// read through another replica's store at once (two stores, each with
    /// its own connection pool, on one database).
    #[tokio::test]
    async fn an_edge_linked_on_one_replica_is_read_on_another() {
        let Some(fx) = testing::postgres().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let replica_a = PgToolGraphStore::new(sqlx::PgPool::connect(fx.url()).await.expect("a"));
        let replica_b = PgToolGraphStore::new(sqlx::PgPool::connect(fx.url()).await.expect("b"));
        let tenant = uuid::Uuid::new_v4().to_string();

        replica_a
            .upsert_edge(&tenant, edge(&tenant, "implements", "code", "adr"))
            .await
            .unwrap();
        let seen = replica_b
            .edges_of(&tenant, &ids(&["adr"]), EdgeDirection::Incoming, None)
            .await
            .unwrap();
        assert_eq!(seen.len(), 1, "replica B does not see replica A's edge");

        assert_eq!(
            replica_b
                .delete_edges_between(&tenant, "code", "adr")
                .await
                .unwrap(),
            1
        );
        assert!(
            replica_a
                .edges_of(&tenant, &ids(&["code"]), EdgeDirection::Outgoing, None)
                .await
                .unwrap()
                .is_empty(),
            "replica A still serves an edge replica B removed"
        );
    }
}
