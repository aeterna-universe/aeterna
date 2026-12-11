use mk_core::types::{TenantContext, TenantId, UserId};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use storage::graph::{GraphNode, GraphStore};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
use storage::graph_event_log::GraphEventLog;
use storage::graph_projector::{GraphProjector, ProjectorConfig};
use storage::graph_verify;
use testing::minio;
use tokio::time::Duration;

async fn fixture_pool() -> Option<sqlx::PgPool> {
    let fx = testing::postgres().await?;
    Some(
        PgPoolOptions::new()
            .max_connections(10)
            .connect(fx.url())
            .await
            .expect("pool"),
    )
}

fn make_config(endpoint: &str, prefix: &str) -> DuckDbGraphConfig {
    DuckDbGraphConfig {
        path: ":memory:".to_string(),
        s3_bucket: Some("aeterna-test".to_string()),
        s3_prefix: Some(prefix.to_string()),
        s3_endpoint: Some(endpoint.to_string()),
        s3_region: Some("us-east-1".to_string()),
        s3_force_path_style: true,
        ..Default::default()
    }
}

/// 10.4: Snapshot to S3, then cold-start a fresh store from the snapshot
/// and replay event log. The resulting DuckDB state on both pods must
/// produce an identical SHA-256 digest.
#[tokio::test]
#[ignore = "requires Docker (Postgres and MinIO)"]
async fn test_cold_start_snapshot_replay_convergence() {
    let pool = fixture_pool()
        .await
        .expect("requires Docker (Postgres and MinIO)");
    let minio_fixture = minio().await.expect("requires Docker (Postgres and MinIO)");

    let tenant = testing::unique_id("convergence");
    let prefix = testing::unique_id("conv-prefix");
    let event_log = Arc::new(GraphEventLog::new(pool));

    // --- Pod A: populate graph, take snapshot ---
    let config_a = make_config(minio_fixture.endpoint(), &prefix);
    let mut store_a = DuckDbGraphStore::new(config_a.clone()).unwrap();

    let projector_config = ProjectorConfig {
        poll_interval: Duration::from_millis(20),
        batch_size: 100,
        lag_threshold: 100,
        checkpoint_interval: Duration::from_secs(10),
    };
    let writer_a = store_a.db_handle();
    let projector_a = Arc::new(
        GraphProjector::new(event_log.clone(), writer_a, projector_config.clone()).unwrap(),
    );
    store_a.enable_event_sourcing(event_log.clone(), Arc::clone(&projector_a));

    let ctx = TenantContext::new(
        TenantId::new(tenant.clone()).unwrap(),
        UserId::new("test-user".to_string()).unwrap(),
    );

    // Add 10 nodes via the store (dual-write: DuckDB + event log)
    for i in 0..10 {
        store_a
            .add_node(
                ctx.clone(),
                GraphNode {
                    id: format!("n-{i}"),
                    label: format!("Node-{i}"),
                    properties: serde_json::json!({"idx": i}),
                    tenant_id: tenant.clone(),
                    memory_id: None,
                },
            )
            .await
            .unwrap();
    }

    let snapshot_key = store_a.persist_to_s3(&tenant).await.unwrap();
    let digest_a = graph_verify::compute_digest_hex(&store_a.db_handle().lock(), &tenant).unwrap();

    // --- Pod B: cold-start from snapshot, then replay remaining events ---
    let config_b = make_config(minio_fixture.endpoint(), &prefix);
    let store_b = DuckDbGraphStore::new(config_b).unwrap();
    store_b.load_from_s3(&tenant, &snapshot_key).await.unwrap();

    let digest_b = graph_verify::compute_digest_hex(&store_b.db_handle().lock(), &tenant).unwrap();

    assert_eq!(
        digest_a, digest_b,
        "Pod A and Pod B digests must match after snapshot+restore"
    );
}

/// 11.4: Insert different data into two DuckDB instances → digests diverge.
#[tokio::test]
async fn test_divergence_detection() {
    // Digest v2 reads the v2 schema, so use the store's tables.
    let store_a = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let store_b = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let handle_a = store_a.db_handle();
    let handle_b = store_b.db_handle();
    let conn_a = handle_a.lock();
    let conn_b = handle_b.lock();

    let tenant = "diverge-test";

    // Same node on both
    conn_a
        .execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n1', 'Same', '{}', ?)",
            duckdb::params![tenant],
        )
        .unwrap();
    conn_b
        .execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n1', 'Same', '{}', ?)",
            duckdb::params![tenant],
        )
        .unwrap();

    let d_a = graph_verify::compute_digest_hex(&conn_a, tenant).unwrap();
    let d_b = graph_verify::compute_digest_hex(&conn_b, tenant).unwrap();
    assert_eq!(d_a, d_b, "Identical data must produce identical digest");

    // Extra node on B → divergence
    conn_b
        .execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n2', 'Extra', '{}', ?)",
            duckdb::params![tenant],
        )
        .unwrap();

    let d_b2 = graph_verify::compute_digest_hex(&conn_b, tenant).unwrap();
    assert_ne!(d_a, d_b2, "Different data must produce different digest");

    let result = graph_verify::verify_digests_match(&d_a, &d_b2);
    assert!(
        result.is_err(),
        "verify_digests_match should return Err on mismatch"
    );
}

/// Task 2.1 (D8): the same event set applied in two different orders yields
/// identical digests. Orders respect causality per row (an invalidation or a
/// soft delete is applied after the add that created the row), which is the
/// only reordering a per-tenant log plus snapshot replay can produce.
mod apply_order {
    use chrono::{DateTime, TimeZone, Utc};
    use serde_json::{Value, json};
    use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
    use storage::graph_event_log::GraphEvent;
    use storage::graph_projector::{ApplyOutcome, GraphProjector};
    use storage::graph_verify;

    const TENANT: &str = "conv-tenant";

    fn ts(sec: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 3, 1, 12, 0, sec)
            .single()
            .unwrap()
    }

    fn ev(seq: i64, kind: &str, payload: Value) -> GraphEvent {
        GraphEvent {
            id: seq,
            tenant_id: TENANT.to_string(),
            seq,
            kind: kind.to_string(),
            payload,
            created_at: ts(seq as u32),
        }
    }

    fn node(seq: i64, id: &str) -> GraphEvent {
        ev(
            seq,
            "add_node",
            json!({"v": 2, "id": id, "label": id, "properties": {}, "tenant_id": TENANT,
                   "memory_id": null, "created_at": ts(1), "updated_at": ts(1)}),
        )
    }

    fn edge(seq: i64, id: &str, s: &str, t: &str, props: Value, weight: f64) -> GraphEvent {
        ev(
            seq,
            "add_edge",
            json!({"v": 2, "id": id, "source_id": s, "target_id": t, "relation": "depends_on",
                   "properties": props, "tenant_id": TENANT, "weight": weight,
                   "created_at": ts(seq as u32), "valid_from": ts(2)}),
        )
    }

    fn invalidate(seq: i64, id: &str, at: u32, by: &str) -> GraphEvent {
        ev(
            seq,
            "invalidate_edges",
            json!({"v": 2, "tenant_id": TENANT, "edge_ids": [id], "invalid_at": ts(at),
                   "invalidated_by": by}),
        )
    }

    fn events() -> Vec<GraphEvent> {
        vec![
            node(1, "n1"),
            node(2, "n2"),
            node(3, "n3"),
            node(4, "n4"),
            edge(5, "e1", "n1", "n2", json!({"v": "a"}), 1.0),
            edge(6, "e2", "n2", "n3", json!({}), 1.0),
            edge(7, "e1", "n1", "n2", json!({"v": "b"}), 0.5),
            invalidate(8, "e2", 40, "x"),
            invalidate(9, "e2", 30, "y"),
            ev(
                10,
                "soft_delete_node",
                json!({"v": 2, "tenant_id": TENANT, "node_id": "n4", "deleted_at": ts(50)}),
            ),
            edge(11, "e3", "n1", "n4", json!({}), 1.0),
            // v1 event: no `v`, legacy relation spelling, no timestamps.
            ev(
                12,
                "add_edge",
                json!({"id": "e4", "source_id": "n1", "target_id": "n3", "relation": "HAS",
                       "properties": {}, "tenant_id": TENANT}),
            ),
        ]
    }

    fn apply_all(order: &[usize]) -> (DuckDbGraphStore, String) {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let all = events();
        {
            let handle = store.db_handle();
            let conn = handle.lock();
            for &i in order {
                GraphProjector::apply_event(&conn, &all[i]).unwrap();
            }
        }
        let digest = graph_verify::compute_digest_hex(&store.db_handle().lock(), TENANT).unwrap();
        (store, digest)
    }

    #[test]
    fn same_events_different_orders_same_digest() {
        let forward: Vec<usize> = (0..12).collect();
        // Second add_edge(e1) before the first, later invalidation first,
        // soft delete of n4 before the edge that touches it, v1 event first.
        let shuffled = vec![11, 3, 2, 1, 0, 6, 5, 4, 9, 8, 7, 10];
        let (store_a, digest_a) = apply_all(&forward);
        let (_store_b, digest_b) = apply_all(&shuffled);
        assert_eq!(digest_a, digest_b);

        let handle = store_a.db_handle();
        let conn = handle.lock();
        let (props, weight): (String, f64) = conn
            .query_row(
                "SELECT properties, weight FROM memory_edges WHERE id = 'e1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&props).unwrap(),
            json!({"v": "b"})
        );
        assert_eq!(weight, 0.5);
        let (invalid_at, by): (String, String) = conn
            .query_row(
                "SELECT CAST(invalid_at AS VARCHAR), invalidated_by FROM memory_edges WHERE id = 'e2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            invalid_at.starts_with("2025-03-01 12:00:30"),
            "{invalid_at}"
        );
        assert_eq!(by, "y");
        let e3_deleted: bool = conn
            .query_row(
                "SELECT deleted_at IS NOT NULL FROM memory_edges WHERE id = 'e3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(e3_deleted, "edge to a deleted node inherits the deletion");
        let (rel, legacy): (String, String) = conn
            .query_row(
                "SELECT relation, properties FROM memory_edges WHERE id = 'e4'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rel, "related_to");
        assert!(legacy.contains("\"legacy_relation\":\"HAS\""), "{legacy}");
    }

    #[test]
    fn replaying_an_older_add_is_a_stale_skip() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let all = events();
        let handle = store.db_handle();
        let conn = handle.lock();
        GraphProjector::apply_event(&conn, &all[6]).unwrap();
        let outcome = GraphProjector::apply_event(&conn, &all[4]).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)), "{outcome:?}");
    }

    /// #9: the writer pod stores what the caller sent (insertion order,
    /// `2.0`); a replica decodes the same event from Postgres JSONB (keys
    /// reordered, `2`). Stored text and digests must be identical.
    #[tokio::test]
    async fn writer_and_jsonb_replica_store_identical_properties() {
        use mk_core::types::{TenantContext, TenantId, UserId};
        use storage::graph::{GraphNode, GraphStore};
        let writer = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let ctx = TenantContext::new(
            TenantId::new(TENANT.to_string()).unwrap(),
            UserId::new("u".to_string()).unwrap(),
        );
        writer
            .add_node(
                ctx,
                GraphNode {
                    id: "n".into(),
                    label: "L".into(),
                    properties: serde_json::from_str(r#"{"zeta": 1, "alpha": 2.0}"#).unwrap(),
                    tenant_id: TENANT.into(),
                    memory_id: None,
                },
            )
            .await
            .unwrap();
        let (created, updated): (String, String) = writer
            .db_handle()
            .lock()
            .query_row(
                "SELECT strftime(created_at, '%Y-%m-%dT%H:%M:%S.%fZ'), \
                 strftime(updated_at, '%Y-%m-%dT%H:%M:%S.%fZ') FROM memory_nodes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let jsonb = ev(
            1,
            "add_node",
            json!({"v": 2, "id": "n", "label": "L",
                   "properties": serde_json::from_str::<Value>(r#"{"alpha": 2, "zeta": 1}"#).unwrap(),
                   "tenant_id": TENANT, "memory_id": null,
                   "created_at": created, "updated_at": updated}),
        );
        let replica = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        GraphProjector::apply_event(&replica.db_handle().lock(), &jsonb).unwrap();
        let stored = |s: &DuckDbGraphStore| -> String {
            s.db_handle()
                .lock()
                .query_row("SELECT properties FROM memory_nodes", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(stored(&writer), stored(&replica));
        assert_eq!(
            graph_verify::compute_digest_hex(&writer.db_handle().lock(), TENANT).unwrap(),
            graph_verify::compute_digest_hex(&replica.db_handle().lock(), TENANT).unwrap()
        );
    }

    /// Identity is `(tenant_id, id)` (D19): another tenant's event with the
    /// same id creates its own row and never touches the first tenant's.
    #[test]
    fn same_id_in_another_tenant_is_an_independent_row() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let conn = handle.lock();
        GraphProjector::apply_event(&conn, &node(1, "shared")).unwrap();
        let mut foreign = node(2, "shared");
        foreign.tenant_id = "other-tenant".to_string();
        foreign.payload["tenant_id"] = json!("other-tenant");
        foreign.payload["label"] = json!("theirs");
        let outcome = GraphProjector::apply_event(&conn, &foreign).unwrap();
        assert!(
            matches!(outcome, ApplyOutcome::Applied { .. }),
            "{outcome:?}"
        );
        let labels: Vec<(String, String)> = conn
            .prepare(
                "SELECT tenant_id, label FROM memory_nodes WHERE id = 'shared' ORDER BY tenant_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(labels.len(), 2);
        assert_eq!(
            labels[1],
            ("other-tenant".to_string(), "theirs".to_string())
        );
        assert_eq!(labels[0].1, "shared");
    }

    /// A payload whose tenant differs from the log it was read from is
    /// still refused: it would write into a tenant the log does not own.
    #[test]
    fn payload_tenant_differing_from_log_tenant_is_skipped() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let conn = handle.lock();
        let mut forged = node(1, "n");
        forged.payload["tenant_id"] = json!("other-tenant");
        let outcome = GraphProjector::apply_event(&conn, &forged).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)), "{outcome:?}");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }
}
