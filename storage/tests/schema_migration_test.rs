use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore, Migration, MigrationRecord};

#[test]
fn test_schema_version_tracked() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let version = store.get_current_schema_version().unwrap();

    assert!(
        version >= 1,
        "Schema version should be at least 1 after initialization"
    );
}

#[test]
fn test_migration_history_recorded() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let history = store.get_migration_history().unwrap();

    assert!(!history.is_empty(), "Migration history should not be empty");
    assert_eq!(history[0].version, 1, "First migration should be version 1");
}

#[test]
fn test_migration_history_ordered() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let history = store.get_migration_history().unwrap();

    for i in 1..history.len() {
        assert!(
            history[i].version > history[i - 1].version,
            "Migrations should be in ascending order"
        );
    }
}

#[test]
fn test_migration_idempotent() {
    let config = DuckDbGraphConfig::default();

    let store1 = DuckDbGraphStore::new(config.clone()).unwrap();
    let version1 = store1.get_current_schema_version().unwrap();
    drop(store1);

    let store2 = DuckDbGraphStore::new(config).unwrap();
    let version2 = store2.get_current_schema_version().unwrap();

    assert_eq!(
        version1, version2,
        "Re-running migrations should not change version"
    );
}

#[test]
fn test_migration_record_has_timestamp() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let history = store.get_migration_history().unwrap();

    for record in history {
        assert!(
            !record.applied_at.is_empty(),
            "Migration record should have applied_at timestamp"
        );
    }
}

#[test]
fn test_migration_record_has_description() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let history = store.get_migration_history().unwrap();

    for record in history {
        assert!(
            !record.description.is_empty(),
            "Migration record should have description"
        );
    }
}

#[test]
fn test_migration_struct_fields() {
    let migration = Migration {
        version: 2,
        description: "Add new column".to_string(),
        up_sql: vec!["ALTER TABLE test ADD COLUMN foo VARCHAR"],
        down_sql: vec!["ALTER TABLE test DROP COLUMN foo"],
    };

    assert_eq!(migration.version, 2);
    assert!(!migration.description.is_empty());
    assert_eq!(migration.up_sql.len(), 1);
    assert_eq!(migration.down_sql.len(), 1);
}

#[test]
fn test_migration_record_serialization() {
    let record = MigrationRecord {
        version: 1,
        applied_at: "2024-01-01T00:00:00".to_string(),
        description: "Initial migration".to_string(),
    };

    let json = serde_json::to_string(&record).unwrap();
    let deserialized: MigrationRecord = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.version, record.version);
    assert_eq!(deserialized.applied_at, record.applied_at);
    assert_eq!(deserialized.description, record.description);
}

#[test]
fn test_health_check_reflects_schema_version() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let health = store.health_check();
    let schema_version = store.get_current_schema_version().unwrap();

    assert_eq!(
        health.schema_version, schema_version,
        "Health check should report current schema version"
    );
}

#[test]
fn test_readiness_requires_schema() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();

    let readiness = store.readiness_check();

    assert!(
        readiness.schema_ready,
        "Schema should be ready after initialization"
    );
}

/// Pins the DuckDB behaviour that forces migration v2 to rebuild
/// `memory_edges` instead of altering it: plain `ADD COLUMN` works on an
/// indexed table, but `NOT NULL` can neither be added with the column nor set
/// afterwards. If this test starts failing, the rebuild can become an ALTER.
#[test]
fn duckdb_cannot_add_not_null_columns_to_indexed_table() {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE t (id VARCHAR PRIMARY KEY, a VARCHAR, tenant VARCHAR);
         CREATE INDEX idx_t_a ON t(tenant, a);
         INSERT INTO t VALUES ('1','x','t1');",
    )
    .unwrap();
    assert!(
        conn.execute_batch("ALTER TABLE t ADD COLUMN b TIMESTAMP")
            .is_ok()
    );
    assert!(
        conn.execute_batch("ALTER TABLE t ADD COLUMN c TIMESTAMP NOT NULL DEFAULT now()")
            .is_err()
    );
    assert!(
        conn.execute_batch("ALTER TABLE t ALTER COLUMN b SET NOT NULL")
            .is_err()
    );
}

const V1_DDL: &str = r#"
    CREATE TABLE schema_version (
        version INTEGER PRIMARY KEY,
        applied_at TIMESTAMP DEFAULT (now()),
        description VARCHAR
    );
    INSERT INTO schema_version (version, description) VALUES (1, 'Initial schema with soft-delete support');
    CREATE TABLE memory_nodes (
        id VARCHAR PRIMARY KEY, label VARCHAR NOT NULL, properties VARCHAR,
        tenant_id VARCHAR NOT NULL, memory_id VARCHAR,
        created_at TIMESTAMP DEFAULT (now()), updated_at TIMESTAMP DEFAULT (now()),
        seq BIGINT DEFAULT 0, deleted_at TIMESTAMP
    );
    CREATE INDEX idx_nodes_tenant ON memory_nodes(tenant_id);
    CREATE TABLE memory_edges (
        id VARCHAR PRIMARY KEY, source_id VARCHAR NOT NULL, target_id VARCHAR NOT NULL,
        relation VARCHAR NOT NULL, properties VARCHAR, tenant_id VARCHAR NOT NULL,
        weight DOUBLE DEFAULT 1.0, created_at TIMESTAMP DEFAULT (now()),
        seq BIGINT DEFAULT 0, deleted_at TIMESTAMP
    );
    CREATE INDEX idx_edges_tenant_source ON memory_edges(tenant_id, source_id);
    CREATE INDEX idx_edges_tenant_target ON memory_edges(tenant_id, target_id);
    CREATE INDEX idx_edges_tenant_deleted ON memory_edges(tenant_id, deleted_at);
    CREATE INDEX idx_edges_source_lookup ON memory_edges(source_id);
    CREATE INDEX idx_edges_target_lookup ON memory_edges(target_id);
    INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES
        ('a', 'A', '{}', 't1'), ('b', 'B', '{}', 't1'), ('c', 'C', '{}', 't1'),
        ('x', 'X', '{}', 't1'), ('y', 'Y', '{}', 't1');
    INSERT INTO memory_edges (id, source_id, target_id, relation, properties, tenant_id, created_at, seq) VALUES
        ('e1', 'a', 'b', 'RELATES_TO', '{"k":1}', 't1', TIMESTAMP '2024-05-01 10:00:00', 1),
        ('e2', 'b', 'c', 'has', '{"k":2}', 't1', TIMESTAMP '2024-06-01 11:30:00.25', 2),
        ('e3', 'x', 'y', 'generalizes', NULL, 't1', TIMESTAMP '2024-07-01 00:00:00', 3),
        ('e4', 'a', 'c', 'supersedes', '{}', 't1', TIMESTAMP '2024-08-01 00:00:00', 4);
"#;

#[derive(Debug, PartialEq)]
struct EdgeRow {
    id: String,
    source: String,
    target: String,
    relation: String,
    properties: serde_json::Value,
    weight: f64,
    created_at: String,
    valid_from: String,
    invalid_at: Option<String>,
}

fn edge_rows(store: &DuckDbGraphStore) -> Vec<EdgeRow> {
    let handle = store.db_handle();
    let conn = handle.lock();
    let mut stmt = conn
        .prepare(
            "SELECT id, source_id, target_id, relation, properties, weight, \
             CAST(created_at AS VARCHAR), CAST(valid_from AS VARCHAR), CAST(invalid_at AS VARCHAR) \
             FROM memory_edges ORDER BY id",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok(EdgeRow {
            id: r.get(0)?,
            source: r.get(1)?,
            target: r.get(2)?,
            relation: r.get(3)?,
            properties: r
                .get::<_, Option<String>>(4)?
                .map(|s| serde_json::from_str(&s).unwrap())
                .unwrap_or(serde_json::Value::Null),
            weight: r.get(5)?,
            created_at: r.get(6)?,
            valid_from: r.get(7)?,
            invalid_at: r.get(8)?,
        })
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn test_fresh_store_reports_version_3() {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    assert_eq!(store.get_current_schema_version().unwrap(), 3);
    let versions: Vec<i32> = store
        .get_migration_history()
        .unwrap()
        .iter()
        .map(|r| r.version)
        .collect();
    assert_eq!(versions, vec![1, 2, 3]);
}

#[tokio::test]
async fn test_v1_file_upgrades_to_v3_and_reopen_is_noop() {
    use storage::graph::{GraphStore, TemporalFilter};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.duckdb");
    {
        let conn = duckdb::Connection::open(&path).unwrap();
        conn.execute_batch(V1_DDL).unwrap();
    }
    let config = DuckDbGraphConfig {
        path: path.to_string_lossy().to_string(),
        ..Default::default()
    };

    let store = DuckDbGraphStore::new(config.clone()).unwrap();
    assert_eq!(store.get_current_schema_version().unwrap(), 3);
    let rows = edge_rows(&store);
    assert_eq!(rows.len(), 4);

    let e1 = &rows[0];
    assert_eq!(e1.relation, "related_to");
    assert_eq!(
        e1.properties,
        serde_json::json!({"k": 1}),
        "known legacy spelling: no legacy_relation"
    );
    assert_eq!(e1.weight, 1.0);
    assert_eq!(e1.valid_from, e1.created_at);
    assert_eq!(e1.created_at, "2024-05-01 10:00:00");
    assert!(e1.invalid_at.is_none());

    let e2 = &rows[1];
    assert_eq!(e2.relation, "related_to");
    assert_eq!(
        e2.properties,
        serde_json::json!({"k": 2, "legacy_relation": "has"})
    );
    assert_eq!(e2.valid_from, "2024-06-01 11:30:00.25");

    let e3 = &rows[2];
    assert_eq!(
        e3.relation, "specializes",
        "generalizes(x, y) becomes specializes(y, x)"
    );
    assert_eq!((e3.source.as_str(), e3.target.as_str()), ("y", "x"));

    assert_eq!(rows[3].relation, "supersedes");

    let index_names: Vec<String> = {
        let handle = store.db_handle();
        let conn = handle.lock();
        let mut stmt = conn
            .prepare("SELECT index_name FROM duckdb_indexes() WHERE table_name = 'memory_edges' ORDER BY 1")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    for idx in [
        "idx_edges_tenant_relation",
        "idx_edges_tenant_invalid",
        "idx_edges_tenant_source",
    ] {
        assert!(
            index_names.iter().any(|n| n == idx),
            "missing {idx}: {index_names:?}"
        );
    }

    // Migrated edges are visible through the normal read path.
    let ctx = mk_core::types::TenantContext::new(
        mk_core::types::TenantId::new("t1".to_string()).unwrap(),
        mk_core::types::UserId::new("u".to_string()).unwrap(),
    );
    let n = store
        .get_neighbors(ctx, "a", TemporalFilter::current())
        .await
        .unwrap();
    assert_eq!(n.len(), 2);

    // v3: identity is (tenant_id, id) on every graph table.
    {
        let handle = store.db_handle();
        let conn = handle.lock();
        for table in ["memory_nodes", "memory_edges", "entities", "entity_edges"] {
            let pk: String = conn
                .query_row(
                    "SELECT CAST(constraint_column_names AS VARCHAR) FROM duckdb_constraints() \
                     WHERE table_name = ? AND constraint_type = 'PRIMARY KEY'",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pk, "[tenant_id, id]", "{table}");
        }
        let change_seq: i64 = conn
            .query_row(
                "SELECT change_seq FROM memory_edges WHERE id = 'e4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(change_seq, 4, "change_seq starts at the row's seq");
    }
    // A migrated id can now be reused by another tenant.
    let ctx2 = mk_core::types::TenantContext::new(
        mk_core::types::TenantId::new("t2".to_string()).unwrap(),
        mk_core::types::UserId::new("u".to_string()).unwrap(),
    );
    store
        .add_node(
            ctx2,
            storage::graph::GraphNode {
                id: "a".into(),
                label: "Other".into(),
                properties: serde_json::json!({}),
                tenant_id: "t2".into(),
                memory_id: None,
            },
        )
        .await
        .unwrap();
    let rows = edge_rows(&store);

    drop(store);
    let reopened = DuckDbGraphStore::new(config).unwrap();
    assert_eq!(reopened.get_current_schema_version().unwrap(), 3);
    assert_eq!(reopened.get_migration_history().unwrap().len(), 3);
    assert_eq!(
        edge_rows(&reopened),
        rows,
        "re-opening must not change data"
    );
}
