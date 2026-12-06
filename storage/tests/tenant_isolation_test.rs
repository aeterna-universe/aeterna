use mk_core::types::{TenantContext, TenantId, UserId};
use storage::graph::TemporalFilter;
use storage::graph::{GraphEdge, GraphNode, GraphStore};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore, GraphError};

fn test_tenant_context(tenant_id: &str) -> TenantContext {
    let tenant = TenantId::new(tenant_id.to_string()).unwrap();
    let user = UserId::new("user-1".to_string()).unwrap();
    TenantContext::new(tenant, user)
}

#[tokio::test]
async fn test_tenant_isolation_cross_tenant_node_access() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");

    let node = GraphNode {
        id: "node-1".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };

    store.add_node(ctx_a.clone(), node).await.unwrap();

    let neighbors = store
        .get_neighbors(ctx_b, "node-1", TemporalFilter::current())
        .await
        .unwrap();
    assert!(
        neighbors.is_empty(),
        "Tenant B should not see Tenant A's nodes"
    );
}

#[tokio::test]
async fn test_tenant_isolation_cross_tenant_edge_creation_blocked() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");

    let node_a = GraphNode {
        id: "node-a".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };
    store.add_node(ctx_a.clone(), node_a).await.unwrap();

    let node_b = GraphNode {
        id: "node-b".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-b".to_string(),
        memory_id: None,
    };
    store.add_node(ctx_b.clone(), node_b).await.unwrap();

    let edge = GraphEdge::new(
        "edge-cross".to_string(),
        "node-a".to_string(),
        "node-b".to_string(),
        "relates_to".parse().unwrap(),
        "tenant-a".to_string(),
    );

    let result = store.add_edge(ctx_a, edge).await;
    assert!(
        result.is_err(),
        "Should not allow edge to cross-tenant node"
    );
}

#[tokio::test]
async fn test_tenant_id_validation_empty() {
    let tenant = TenantId::new("".to_string());
    assert!(
        tenant.is_none(),
        "Empty tenant ID should be rejected at TenantId creation"
    );
}

#[tokio::test]
async fn test_tenant_id_validation_sql_injection_single_quote() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let malicious_tenant_id = "tenant-drop-table";
    if let Some(t) = TenantId::new(malicious_tenant_id.to_string()) {
        let ctx = TenantContext::new(t, UserId::new("user".to_string()).unwrap());
        let node = GraphNode {
            id: "node-1".to_string(),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenant'; DROP TABLE memory_nodes; --".to_string(),
            memory_id: None,
        };

        let result = store.add_node(ctx, node).await;
        assert!(
            result.is_err(),
            "Node with SQL injection in tenant_id should be rejected: {:?}",
            result
        );
        let err = result.unwrap_err();
        if let Some(graph_err) = err.downcast_ref::<GraphError>() {
            assert!(
                matches!(
                    graph_err,
                    GraphError::TenantViolation(_) | GraphError::InvalidTenantIdFormat(_)
                ),
                "Expected TenantViolation or InvalidTenantIdFormat, got {:?}",
                graph_err
            );
        } else {
            panic!("Expected GraphError, got {:?}", err);
        }
    }
}

#[tokio::test]
async fn test_tenant_id_validation_sql_injection_double_dash() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let valid_tenant_id = "tenant-valid";
    if let Some(t) = TenantId::new(valid_tenant_id.to_string()) {
        let ctx = TenantContext::new(t, UserId::new("user".to_string()).unwrap());
        let node = GraphNode {
            id: "node-1".to_string(),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenant--comment".to_string(),
            memory_id: None,
        };

        let result = store.add_node(ctx, node).await;
        assert!(
            result.is_err(),
            "Node with SQL comment in tenant_id should be rejected: {:?}",
            result
        );
        let err = result.unwrap_err();
        if let Some(graph_err) = err.downcast_ref::<GraphError>() {
            assert!(
                matches!(
                    graph_err,
                    GraphError::TenantViolation(_) | GraphError::InvalidTenantIdFormat(_)
                ),
                "Expected TenantViolation or InvalidTenantIdFormat, got {:?}",
                graph_err
            );
        } else {
            panic!("Expected GraphError, got {:?}", err);
        }
    }
}

#[tokio::test]
async fn test_tenant_id_validation_sql_injection_union() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let valid_tenant_id = "tenant-valid";
    if let Some(t) = TenantId::new(valid_tenant_id.to_string()) {
        let ctx = TenantContext::new(t, UserId::new("user".to_string()).unwrap());
        let node = GraphNode {
            id: "node-1".to_string(),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenantUNIONSELECT".to_string(),
            memory_id: None,
        };

        let result = store.add_node(ctx, node).await;
        assert!(
            result.is_err(),
            "Node with UNION SELECT in tenant_id should be rejected: {:?}",
            result
        );
        let err = result.unwrap_err();
        if let Some(graph_err) = err.downcast_ref::<GraphError>() {
            assert!(
                matches!(
                    graph_err,
                    GraphError::TenantViolation(_) | GraphError::InvalidTenantIdFormat(_)
                ),
                "Expected TenantViolation or InvalidTenantIdFormat, got {:?}",
                graph_err
            );
        } else {
            panic!("Expected GraphError, got {:?}", err);
        }
    }
}

#[tokio::test]
async fn test_tenant_id_validation_sql_injection_semicolon() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let valid_tenant_id = "tenant-valid";
    if let Some(t) = TenantId::new(valid_tenant_id.to_string()) {
        let ctx = TenantContext::new(t, UserId::new("user".to_string()).unwrap());
        let node = GraphNode {
            id: "node-1".to_string(),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenant;DELETE".to_string(),
            memory_id: None,
        };

        let result = store.add_node(ctx, node).await;
        assert!(
            result.is_err(),
            "Node with semicolon in tenant_id should be rejected: {:?}",
            result
        );
        let err = result.unwrap_err();
        if let Some(graph_err) = err.downcast_ref::<GraphError>() {
            assert!(
                matches!(
                    graph_err,
                    GraphError::TenantViolation(_) | GraphError::InvalidTenantIdFormat(_)
                ),
                "Expected TenantViolation or InvalidTenantIdFormat, got {:?}",
                graph_err
            );
        } else {
            panic!("Expected GraphError, got {:?}", err);
        }
    }
}

#[tokio::test]
async fn test_tenant_id_validation_too_long() {
    let long_tenant_id = "a".repeat(200);
    let tenant = TenantId::new(long_tenant_id);
    assert!(
        tenant.is_none(),
        "Too-long tenant ID should be rejected at TenantId creation"
    );
}

#[tokio::test]
async fn test_tenant_id_validation_valid_patterns() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let valid_tenant_ids = vec![
        "tenant-1",
        "tenant_one",
        "TenantOne",
        "tenant123",
        "my-tenant-id",
        "UPPERCASE_TENANT",
    ];

    for tenant_id in valid_tenant_ids {
        let ctx = test_tenant_context(tenant_id);
        let node = GraphNode {
            id: format!("node-{}", tenant_id),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: tenant_id.to_string(),
            memory_id: None,
        };

        let result = store.add_node(ctx, node).await;
        assert!(
            result.is_ok(),
            "Valid tenant ID '{}' should be accepted: {:?}",
            tenant_id,
            result
        );
    }
}

#[tokio::test]
async fn test_tenant_isolation_node_mismatch_rejected() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx = test_tenant_context("tenant-a");
    let node = GraphNode {
        id: "node-1".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-b".to_string(),
        memory_id: None,
    };

    let result = store.add_node(ctx, node).await;
    assert!(
        result.is_err(),
        "Node with mismatched tenant_id should be rejected: {:?}",
        result
    );
    let err = result.unwrap_err();
    if let Some(graph_err) = err.downcast_ref::<GraphError>() {
        assert!(
            matches!(graph_err, GraphError::TenantViolation(_)),
            "Expected TenantViolation, got {:?}",
            graph_err
        );
    } else {
        panic!("Expected GraphError, got {:?}", err);
    }
}

#[tokio::test]
async fn test_tenant_isolation_edge_mismatch_rejected() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx = test_tenant_context("tenant-a");

    let node1 = GraphNode {
        id: "node-1".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };
    let node2 = GraphNode {
        id: "node-2".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };
    store.add_node(ctx.clone(), node1).await.unwrap();
    store.add_node(ctx.clone(), node2).await.unwrap();

    let edge = GraphEdge::new(
        "edge-1".to_string(),
        "node-1".to_string(),
        "node-2".to_string(),
        "relates_to".parse().unwrap(),
        "tenant-b".to_string(),
    );

    let result = store.add_edge(ctx, edge).await;
    assert!(
        result.is_err(),
        "Edge with mismatched tenant_id should be rejected: {:?}",
        result
    );
    let err = result.unwrap_err();
    if let Some(graph_err) = err.downcast_ref::<GraphError>() {
        assert!(
            matches!(graph_err, GraphError::TenantViolation(_)),
            "Expected TenantViolation, got {:?}",
            graph_err
        );
    } else {
        panic!("Expected GraphError, got {:?}", err);
    }
}

#[tokio::test]
async fn test_tenant_isolation_find_related_cross_tenant() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");

    let node_a1 = GraphNode {
        id: "node-a1".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };
    let node_a2 = GraphNode {
        id: "node-a2".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-a".to_string(),
        memory_id: None,
    };
    store.add_node(ctx_a.clone(), node_a1).await.unwrap();
    store.add_node(ctx_a.clone(), node_a2).await.unwrap();

    let edge_a = GraphEdge::new(
        "edge-a".to_string(),
        "node-a1".to_string(),
        "node-a2".to_string(),
        "relates_to".parse().unwrap(),
        "tenant-a".to_string(),
    );
    store.add_edge(ctx_a.clone(), edge_a).await.unwrap();

    let related = store
        .find_related(ctx_b, "node-a1", 2, TemporalFilter::current())
        .unwrap();
    assert!(
        related.is_empty(),
        "Tenant B should not see Tenant A's related nodes"
    );

    let related_a = store
        .find_related(ctx_a, "node-a1", 2, TemporalFilter::current())
        .unwrap();
    assert!(
        !related_a.is_empty(),
        "Tenant A should see its own related nodes"
    );
}

#[tokio::test]
async fn test_tenant_isolation_stats_per_tenant() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");

    for i in 0..3 {
        let node = GraphNode {
            id: format!("node-a-{}", i),
            label: "test".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenant-a".to_string(),
            memory_id: None,
        };
        store.add_node(ctx_a.clone(), node).await.unwrap();
    }

    let node_b = GraphNode {
        id: "node-b-0".to_string(),
        label: "test".to_string(),
        properties: serde_json::json!({}),
        tenant_id: "tenant-b".to_string(),
        memory_id: None,
    };
    store.add_node(ctx_b.clone(), node_b).await.unwrap();

    let stats_a = store.get_stats(ctx_a, TemporalFilter::current()).unwrap();
    let stats_b = store.get_stats(ctx_b, TemporalFilter::current()).unwrap();

    assert_eq!(stats_a.node_count, 3, "Tenant A should see 3 nodes");
    assert_eq!(stats_b.node_count, 1, "Tenant B should see 1 node");
}

fn node(id: &str, label: &str, tenant: &str) -> GraphNode {
    GraphNode {
        id: id.to_string(),
        label: label.to_string(),
        properties: serde_json::json!({}),
        tenant_id: tenant.to_string(),
        memory_id: None,
    }
}

/// Node ids are a global key: another tenant must not be able to overwrite a
/// node it does not own by reusing its id.
#[tokio::test]
async fn test_tenant_isolation_node_id_reuse_cannot_overwrite_other_tenant() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    store
        .add_node(ctx_a.clone(), node("shared", "Original", "tenant-a"))
        .await
        .unwrap();
    store
        .add_node(ctx_a.clone(), node("leaf", "Leaf", "tenant-a"))
        .await
        .unwrap();
    store
        .add_edge(
            ctx_a.clone(),
            GraphEdge::new(
                "e-a",
                "leaf",
                "shared",
                "related_to".parse().unwrap(),
                "tenant-a",
            ),
        )
        .await
        .unwrap();

    let hijack = store
        .add_node(ctx_b.clone(), node("shared", "Hijacked", "tenant-b"))
        .await;
    assert!(hijack.is_err(), "upsert across tenants must be refused");

    let seen = store
        .get_neighbors(ctx_a.clone(), "leaf", TemporalFilter::current())
        .await
        .unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1.label, "Original");
    assert_eq!(seen[0].1.tenant_id, "tenant-a");
    assert!(
        store
            .search_nodes(ctx_b, "Hijacked", 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn test_tenant_isolation_edge_id_reuse_cannot_overwrite_other_tenant() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    for (id, t, c) in [
        ("a1", "tenant-a", &ctx_a),
        ("a2", "tenant-a", &ctx_a),
        ("b1", "tenant-b", &ctx_b),
        ("b2", "tenant-b", &ctx_b),
    ] {
        store.add_node(c.clone(), node(id, "N", t)).await.unwrap();
    }
    store
        .add_edge(
            ctx_a.clone(),
            GraphEdge::new(
                "e-shared",
                "a1",
                "a2",
                "references".parse().unwrap(),
                "tenant-a",
            ),
        )
        .await
        .unwrap();
    let hijack = store
        .add_edge(
            ctx_b.clone(),
            GraphEdge::new(
                "e-shared",
                "b1",
                "b2",
                "supersedes".parse().unwrap(),
                "tenant-b",
            ),
        )
        .await;
    assert!(
        hijack.is_err(),
        "edge upsert across tenants must be refused"
    );
    let seen = store
        .get_neighbors(ctx_a, "a1", TemporalFilter::current())
        .await
        .unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0.relation.as_str(), "references");
    assert_eq!(seen[0].0.target_id, "a2");
    assert!(
        store
            .get_neighbors(ctx_b, "b1", TemporalFilter::current())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn test_tenant_isolation_atomic_batch_cannot_overwrite_other_tenant() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    store
        .add_node(ctx_a.clone(), node("shared", "Original", "tenant-a"))
        .await
        .unwrap();
    let res = store.add_nodes_and_edges_atomic(
        &ctx_b,
        "tenant-b",
        vec![node("shared", "Hijacked", "tenant-b")],
        vec![],
    );
    assert!(matches!(res, Err(GraphError::TenantViolation(_))));
    let found = store.search_nodes(ctx_a, "Original", 10).await.unwrap();
    assert_eq!(found.len(), 1);
}

#[tokio::test]
async fn test_tenant_isolation_entity_upsert_cannot_overwrite_other_tenant() {
    use storage::graph_duckdb::{Entity, EntityEdge};
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    let entity = |name: &str, t: &str| Entity {
        id: "ent-shared".to_string(),
        name: name.to_string(),
        entity_type: "Person".to_string(),
        properties: serde_json::json!({}),
        tenant_id: t.to_string(),
        created_at: chrono::Utc::now(),
        deleted_at: None,
    };
    let eedge = |t: &str, rel: &str| EntityEdge {
        id: "eedge-shared".to_string(),
        source_entity_id: "ent-shared".to_string(),
        target_entity_id: "ent-shared".to_string(),
        relation: rel.to_string(),
        properties: serde_json::json!({}),
        tenant_id: t.to_string(),
        created_at: chrono::Utc::now(),
        deleted_at: None,
    };
    store
        .add_entities_atomic(
            &ctx_a,
            "tenant-a",
            vec![entity("Alice", "tenant-a")],
            vec![eedge("tenant-a", "self")],
        )
        .unwrap();
    let r1 = store.add_entities_atomic(
        &ctx_b,
        "tenant-b",
        vec![entity("Mallory", "tenant-b")],
        vec![],
    );
    assert!(matches!(r1, Err(GraphError::TenantViolation(_))));
    let r2 = store.add_entities_atomic(
        &ctx_b,
        "tenant-b",
        vec![],
        vec![eedge("tenant-b", "hijack")],
    );
    assert!(matches!(r2, Err(GraphError::TenantViolation(_))));
    let name: String = store
        .db_handle()
        .lock()
        .query_row(
            "SELECT name FROM entities WHERE id = 'ent-shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name, "Alice");
    let rel: String = store
        .db_handle()
        .lock()
        .query_row(
            "SELECT relation FROM entity_edges WHERE id = 'eedge-shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rel, "self");
}
