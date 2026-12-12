use storage::graph_duckdb::{
    BackupConfig, BackupResult, DuckDbGraphConfig, DuckDbGraphStore, GraphError, RecoveryResult,
    SnapshotMetadata,
};

#[test]
fn test_backup_config_defaults() {
    let config = BackupConfig::default();
    assert_eq!(config.snapshot_interval_secs, 3600);
    assert_eq!(config.retention_count, 24);
    assert_eq!(config.retention_max_age_secs, 86400 * 7);
    assert!(!config.auto_backup_enabled);
    assert_eq!(config.backup_prefix, "backups");
}

#[test]
fn test_backup_config_custom() {
    let config = BackupConfig {
        snapshot_interval_secs: 1800,
        retention_count: 48,
        retention_max_age_secs: 86400 * 14,
        auto_backup_enabled: true,
        backup_prefix: "custom-backups".to_string(),
    };
    assert_eq!(config.snapshot_interval_secs, 1800);
    assert_eq!(config.retention_count, 48);
    assert!(config.auto_backup_enabled);
}

#[test]
fn test_snapshot_metadata_serialization() {
    let metadata = SnapshotMetadata {
        snapshot_id: "snap-123".to_string(),
        tenant_id: "tenant-1".to_string(),
        s3_key: "backups/tenant-1/20240101_120000/snapshot_snap-123.parquet".to_string(),
        created_at: chrono::Utc::now(),
        size_bytes: 1024,
        checksum: "abc123".to_string(),
        node_count: 100,
        edge_count: 50,
        schema_version: 1,
    };

    let json = serde_json::to_string(&metadata).unwrap();
    let deserialized: SnapshotMetadata = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.snapshot_id, metadata.snapshot_id);
    assert_eq!(deserialized.tenant_id, metadata.tenant_id);
    assert_eq!(deserialized.size_bytes, metadata.size_bytes);
    assert_eq!(deserialized.node_count, metadata.node_count);
}

#[test]
fn test_backup_result_fields() {
    let result = BackupResult {
        snapshot_id: "snap-456".to_string(),
        s3_key: "backups/tenant/snapshot.parquet".to_string(),
        size_bytes: 2048,
        duration_ms: 150,
        checksum: "def456".to_string(),
    };

    assert_eq!(result.snapshot_id, "snap-456");
    assert_eq!(result.size_bytes, 2048);
    assert_eq!(result.duration_ms, 150);
}

#[test]
fn test_recovery_result_fields() {
    let result = RecoveryResult {
        snapshot_id: "snap-789".to_string(),
        nodes_restored: 100,
        edges_restored: 50,
        duration_ms: 200,
    };

    assert_eq!(result.snapshot_id, "snap-789");
    assert_eq!(result.nodes_restored, 100);
    assert_eq!(result.edges_restored, 50);
}

#[tokio::test]
async fn test_create_backup_requires_s3_config() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let backup_config = BackupConfig::default();

    let result = store.create_backup("tenant-1", &backup_config).await;

    assert!(result.is_err(), "Expected S3 error");
    let err = result.unwrap_err();

    // Handle both boxed errors and direct GraphError
    let graph_err: &GraphError =
        if let Some(e) = (&err as &dyn std::any::Any).downcast_ref::<GraphError>() {
            e
        } else {
            panic!("Expected GraphError, got error of type: {:?}", err);
        };

    match graph_err {
        GraphError::S3(msg) => {
            assert!(msg.contains("S3 bucket not configured"));
        }
        _ => panic!("Expected S3 error, got {:?}", graph_err),
    }
}

#[tokio::test]
async fn test_list_snapshots_requires_s3_config() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let backup_config = BackupConfig::default();

    let result = store.list_snapshots("tenant-1", &backup_config).await;

    assert!(result.is_err(), "Expected S3 error");
    let err = result.unwrap_err();

    // Convert to Any to check type
    let any_err = &err as &dyn std::any::Any;

    if let Some(graph_err) = any_err.downcast_ref::<GraphError>() {
        // err is GraphError
        match graph_err {
            GraphError::S3(msg) => {
                assert!(msg.contains("S3 bucket not configured"));
            }
            _ => panic!("Expected S3 error, got {:?}", graph_err),
        }
    } else {
        // err might be Box<dyn Error>, try to downcast
        panic!("Expected GraphError, got error of type: {:?}", err);
    }
}

#[tokio::test]
async fn test_restore_from_snapshot_requires_s3_config() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let backup_config = BackupConfig::default();

    let result = store
        .restore_from_snapshot("tenant-1", "snap-123", &backup_config)
        .await;

    assert!(matches!(result, Err(GraphError::S3(_))));
}

#[tokio::test]
async fn test_apply_retention_policy_requires_s3_config() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    let backup_config = BackupConfig::default();

    let result = store
        .apply_retention_policy("tenant-1", &backup_config)
        .await;

    assert!(matches!(result, Err(GraphError::S3(_))));
}

#[tokio::test]
async fn test_create_backup_validates_tenant_id() {
    let config = DuckDbGraphConfig {
        s3_bucket: Some("test-bucket".to_string()),
        ..Default::default()
    };
    let store = DuckDbGraphStore::new(config).unwrap();
    let backup_config = BackupConfig::default();

    let result = store.create_backup("", &backup_config).await;
    assert!(matches!(result, Err(GraphError::InvalidTenantIdFormat(_))));

    let result = store
        .create_backup("tenant'; DROP TABLE", &backup_config)
        .await;
    assert!(matches!(result, Err(GraphError::InvalidTenantIdFormat(_))));
}

#[tokio::test]
async fn test_list_snapshots_validates_tenant_id() {
    let config = DuckDbGraphConfig {
        s3_bucket: Some("test-bucket".to_string()),
        ..Default::default()
    };
    let store = DuckDbGraphStore::new(config).unwrap();
    let backup_config = BackupConfig::default();

    let result = store.list_snapshots("", &backup_config).await;
    assert!(matches!(result, Err(GraphError::InvalidTenantIdFormat(_))));
}

#[tokio::test]
async fn test_restore_validates_tenant_id() {
    let config = DuckDbGraphConfig {
        s3_bucket: Some("test-bucket".to_string()),
        ..Default::default()
    };
    let store = DuckDbGraphStore::new(config).unwrap();
    let backup_config = BackupConfig::default();

    let result = store
        .restore_from_snapshot("tenant--injection", "snap-1", &backup_config)
        .await;
    assert!(matches!(result, Err(GraphError::InvalidTenantIdFormat(_))));
}

#[test]
fn test_backup_config_retention_calculations() {
    let config = BackupConfig {
        snapshot_interval_secs: 3600,
        retention_count: 24,
        retention_max_age_secs: 86400,
        auto_backup_enabled: true,
        backup_prefix: "backups".to_string(),
    };

    let expected_daily_snapshots = 86400 / config.snapshot_interval_secs;
    assert_eq!(expected_daily_snapshots, 24);
    assert!(config.retention_count >= expected_daily_snapshots as usize);
}

/// Task 2.5: named-column Parquet snapshots (format_version = 2).
///
/// These need DuckDB's `parquet` extension, which the bundled build does not
/// contain and cannot download offline, so they are ignored by default (run
/// with `--include-ignored` where the extension is installable).
mod parquet_v2 {
    use chrono::{TimeZone, Utc};
    use mk_core::types::{TenantContext, TenantId, UserId};
    use storage::graph::{EdgeInvalidation, EdgeRelation, GraphEdge, GraphNode, GraphStore};
    use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
    use storage::graph_verify;

    fn ctx(t: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new(t.to_string()).unwrap(),
            UserId::new("u".to_string()).unwrap(),
        )
    }

    type EdgeRow = (String, String, f64, String, Option<String>, Option<String>);

    fn edge_rows(store: &DuckDbGraphStore, t: &str) -> Vec<EdgeRow> {
        let handle = store.db_handle();
        let conn = handle.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, relation, weight, CAST(valid_from AS VARCHAR), \
                 CAST(invalid_at AS VARCHAR), invalidated_by FROM memory_edges \
                 WHERE tenant_id = ? ORDER BY id",
            )
            .unwrap();
        stmt.query_map([t], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs the DuckDB parquet extension"]
    async fn v2_round_trip_keeps_temporal_columns_and_weight() {
        let t = "parquet-v2";
        let a = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        for id in ["x", "y", "z"] {
            a.add_node(
                ctx(t),
                GraphNode {
                    id: id.into(),
                    label: id.into(),
                    properties: serde_json::json!({}),
                    tenant_id: t.into(),
                    memory_id: Some(format!("m-{id}")),
                },
            )
            .await
            .unwrap();
        }
        let past = Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).single().unwrap();
        let mut e1 = GraphEdge::new("e1", "x", "y", EdgeRelation::DependsOn, t);
        e1.weight = 0.25;
        e1.valid_from = Some(past);
        a.add_edge(ctx(t), e1).await.unwrap();
        let e2 = GraphEdge::new("e2", "y", "z", "works_at".parse().unwrap(), t);
        a.add_edge(ctx(t), e2).await.unwrap();
        a.invalidate_edges(
            ctx(t),
            EdgeInvalidation {
                edge_ids: vec!["e2".into()],
                invalid_at: past,
                invalidated_by: Some("m-z".into()),
            },
        )
        .await
        .unwrap();

        let bytes = a.export_to_parquet(t).unwrap();
        let b = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        b.import_from_parquet(t, &bytes).unwrap();

        assert_eq!(edge_rows(&a, t), edge_rows(&b, t));
        let rows = edge_rows(&b, t);
        assert_eq!(rows[0].2, 0.25);
        assert!(rows[0].3.starts_with("2024-01-02 03:04:05"));
        assert_eq!(rows[1].1, "works_at");
        assert_eq!(rows[1].5.as_deref(), Some("m-z"));
        let da = graph_verify::compute_digest_hex(&a.db_handle().lock(), t).unwrap();
        let db = graph_verify::compute_digest_hex(&b.db_handle().lock(), t).unwrap();
        assert_eq!(da, db);
    }

    /// `fixtures/graph_snapshot_v1.parquet` was written with the pre-v2 export
    /// query (no `format_version`, VARCHAR `created_at`/`weight`/`seq`).
    #[test]
    #[ignore = "needs the DuckDB parquet extension"]
    fn v1_fixture_still_imports() {
        let bytes = include_bytes!("fixtures/graph_snapshot_v1.parquet");
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        store.import_from_parquet("fixture", bytes).unwrap();
        let rows = edge_rows(&store, "fixture");
        assert_eq!(rows.len(), 2);
        // e1: RELATES_TO is a known spelling -> related_to, valid_from = created_at.
        assert_eq!(rows[0].1, "related_to");
        assert_eq!(rows[0].2, 0.75);
        assert!(
            rows[0].3.starts_with("2024-05-01 10:00:00"),
            "{:?}",
            rows[0]
        );
        assert_eq!(rows[0].4, None);
        // e2: unknown `has` -> related_to with legacy_relation.
        assert_eq!(rows[1].1, "related_to");
        let handle = store.db_handle();
        let conn = handle.lock();
        let props: String = conn
            .query_row(
                "SELECT properties FROM memory_edges WHERE id = 'e2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(props.contains("\"legacy_relation\":\"has\""), "{props}");
        let memory_id: Option<String> = conn
            .query_row(
                "SELECT memory_id FROM memory_nodes WHERE id = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(memory_id.as_deref(), Some("m-a"));
    }

    #[tokio::test]
    #[ignore = "needs the DuckDB parquet extension"]
    async fn delta_import_is_last_writer_wins_by_seq() {
        let t = "parquet-delta";
        let a = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        for id in ["x", "y"] {
            a.add_node(
                ctx(t),
                GraphNode {
                    id: id.into(),
                    label: id.into(),
                    properties: serde_json::json!({}),
                    tenant_id: t.into(),
                    memory_id: None,
                },
            )
            .await
            .unwrap();
        }
        a.add_edge(
            ctx(t),
            GraphEdge::new("e1", "x", "y", EdgeRelation::RelatedTo, t),
        )
        .await
        .unwrap();
        let full = a.export_to_parquet(t).unwrap();
        let (_, _, since) = a.export_delta_to_parquet(t, 0).unwrap();
        let mut refreshed = GraphEdge::new("e1", "x", "y", EdgeRelation::RelatedTo, t);
        refreshed.weight = 0.5;
        a.add_edge(ctx(t), refreshed).await.unwrap();
        let (delta, rows, _) = a.export_delta_to_parquet(t, since).unwrap();
        assert_eq!(rows, 1);

        let b = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        b.import_from_parquet(t, &full).unwrap();
        b.import_delta_from_parquet(t, &delta).unwrap();
        assert_eq!(edge_rows(&b, t)[0].2, 0.5);
    }
}
