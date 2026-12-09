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

/// Identity is `(tenant_id, id)` (D19): two tenants can use the same node id
/// independently, and neither sees or modifies the other's row.
#[tokio::test]
async fn test_tenant_isolation_same_node_id_is_independent_per_tenant() {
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

    store
        .add_node(ctx_b.clone(), node("shared", "Other", "tenant-b"))
        .await
        .expect("tenant B owns its own `shared`");
    store
        .add_node(ctx_b.clone(), node("leaf", "LeafB", "tenant-b"))
        .await
        .unwrap();
    store
        .add_edge(
            ctx_b.clone(),
            GraphEdge::new(
                "e-a",
                "leaf",
                "shared",
                "references".parse().unwrap(),
                "tenant-b",
            ),
        )
        .await
        .expect("tenant B owns its own `e-a`");

    let seen_a = store
        .get_neighbors(ctx_a.clone(), "leaf", TemporalFilter::current())
        .await
        .unwrap();
    assert_eq!(seen_a.len(), 1);
    assert_eq!(seen_a[0].1.label, "Original");
    assert_eq!(seen_a[0].0.relation.as_str(), "related_to");
    let seen_b = store
        .get_neighbors(ctx_b.clone(), "leaf", TemporalFilter::current())
        .await
        .unwrap();
    assert_eq!(seen_b.len(), 1);
    assert_eq!(seen_b[0].1.label, "Other");
    assert_eq!(seen_b[0].0.relation.as_str(), "references");
    assert!(
        store
            .search_nodes(ctx_a.clone(), "Other", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .search_nodes(ctx_b.clone(), "Original", 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Deleting B's row leaves A's row alone.
    store
        .soft_delete_node(ctx_b.clone(), "shared")
        .await
        .unwrap();
    assert_eq!(
        store
            .search_nodes(ctx_a, "Original", 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .search_nodes(ctx_b, "Other", 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn test_tenant_isolation_atomic_batch_with_same_ids_is_independent() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    store
        .add_node(ctx_a.clone(), node("shared", "Original", "tenant-a"))
        .await
        .unwrap();
    store
        .add_nodes_and_edges_atomic(
            &ctx_b,
            "tenant-b",
            vec![node("shared", "Batch", "tenant-b")],
            vec![],
        )
        .await
        .expect("same id in another tenant is a different row");
    assert_eq!(
        store
            .search_nodes(ctx_a.clone(), "Original", 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .search_nodes(ctx_a, "Batch", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.search_nodes(ctx_b, "Batch", 10).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn test_tenant_isolation_same_entity_ids_are_independent() {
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
    store
        .add_entities_atomic(
            &ctx_b,
            "tenant-b",
            vec![entity("Mallory", "tenant-b")],
            vec![eedge("tenant-b", "other")],
        )
        .unwrap();
    let conn = store.db_handle();
    let conn = conn.lock();
    let names: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare("SELECT tenant_id, name FROM entities WHERE id = 'ent-shared' ORDER BY 1")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        names,
        vec![
            ("tenant-a".to_string(), "Alice".to_string()),
            ("tenant-b".to_string(), "Mallory".to_string())
        ]
    );
    let rels: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT tenant_id, relation FROM entity_edges WHERE id = 'eedge-shared' ORDER BY 1",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        rels,
        vec![
            ("tenant-a".to_string(), "self".to_string()),
            ("tenant-b".to_string(), "other".to_string())
        ]
    );
}

/// An entity edge must connect entities of the caller's tenant (#8): ids that
/// exist only in another tenant (or nowhere) are refused and nothing is written.
#[tokio::test]
async fn test_entity_edge_endpoints_must_belong_to_tenant() {
    use storage::graph_duckdb::{Entity, EntityEdge};
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let ctx_a = test_tenant_context("tenant-a");
    let ctx_b = test_tenant_context("tenant-b");
    store
        .add_entities_atomic(
            &ctx_a,
            "tenant-a",
            vec![Entity {
                id: "only-in-a".to_string(),
                name: "A".to_string(),
                entity_type: "Person".to_string(),
                properties: serde_json::json!({}),
                tenant_id: "tenant-a".to_string(),
                created_at: chrono::Utc::now(),
                deleted_at: None,
            }],
            vec![],
        )
        .unwrap();
    let res = store.add_entities_atomic(
        &ctx_b,
        "tenant-b",
        vec![],
        vec![EntityEdge {
            id: "eb".to_string(),
            source_entity_id: "only-in-a".to_string(),
            target_entity_id: "only-in-a".to_string(),
            relation: "knows".to_string(),
            properties: serde_json::json!({}),
            tenant_id: "tenant-b".to_string(),
            created_at: chrono::Utc::now(),
            deleted_at: None,
        }],
    );
    assert!(
        matches!(res, Err(GraphError::ReferentialIntegrity(_))),
        "{res:?}"
    );
    let n: i64 = store
        .db_handle()
        .lock()
        .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

/// Two pods apply tenant A's and tenant B's logs in opposite orders. Both
/// logs create a node with the same id. With `(tenant_id, id)` identity both
/// pods end with both rows and identical per-tenant digests (#3).
#[test]
fn test_two_pods_apply_same_id_from_two_tenants_in_any_order() {
    use chrono::TimeZone;
    use storage::graph_event_log::GraphEvent;
    use storage::graph_projector::{ApplyOutcome, GraphProjector};
    use storage::graph_verify::compute_digest_hex;

    let at = chrono::Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
    let ev = |tenant: &str, seq: i64, kind: &str, payload: serde_json::Value| GraphEvent {
        id: seq,
        tenant_id: tenant.to_string(),
        seq,
        kind: kind.to_string(),
        payload,
        created_at: at,
    };
    let add_node = |tenant: &str, seq: i64, label: &str| {
        ev(
            tenant,
            seq,
            "add_node",
            serde_json::json!({"v": 2, "id": "shared", "label": label, "properties": {"t": tenant},
                   "tenant_id": tenant, "memory_id": null,
                   "created_at": "2025-01-01T00:00:00Z", "updated_at": "2025-01-01T00:00:00Z"}),
        )
    };
    let a_log = vec![
        add_node("tenant-a", 1, "A1"),
        add_node("tenant-a", 2, "A2"),
        ev(
            "tenant-a",
            3,
            "soft_delete_node",
            serde_json::json!({"v": 2, "tenant_id": "tenant-a", "node_id": "shared",
                   "deleted_at": "2025-01-02T00:00:00Z"}),
        ),
    ];
    let b_log = vec![add_node("tenant-b", 1, "B1"), add_node("tenant-b", 2, "B2")];

    let pod1 = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let pod2 = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    {
        let h = pod1.db_handle();
        let conn = h.lock();
        for e in a_log.iter().chain(b_log.iter()) {
            let out = GraphProjector::apply_event(&conn, e).unwrap();
            assert!(matches!(out, ApplyOutcome::Applied { .. }), "{out:?}");
        }
    }
    {
        let h = pod2.db_handle();
        let conn = h.lock();
        // Interleave B first, then A.
        for e in b_log.iter().chain(a_log.iter()) {
            let out = GraphProjector::apply_event(&conn, e).unwrap();
            assert!(matches!(out, ApplyOutcome::Applied { .. }), "{out:?}");
        }
    }
    for tenant in ["tenant-a", "tenant-b"] {
        let d1 = compute_digest_hex(&pod1.db_handle().lock(), tenant).unwrap();
        let d2 = compute_digest_hex(&pod2.db_handle().lock(), tenant).unwrap();
        assert_eq!(d1, d2, "digest of {tenant} differs between pods");
    }
    for pod in [&pod1, &pod2] {
        let h = pod.db_handle();
        let conn = h.lock();
        let rows: Vec<(String, String, bool)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT tenant_id, label, deleted_at IS NOT NULL FROM memory_nodes \
                     WHERE id = 'shared' ORDER BY tenant_id",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(
            rows,
            vec![
                ("tenant-a".to_string(), "A2".to_string(), true),
                ("tenant-b".to_string(), "B2".to_string(), false)
            ]
        );
    }
}
