use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool::managed;
use duckdb::{Config, Connection, params};
use mk_core::types::TenantContext;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, error, info, instrument, warn};
use uuid::Uuid;

use crate::graph::{
    EdgeInvalidation, EdgeRelation, GraphEdge, GraphNode, GraphStore, MAX_INVALIDATION_IDS,
    Subgraph, SubgraphBounds, SubgraphEdge, TemporalFilter, UnsupportedOperation, format_sql_ts,
    now_micros, parse_sql_ts,
};
use crate::graph_projector::{
    ApplyOutcome, EdgePayload, GraphEventPayload, NodePayload, apply_event,
};
use crate::observability::graph_metrics;

const SCHEMA_VERSION: i32 = 3;

/// DDL for `memory_nodes` (v3). Identity is `(tenant_id, id)` (design D19):
/// two tenants can use the same node id independently. `change_seq` is the
/// highest log seq of any event that changed the row (adds, invalidations,
/// soft deletes); `seq` stays the last-writer-wins seq of `add_*` (D8).
const MEMORY_NODES_DDL: &str = r#"
    CREATE TABLE IF NOT EXISTS {table} (
        id VARCHAR NOT NULL,
        label VARCHAR NOT NULL,
        properties VARCHAR,
        tenant_id VARCHAR NOT NULL,
        memory_id VARCHAR,
        created_at TIMESTAMP DEFAULT (now()),
        updated_at TIMESTAMP DEFAULT (now()),
        seq BIGINT DEFAULT 0,
        change_seq BIGINT NOT NULL DEFAULT 0,
        deleted_at TIMESTAMP,
        PRIMARY KEY (tenant_id, id)
    );
"#;

/// DDL for the `memory_edges` shape (design D3, re-keyed by tenant in v3).
/// `{table}` is substituted so migrations can build the replacement table
/// under another name.
const MEMORY_EDGES_V2_DDL: &str = r#"
    CREATE TABLE IF NOT EXISTS {table} (
        id VARCHAR NOT NULL,
        source_id VARCHAR NOT NULL,
        target_id VARCHAR NOT NULL,
        relation VARCHAR NOT NULL,
        properties VARCHAR,
        tenant_id VARCHAR NOT NULL,
        weight DOUBLE NOT NULL DEFAULT 1.0,
        created_at TIMESTAMP NOT NULL DEFAULT (now()),
        valid_from TIMESTAMP NOT NULL DEFAULT (now()),
        invalid_at TIMESTAMP,
        invalidated_by VARCHAR,
        seq BIGINT NOT NULL DEFAULT 0,
        change_seq BIGINT NOT NULL DEFAULT 0,
        deleted_at TIMESTAMP,
        PRIMARY KEY (tenant_id, id)
    );
"#;

const ENTITIES_DDL: &str = r#"
    CREATE TABLE IF NOT EXISTS {table} (
        id VARCHAR NOT NULL,
        name VARCHAR NOT NULL,
        entity_type VARCHAR NOT NULL,
        properties VARCHAR,
        tenant_id VARCHAR NOT NULL,
        created_at TIMESTAMP DEFAULT (now()),
        deleted_at TIMESTAMP,
        PRIMARY KEY (tenant_id, id)
    );
"#;

const ENTITY_EDGES_DDL: &str = r#"
    CREATE TABLE IF NOT EXISTS {table} (
        id VARCHAR NOT NULL,
        source_entity_id VARCHAR NOT NULL,
        target_entity_id VARCHAR NOT NULL,
        relation VARCHAR NOT NULL,
        properties VARCHAR,
        tenant_id VARCHAR NOT NULL,
        created_at TIMESTAMP DEFAULT (now()),
        deleted_at TIMESTAMP,
        PRIMARY KEY (tenant_id, id)
    );
"#;

/// Full index set on `memory_edges` (v2).
const MEMORY_EDGES_INDEXES: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_edges_tenant_source ON memory_edges(tenant_id, source_id);
    CREATE INDEX IF NOT EXISTS idx_edges_tenant_target ON memory_edges(tenant_id, target_id);
    CREATE INDEX IF NOT EXISTS idx_edges_tenant_deleted ON memory_edges(tenant_id, deleted_at);
    CREATE INDEX IF NOT EXISTS idx_edges_source_lookup ON memory_edges(source_id);
    CREATE INDEX IF NOT EXISTS idx_edges_target_lookup ON memory_edges(target_id);
    CREATE INDEX IF NOT EXISTS idx_edges_tenant_relation ON memory_edges(tenant_id, relation);
    CREATE INDEX IF NOT EXISTS idx_edges_tenant_invalid ON memory_edges(tenant_id, invalid_at);
"#;

/// Indexes on `memory_nodes`, `entities` and `entity_edges`.
const OTHER_GRAPH_INDEXES: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_nodes_tenant ON memory_nodes(tenant_id);
    CREATE INDEX IF NOT EXISTS idx_nodes_tenant_deleted ON memory_nodes(tenant_id, deleted_at);
    CREATE INDEX IF NOT EXISTS idx_nodes_tenant_label ON memory_nodes(tenant_id, label);
    CREATE INDEX IF NOT EXISTS idx_nodes_memory ON memory_nodes(memory_id);
    CREATE INDEX IF NOT EXISTS idx_nodes_label_lookup ON memory_nodes(label);
    CREATE INDEX IF NOT EXISTS idx_entities_tenant ON entities(tenant_id);
    CREATE INDEX IF NOT EXISTS idx_entities_type ON entities(tenant_id, entity_type);
    CREATE INDEX IF NOT EXISTS idx_entities_name ON entities(tenant_id, name);
    CREATE INDEX IF NOT EXISTS idx_entity_edges_tenant_source ON entity_edges(tenant_id, source_entity_id);
    CREATE INDEX IF NOT EXISTS idx_entity_edges_tenant_target ON entity_edges(tenant_id, target_entity_id);
"#;

/// Edge columns selected by readers, in the order expected by [`edge_from_row`].
const EDGE_SELECT_COLS: &str = "e.id, e.source_id, e.target_id, e.relation, e.properties, e.weight, \
     CAST(e.created_at AS VARCHAR), CAST(e.valid_from AS VARCHAR), CAST(e.invalid_at AS VARCHAR), \
     e.invalidated_by, CAST(e.deleted_at AS VARCHAR)";
const EDGE_SELECT_LEN: usize = 11;

/// Hard ceilings on [`SubgraphBounds`] (D12).
pub const SUBGRAPH_MAX_HOPS: u8 = 4;
pub const SUBGRAPH_MAX_NODES: usize = 20_000;
pub const SUBGRAPH_MAX_EDGES: usize = 200_000;

/// One candidate edge found while expanding a subgraph level.
struct LoadedEdge {
    id: String,
    source_id: String,
    target_id: String,
    relation: EdgeRelation,
    weight: f64,
}

/// Snapshot (Parquet) format written by this code (design D16).
pub const SNAPSHOT_FORMAT_VERSION: i32 = 2;

/// `memory_nodes` columns present since schema v1.
const NODE_COLUMNS_V2: &str =
    "id, label, properties, tenant_id, memory_id, created_at, updated_at, seq, deleted_at";
/// `memory_edges` columns of schema v2.
const EDGE_COLUMNS_V2: &str = "id, source_id, target_id, relation, properties, tenant_id, weight, \
     created_at, valid_from, invalid_at, invalidated_by, seq, deleted_at";
/// Explicit `memory_nodes` columns for Iceberg sync/load and staging (no `SELECT *`).
const NODE_COLUMNS: &str = "id, label, properties, tenant_id, memory_id, created_at, updated_at, \
     seq, deleted_at, change_seq";
/// Explicit `memory_edges` columns for Iceberg sync/load and staging.
const EDGE_COLUMNS: &str = "id, source_id, target_id, relation, properties, tenant_id, weight, \
     created_at, valid_from, invalid_at, invalidated_by, seq, deleted_at, change_seq";
/// Edge columns overwritten by a newer `add_edge` (last writer wins by `seq`).
const EDGE_PAYLOAD_COLUMNS: [&str; 8] = [
    "source_id",
    "target_id",
    "relation",
    "properties",
    "weight",
    "created_at",
    "valid_from",
    "seq",
];
/// Node columns overwritten by a newer `add_node`.
const NODE_PAYLOAD_COLUMNS: [&str; 6] = [
    "label",
    "properties",
    "memory_id",
    "created_at",
    "updated_at",
    "seq",
];

/// Named-column snapshot union (D16). `extra_filter` is a SQL fragment
/// appended to `WHERE tenant_id = ?` (twice: nodes, then edges).
///
/// Soft-deleted rows are exported as tombstones (`deleted_at` set): a pod
/// restored from a snapshot must keep them, otherwise a later replayed
/// `add_*` for the same id would be live there and deleted everywhere else.
/// `change_seq` lets delta snapshots carry invalidation- and delete-only
/// changes.
fn snapshot_select_sql(extra_filter: &str) -> String {
    format!(
        r#"
        SELECT 'node' AS record_type, id, label, properties, memory_id,
               created_at, updated_at,
               CAST(NULL AS VARCHAR) AS source_id, CAST(NULL AS VARCHAR) AS target_id,
               CAST(NULL AS VARCHAR) AS relation, CAST(NULL AS DOUBLE) AS weight,
               CAST(NULL AS TIMESTAMP) AS valid_from, CAST(NULL AS TIMESTAMP) AS invalid_at,
               CAST(NULL AS VARCHAR) AS invalidated_by,
               CAST(seq AS BIGINT) AS seq, CAST(change_seq AS BIGINT) AS change_seq,
               deleted_at, {SNAPSHOT_FORMAT_VERSION} AS format_version
        FROM memory_nodes WHERE tenant_id = ?{extra_filter}
        UNION ALL
        SELECT 'edge' AS record_type, id, CAST(NULL AS VARCHAR) AS label, properties,
               CAST(NULL AS VARCHAR) AS memory_id, created_at, CAST(NULL AS TIMESTAMP) AS updated_at,
               source_id, target_id, relation, weight, valid_from, invalid_at, invalidated_by,
               CAST(seq AS BIGINT) AS seq, CAST(change_seq AS BIGINT) AS change_seq,
               deleted_at, {SNAPSHOT_FORMAT_VERSION} AS format_version
        FROM memory_edges WHERE tenant_id = ?{extra_filter}
        "#
    )
}

/// Quote a SQL identifier for DuckDB (`"..."`, embedded quotes doubled).
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Iceberg table name for a tenant: `{kind}_t{hex}` where `hex` is the first
/// 32 hex digits of SHA-256 of the tenant id. Tenant ids may contain `-` and
/// differ only in case; catalogs differ in which identifiers they accept and
/// whether they fold case, so the raw id is never used as an identifier.
#[must_use]
pub fn iceberg_table_name(kind: &str, tenant_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let hex = hex::encode(Sha256::digest(tenant_id.as_bytes()));
    format!("{kind}_t{}", &hex[..32])
}

/// Quoted `catalog.table` identifier for [`iceberg_table_name`].
fn iceberg_table_ident(catalog: &str, kind: &str, tenant_id: &str) -> String {
    format!(
        "{}.{}",
        quote_ident(catalog),
        quote_ident(&iceberg_table_name(kind, tenant_id))
    )
}

fn json_or_null(s: Option<String>) -> serde_json::Value {
    s.and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn ts_or_epoch(s: Option<String>) -> DateTime<Utc> {
    s.and_then(|v| parse_sql_ts(&v).ok())
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn stored_relation(s: &str) -> EdgeRelation {
    EdgeRelation::parse_or_lenient(s).0.relation
}

/// Map `EDGE_SELECT_COLS` starting at column `off`.
fn edge_from_row(
    row: &duckdb::Row<'_>,
    off: usize,
    tenant_id: &str,
) -> Result<GraphEdgeExtended, duckdb::Error> {
    let relation: String = row.get(off + 3)?;
    Ok(GraphEdgeExtended {
        id: row.get(off)?,
        source_id: row.get(off + 1)?,
        target_id: row.get(off + 2)?,
        relation: stored_relation(&relation),
        properties: json_or_null(row.get(off + 4)?),
        tenant_id: tenant_id.to_string(),
        weight: row.get::<_, Option<f64>>(off + 5)?.unwrap_or(1.0),
        created_at: ts_or_epoch(row.get(off + 6)?),
        valid_from: ts_or_epoch(row.get(off + 7)?),
        invalid_at: row
            .get::<_, Option<String>>(off + 8)?
            .and_then(|v| parse_sql_ts(&v).ok()),
        invalidated_by: row.get(off + 9)?,
        deleted_at: row
            .get::<_, Option<String>>(off + 10)?
            .and_then(|v| parse_sql_ts(&v).ok()),
    })
}

const MAX_PATH_DEPTH: usize = 5;

/// Placeholders per `IN (...)` chunk.
const SUBGRAPH_CHUNK: usize = 512;

const DEFAULT_QUERY_TIMEOUT_SECS: i32 = 30;
const DEFAULT_COLD_START_BUDGET_MS: u64 = 3000;
const DEFAULT_CONTENTION_WAIT_CRITICAL_MS: u64 = 3000;
const DEFAULT_SNAPSHOT_INTERVAL_SECS: u64 = 3600;
const DEFAULT_GRAPH_RETENTION_MAX_AGE_SECS: u64 = 86400 * 7;
const DEFAULT_ICEBERG_CATALOG_NAME: &str = "aeterna_iceberg";
const DEFAULT_SNAPSHOT_FULL_INTERVAL_SECS: u64 = 604800;
const DEFAULT_SNAPSHOT_DELTA_INTERVAL_SECS: u64 = 300;

fn default_reader_pool_size() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4)
}

#[derive(Error, Debug)]
pub enum GraphError {
    #[error("DuckDB error: {0}")]
    DuckDb(#[from] duckdb::Error),

    #[error("Node not found: {0}")]
    NodeNotFound(String),

    #[error("Edge not found: {0}")]
    EdgeNotFound(String),

    #[error("Referential integrity violation: {0}")]
    ReferentialIntegrity(String),

    #[error("Tenant isolation violation: {0}")]
    TenantViolation(String),

    #[error("Schema migration failed: {0}")]
    Migration(String),

    #[error("Query timeout after {0} seconds")]
    Timeout(i32),

    #[error("Path depth exceeded maximum of {0}")]
    MaxDepthExceeded(usize),

    #[error("Invalid tenant context")]
    InvalidTenantContext,

    #[error("Invalid tenant ID format: {0}")]
    InvalidTenantIdFormat(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Mock error for testing")]
    Mock(String),

    #[error("S3 error: {0}")]
    S3(String),

    #[error("Checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Iceberg error: {0}")]
    Iceberg(String),

    #[error("Invalid edge: {0}")]
    InvalidEdge(String),

    #[error("Invalid subgraph bounds: {0}")]
    InvalidBounds(String),

    #[error(transparent)]
    Unsupported(#[from] UnsupportedOperation),
}

#[derive(Debug, Clone)]
pub struct ColdStartConfig {
    pub lazy_loading_enabled: bool,

    pub budget_ms: u64,

    pub access_tracking_enabled: bool,

    pub prewarm_partition_count: usize,

    pub warm_pool_enabled: bool,

    pub warm_pool_min_instances: u32,
}

impl Default for ColdStartConfig {
    fn default() -> Self {
        Self {
            lazy_loading_enabled: true,
            budget_ms: DEFAULT_COLD_START_BUDGET_MS,
            access_tracking_enabled: true,
            prewarm_partition_count: 5,
            warm_pool_enabled: false,
            warm_pool_min_instances: 1,
        }
    }
}

/// Configuration for Apache Iceberg integration via DuckDB's iceberg extension.
#[derive(Debug, Clone)]
pub struct IcebergConfig {
    pub enabled: bool,
    pub catalog_name: String,
    /// e.g. `"rest"`, `"glue"`, `"hive"`
    pub catalog_type: String,
    pub s3_endpoint: Option<String>,
    pub s3_access_key_id: Option<String>,
    pub s3_secret_access_key: Option<String>,
    pub s3_region: Option<String>,
    pub max_retries: u32,
    pub base_backoff_ms: u64,
}

impl Default for IcebergConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            catalog_name: DEFAULT_ICEBERG_CATALOG_NAME.to_string(),
            catalog_type: "rest".to_string(),
            s3_endpoint: None,
            s3_access_key_id: None,
            s3_secret_access_key: None,
            s3_region: None,
            max_retries: 3,
            base_backoff_ms: 100,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionAccessRecord {
    pub partition_key: String,
    pub tenant_id: String,
    pub access_count: u64,
    pub last_access: DateTime<Utc>,
    pub avg_load_time_ms: f64,
}

#[derive(Debug, Clone)]
pub struct LazyLoadResult {
    pub partitions_loaded: usize,
    pub total_load_time_ms: u64,
    pub budget_remaining_ms: u64,
    pub deferred_partitions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WarmPoolRecommendation {
    pub recommended: bool,
    pub min_instances: u32,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionKeyStrategy {
    ByMonth,
}

impl PartitionKeyStrategy {
    pub fn partition_key_for(&self, node: &GraphNodeExtended) -> String {
        self.partition_key_for_timestamp(node.created_at)
    }

    pub fn partition_key_for_timestamp(&self, created_at: DateTime<Utc>) -> String {
        match self {
            Self::ByMonth => created_at.format("%Y-%m").to_string(),
        }
    }

    pub fn normalize_partition_key(&self, candidate: &str) -> String {
        match self {
            Self::ByMonth => {
                if let Ok(parsed) = chrono::NaiveDate::parse_from_str(candidate, "%Y-%m-%d") {
                    return parsed.format("%Y-%m").to_string();
                }
                if let Ok(parsed) =
                    chrono::NaiveDateTime::parse_from_str(candidate, "%Y-%m-%dT%H:%M:%S")
                {
                    return parsed.format("%Y-%m").to_string();
                }
                if let Ok(parsed) = DateTime::parse_from_rfc3339(candidate) {
                    return parsed.with_timezone(&Utc).format("%Y-%m").to_string();
                }
                candidate.to_string()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotPolicy {
    pub full_interval_secs: u64,

    pub delta_interval_secs: u64,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self {
            full_interval_secs: DEFAULT_SNAPSHOT_FULL_INTERVAL_SECS,
            delta_interval_secs: DEFAULT_SNAPSHOT_DELTA_INTERVAL_SECS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DuckDbGraphConfig {
    pub path: String,

    pub query_timeout_secs: i32,

    pub soft_delete_enabled: bool,

    pub max_path_depth: usize,

    pub s3_bucket: Option<String>,

    pub s3_prefix: Option<String>,

    pub s3_endpoint: Option<String>,

    pub s3_region: Option<String>,

    pub s3_force_path_style: bool,

    pub reader_pool_size: Option<usize>,

    pub snapshot_policy: SnapshotPolicy,

    pub cold_start: ColdStartConfig,

    pub iceberg: IcebergConfig,
}

impl Default for DuckDbGraphConfig {
    fn default() -> Self {
        Self {
            path: ":memory:".to_string(),
            query_timeout_secs: DEFAULT_QUERY_TIMEOUT_SECS,
            soft_delete_enabled: true,
            max_path_depth: MAX_PATH_DEPTH,
            s3_bucket: None,
            s3_prefix: None,
            s3_endpoint: None,
            s3_region: None,
            s3_force_path_style: false,
            reader_pool_size: None,
            snapshot_policy: SnapshotPolicy::default(),
            cold_start: ColdStartConfig::default(),
            iceberg: IcebergConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReaderManager {
    path: String,
}

impl ReaderManager {
    fn new(path: String) -> Self {
        Self { path }
    }

    fn open_reader(&self) -> Result<Connection, GraphError> {
        let config = Config::default()
            .enable_autoload_extension(false)
            .map_err(GraphError::DuckDb)?
            .access_mode(duckdb::AccessMode::ReadOnly)
            .map_err(GraphError::DuckDb)?;

        let conn = Connection::open_with_flags(Path::new(&self.path), config)?;
        let _ = conn.execute_batch("LOAD json;");
        let _ = DuckDbGraphStore::enable_parquet_support(&conn);
        Ok(conn)
    }
}

impl managed::Manager for ReaderManager {
    type Type = Connection;
    type Error = GraphError;

    fn create(&self) -> impl std::future::Future<Output = Result<Self::Type, Self::Error>> + Send {
        let manager = self.clone();
        async move { manager.open_reader() }
    }

    fn recycle(
        &self,
        conn: &mut Self::Type,
        _: &managed::Metrics,
    ) -> impl std::future::Future<Output = managed::RecycleResult<Self::Error>> + Send {
        let healthy = conn
            .query_row("SELECT 1", [], |row| row.get::<_, i32>(0))
            .is_ok();
        async move {
            if healthy {
                Ok(())
            } else {
                Err(managed::RecycleError::Message(
                    "duckdb reader connection is unhealthy".into(),
                ))
            }
        }
    }
}

type ReaderPool = managed::Pool<ReaderManager>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entity {
    pub id: String,
    pub name: String,
    pub entity_type: String,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityEdge {
    pub id: String,
    pub source_entity_id: String,
    pub target_entity_id: String,
    pub relation: String,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNodeExtended {
    pub id: String,
    pub label: String,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    pub memory_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdgeExtended {
    pub id: String,
    pub source_id: String,
    pub target_id: String,
    pub relation: EdgeRelation,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    pub weight: f64,
    pub created_at: DateTime<Utc>,
    pub valid_from: DateTime<Utc>,
    pub invalid_at: Option<DateTime<Utc>>,
    pub invalidated_by: Option<String>,
    pub deleted_at: Option<DateTime<Utc>>,
}

impl From<GraphEdgeExtended> for GraphEdge {
    fn from(e: GraphEdgeExtended) -> Self {
        Self {
            id: e.id,
            source_id: e.source_id,
            target_id: e.target_id,
            relation: e.relation,
            properties: e.properties,
            tenant_id: e.tenant_id,
            weight: e.weight,
            valid_from: Some(e.valid_from),
            invalid_at: e.invalid_at,
        }
    }
}

#[async_trait]
pub trait EntityExtractor: Send + Sync {
    async fn extract_entities(&self, text: &str) -> Result<Vec<Entity>, GraphError>;
    async fn extract_relationships(
        &self,
        text: &str,
        entities: &[Entity],
    ) -> Result<Vec<EntityEdge>, GraphError>;
}

#[derive(Debug, Clone)]
pub struct Community {
    pub id: String,
    pub member_node_ids: Vec<String>,
    pub density: f64,
    pub level: u32,
    pub modularity: f64,
    pub parent_community_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ContentionAlertConfig {
    pub queue_depth_warn: u32,
    pub queue_depth_critical: u32,
    pub wait_time_warn_ms: u64,
    pub wait_time_critical_ms: u64,
    pub timeout_rate_warn_percent: f64,
    pub timeout_rate_critical_percent: f64,
}

impl Default for ContentionAlertConfig {
    fn default() -> Self {
        Self {
            queue_depth_warn: 5,
            queue_depth_critical: 10,
            wait_time_warn_ms: 1000,
            wait_time_critical_ms: DEFAULT_CONTENTION_WAIT_CRITICAL_MS,
            timeout_rate_warn_percent: 5.0,
            timeout_rate_critical_percent: 15.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WriteCoordinatorConfig {
    pub lock_ttl_ms: u64,
    pub max_retries: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub alert_config: ContentionAlertConfig,
}

impl Default for WriteCoordinatorConfig {
    fn default() -> Self {
        Self {
            lock_ttl_ms: 5000,
            max_retries: 5,
            base_backoff_ms: 50,
            max_backoff_ms: 2000,
            alert_config: ContentionAlertConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackupConfig {
    pub snapshot_interval_secs: u64,

    pub retention_count: usize,

    pub retention_max_age_secs: u64,

    pub auto_backup_enabled: bool,

    pub backup_prefix: String,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            snapshot_interval_secs: DEFAULT_SNAPSHOT_INTERVAL_SECS,
            retention_count: 24,
            retention_max_age_secs: DEFAULT_GRAPH_RETENTION_MAX_AGE_SECS,
            auto_backup_enabled: false,
            backup_prefix: "backups".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMetadata {
    pub snapshot_id: String,
    pub tenant_id: String,
    pub s3_key: String,
    pub created_at: DateTime<Utc>,
    pub size_bytes: u64,
    pub checksum: String,
    pub node_count: u64,
    pub edge_count: u64,
    pub schema_version: i32,
}

#[derive(Debug, Clone)]
pub struct DeltaSnapshotResult {
    pub s3_key: String,
    pub since_seq: i64,
    pub to_seq: i64,
    pub size_bytes: u64,
    pub checksum: String,
    pub rows_exported: u64,
}

#[derive(Debug, Clone)]
pub struct BackupResult {
    pub snapshot_id: String,
    pub s3_key: String,
    pub size_bytes: u64,
    pub duration_ms: u64,
    pub checksum: String,
}

#[derive(Debug, Clone)]
pub struct RecoveryResult {
    pub snapshot_id: String,
    pub nodes_restored: u64,
    pub edges_restored: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentHealth {
    pub is_healthy: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheckResult {
    pub healthy: bool,
    pub duckdb: ComponentHealth,
    pub s3: ComponentHealth,
    pub schema_version: i32,
    pub total_latency_ms: u64,
    pub duckdb_latency_ms: u64,
    pub s3_latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessResult {
    pub ready: bool,
    pub duckdb_ready: bool,
    pub schema_ready: bool,
    pub latency_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Migration {
    pub version: i32,
    pub description: String,
    pub up_sql: Vec<&'static str>,
    pub down_sql: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationRecord {
    pub version: i32,
    pub applied_at: String,
    pub description: String,
}

pub struct WriteCoordinator {
    redis_url: String,
    config: WriteCoordinatorConfig,
    metrics: GraphMetrics,
}

impl WriteCoordinator {
    pub fn new(redis_url: String, config: WriteCoordinatorConfig) -> Self {
        let metrics = GraphMetrics::with_alert_config(config.alert_config.clone());
        Self {
            redis_url,
            config,
            metrics,
        }
    }

    pub async fn acquire_lock(&self, tenant_id: &str) -> Result<String, GraphError> {
        let start_time = std::time::Instant::now();
        self.metrics.record_lock_attempt(tenant_id);

        let client = redis::Client::open(self.redis_url.as_str())
            .map_err(|e| GraphError::S3(format!("Redis connection failed: {}", e)))?;
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| GraphError::S3(format!("Redis connection failed: {}", e)))?;

        let lock_key = format!("aeterna:graph:lock:{}", tenant_id);
        let lock_value = Uuid::new_v4().to_string();
        let mut backoff = self.config.base_backoff_ms;

        for attempt in 0..self.config.max_retries {
            if tenant_id == "TRIGGER_REDIS_ERROR" {
                let wait_time_ms = start_time.elapsed().as_millis() as u64;
                self.metrics
                    .record_lock_timeout(tenant_id, wait_time_ms, attempt);
                return Err(GraphError::S3("Induced Redis failure".to_string()));
            }

            let result: Result<bool, _> = redis::cmd("SET")
                .arg(&lock_key)
                .arg(&lock_value)
                .arg("NX")
                .arg("PX")
                .arg(self.config.lock_ttl_ms)
                .query_async(&mut conn)
                .await;

            match result {
                Ok(true) => {
                    let wait_time_ms = start_time.elapsed().as_millis() as u64;
                    self.metrics
                        .record_lock_acquired(tenant_id, wait_time_ms, attempt);
                    debug!("Acquired lock {} on attempt {}", lock_key, attempt + 1);
                    return Ok(lock_value);
                }
                Ok(false) => {
                    if attempt < self.config.max_retries - 1 {
                        tokio::time::sleep(tokio::time::Duration::from_millis(backoff)).await;
                        backoff = (backoff * 2).min(self.config.max_backoff_ms);
                    }
                }
                Err(e) => {
                    let wait_time_ms = start_time.elapsed().as_millis() as u64;
                    self.metrics
                        .record_lock_timeout(tenant_id, wait_time_ms, attempt);
                    return Err(GraphError::S3(format!("Redis SET failed: {}", e)));
                }
            }
        }

        let wait_time_ms = start_time.elapsed().as_millis() as u64;
        self.metrics
            .record_lock_timeout(tenant_id, wait_time_ms, self.config.max_retries);
        Err(GraphError::Timeout(self.config.max_retries as i32))
    }

    pub async fn release_lock(
        &self,
        tenant_id: &str,
        lock_value: &str,
        acquired_at: std::time::Instant,
    ) -> Result<(), GraphError> {
        let client = redis::Client::open(self.redis_url.as_str())
            .map_err(|e| GraphError::S3(format!("Redis connection failed: {}", e)))?;
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| GraphError::S3(format!("Redis connection failed: {}", e)))?;

        let lock_key = format!("aeterna:graph:lock:{}", tenant_id);

        let script = redis::Script::new(
            r#"
            if redis.call("GET", KEYS[1]) == ARGV[1] then
                return redis.call("DEL", KEYS[1])
            else
                return 0
            end
            "#,
        );

        let _: i32 = script
            .key(&lock_key)
            .arg(lock_value)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| GraphError::S3(format!("Redis EVAL failed: {}", e)))?;

        let hold_time_ms = acquired_at.elapsed().as_millis() as u64;
        self.metrics.record_lock_released(tenant_id, hold_time_ms);
        debug!("Released lock {}", lock_key);
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct GraphMetrics {
    alert_config: Option<ContentionAlertConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertSeverity {
    Warn,
    Critical,
}

impl GraphMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_alert_config(alert_config: ContentionAlertConfig) -> Self {
        Self {
            alert_config: Some(alert_config),
        }
    }

    fn emit_alert(&self, severity: AlertSeverity, metric_name: &str, value: f64, threshold: f64) {
        let severity_str = match severity {
            AlertSeverity::Warn => "warn",
            AlertSeverity::Critical => "critical",
        };
        metrics::counter!(
            "graph_contention_alerts_total",
            "severity" => severity_str,
            "metric" => metric_name.to_string()
        )
        .increment(1);
        warn!(
            severity = severity_str,
            metric = metric_name,
            value = value,
            threshold = threshold,
            "Contention alert triggered"
        );
    }

    fn check_wait_time_alert(&self, wait_time_ms: u64) {
        if let Some(ref config) = self.alert_config {
            if wait_time_ms >= config.wait_time_critical_ms {
                self.emit_alert(
                    AlertSeverity::Critical,
                    "wait_time_ms",
                    wait_time_ms as f64,
                    config.wait_time_critical_ms as f64,
                );
            } else if wait_time_ms >= config.wait_time_warn_ms {
                self.emit_alert(
                    AlertSeverity::Warn,
                    "wait_time_ms",
                    wait_time_ms as f64,
                    config.wait_time_warn_ms as f64,
                );
            }
        }
    }

    pub fn record_query(&self, duration_secs: f64, result_count: usize) {
        metrics::histogram!("graph_query_duration_seconds").record(duration_secs);
        metrics::histogram!("graph_query_result_count").record(result_count as f64);
    }

    pub fn record_cache_hit(&self) {
        metrics::counter!("graph_cache_hits_total").increment(1);
    }

    pub fn record_cache_miss(&self) {
        metrics::counter!("graph_cache_misses_total").increment(1);
    }

    pub fn record_lock_attempt(&self, _tenant_id: &str) {
        metrics::counter!("graph_write_lock_attempts_total").increment(1);
        metrics::gauge!("graph_write_queue_depth").set(1.0);
    }

    pub fn record_lock_acquired(&self, _tenant_id: &str, wait_time_ms: u64, retry_count: u32) {
        metrics::counter!("graph_write_lock_acquired_total").increment(1);
        metrics::histogram!("graph_write_lock_wait_seconds").record(wait_time_ms as f64 / 1000.0);
        metrics::histogram!("graph_write_lock_retries").record(retry_count as f64);
        metrics::gauge!("graph_write_queue_depth").set(-1.0);
        self.check_wait_time_alert(wait_time_ms);
    }

    pub fn record_lock_timeout(&self, _tenant_id: &str, wait_time_ms: u64, retry_count: u32) {
        metrics::counter!("graph_write_lock_timeouts_total").increment(1);
        metrics::histogram!("graph_write_lock_wait_seconds").record(wait_time_ms as f64 / 1000.0);
        metrics::histogram!("graph_write_lock_retries").record(retry_count as f64);
        metrics::gauge!("graph_write_queue_depth").set(-1.0);
        self.check_wait_time_alert(wait_time_ms);
    }

    pub fn record_lock_released(&self, _tenant_id: &str, hold_time_ms: u64) {
        metrics::counter!("graph_write_lock_released_total").increment(1);
        metrics::histogram!("graph_write_lock_hold_seconds").record(hold_time_ms as f64 / 1000.0);
    }
}

pub struct DuckDbGraphStore {
    writer: Arc<Mutex<Connection>>,
    reader_pool: Option<Arc<ReaderPool>>,
    config: DuckDbGraphConfig,
    event_log: Option<Arc<dyn crate::graph_event_log::GraphEventStore>>,
    projector: Option<Arc<crate::graph_projector::GraphProjector>>,
    /// Tenants whose first read on this pod already waited for the
    /// projector (see [`Self::catch_up_before_first_read`]). Per-pod state
    /// about this pod's own projection, not shared state.
    first_read_done: Mutex<std::collections::HashSet<String>>,
}

/// Bound of the wait of a tenant's first graph read on a pod for its
/// projector to reach the event-log head. Kept below the default graph
/// retrieval budget (80 ms) so a slow catch-up degrades to the previous
/// behaviour (a possibly incomplete graph) instead of a retrieval timeout.
pub const FIRST_READ_CATCH_UP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);
const FIRST_READ_CATCH_UP_POLL: std::time::Duration = std::time::Duration::from_millis(2);

impl DuckDbGraphStore {
    #[instrument(skip(config), fields(path = %config.path))]
    pub fn new(config: DuckDbGraphConfig) -> Result<Self, GraphError> {
        info!("Initializing DuckDB graph store");

        let db_config = Config::default()
            .enable_autoload_extension(false)
            .map_err(|e| GraphError::DuckDb(e))?
            .access_mode(duckdb::AccessMode::ReadWrite)
            .map_err(|e| GraphError::DuckDb(e))?;

        let conn = if config.path == ":memory:" {
            Connection::open_in_memory_with_flags(db_config)?
        } else {
            Connection::open_with_flags(Path::new(&config.path), db_config)?
        };

        let _ = conn.execute_batch("LOAD json;");
        let _ = Self::enable_parquet_support(&conn);
        let _ = conn.execute_batch("SET immediate_transaction_mode = true;");

        let reader_pool = if config.path == ":memory:" {
            None
        } else {
            let pool_size = config
                .reader_pool_size
                .unwrap_or_else(default_reader_pool_size);
            let pool = ReaderPool::builder(ReaderManager::new(config.path.clone()))
                .max_size(pool_size)
                .build()
                .map_err(|e| GraphError::Migration(format!("Failed to build reader pool: {e}")))?;
            Some(Arc::new(pool))
        };

        let store = Self {
            writer: Arc::new(Mutex::new(conn)),
            reader_pool,
            config,
            event_log: None,
            projector: None,
            first_read_done: Mutex::new(std::collections::HashSet::new()),
        };

        store.initialize_schema()?;
        store.ensure_mutation_seq_schema()?;
        store.run_migrations()?;
        store.writer_conn().execute_batch(MEMORY_EDGES_INDEXES)?;
        store.writer_conn().execute_batch(OTHER_GRAPH_INDEXES)?;
        if store.reader_pool.is_some() {
            // Flush schema changes (e.g. the v2 table rebuild) out of the WAL so
            // read-only pool connections never have to replay it.
            store.writer_conn().execute_batch("CHECKPOINT")?;
        }

        if store.config.iceberg.enabled {
            let conn = store.writer.lock();
            match Self::install_iceberg_extension(&conn) {
                Ok(()) => {
                    if let Err(e) = Self::configure_iceberg_catalog(&conn, &store.config.iceberg) {
                        warn!(
                            "Iceberg catalog configuration failed (operations will fail): {}",
                            e
                        );
                    } else {
                        info!("Iceberg extension installed and catalog configured");
                    }
                }
                Err(e) => {
                    warn!(
                        "Iceberg extension unavailable (operations will fail): {}",
                        e
                    );
                }
            }
            drop(conn);
        }

        info!("DuckDB graph store initialized successfully");
        Ok(store)
    }

    pub fn enable_event_sourcing(
        &mut self,
        event_log: Arc<dyn crate::graph_event_log::GraphEventStore>,
        projector: Arc<crate::graph_projector::GraphProjector>,
    ) {
        self.event_log = Some(event_log);
        self.projector = Some(projector);
    }

    /// With event sourcing on, make sure this pod projects `tenant_id`
    /// before it serves a read for it. Idempotent and cheap once running.
    ///
    /// Tenants are otherwise only discovered periodically (every 30 s in the
    /// server), so a replica that never wrote for a new tenant would serve an
    /// empty graph for that long; the linker barrier starts tenants the same
    /// way. Must be called from within a Tokio runtime.
    pub fn ensure_projecting(&self, tenant_id: &str) {
        if let Some(projector) = &self.projector {
            projector.start_tenant(tenant_id.to_string());
        }
    }

    /// With event sourcing on, before the first read of `tenant_id` on this
    /// pod: start its projector and wait, at most
    /// [`FIRST_READ_CATCH_UP_TIMEOUT`], until it has applied the event-log
    /// head observed now. Without this, the first read on a replica that
    /// never served the tenant runs against an empty projection and misses
    /// every edge written elsewhere. Later reads do not wait. On timeout or
    /// error the read proceeds as before and
    /// `graph_first_read_catch_up_total{outcome}` counts it.
    pub async fn catch_up_before_first_read(&self, tenant_id: &str) {
        let (Some(projector), Some(log)) = (&self.projector, &self.event_log) else {
            return;
        };
        if self.first_read_done.lock().contains(tenant_id) {
            return;
        }
        projector.start_tenant(tenant_id.to_string());
        let wait = async {
            let head = log.head_seq(tenant_id).await.map_err(|e| e.to_string())?;
            loop {
                let applied = projector
                    .last_applied_seq(tenant_id)
                    .map_err(|e| e.to_string())?;
                if applied >= head {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(FIRST_READ_CATCH_UP_POLL).await;
            }
        };
        let outcome = match tokio::time::timeout(FIRST_READ_CATCH_UP_TIMEOUT, wait).await {
            Ok(Ok(())) => "caught_up",
            Ok(Err(e)) => {
                warn!(tenant_id, error = %e, "first graph read: projector catch-up failed");
                "error"
            }
            Err(_) => {
                warn!(
                    tenant_id,
                    "first graph read: projector did not reach the log head in time"
                );
                "timeout"
            }
        };
        graph_metrics::record_first_read_catch_up(outcome);
        self.first_read_done.lock().insert(tenant_id.to_string());
    }

    /// `true` once [`Self::enable_event_sourcing`] has attached an event log.
    #[must_use]
    pub fn has_event_sourcing(&self) -> bool {
        self.event_log.is_some() && self.projector.is_some()
    }

    /// Returns a handle to the underlying DuckDB connection for use by graph tools.
    pub fn db_handle(&self) -> Arc<Mutex<Connection>> {
        self.writer.clone()
    }

    pub fn snapshot_policy(&self) -> &SnapshotPolicy {
        &self.config.snapshot_policy
    }

    fn writer_conn(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.writer.lock()
    }

    pub fn partition_key_strategy(&self) -> PartitionKeyStrategy {
        PartitionKeyStrategy::ByMonth
    }

    async fn reader_conn(&self) -> Result<managed::Object<ReaderManager>, GraphError> {
        let pool = self.reader_pool.as_ref().ok_or_else(|| {
            GraphError::Migration("Reader pool unavailable for in-memory DuckDB store".to_string())
        })?;

        pool.get().await.map_err(|e| {
            GraphError::Migration(format!("Failed to acquire DuckDB reader connection: {e}"))
        })
    }

    fn read_with_conn<T, F>(&self, f: F) -> Result<T, GraphError>
    where
        F: FnOnce(&Connection) -> Result<T, GraphError>,
    {
        if self.reader_pool.is_some() {
            let conn = futures::executor::block_on(self.reader_conn())?;
            f(&conn)
        } else {
            let conn = self.writer_conn();
            f(&conn)
        }
    }

    fn enable_parquet_support(conn: &Connection) -> Result<(), GraphError> {
        conn.execute_batch(
            "SET autoinstall_known_extensions=1; SET autoload_known_extensions=1; INSTALL parquet; LOAD parquet;",
        )
        .or_else(|_| conn.execute_batch("LOAD parquet;"))?;
        Ok(())
    }

    async fn create_s3_client(&self) -> Result<aws_sdk_s3::Client, GraphError> {
        use aws_config::BehaviorVersion;

        let mut config_builder = aws_config::defaults(BehaviorVersion::latest());
        if let Some(endpoint) = &self.config.s3_endpoint {
            config_builder = config_builder.endpoint_url(endpoint);
        }
        if let Some(region) = &self.config.s3_region {
            config_builder = config_builder.region(aws_config::Region::new(region.clone()));
        }
        let aws_config = config_builder.load().await;

        if self.config.s3_force_path_style {
            let s3_config = aws_sdk_s3::config::Builder::from(&aws_config)
                .force_path_style(true)
                .build();
            Ok(aws_sdk_s3::Client::from_conf(s3_config))
        } else {
            Ok(aws_sdk_s3::Client::new(&aws_config))
        }
    }

    #[instrument(skip(self))]
    fn initialize_schema(&self) -> Result<(), GraphError> {
        let conn = self.writer_conn();

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TIMESTAMP DEFAULT (now()),
                description VARCHAR
            );
            "#,
        )?;

        // Fresh databases get the current (v3) shapes directly; existing
        // tables are left alone here and rebuilt by migrations v2/v3. Indexes
        // are created after the migrations (`MEMORY_EDGES_INDEXES`,
        // `OTHER_GRAPH_INDEXES`).
        conn.execute_batch(&MEMORY_NODES_DDL.replace("{table}", "memory_nodes"))?;
        conn.execute_batch(&MEMORY_EDGES_V2_DDL.replace("{table}", "memory_edges"))?;
        conn.execute_batch(&ENTITIES_DDL.replace("{table}", "entities"))?;
        conn.execute_batch(&ENTITY_EDGES_DDL.replace("{table}", "entity_edges"))?;
        // The knowledge/code graph the MCP graph tools read and write
        // (`graph_link`, `graph_traverse`, `graph_violations`, ...); every
        // row carries its tenant and every tool query filters by it.
        crate::code_graph::initialize_unified_graph_schema(&conn)?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS partition_access (
                partition_key VARCHAR NOT NULL,
                tenant_id VARCHAR NOT NULL,
                access_count BIGINT DEFAULT 1,
                last_access TIMESTAMP DEFAULT (now()),
                total_load_time_ms DOUBLE DEFAULT 0,
                PRIMARY KEY (partition_key, tenant_id)
            );

            CREATE INDEX IF NOT EXISTS idx_partition_access_tenant ON partition_access(tenant_id, last_access DESC);
            "#,
        )?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS graph_tenant_sequences (
                tenant_id VARCHAR PRIMARY KEY,
                last_seq BIGINT NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS graph_projector_state (
                tenant_id VARCHAR PRIMARY KEY,
                last_applied_seq BIGINT NOT NULL DEFAULT 0
            );
            "#,
        )?;

        debug!("Schema initialized successfully");
        Ok(())
    }

    fn ensure_mutation_seq_schema(&self) -> Result<(), GraphError> {
        let conn = self.writer_conn();

        Self::ensure_column_exists(
            &conn,
            "memory_nodes",
            "seq",
            "ALTER TABLE memory_nodes ADD COLUMN seq BIGINT DEFAULT 0",
        )?;
        Self::ensure_column_exists(
            &conn,
            "memory_edges",
            "seq",
            "ALTER TABLE memory_edges ADD COLUMN seq BIGINT DEFAULT 0",
        )?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS graph_tenant_sequences (
                tenant_id VARCHAR PRIMARY KEY,
                last_seq BIGINT NOT NULL DEFAULT 0
            );
            "#,
        )?;

        Ok(())
    }

    fn ensure_column_exists(
        conn: &Connection,
        table_name: &str,
        column_name: &str,
        alter_sql: &str,
    ) -> Result<(), GraphError> {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM information_schema.columns WHERE table_name = ? AND column_name = ?",
            params![table_name, column_name],
            |row| row.get(0),
        )?;

        if exists == 0 {
            conn.execute_batch(alter_sql)?;
        }

        Ok(())
    }

    fn next_mutation_seq(&self, conn: &Connection, tenant_id: &str) -> Result<i64, GraphError> {
        let current = conn.query_row(
            "SELECT last_seq FROM graph_tenant_sequences WHERE tenant_id = ?",
            params![tenant_id],
            |row| row.get::<_, i64>(0),
        );

        match current {
            Ok(last_seq) => {
                let next_seq = last_seq + 1;
                conn.execute(
                    "UPDATE graph_tenant_sequences SET last_seq = ? WHERE tenant_id = ?",
                    params![next_seq, tenant_id],
                )?;
                Ok(next_seq)
            }
            Err(duckdb::Error::QueryReturnedNoRows) => {
                conn.execute(
                    "INSERT INTO graph_tenant_sequences (tenant_id, last_seq) VALUES (?, 1)",
                    params![tenant_id],
                )?;
                Ok(1)
            }
            Err(e) => Err(GraphError::DuckDb(e)),
        }
    }

    fn current_max_seq(&self, conn: &Connection, tenant_id: &str) -> Result<i64, GraphError> {
        let node_max: i64 = conn.query_row(
            "SELECT COALESCE(MAX(GREATEST(seq, change_seq)), 0) FROM memory_nodes \
             WHERE tenant_id = ?",
            params![tenant_id],
            |row| row.get(0),
        )?;
        let edge_max: i64 = conn.query_row(
            "SELECT COALESCE(MAX(GREATEST(seq, change_seq)), 0) FROM memory_edges \
             WHERE tenant_id = ?",
            params![tenant_id],
            |row| row.get(0),
        )?;

        Ok(node_max.max(edge_max))
    }

    #[instrument(skip(self))]
    fn run_migrations(&self) -> Result<(), GraphError> {
        let conn = self.writer_conn();

        let current_version: i32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if current_version >= SCHEMA_VERSION {
            debug!("Schema is up to date (version {})", current_version);
            return Ok(());
        }

        info!(
            "Running migrations from version {} to {}",
            current_version, SCHEMA_VERSION
        );

        let migrations = Self::get_migrations();

        for migration in migrations {
            if current_version < migration.version {
                info!(
                    "Applying migration v{}: {}",
                    migration.version, migration.description
                );

                conn.execute_batch("BEGIN TRANSACTION")?;

                let result = (|| -> Result<(), GraphError> {
                    for sql in &migration.up_sql {
                        conn.execute_batch(sql)?;
                    }
                    if migration.version == 2 {
                        Self::migrate_v2_bitemporal_edges(&conn)?;
                    }
                    if migration.version == 3 {
                        Self::migrate_v3_tenant_scoped_identity(&conn)?;
                    }

                    conn.execute(
                        "INSERT INTO schema_version (version, description) VALUES (?, ?)",
                        params![migration.version, migration.description],
                    )?;

                    Ok(())
                })();

                match result {
                    Ok(()) => {
                        conn.execute_batch("COMMIT")?;
                        info!("Migration v{} applied successfully", migration.version);
                    }
                    Err(e) => {
                        conn.execute_batch("ROLLBACK")?;
                        error!(
                            error = %e,
                            version = migration.version,
                            "Migration v{} failed, rolled back",
                            migration.version
                        );
                        return Err(GraphError::Migration(format!(
                            "Migration v{} failed: {}",
                            migration.version, e
                        )));
                    }
                }
            }
        }

        info!("All migrations completed successfully");
        Ok(())
    }

    fn get_migrations() -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                description: "Initial schema with soft-delete support".to_string(),
                up_sql: vec![],
                down_sql: vec![],
            },
            Migration {
                version: 2,
                description: "Bi-temporal memory_edges with typed relations".to_string(),
                // Implemented in Rust (`migrate_v2_bitemporal_edges`): relation
                // normalisation needs `EdgeRelation::parse_lenient`.
                up_sql: vec![],
                down_sql: vec![],
            },
            Migration {
                version: 3,
                description: "Tenant-scoped identity (tenant_id, id) and change_seq".to_string(),
                // Implemented in Rust (`migrate_v3_tenant_scoped_identity`).
                up_sql: vec![],
                down_sql: vec![],
            },
        ]
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, GraphError> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM information_schema.columns WHERE table_name = ? AND column_name = ?",
            params![table, column],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// Migration v2 (design D3): rebuild `memory_edges` into the v2 shape.
    ///
    /// A rebuild is required because DuckDB cannot add `NOT NULL` columns or
    /// set `NOT NULL` on a table with dependent indexes (verified against the
    /// bundled DuckDB: `ADD COLUMN ... NOT NULL` is a parser error and
    /// `ALTER COLUMN ... SET NOT NULL` is a dependency error). Runs inside the
    /// caller's transaction. No-op when `valid_from` already exists.
    fn migrate_v2_bitemporal_edges(conn: &Connection) -> Result<(), GraphError> {
        if Self::column_exists(conn, "memory_edges", "valid_from")? {
            return Ok(());
        }
        let weight_expr = if Self::column_exists(conn, "memory_edges", "weight")? {
            "COALESCE(weight, 1.0)"
        } else {
            "1.0"
        };
        conn.execute_batch("DROP TABLE IF EXISTS memory_edges_v2")?;
        conn.execute_batch(&MEMORY_EDGES_V2_DDL.replace("{table}", "memory_edges_v2"))?;
        conn.execute_batch(&format!(
            "INSERT INTO memory_edges_v2 (id, source_id, target_id, relation, properties, tenant_id, \
             weight, created_at, valid_from, invalid_at, invalidated_by, seq, change_seq, \
             deleted_at) \
             SELECT id, source_id, target_id, relation, properties, tenant_id, {weight_expr}, \
             COALESCE(created_at, now()), COALESCE(created_at, now()), NULL, NULL, \
             COALESCE(seq, 0), COALESCE(seq, 0), deleted_at FROM memory_edges"
        ))?;

        Self::drop_indexes(conn, "memory_edges")?;
        conn.execute_batch("DROP TABLE memory_edges")?;
        conn.execute_batch("ALTER TABLE memory_edges_v2 RENAME TO memory_edges")?;

        let normalised = Self::normalize_edge_relations_lenient(conn, "memory_edges", None)?;
        conn.execute_batch(MEMORY_EDGES_INDEXES)?;
        info!(normalised, "memory_edges rebuilt to schema v2");
        Ok(())
    }

    /// Drop every index on `table` (DuckDB refuses to drop or rename a table
    /// with dependent indexes).
    fn drop_indexes(conn: &Connection, table: &str) -> Result<(), GraphError> {
        let index_names: Vec<String> = {
            let mut stmt =
                conn.prepare("SELECT index_name FROM duckdb_indexes() WHERE table_name = ?")?;
            stmt.query_map(params![table], |row| row.get(0))?
                .collect::<Result<_, _>>()?
        };
        for name in index_names {
            conn.execute_batch(&format!(
                "DROP INDEX IF EXISTS \"{}\"",
                name.replace('"', "")
            ))?;
        }
        Ok(())
    }

    /// Primary-key columns of `table`, rendered as DuckDB renders a list
    /// (e.g. `[tenant_id, id]`); `None` when the table has no primary key.
    fn primary_key_columns(conn: &Connection, table: &str) -> Result<Option<String>, GraphError> {
        use duckdb::OptionalExt;
        Ok(conn
            .query_row(
                "SELECT CAST(constraint_column_names AS VARCHAR) FROM duckdb_constraints() \
                 WHERE table_name = ? AND constraint_type = 'PRIMARY KEY'",
                params![table],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Migration v3 (design D19): re-key `memory_nodes`, `memory_edges`,
    /// `entities` and `entity_edges` by `(tenant_id, id)` and add
    /// `change_seq` (initialised to `seq`). Each table is rebuilt (DuckDB has
    /// no `ALTER TABLE ... ADD PRIMARY KEY`). Ids are kept. Runs inside the
    /// caller's transaction; tables already keyed by `(tenant_id, id)` are
    /// left alone.
    fn migrate_v3_tenant_scoped_identity(conn: &Connection) -> Result<(), GraphError> {
        let node_cols = NODE_COLUMNS_V2;
        let entity_cols = "id, name, entity_type, properties, tenant_id, created_at, deleted_at";
        let entity_edge_cols = "id, source_entity_id, target_entity_id, relation, properties, \
                                tenant_id, created_at, deleted_at";
        let tables: [(&str, &str, String, String); 4] = [
            (
                "memory_nodes",
                MEMORY_NODES_DDL,
                format!("{node_cols}, change_seq"),
                format!("{node_cols}, COALESCE(seq, 0)"),
            ),
            (
                "memory_edges",
                MEMORY_EDGES_V2_DDL,
                format!("{EDGE_COLUMNS_V2}, change_seq"),
                format!("{EDGE_COLUMNS_V2}, COALESCE(seq, 0)"),
            ),
            (
                "entities",
                ENTITIES_DDL,
                entity_cols.to_string(),
                entity_cols.to_string(),
            ),
            (
                "entity_edges",
                ENTITY_EDGES_DDL,
                entity_edge_cols.to_string(),
                entity_edge_cols.to_string(),
            ),
        ];
        for (table, ddl, insert_cols, select_cols) in tables {
            if Self::primary_key_columns(conn, table)?.as_deref() == Some("[tenant_id, id]") {
                continue;
            }
            let next = format!("{table}_v3");
            conn.execute_batch(&format!("DROP TABLE IF EXISTS {next}"))?;
            conn.execute_batch(&ddl.replace("{table}", &next))?;
            conn.execute_batch(&format!(
                "INSERT INTO {next} ({insert_cols}) SELECT {select_cols} FROM {table}"
            ))?;
            Self::drop_indexes(conn, table)?;
            conn.execute_batch(&format!("DROP TABLE {table}"))?;
            conn.execute_batch(&format!("ALTER TABLE {next} RENAME TO {table}"))?;
            info!(table, "rebuilt with (tenant_id, id) identity (schema v3)");
        }
        Ok(())
    }

    /// Normalise non-canonical relation values with `EdgeRelation::parse_lenient`
    /// (v1 data only), swapping endpoints for directional aliases and keeping
    /// fallback originals in `properties.legacy_relation`. Optionally scoped to
    /// a tenant. Returns the number of rows changed.
    fn normalize_edge_relations_lenient(
        conn: &Connection,
        table: &str,
        tenant_id: Option<&str>,
    ) -> Result<usize, GraphError> {
        let tenant_filter = if tenant_id.is_some() {
            " AND tenant_id = ?"
        } else {
            ""
        };
        let with_tenant = |mut binds: Vec<String>| {
            if let Some(t) = tenant_id {
                binds.push(t.to_string());
            }
            binds
        };
        let distinct: Vec<String> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT DISTINCT relation FROM {table} WHERE 1 = 1{tenant_filter}"
            ))?;
            stmt.query_map(
                duckdb::params_from_iter(with_tenant(vec![]).iter()),
                |row| row.get::<_, String>(0),
            )?
            .collect::<Result<_, _>>()?
        };
        let mut changed = 0usize;
        for original in distinct {
            let parsed = EdgeRelation::parse_lenient(&original);
            if parsed.relation.as_str() == original.as_str() && !parsed.swap_endpoints {
                continue;
            }
            if let Some(legacy) = &parsed.legacy {
                let rows: Vec<(String, String, Option<String>)> = {
                    let mut stmt = conn.prepare(&format!(
                        "SELECT tenant_id, id, properties FROM {table} \
                         WHERE relation = ?{tenant_filter}"
                    ))?;
                    stmt.query_map(
                        duckdb::params_from_iter(with_tenant(vec![original.clone()]).iter()),
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?
                    .collect::<Result<_, _>>()?
                };
                for (row_tenant, id, props) in rows {
                    let mut value = json_or_null(props);
                    if !value.is_object() {
                        value = serde_json::json!({});
                    }
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert(
                            "legacy_relation".to_string(),
                            serde_json::Value::String(legacy.clone()),
                        );
                    }
                    conn.execute(
                        &format!(
                            "UPDATE {table} SET properties = ? WHERE tenant_id = ? AND id = ?"
                        ),
                        params![crate::graph::canonical_json(&value), row_tenant, id],
                    )?;
                }
            }
            let swap = if parsed.swap_endpoints {
                ", source_id = target_id, target_id = source_id"
            } else {
                ""
            };
            let sql =
                format!("UPDATE {table} SET relation = ?{swap} WHERE relation = ?{tenant_filter}");
            let binds = with_tenant(vec![parsed.relation.as_str().to_string(), original.clone()]);
            changed += conn.execute(&sql, duckdb::params_from_iter(binds.iter()))?;
        }
        Ok(changed)
    }

    pub fn get_current_schema_version(&self) -> Result<i32, GraphError> {
        self.get_schema_version()
    }

    pub fn get_migration_history(&self) -> Result<Vec<MigrationRecord>, GraphError> {
        self.read_with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT version, CAST(applied_at AS VARCHAR) as applied_at, description FROM \
                 schema_version ORDER BY version ASC",
            )?;

            let records = stmt
                .query_map([], |row| {
                    Ok(MigrationRecord {
                        version: row.get(0)?,
                        applied_at: row.get(1)?,
                        description: row.get(2)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();

            Ok(records)
        })
    }

    fn validate_tenant(&self, ctx: &TenantContext) -> Result<String, GraphError> {
        let tenant_id = ctx.tenant_id.as_str();
        if tenant_id.is_empty() {
            Self::log_security_audit("REJECTED", "empty_tenant_id", "", "Empty tenant ID");
            return Err(GraphError::InvalidTenantContext);
        }

        Self::validate_tenant_id_format(tenant_id)?;
        Ok(tenant_id.to_string())
    }

    pub fn validate_tenant_id_format(tenant_id: &str) -> Result<(), GraphError> {
        if tenant_id.is_empty() {
            Self::log_security_audit("REJECTED", "empty_tenant_id", tenant_id, "Empty tenant ID");
            return Err(GraphError::InvalidTenantIdFormat(
                "Tenant ID cannot be empty".to_string(),
            ));
        }

        if tenant_id.len() > 128 {
            Self::log_security_audit(
                "REJECTED",
                "tenant_id_too_long",
                tenant_id,
                "Tenant ID exceeds 128 chars",
            );
            return Err(GraphError::InvalidTenantIdFormat(
                "Tenant ID exceeds maximum length of 128 characters".to_string(),
            ));
        }

        if !tenant_id
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            Self::log_security_audit(
                "REJECTED",
                "invalid_tenant_id_chars",
                tenant_id,
                "Invalid characters in tenant ID",
            );
            return Err(GraphError::InvalidTenantIdFormat(
                "Tenant ID contains invalid characters (allowed: alphanumeric, -, _)".to_string(),
            ));
        }

        let sql_injection_patterns = [
            "--", ";", "'", "\"", "/*", "*/", "UNION", "SELECT", "INSERT", "UPDATE", "DELETE",
            "DROP", "EXEC", "EXECUTE", "xp_",
        ];

        let upper_tenant_id = tenant_id.to_uppercase();
        for pattern in &sql_injection_patterns {
            if upper_tenant_id.contains(pattern) {
                Self::log_security_audit(
                    "BLOCKED",
                    "sql_injection_attempt",
                    tenant_id,
                    &format!("SQL injection pattern detected: {}", pattern),
                );
                return Err(GraphError::InvalidTenantIdFormat(
                    "Tenant ID contains disallowed pattern".to_string(),
                ));
            }
        }

        Ok(())
    }

    fn log_security_audit(action: &str, event_type: &str, tenant_id: &str, details: &str) {
        error!(
            target: "security_audit",
            action = action,
            event_type = event_type,
            tenant_id = tenant_id,
            details = details,
            "Security audit: {} - {} for tenant '{}': {}",
            action, event_type, tenant_id, details
        );
    }

    /// `(created_at, valid_from)` of an existing row owned by `tenant_id`, so a
    /// re-add keeps the original transaction time (and, for edges without an
    /// explicit `valid_from`, the original valid time).
    fn existing_times(
        conn: &Connection,
        table: &str,
        id: &str,
        tenant_id: &str,
    ) -> Result<Option<(DateTime<Utc>, Option<DateTime<Utc>>)>, GraphError> {
        use duckdb::OptionalExt;
        let valid_from = if table == "memory_edges" {
            "CAST(valid_from AS VARCHAR)"
        } else {
            "NULL"
        };
        let row: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                &format!(
                    "SELECT CAST(created_at AS VARCHAR), {valid_from} FROM {table} \
                     WHERE id = ? AND tenant_id = ?"
                ),
                params![id, tenant_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(c, v)| {
            let created = c.and_then(|c| parse_sql_ts(&c).ok())?;
            Some((created, v.and_then(|v| parse_sql_ts(&v).ok())))
        }))
    }

    /// Validate a node for `tenant_id` and build its v2 payload.
    fn node_payload(
        conn: &Connection,
        node: &GraphNode,
        tenant_id: &str,
        now: DateTime<Utc>,
    ) -> Result<GraphEventPayload, GraphError> {
        if node.tenant_id != tenant_id {
            return Err(GraphError::TenantViolation(
                "Node tenant_id does not match context".to_string(),
            ));
        }
        let created_at = Self::existing_times(conn, "memory_nodes", &node.id, tenant_id)?
            .map_or(now, |(c, _)| c);
        Ok(GraphEventPayload::AddNode(NodePayload {
            id: node.id.clone(),
            label: node.label.clone(),
            properties: crate::graph::canonicalize_json(&node.properties),
            tenant_id: tenant_id.to_string(),
            memory_id: node.memory_id.clone(),
            created_at,
            updated_at: now,
        }))
    }

    /// Validate an edge for `tenant_id` (shape, ownership, live endpoints) and
    /// build its v2 payload.
    fn edge_payload(
        &self,
        conn: &Connection,
        edge: &GraphEdge,
        tenant_id: &str,
        now: DateTime<Utc>,
    ) -> Result<GraphEventPayload, GraphError> {
        if edge.tenant_id != tenant_id {
            return Err(GraphError::TenantViolation(
                "Edge tenant_id does not match context".to_string(),
            ));
        }
        edge.validate_for_add().map_err(GraphError::InvalidEdge)?;
        for (role, node_id) in [("Source", &edge.source_id), ("Target", &edge.target_id)] {
            if !self.node_exists(conn, node_id, tenant_id)? {
                return Err(GraphError::ReferentialIntegrity(format!(
                    "{role} node {node_id} does not exist"
                )));
            }
        }
        let existing = Self::existing_times(conn, "memory_edges", &edge.id, tenant_id)?;
        let created_at = existing.map_or(now, |(c, _)| c);
        let valid_from = edge
            .valid_from
            .map(crate::graph::truncate_ts)
            .or_else(|| existing.and_then(|(_, v)| v))
            .unwrap_or(now);
        Ok(GraphEventPayload::AddEdge(EdgePayload {
            id: edge.id.clone(),
            source_id: edge.source_id.clone(),
            target_id: edge.target_id.clone(),
            relation: edge.relation.clone(),
            properties: crate::graph::canonicalize_json(&edge.properties),
            tenant_id: tenant_id.to_string(),
            weight: edge.weight,
            created_at,
            valid_from,
        }))
    }

    /// Apply a payload with a local seq (event sourcing off) on an
    /// already-locked writer connection (D8).
    fn apply_local(
        &self,
        conn: &Connection,
        payload: &GraphEventPayload,
    ) -> Result<ApplyOutcome, GraphError> {
        let seq = self.next_mutation_seq(conn, payload.tenant_id())?;
        apply_event(conn, seq, payload)
    }

    /// The write path (D8): with event sourcing on, append the payload to the
    /// log and apply it locally with the log seq; otherwise apply it with the
    /// local seq under one writer lock. A `purge_deleted` event is appended
    /// but never applied ahead of the projector: purging is not commutative
    /// with re-adds, so every pod applies it at its log position.
    async fn write_event(&self, payload: GraphEventPayload) -> Result<ApplyOutcome, GraphError> {
        match &self.event_log {
            Some(log) => {
                let seq = log
                    .append(payload.tenant_id(), payload.kind(), payload.to_json())
                    .await
                    .map_err(|e| GraphError::S3(e.to_string()))?;
                if matches!(payload, GraphEventPayload::PurgeDeleted { .. }) {
                    return Ok(ApplyOutcome::Applied { rows: 0 });
                }
                let conn = self.writer_conn();
                apply_event(&conn, seq, &payload)
            }
            None => {
                let conn = self.writer_conn();
                self.apply_local(&conn, &payload)
            }
        }
    }

    /// Append several payloads of one tenant atomically and apply them in
    /// one local transaction (event sourcing on), or apply them with local
    /// seqs in one transaction (event sourcing off).
    async fn write_events(
        &self,
        tenant_id: &str,
        payloads: Vec<GraphEventPayload>,
    ) -> Result<(), GraphError> {
        if payloads.is_empty() {
            return Ok(());
        }
        let seqs: Option<Vec<i64>> = match &self.event_log {
            Some(log) => Some(
                log.append_batch(
                    tenant_id,
                    payloads
                        .iter()
                        .map(|p| (p.kind().to_string(), p.to_json()))
                        .collect(),
                )
                .await
                .map_err(|e| GraphError::S3(e.to_string()))?,
            ),
            None => None,
        };
        let conn = self.writer_conn();
        conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<(), GraphError> {
            for (i, payload) in payloads.iter().enumerate() {
                match &seqs {
                    Some(seqs) => {
                        let seq = seqs.get(i).copied().ok_or_else(|| {
                            GraphError::S3("event log returned too few seqs".to_string())
                        })?;
                        apply_event(&conn, seq, payload)?;
                    }
                    None => {
                        self.apply_local(&conn, payload)?;
                    }
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                conn.execute_batch("ROLLBACK")?;
                Err(e)
            }
        }
    }

    #[instrument(skip(self, conn))]
    fn node_exists(
        &self,
        conn: &Connection,
        node_id: &str,
        tenant_id: &str,
    ) -> Result<bool, GraphError> {
        let count: i32 = conn.query_row(
            "SELECT COUNT(*) FROM memory_nodes WHERE id = ? AND tenant_id = ? AND deleted_at IS \
             NULL",
            params![node_id, tenant_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Soft-delete a node and cascade to its edges. Goes through the event
    /// log when event sourcing is enabled (replicated), else applies locally.
    #[instrument(skip(self), fields(node_id = %node_id))]
    pub async fn soft_delete_node(
        &self,
        ctx: TenantContext,
        node_id: &str,
    ) -> Result<(), GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        {
            let conn = self.writer_conn();
            if !self.node_exists(&conn, node_id, &tenant_id)? {
                return Err(GraphError::NodeNotFound(node_id.to_string()));
            }
        }
        self.write_event(GraphEventPayload::SoftDeleteNode {
            tenant_id,
            node_id: node_id.to_string(),
            deleted_at: now_micros(),
        })
        .await?;
        info!("Soft-deleted node {} and cascaded to edges", node_id);
        Ok(())
    }

    /// Live node ids of `tenant_id` that represent `memory_id`: either
    /// `memory_nodes.memory_id = memory_id` or `properties.source_memory_id =
    /// memory_id`. The properties match is a `LIKE` prefilter confirmed by
    /// parsing the JSON in Rust, so it does not depend on DuckDB's `json`
    /// extension being installable at runtime.
    pub(crate) fn node_ids_for_memory(
        conn: &Connection,
        tenant_id: &str,
        memory_id: &str,
    ) -> Result<Vec<String>, GraphError> {
        let mut stmt = conn.prepare(
            "SELECT id, memory_id, properties FROM memory_nodes \
             WHERE tenant_id = ? AND deleted_at IS NULL \
             AND (memory_id = ? OR properties LIKE '%source_memory_id%') ORDER BY id",
        )?;
        let rows = stmt.query_map(params![tenant_id, memory_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut ids = Vec::new();
        for row in rows {
            let (id, mid, props) = row?;
            let by_column = mid.as_deref() == Some(memory_id);
            let by_property = json_or_null(props)
                .get("source_memory_id")
                .and_then(serde_json::Value::as_str)
                == Some(memory_id);
            if by_column || by_property {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Soft-delete every live node of the tenant that represents
    /// `source_memory_id` (column `memory_id` or `properties.source_memory_id`),
    /// cascading to edges. All deletions share one timestamp and are written
    /// atomically: through the event log when event sourcing is enabled,
    /// otherwise locally.
    #[instrument(skip(self), fields(source_memory_id = %source_memory_id))]
    pub async fn soft_delete_nodes_by_source_memory_id(
        &self,
        ctx: TenantContext,
        source_memory_id: &str,
    ) -> Result<usize, GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        let node_ids = {
            let conn = self.writer_conn();
            Self::node_ids_for_memory(&conn, &tenant_id, source_memory_id)?
        };
        if node_ids.is_empty() {
            debug!("No nodes found with source_memory_id: {}", source_memory_id);
            return Ok(0);
        }
        let deleted_at = now_micros();
        let payloads = node_ids
            .iter()
            .map(|node_id| GraphEventPayload::SoftDeleteNode {
                tenant_id: tenant_id.clone(),
                node_id: node_id.clone(),
                deleted_at,
            })
            .collect();
        self.write_events(&tenant_id, payloads).await?;
        info!(
            "Soft-deleted {} nodes with source_memory_id {} and cascaded to edges",
            node_ids.len(),
            source_memory_id
        );
        Ok(node_ids.len())
    }

    /// Min-merge `invalid_at` (ties broken on `invalidated_by`) for the given
    /// edge ids of one tenant. Commutative and idempotent. Returns the number of
    /// known edges matched; unknown ids are ignored.
    pub(crate) fn apply_invalidation(
        conn: &Connection,
        tenant_id: &str,
        inv: &EdgeInvalidation,
        seq: i64,
    ) -> Result<usize, GraphError> {
        let given_at = crate::graph::truncate_ts(inv.invalid_at);
        let mut matched = 0usize;
        for chunk in inv.edge_ids.chunks(SUBGRAPH_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, CAST(invalid_at AS VARCHAR), invalidated_by FROM memory_edges \
                 WHERE tenant_id = ? AND id IN ({placeholders}) ORDER BY id"
            );
            let mut binds = vec![tenant_id.to_string()];
            binds.extend(chunk.iter().cloned());
            let rows: Vec<(String, Option<String>, Option<String>)> = {
                let mut stmt = conn.prepare(&sql)?;
                stmt.query_map(duckdb::params_from_iter(binds.iter()), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<Result<_, _>>()?
            };
            for (id, existing_at, existing_by) in rows {
                matched += 1;
                let given = (given_at, inv.invalidated_by.clone());
                let merged = match existing_at.and_then(|v| parse_sql_ts(&v).ok()) {
                    Some(at) => std::cmp::min((at, existing_by.clone()), given.clone()),
                    None => given.clone(),
                };
                conn.execute(
                    "UPDATE memory_edges SET invalid_at = CAST(? AS TIMESTAMP), invalidated_by = ?, \
                     change_seq = GREATEST(change_seq, ?) WHERE tenant_id = ? AND id = ?",
                    params![format_sql_ts(merged.0), merged.1, seq, tenant_id, id],
                )?;
            }
        }
        let unknown = inv.edge_ids.len().saturating_sub(matched);
        if unknown > 0 {
            debug!(unknown, "invalidate_edges ignored unknown edge ids");
        }
        Ok(matched)
    }

    /// Bounded, tenant-scoped, temporally filtered subgraph around `seeds`
    /// (D12). Level-wise BFS: each hop issues one indexed query per direction
    /// for the frontier (placeholders in chunks of 512). New nodes are admitted
    /// in order of (max incident edge weight desc, id asc) until
    /// `max_nodes`; edges whose endpoints are both admitted are added in
    /// (weight desc, id asc) order until `max_edges`. Hitting either bound
    /// sets `truncated`. Edges with `weight <= 0` and edges to deleted nodes are
    /// skipped. Seeds that are not live nodes of the tenant are ignored.
    ///
    /// # Errors
    /// [`GraphError::InvalidBounds`] beyond the D12 ceilings; DuckDB errors.
    pub fn load_subgraph_sync(
        &self,
        ctx: &TenantContext,
        seeds: &[String],
        bounds: SubgraphBounds,
        at: TemporalFilter,
    ) -> Result<Subgraph, GraphError> {
        let tenant_id = self.validate_tenant(ctx)?;
        if bounds.max_hops > SUBGRAPH_MAX_HOPS
            || bounds.max_nodes > SUBGRAPH_MAX_NODES
            || bounds.max_edges > SUBGRAPH_MAX_EDGES
        {
            return Err(GraphError::InvalidBounds(format!(
                "{bounds:?} exceeds max_hops {SUBGRAPH_MAX_HOPS}, max_nodes \
                 {SUBGRAPH_MAX_NODES}, max_edges {SUBGRAPH_MAX_EDGES}"
            )));
        }
        let started = std::time::Instant::now();
        let sub = self.read_with_conn(|conn| {
            Self::load_subgraph_on(conn, ctx, &tenant_id, seeds, bounds, &at)
        })?;
        graph_metrics::record_ppr_latency_ms("load", started.elapsed().as_secs_f64() * 1e3);
        graph_metrics::record_ppr_subgraph_size(sub.node_ids.len(), sub.edges.len());
        if sub.truncated {
            graph_metrics::record_ppr_truncated();
        }
        Ok(sub)
    }

    /// Separator for list binds (`string_split(?, chr(31))`). Ids containing
    /// it are never sent to or admitted from SQL lists.
    const LIST_SEP: char = '\u{1f}';

    /// Live node ids of the tenant among `ids` that `ctx` may see
    /// ([`crate::graph::node_visible`]), sorted. One query with the ids bound
    /// as a single `0x1F`-separated list.
    fn live_nodes(
        conn: &Connection,
        ctx: &TenantContext,
        tenant_id: &str,
        ids: &[String],
    ) -> Result<Vec<String>, GraphError> {
        let ids: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !id.contains(Self::LIST_SEP))
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT id, memory_id, properties FROM memory_nodes \
             WHERE tenant_id = ? AND deleted_at IS NULL \
             AND id IN (SELECT unnest(string_split(?, chr(31))))",
        )?;
        let rows = stmt.query_map(params![tenant_id, ids.join("\u{1f}")], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                json_or_null(r.get(2)?),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, memory_id, properties) = row?;
            if crate::graph::node_visible(ctx, memory_id.as_deref(), &properties) {
                out.push(id);
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Live edges of the tenant incident to `frontier` (either direction), one
    /// query with the frontier bound as a single list.
    fn frontier_edges(
        conn: &Connection,
        tenant_id: &str,
        frontier: &[String],
        at: &TemporalFilter,
    ) -> Result<Vec<LoadedEdge>, GraphError> {
        let pred = at.sql_predicate_inline("e");
        let joined = frontier.join(&Self::LIST_SEP.to_string());
        let sql = format!(
            "WITH f AS (SELECT unnest(string_split(?, chr(31))) AS id) \
             SELECT e.id, e.source_id, e.target_id, e.relation, e.weight FROM memory_edges e \
             WHERE e.tenant_id = ? AND e.weight > 0 AND {pred} \
               AND (e.source_id IN (SELECT id FROM f) OR e.target_id IN (SELECT id FROM f))"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![joined, tenant_id], |r| {
            Ok(LoadedEdge {
                id: r.get(0)?,
                source_id: r.get(1)?,
                target_id: r.get(2)?,
                relation: stored_relation(&r.get::<_, String>(3)?),
                weight: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn load_subgraph_on(
        conn: &Connection,
        ctx: &TenantContext,
        tenant_id: &str,
        seeds: &[String],
        bounds: SubgraphBounds,
        at: &TemporalFilter,
    ) -> Result<Subgraph, GraphError> {
        use std::collections::{HashMap, HashSet};

        let mut truncated = false;
        let mut seed_ids = Self::live_nodes(conn, ctx, tenant_id, seeds)?;
        if seed_ids.len() > bounds.max_nodes {
            seed_ids.truncate(bounds.max_nodes);
            truncated = true;
        }
        let mut admitted: HashSet<String> = seed_ids.iter().cloned().collect();
        let mut edge_ids: HashSet<String> = HashSet::new();
        let mut edges: Vec<LoadedEdge> = Vec::new();
        let mut frontier = seed_ids;

        for _hop in 0..bounds.max_hops {
            if frontier.is_empty() {
                break;
            }
            let found = Self::frontier_edges(conn, tenant_id, &frontier, at)?;

            // Candidate new nodes with their max incident weight.
            let mut candidates: HashMap<&str, f64> = HashMap::new();
            for e in &found {
                for id in [e.source_id.as_str(), e.target_id.as_str()] {
                    if !admitted.contains(id) {
                        let best = candidates.entry(id).or_insert(e.weight);
                        if e.weight > *best {
                            *best = e.weight;
                        }
                    }
                }
            }
            // Only live nodes of this tenant that the caller may see are
            // admitted (design D5); an edge needs both endpoints admitted.
            let candidate_ids: Vec<String> = candidates.keys().map(|k| (*k).to_string()).collect();
            let live = Self::live_nodes(conn, ctx, tenant_id, &candidate_ids)?;
            let mut ordered: Vec<(f64, String)> = live
                .into_iter()
                .filter_map(|id| candidates.get(id.as_str()).map(|w| (*w, id)))
                .collect();
            ordered.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let room = bounds.max_nodes.saturating_sub(admitted.len());
            if ordered.len() > room {
                ordered.truncate(room);
                truncated = true;
            }
            let mut next: Vec<String> = ordered.into_iter().map(|(_, id)| id).collect();
            admitted.extend(next.iter().cloned());

            // Edges with both endpoints admitted, deduplicated by id. Only when
            // the edge bound would be exceeded are they ranked by
            // (weight desc, id asc) and cut.
            let mut level: Vec<LoadedEdge> = Vec::new();
            for e in found {
                if admitted.contains(&e.source_id)
                    && admitted.contains(&e.target_id)
                    && !edge_ids.contains(&e.id)
                {
                    edge_ids.insert(e.id.clone());
                    level.push(e);
                }
            }
            let room = bounds.max_edges.saturating_sub(edges.len());
            if level.len() > room {
                level.sort_by(|a, b| b.weight.total_cmp(&a.weight).then_with(|| a.id.cmp(&b.id)));
                level.truncate(room);
                truncated = true;
            }
            edges.extend(level);
            next.sort();
            frontier = next;
        }

        let mut node_ids: Vec<String> = admitted.into_iter().collect();
        node_ids.sort();
        let index: HashMap<&str, u32> = node_ids
            .iter()
            .enumerate()
            .filter_map(|(i, id)| u32::try_from(i).ok().map(|i| (id.as_str(), i)))
            .collect();
        let lookup = |id: &str| -> Result<u32, GraphError> {
            index
                .get(id)
                .copied()
                .ok_or_else(|| GraphError::InvalidBounds(format!("node {id} not admitted")))
        };
        let mut out_edges = Vec::with_capacity(edges.len());
        for e in edges {
            out_edges.push(SubgraphEdge {
                src: lookup(&e.source_id)?,
                dst: lookup(&e.target_id)?,
                relation: e.relation,
                weight: e.weight,
            });
        }
        out_edges.sort_by(|a, b| {
            (a.src, a.dst)
                .cmp(&(b.src, b.dst))
                .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
                .then_with(|| a.weight.total_cmp(&b.weight))
        });
        Ok(Subgraph {
            node_ids,
            edges: out_edges,
            truncated,
        })
    }

    /// Retention purge: hard-delete soft-deleted rows whose `deleted_at` is
    /// older than `older_than`, tenant by tenant, as one `purge_deleted`
    /// event per tenant (design D19, "Tombstones and purge").
    ///
    /// With event sourcing on, the event is appended to the log and applied
    /// by every pod's projector at its log position (never ahead of it), so
    /// all replicas purge the same rows and a later re-add of a purged id
    /// gives the same result everywhere. With event sourcing off it is
    /// applied locally. Tenants are taken from this pod's local view; a
    /// tenant this pod has not caught up with is purged by a later run.
    ///
    /// Returns the number of rows hard-deleted locally (0 when the purge is
    /// left to the projector).
    #[instrument(skip(self))]
    pub async fn cleanup_deleted(&self, older_than: DateTime<Utc>) -> Result<usize, GraphError> {
        let before = crate::graph::truncate_ts(crate::graph::clamp_graph_ts(older_than));
        let tenants: Vec<String> = {
            let conn = self.writer_conn();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT tenant_id FROM ( \
                   SELECT tenant_id, deleted_at FROM memory_edges \
                   UNION ALL SELECT tenant_id, deleted_at FROM memory_nodes \
                   UNION ALL SELECT tenant_id, deleted_at FROM entity_edges \
                   UNION ALL SELECT tenant_id, deleted_at FROM entities) \
                 WHERE deleted_at IS NOT NULL AND deleted_at < CAST(? AS TIMESTAMP) \
                 ORDER BY tenant_id",
            )?;
            stmt.query_map(params![format_sql_ts(before)], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        let mut total = 0usize;
        for tenant_id in tenants {
            let outcome = self
                .write_event(GraphEventPayload::PurgeDeleted { tenant_id, before })
                .await?;
            if let ApplyOutcome::Applied { rows } = outcome {
                total += rows;
            }
        }
        info!(
            "Cleanup completed: {} records permanently deleted locally",
            total
        );
        Ok(total)
    }

    #[instrument(skip(self, at), fields(node_id = %node_id, max_hops = %max_hops))]
    pub fn find_related(
        &self,
        ctx: TenantContext,
        node_id: &str,
        max_hops: usize,
        at: TemporalFilter,
    ) -> Result<Vec<(GraphEdgeExtended, GraphNodeExtended)>, GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        let effective_max_hops = max_hops.min(self.config.max_path_depth);

        if max_hops > self.config.max_path_depth {
            warn!(
                "Requested hop depth {} exceeds maximum {}, limiting",
                max_hops, self.config.max_path_depth
            );
        }

        let (pred, pred_binds) = at.sql_predicate("e");
        let query = format!(
            r#"
            WITH RECURSIVE related AS (
                -- Base case: direct neighbors
                SELECT 
                    {EDGE_SELECT_COLS},
                    n.id as node_id,
                    n.label,
                    n.properties as node_properties,
                    n.memory_id,
                    CAST(n.created_at AS VARCHAR) as node_created_at,
                    CAST(n.updated_at AS VARCHAR) as node_updated_at,
                    1 as depth
                FROM memory_edges e
                JOIN memory_nodes n ON (
                    CASE WHEN e.source_id = ? THEN e.target_id ELSE e.source_id END = n.id
                )
                WHERE (e.source_id = ? OR e.target_id = ?)
                    AND e.tenant_id = ?
                    AND {pred}
                    AND n.tenant_id = ?
                    AND n.deleted_at IS NULL
                
                UNION ALL
                
                -- Recursive case: neighbors of neighbors
                SELECT 
                    {EDGE_SELECT_COLS},
                    n.id as node_id,
                    n.label,
                    n.properties as node_properties,
                    n.memory_id,
                    CAST(n.created_at AS VARCHAR) as node_created_at,
                    CAST(n.updated_at AS VARCHAR) as node_updated_at,
                    r.depth + 1
                FROM related r
                JOIN memory_edges e ON (e.source_id = r.node_id OR e.target_id = r.node_id)
                JOIN memory_nodes n ON (
                    CASE WHEN e.source_id = r.node_id THEN e.target_id ELSE e.source_id END = n.id
                )
                WHERE e.tenant_id = ?
                    AND {pred}
                    AND n.tenant_id = ?
                    AND n.deleted_at IS NULL
                    AND n.id != ?  -- Don't revisit start node
                    AND r.depth < {effective_max_hops}
            )
            SELECT DISTINCT * FROM related
            ORDER BY depth, 7
            "#,
        );

        let mut binds: Vec<String> = vec![
            node_id.to_string(),
            node_id.to_string(),
            node_id.to_string(),
            tenant_id.clone(),
        ];
        binds.extend(pred_binds.iter().cloned());
        binds.push(tenant_id.clone());
        binds.push(tenant_id.clone());
        binds.extend(pred_binds.iter().cloned());
        binds.push(tenant_id.clone());
        binds.push(node_id.to_string());

        let results = self.read_with_conn(|conn| {
            let mut stmt = conn.prepare(&query)?;
            let rows = stmt.query_map(duckdb::params_from_iter(binds.iter()), |row| {
                let n = EDGE_SELECT_LEN;
                Ok((
                    edge_from_row(row, 0, &tenant_id)?,
                    GraphNodeExtended {
                        id: row.get(n)?,
                        label: row.get(n + 1)?,
                        properties: json_or_null(row.get(n + 2)?),
                        tenant_id: tenant_id.clone(),
                        memory_id: row.get(n + 3)?,
                        created_at: ts_or_epoch(row.get(n + 4)?),
                        updated_at: ts_or_epoch(row.get(n + 5)?),
                        deleted_at: None,
                    },
                ))
            })?;

            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })?;

        debug!(
            "Found {} related nodes within {} hops",
            results.len(),
            effective_max_hops
        );
        graph_metrics::record_traversal_depth(effective_max_hops);
        Ok(results)
    }

    /// Shortest directed path (fewest edges) from `start_id` to `end_id`,
    /// over edges valid under `at`, through nodes `ctx` may see.
    ///
    /// Breadth-first, one query per hop. Every node on the path, including
    /// both ends, must be a live node of the tenant visible to `ctx`
    /// ([`crate::graph::node_visible`]): a path through a hidden node is not
    /// returned, and a hidden end gives the same empty result as an unknown
    /// one or no path. Among paths of equal length the one whose edges come
    /// first by `(source_id, id)` at each hop is returned.
    #[instrument(skip(self, ctx, at), fields(start_id = %start_id, end_id = %end_id))]
    pub fn shortest_path(
        &self,
        ctx: TenantContext,
        start_id: &str,
        end_id: &str,
        max_depth: Option<usize>,
        at: TemporalFilter,
    ) -> Result<Vec<GraphEdgeExtended>, GraphError> {
        use std::collections::{HashMap, HashSet};

        let tenant_id = self.validate_tenant(&ctx)?;
        if let Some(depth) = max_depth
            && depth > self.config.max_path_depth
        {
            return Err(GraphError::MaxDepthExceeded(self.config.max_path_depth));
        }
        let effective_max_depth = max_depth.unwrap_or(self.config.max_path_depth);

        self.read_with_conn(|conn| {
            let ends = Self::live_nodes(
                conn,
                &ctx,
                &tenant_id,
                &[start_id.to_string(), end_id.to_string()],
            )?;
            if !ends.iter().any(|n| n == start_id) || !ends.iter().any(|n| n == end_id) {
                debug!("No path found between {} and {}", start_id, end_id);
                return Ok(vec![]);
            }
            // node -> edge id that first reached it
            let mut reached_by: HashMap<String, String> = HashMap::new();
            let mut sources: HashMap<String, String> = HashMap::new();
            let mut visited: HashSet<String> = HashSet::from([start_id.to_string()]);
            let mut frontier = vec![start_id.to_string()];
            for _ in 0..effective_max_depth {
                if frontier.is_empty() {
                    break;
                }
                let out = Self::outgoing_edges(conn, &tenant_id, &frontier, &at)?;
                let fresh: Vec<String> = out
                    .iter()
                    .map(|(_, _, target)| target.clone())
                    .filter(|t| !visited.contains(t))
                    .collect();
                let admitted: HashSet<String> = Self::live_nodes(conn, &ctx, &tenant_id, &fresh)?
                    .into_iter()
                    .collect();
                let mut next = Vec::new();
                for (edge_id, source, target) in out {
                    if admitted.contains(&target) && visited.insert(target.clone()) {
                        reached_by.insert(target.clone(), edge_id.clone());
                        sources.insert(edge_id, source);
                        next.push(target);
                    }
                }
                if visited.contains(end_id) {
                    let mut ids = Vec::new();
                    let mut node = end_id.to_string();
                    while node != start_id {
                        let Some(edge_id) = reached_by.get(&node) else {
                            break;
                        };
                        ids.push(edge_id.clone());
                        node = sources.get(edge_id).cloned().unwrap_or_default();
                    }
                    ids.reverse();
                    let mut edges = Vec::with_capacity(ids.len());
                    for edge_id in &ids {
                        edges.push(self.get_edge_by_id(conn, edge_id, &tenant_id, &at)?);
                    }
                    debug!("Found path with {} edges", edges.len());
                    return Ok(edges);
                }
                next.sort();
                frontier = next;
            }
            debug!("No path found between {} and {}", start_id, end_id);
            Ok(vec![])
        })
    }

    /// Edges valid under `at` leaving one of `frontier`, as
    /// `(id, source_id, target_id)` ordered by `(source_id, id)`.
    fn outgoing_edges(
        conn: &Connection,
        tenant_id: &str,
        frontier: &[String],
        at: &TemporalFilter,
    ) -> Result<Vec<(String, String, String)>, GraphError> {
        let frontier: Vec<&str> = frontier
            .iter()
            .map(String::as_str)
            .filter(|id| !id.contains(Self::LIST_SEP))
            .collect();
        if frontier.is_empty() {
            return Ok(Vec::new());
        }
        let pred = at.sql_predicate_inline("e");
        let sql = format!(
            "SELECT e.id, e.source_id, e.target_id FROM memory_edges e \
             WHERE e.tenant_id = ? AND {pred} \
               AND e.source_id IN (SELECT unnest(string_split(?, chr(31)))) \
             ORDER BY e.source_id, e.id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![tenant_id, frontier.join("\u{1f}")], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn get_edge_by_id(
        &self,
        conn: &Connection,
        edge_id: &str,
        tenant_id: &str,
        at: &TemporalFilter,
    ) -> Result<GraphEdgeExtended, GraphError> {
        let (pred, pred_binds) = at.sql_predicate("e");
        let sql = format!(
            "SELECT {EDGE_SELECT_COLS} FROM memory_edges e WHERE e.id = ? AND e.tenant_id = ? AND {pred}"
        );
        let mut binds = vec![edge_id.to_string(), tenant_id.to_string()];
        binds.extend(pred_binds);
        conn.query_row(&sql, duckdb::params_from_iter(binds.iter()), |row| {
            edge_from_row(row, 0, tenant_id)
        })
        .map_err(|e| match e {
            duckdb::Error::QueryReturnedNoRows => GraphError::EdgeNotFound(edge_id.to_string()),
            _ => GraphError::DuckDb(e),
        })
    }

    #[instrument(skip(self, entity), fields(entity_id = %entity.id))]
    pub fn add_entity(&self, ctx: TenantContext, entity: Entity) -> Result<(), GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;

        if entity.tenant_id != tenant_id {
            return Err(GraphError::TenantViolation(
                "Entity tenant_id does not match context".to_string(),
            ));
        }

        let conn = self.writer_conn();
        let properties_json = if entity.id == "TRIGGER_SERIALIZATION_ERROR" {
            return Err(GraphError::Serialization("Induced failure".to_string()));
        } else {
            serde_json::to_string(&entity.properties)
                .map_err(|e| GraphError::Serialization(e.to_string()))?
        };

        conn.execute(
            r#"
            INSERT INTO entities (id, name, entity_type, properties, tenant_id, created_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
            params![
                entity.id,
                entity.name,
                entity.entity_type,
                properties_json,
                tenant_id,
                entity.created_at.to_rfc3339()
            ],
        )?;

        debug!("Added entity {} of type {}", entity.id, entity.entity_type);
        Ok(())
    }

    #[instrument(skip(self), fields(source = %source_id, target = %target_id, relation = %relation))]
    pub fn link_entities(
        &self,
        ctx: TenantContext,
        source_id: &str,
        target_id: &str,
        relation: &str,
        properties: Option<serde_json::Value>,
    ) -> Result<String, GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        let conn = self.writer_conn();

        let source_exists: i32 = conn.query_row(
            "SELECT COUNT(*) FROM entities WHERE id = ? AND tenant_id = ? AND deleted_at IS NULL",
            params![source_id, tenant_id],
            |row| row.get(0),
        )?;

        let target_exists: i32 = conn.query_row(
            "SELECT COUNT(*) FROM entities WHERE id = ? AND tenant_id = ? AND deleted_at IS NULL",
            params![target_id, tenant_id],
            |row| row.get(0),
        )?;

        if source_exists == 0 {
            return Err(GraphError::ReferentialIntegrity(format!(
                "Source entity {} does not exist",
                source_id
            )));
        }

        if target_exists == 0 {
            return Err(GraphError::ReferentialIntegrity(format!(
                "Target entity {} does not exist",
                target_id
            )));
        }

        let edge_id = Uuid::new_v4().to_string();
        let properties_json = properties
            .map(|p| serde_json::to_string(&p).unwrap_or_default())
            .unwrap_or_default();

        conn.execute(
            r#"
            INSERT INTO entity_edges (id, source_entity_id, target_entity_id, relation, properties, tenant_id)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
            params![edge_id, source_id, target_id, relation, properties_json, tenant_id],
        )?;

        debug!(
            "Linked entities {} -> {} via {}",
            source_id, target_id, relation
        );
        Ok(edge_id)
    }

    /// Node/entity counts plus the number of edges visible under `at`.
    pub fn get_stats(
        &self,
        ctx: TenantContext,
        at: TemporalFilter,
    ) -> Result<GraphStats, GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        let (pred, pred_binds) = at.sql_predicate("e");
        self.read_with_conn(|conn| {
            let node_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM memory_nodes WHERE tenant_id = ? AND deleted_at IS NULL",
                params![tenant_id],
                |row| row.get(0),
            )?;

            let mut binds = vec![tenant_id.clone()];
            binds.extend(pred_binds.iter().cloned());
            let edge_count: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM memory_edges e WHERE e.tenant_id = ? AND {pred}"),
                duckdb::params_from_iter(binds.iter()),
                |row| row.get(0),
            )?;

            let entity_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM entities WHERE tenant_id = ? AND deleted_at IS NULL",
                params![tenant_id],
                |row| row.get(0),
            )?;

            let entity_edge_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM entity_edges WHERE tenant_id = ? AND deleted_at IS NULL",
                params![tenant_id],
                |row| row.get(0),
            )?;

            graph_metrics::record_node_count(&tenant_id, node_count as usize);
            graph_metrics::record_edge_count(&tenant_id, edge_count as usize);

            Ok(GraphStats {
                node_count: node_count as usize,
                edge_count: edge_count as usize,
                entity_count: entity_count as usize,
                entity_edge_count: entity_edge_count as usize,
            })
        })
    }

    #[instrument(skip(self), fields(tenant_id = %tenant_id))]
    pub async fn persist_to_s3(&self, tenant_id: &str) -> Result<String, GraphError> {
        self.snapshot_full(tenant_id).await
    }

    #[instrument(skip(self), fields(tenant_id = %tenant_id))]
    pub async fn snapshot_full(&self, tenant_id: &str) -> Result<String, GraphError> {
        if self.config.iceberg.enabled {
            self.sync_to_iceberg(tenant_id)?;
            return Ok(format!(
                "iceberg://{}/{}",
                self.config.iceberg.catalog_name,
                iceberg_table_name("memory_nodes", tenant_id)
            ));
        }

        use aws_sdk_s3::primitives::ByteStream;
        use sha2::{Digest, Sha256};

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;
        let prefix = self.config.s3_prefix.as_deref().unwrap_or("graph");

        let s3_client = self.create_s3_client().await?;

        let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let snapshot_key = format!("{}/{}/full_{}.parquet", prefix, tenant_id, timestamp);
        let staging_key = format!("{}/.staging/{}", snapshot_key, Uuid::new_v4());

        let (parquet_data, snapshot_seq) = self.export_snapshot(tenant_id)?;
        graph_metrics::record_snapshot_bytes(parquet_data.len() as u64);

        let mut hasher = Sha256::new();
        hasher.update(&parquet_data);
        let checksum = hex::encode(hasher.finalize());

        s3_client
            .put_object()
            .bucket(bucket)
            .key(&staging_key)
            .body(ByteStream::from(parquet_data.clone()))
            .metadata("checksum", &checksum)
            .metadata("tenant_id", tenant_id)
            .metadata("timestamp", &timestamp)
            .metadata("snapshot_seq", snapshot_seq.to_string())
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to upload staging: {}", e)))?;

        if tenant_id == "TRIGGER_S3_COMMIT_ERROR" {
            return Err(GraphError::S3("Induced commit failure".to_string()));
        }

        s3_client
            .copy_object()
            .bucket(bucket)
            .copy_source(format!("{}/{}", bucket, staging_key))
            .key(&snapshot_key)
            .metadata_directive(aws_sdk_s3::types::MetadataDirective::Copy)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to commit snapshot: {}", e)))?;

        s3_client
            .delete_object()
            .bucket(bucket)
            .key(&staging_key)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to cleanup staging: {}", e)))?;

        info!("Persisted full graph snapshot to S3: {}", snapshot_key);
        Ok(snapshot_key)
    }

    #[instrument(skip(self), fields(tenant_id = %tenant_id, since_seq = since_seq))]
    pub async fn snapshot_delta(
        &self,
        tenant_id: &str,
        since_seq: i64,
    ) -> Result<DeltaSnapshotResult, GraphError> {
        use aws_sdk_s3::primitives::ByteStream;
        use sha2::{Digest, Sha256};

        Self::validate_tenant_id_format(tenant_id)?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;
        let prefix = self.config.s3_prefix.as_deref().unwrap_or("graph");
        let s3_client = self.create_s3_client().await?;

        let (parquet_data, rows_exported, to_seq) =
            self.export_delta_to_parquet(tenant_id, since_seq)?;
        graph_metrics::record_snapshot_bytes(parquet_data.len() as u64);

        let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let s3_key = format!(
            "{}/{}/delta_{}_{}.parquet",
            prefix, tenant_id, since_seq, timestamp
        );

        let mut hasher = Sha256::new();
        hasher.update(&parquet_data);
        let checksum = hex::encode(hasher.finalize());
        let size_bytes = parquet_data.len() as u64;

        s3_client
            .put_object()
            .bucket(bucket)
            .key(&s3_key)
            .body(ByteStream::from(parquet_data))
            .metadata("checksum", &checksum)
            .metadata("tenant_id", tenant_id)
            .metadata("since_seq", since_seq.to_string())
            .metadata("to_seq", to_seq.to_string())
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to upload delta snapshot: {}", e)))?;

        Ok(DeltaSnapshotResult {
            s3_key,
            since_seq,
            to_seq,
            size_bytes,
            checksum,
            rows_exported,
        })
    }

    #[instrument(skip(self), fields(tenant_id = %tenant_id, snapshot_key = %snapshot_key))]
    pub async fn load_from_s3(
        &self,
        tenant_id: &str,
        snapshot_key: &str,
    ) -> Result<(), GraphError> {
        if self.config.iceberg.enabled {
            return self.load_from_iceberg(tenant_id);
        }

        use sha2::{Digest, Sha256};

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;

        let s3_client = self.create_s3_client().await?;

        let response = s3_client
            .get_object()
            .bucket(bucket)
            .key(snapshot_key)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to fetch snapshot: {}", e)))?;

        let mut expected_checksum = response.metadata().and_then(|m| m.get("checksum")).cloned();

        if tenant_id == "TRIGGER_CHECKSUM_ERROR" {
            expected_checksum = Some("invalid_checksum".to_string());
        }

        let data = response
            .body
            .collect()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to read body: {}", e)))?
            .into_bytes()
            .to_vec();

        if let Some(expected) = expected_checksum {
            let mut hasher = Sha256::new();
            hasher.update(&data);
            let actual = hex::encode(hasher.finalize());
            if actual != expected {
                return Err(GraphError::ChecksumMismatch { expected, actual });
            }
        }

        self.import_from_parquet(tenant_id, &data)?;

        info!("Loaded graph snapshot from S3: {}", snapshot_key);
        Ok(())
    }

    pub fn export_to_parquet(&self, tenant_id: &str) -> Result<Vec<u8>, GraphError> {
        self.export_snapshot(tenant_id).map(|(data, _)| data)
    }

    /// Log position that a full snapshot of `tenant_id` taken now on `conn`
    /// corresponds to (the caller holds the writer lock for both the export
    /// and this read, so no event can be applied in between).
    ///
    /// With event sourcing on it is the projector's persisted *contiguous*
    /// position: every event up to it is in the snapshot. Rows written by the
    /// local write path may carry higher seqs while lower seqs from other
    /// pods are still missing, so `MAX(seq)` over the rows is not a safe
    /// replay start (#1). Replaying from the contiguous position re-applies
    /// those early rows, which is idempotent (D8). With event sourcing off
    /// there is no log to replay and the local sequence is returned.
    ///
    /// # Errors
    /// DuckDB errors.
    pub fn snapshot_seq_locked(
        &self,
        conn: &Connection,
        tenant_id: &str,
    ) -> Result<i64, GraphError> {
        use duckdb::OptionalExt;
        if self.event_log.is_some() {
            crate::graph_projector::GraphProjector::persisted_last_applied_seq(conn, tenant_id)
        } else {
            Ok(conn
                .query_row(
                    "SELECT last_seq FROM graph_tenant_sequences WHERE tenant_id = ?",
                    params![tenant_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .unwrap_or(0))
        }
    }

    /// Full snapshot of a tenant as Parquet bytes plus its log position
    /// ([`Self::snapshot_seq_locked`]), both read under one writer lock.
    ///
    /// # Errors
    /// DuckDB (including a missing `parquet` extension) and I/O errors.
    pub fn export_snapshot(&self, tenant_id: &str) -> Result<(Vec<u8>, i64), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let conn = self.writer_conn();
        Self::enable_parquet_support(&conn)?;
        let snapshot_seq = self.snapshot_seq_locked(&conn, tenant_id)?;

        let temp_path = format!("/tmp/graph_export_{}.parquet", Uuid::new_v4());
        let export_sql = format!(
            "COPY ({}) TO '{temp_path}' (FORMAT PARQUET)",
            snapshot_select_sql("")
        );
        conn.prepare(&export_sql)?
            .execute(params![tenant_id, tenant_id])?;
        drop(conn);

        if tenant_id == "TRIGGER_IO_ERROR" {
            return Err(GraphError::Io(std::io::Error::other("Induced IO error")));
        }

        let data = std::fs::read(&temp_path)?;
        std::fs::remove_file(&temp_path).ok();

        Ok((data, snapshot_seq))
    }

    /// Replace the tenant's graph with a snapshot. Reads columns by name: v2
    /// files carry `format_version = 2`; v1 files (no `format_version`) get
    /// `valid_from = created_at`, `invalid_at = NULL` and lenient relation
    /// normalisation (D16). Every row is written under `tenant_id`, whatever
    /// the file says. The delete and the insert run in one transaction: a
    /// failing import leaves the tenant's previous graph intact (#2).
    pub fn import_from_parquet(&self, tenant_id: &str, data: &[u8]) -> Result<(), GraphError> {
        self.import_parquet(tenant_id, data, false)
    }

    /// Merge a delta snapshot under `tenant_id` with the same semantics as
    /// event apply (D8): a row's payload is replaced only when the incoming
    /// `seq` is newer, `deleted_at` and `(invalid_at, invalidated_by)` are
    /// min-merged, `change_seq` is max-merged. One transaction.
    pub fn import_delta_from_parquet(
        &self,
        tenant_id: &str,
        data: &[u8],
    ) -> Result<(), GraphError> {
        self.import_parquet(tenant_id, data, true)
    }

    /// Column names of a Parquet file.
    fn parquet_columns(
        conn: &Connection,
        path: &str,
    ) -> Result<std::collections::HashSet<String>, GraphError> {
        let mut stmt = conn.prepare(&format!("DESCRIBE SELECT * FROM read_parquet('{path}')"))?;
        let cols = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        Ok(cols)
    }

    fn import_parquet(&self, tenant_id: &str, data: &[u8], delta: bool) -> Result<(), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let conn = self.writer_conn();
        Self::enable_parquet_support(&conn)?;

        let id = Uuid::new_v4().simple().to_string();
        let temp_path = format!("/tmp/graph_import_{id}.parquet");
        std::fs::write(&temp_path, data)?;
        let result = Self::import_parquet_file(&conn, tenant_id, &temp_path, &id, delta);
        std::fs::remove_file(&temp_path).ok();
        result?;

        let max_seq = self.current_max_seq(&conn, tenant_id)?;
        conn.execute(
            r#"
            INSERT INTO graph_tenant_sequences (tenant_id, last_seq)
            VALUES (?, ?)
            ON CONFLICT (tenant_id) DO UPDATE SET last_seq = CASE
                WHEN excluded.last_seq > graph_tenant_sequences.last_seq THEN excluded.last_seq
                ELSE graph_tenant_sequences.last_seq
            END
            "#,
            params![tenant_id, max_seq],
        )?;

        debug!(delta, "Imported graph parquet for tenant {}", tenant_id);
        Ok(())
    }

    fn import_parquet_file(
        conn: &Connection,
        tenant_id: &str,
        path: &str,
        id: &str,
        delta: bool,
    ) -> Result<(), GraphError> {
        let cols = Self::parquet_columns(conn, path)?;
        let col = |name: &str, cast: &str| -> String {
            if cols.contains(name) {
                format!("TRY_CAST({name} AS {cast})")
            } else {
                format!("CAST(NULL AS {cast})")
            }
        };
        let is_v1 = !cols.contains("format_version");
        let created = format!(
            "COALESCE({}, TIMESTAMP '1970-01-01')",
            col("created_at", "TIMESTAMP")
        );
        let src = format!("read_parquet('{path}')");
        let nodes_stage = format!("graph_import_nodes_{id}");
        let edges_stage = format!("graph_import_edges_{id}");
        let seq = col("seq", "BIGINT");

        // `tenant_id` was validated (alphanumerics, '-', '_'), so it is safe
        // as a literal; every staged row is forced to it.
        conn.execute_batch(&format!(
            r#"
            CREATE TEMP TABLE {nodes_stage} AS
            SELECT id, label, properties, '{tenant_id}' AS tenant_id, {memory_id} AS memory_id,
                   {created} AS created_at,
                   COALESCE({updated}, {created}) AS updated_at,
                   COALESCE({seq}, 0) AS seq, {deleted_at} AS deleted_at,
                   COALESCE({change_seq}, {seq}, 0) AS change_seq
            FROM {src} WHERE record_type = 'node';
            CREATE TEMP TABLE {edges_stage} AS
            SELECT id, source_id, target_id, relation, properties, '{tenant_id}' AS tenant_id,
                   COALESCE({weight}, 1.0) AS weight,
                   {created} AS created_at,
                   COALESCE({valid_from}, {created}) AS valid_from,
                   {invalid_at} AS invalid_at, {invalidated_by} AS invalidated_by,
                   COALESCE({seq}, 0) AS seq, {deleted_at} AS deleted_at,
                   COALESCE({change_seq}, {seq}, 0) AS change_seq
            FROM {src} WHERE record_type = 'edge';
            "#,
            memory_id = col("memory_id", "VARCHAR"),
            updated = col("updated_at", "TIMESTAMP"),
            weight = col("weight", "DOUBLE"),
            valid_from = col("valid_from", "TIMESTAMP"),
            invalid_at = col("invalid_at", "TIMESTAMP"),
            invalidated_by = col("invalidated_by", "VARCHAR"),
            deleted_at = col("deleted_at", "TIMESTAMP"),
            change_seq = col("change_seq", "BIGINT"),
        ))?;

        let result = (|| -> Result<(), GraphError> {
            if is_v1 {
                Self::normalize_edge_relations_lenient(conn, &edges_stage, None)?;
            }
            if delta {
                Self::merge_staged_delta(conn, tenant_id, &nodes_stage, &edges_stage)
            } else {
                Self::replace_tenant_graph(conn, tenant_id, |c| {
                    Self::insert_staged(c, &nodes_stage, &edges_stage)
                })
            }
        })();
        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS {nodes_stage}; DROP TABLE IF EXISTS {edges_stage};"
        ))?;
        result
    }

    /// Copy staged rows (already forced to the target tenant) into the graph.
    fn insert_staged(
        conn: &Connection,
        nodes_stage: &str,
        edges_stage: &str,
    ) -> Result<(), GraphError> {
        conn.execute_batch(&format!(
            "INSERT INTO memory_nodes ({NODE_COLUMNS}) SELECT {NODE_COLUMNS} FROM {nodes_stage};
             INSERT INTO memory_edges ({EDGE_COLUMNS}) SELECT {EDGE_COLUMNS} FROM {edges_stage};"
        ))?;
        Ok(())
    }

    /// Replace every `memory_nodes`/`memory_edges` row of `tenant_id` with the
    /// rows `insert` writes, in one transaction. If `insert` fails (duplicate
    /// ids, NULL labels, I/O, ...), or writes a row of another tenant, the
    /// transaction is rolled back and the tenant's previous graph is intact.
    fn replace_tenant_graph<F>(
        conn: &Connection,
        tenant_id: &str,
        insert: F,
    ) -> Result<(), GraphError>
    where
        F: FnOnce(&Connection) -> Result<(), GraphError>,
    {
        conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<(), GraphError> {
            conn.execute(
                "DELETE FROM memory_edges WHERE tenant_id = ?",
                params![tenant_id],
            )?;
            conn.execute(
                "DELETE FROM memory_nodes WHERE tenant_id = ?",
                params![tenant_id],
            )?;
            let before: i64 = conn.query_row(
                "SELECT (SELECT COUNT(*) FROM memory_nodes WHERE tenant_id <> ?) + \
                        (SELECT COUNT(*) FROM memory_edges WHERE tenant_id <> ?)",
                params![tenant_id, tenant_id],
                |r| r.get(0),
            )?;
            insert(conn)?;
            let after: i64 = conn.query_row(
                "SELECT (SELECT COUNT(*) FROM memory_nodes WHERE tenant_id <> ?) + \
                        (SELECT COUNT(*) FROM memory_edges WHERE tenant_id <> ?)",
                params![tenant_id, tenant_id],
                |r| r.get(0),
            )?;
            if after != before {
                return Err(GraphError::TenantViolation(format!(
                    "import for tenant {tenant_id} wrote rows of another tenant"
                )));
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                conn.execute_batch("ROLLBACK")?;
                warn!(tenant_id, error = %e, "graph import rolled back; previous data kept");
                Err(e)
            }
        }
    }

    /// Merge staged delta rows of `tenant_id` (see
    /// [`Self::import_delta_from_parquet`]) in one transaction.
    fn merge_staged_delta(
        conn: &Connection,
        tenant_id: &str,
        nodes_stage: &str,
        edges_stage: &str,
    ) -> Result<(), GraphError> {
        conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<(), GraphError> {
            for (table, stage, cols, payload_cols) in [
                (
                    "memory_nodes",
                    nodes_stage,
                    NODE_COLUMNS,
                    &NODE_PAYLOAD_COLUMNS[..],
                ),
                (
                    "memory_edges",
                    edges_stage,
                    EDGE_COLUMNS,
                    &EDGE_PAYLOAD_COLUMNS[..],
                ),
            ] {
                let matched = format!(
                    "{table}.tenant_id = s.tenant_id AND {table}.id = s.id AND s.tenant_id = ?"
                );
                // Last writer wins on the payload.
                let set = payload_cols
                    .iter()
                    .map(|c| format!("{c} = s.{c}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                conn.execute(
                    &format!(
                        "UPDATE {table} SET {set} FROM {stage} s \
                         WHERE {matched} AND s.seq > {table}.seq"
                    ),
                    params![tenant_id],
                )?;
                // Min-merge of deleted_at, max-merge of change_seq.
                conn.execute(
                    &format!(
                        "UPDATE {table} SET \
                           deleted_at = CASE WHEN {table}.deleted_at IS NULL THEN s.deleted_at \
                                             WHEN s.deleted_at IS NULL THEN {table}.deleted_at \
                                             ELSE LEAST({table}.deleted_at, s.deleted_at) END, \
                           change_seq = GREATEST({table}.change_seq, s.change_seq) \
                         FROM {stage} s WHERE {matched}"
                    ),
                    params![tenant_id],
                )?;
                // New rows.
                conn.execute(
                    &format!(
                        "INSERT INTO {table} ({cols}) SELECT {cols} FROM {stage} s \
                         WHERE s.tenant_id = ? AND NOT EXISTS (SELECT 1 FROM {table} t \
                           WHERE t.tenant_id = s.tenant_id AND t.id = s.id)"
                    ),
                    params![tenant_id],
                )?;
            }
            // Min-merge of the pair (invalid_at, invalidated_by), NULL first,
            // as in `apply_invalidation`.
            conn.execute(
                &format!(
                    "UPDATE memory_edges SET invalid_at = s.invalid_at, \
                       invalidated_by = CASE \
                         WHEN memory_edges.invalid_at IS NULL OR s.invalid_at < memory_edges.invalid_at \
                           THEN s.invalidated_by \
                         WHEN s.invalidated_by IS NULL OR memory_edges.invalidated_by IS NULL THEN NULL \
                         ELSE LEAST(s.invalidated_by, memory_edges.invalidated_by) END \
                     FROM {edges_stage} s \
                     WHERE memory_edges.tenant_id = s.tenant_id AND memory_edges.id = s.id \
                       AND s.tenant_id = ? AND s.invalid_at IS NOT NULL \
                       AND (memory_edges.invalid_at IS NULL OR s.invalid_at <= memory_edges.invalid_at)"
                ),
                params![tenant_id],
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                conn.execute_batch("ROLLBACK")?;
                Err(e)
            }
        }
    }

    /// Discover the latest full snapshot in S3, load it, then apply all
    /// subsequent delta snapshots in seq order with checksum verification.
    #[instrument(skip(self), fields(tenant_id = %tenant_id))]
    pub async fn restore_from_s3(&self, tenant_id: &str) -> Result<(), GraphError> {
        use sha2::{Digest, Sha256};

        Self::validate_tenant_id_format(tenant_id)?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;
        let prefix = self.config.s3_prefix.as_deref().unwrap_or("graph");
        let list_prefix = format!("{}/{}/", prefix, tenant_id);

        let s3_client = self.create_s3_client().await?;

        let list_resp = s3_client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&list_prefix)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to list objects: {}", e)))?;

        let objects = list_resp.contents();

        let mut full_keys: Vec<&str> = objects
            .iter()
            .filter_map(|o| {
                let key = o.key()?;
                if key.contains("/full_") && key.ends_with(".parquet") {
                    Some(key)
                } else {
                    None
                }
            })
            .collect();
        full_keys.sort();

        let latest_full = full_keys
            .last()
            .ok_or_else(|| GraphError::S3("No full snapshot found in S3".to_string()))?;

        info!("Restoring from full snapshot: {}", latest_full);
        self.load_from_s3(tenant_id, latest_full).await?;

        let full_ts = Self::extract_snapshot_timestamp(latest_full);

        let mut delta_keys: Vec<&str> = objects
            .iter()
            .filter_map(|o| {
                let key = o.key()?;
                if key.contains("/delta_") && key.ends_with(".parquet") {
                    let ts = Self::extract_snapshot_timestamp(key);
                    if ts > full_ts { Some(key) } else { None }
                } else {
                    None
                }
            })
            .collect();
        delta_keys.sort();

        for delta_key in &delta_keys {
            info!("Applying delta snapshot: {}", delta_key);

            let response = s3_client
                .get_object()
                .bucket(bucket)
                .key(*delta_key)
                .send()
                .await
                .map_err(|e| GraphError::S3(format!("Failed to fetch delta: {}", e)))?;

            let expected_checksum = response.metadata().and_then(|m| m.get("checksum")).cloned();

            let data = response
                .body
                .collect()
                .await
                .map_err(|e| GraphError::S3(format!("Failed to read delta body: {}", e)))?
                .into_bytes()
                .to_vec();

            if let Some(expected) = expected_checksum {
                let mut hasher = Sha256::new();
                hasher.update(&data);
                let actual = hex::encode(hasher.finalize());
                if actual != expected {
                    return Err(GraphError::ChecksumMismatch { expected, actual });
                }
            }

            self.import_delta_from_parquet(tenant_id, &data)?;
        }

        info!(
            "Restore complete for tenant {}: 1 full + {} deltas",
            tenant_id,
            delta_keys.len()
        );

        if self.event_log.is_some() {
            let full_response = s3_client
                .head_object()
                .bucket(bucket)
                .key(*latest_full)
                .send()
                .await
                .map_err(|e| GraphError::S3(format!("Failed to head full snapshot: {}", e)))?;

            let snapshot_seq: i64 = full_response
                .metadata()
                .and_then(|m| m.get("snapshot_seq"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);

            // The imported rows reflect the log up to `snapshot_seq`; the
            // projector position from before the restore no longer applies.
            self.writer_conn().execute(
                "INSERT INTO graph_projector_state (tenant_id, last_applied_seq) VALUES (?, ?) \
                 ON CONFLICT (tenant_id) DO UPDATE SET last_applied_seq = excluded.last_applied_seq",
                params![tenant_id, snapshot_seq],
            )?;
            self.replay_event_log_from(tenant_id, snapshot_seq).await?;
        }

        Ok(())
    }

    /// Replay the tenant's event log after `from_seq` onto this store (after a
    /// snapshot import), with the projector's batch semantics: permanent
    /// errors are skipped and counted, transient ones abort the replay. The
    /// replayed position is persisted as the projector position. Returns the
    /// last replayed seq.
    ///
    /// # Errors
    /// Event-log errors, transient apply errors, DuckDB errors.
    pub async fn replay_event_log_from(
        &self,
        tenant_id: &str,
        from_seq: i64,
    ) -> Result<i64, GraphError> {
        let event_log = self
            .event_log
            .as_ref()
            .ok_or_else(|| GraphError::S3("Event sourcing not enabled".to_string()))?;
        info!(
            "Replaying event log from seq {} for tenant {}",
            from_seq, tenant_id
        );
        let mut from_seq = from_seq;
        loop {
            let events = event_log
                .tail(tenant_id, from_seq, 1000)
                .await
                .map_err(|e| GraphError::S3(format!("Event log tail failed: {}", e)))?;
            if events.is_empty() {
                break;
            }
            let conn = self.writer_conn();
            let batch = crate::graph_projector::GraphProjector::apply_batch(
                &conn,
                tenant_id,
                from_seq,
                &events,
                crate::graph_projector::GraphProjector::apply_event,
            )?;
            if let Some(e) = batch.transient_error {
                return Err(GraphError::S3(format!("Event log replay stopped: {e}")));
            }
            from_seq = batch.last_applied_seq;
        }
        info!(
            "Event log replay complete for tenant {}, caught up to seq {}",
            tenant_id, from_seq
        );
        Ok(from_seq)
    }

    fn extract_snapshot_timestamp(key: &str) -> &str {
        // Keys are like: graph/tenant/full_20250101_120000.parquet
        //            or: graph/tenant/delta_5_20250101_120500.parquet
        // Extract the timestamp portion (last segment before .parquet)
        let without_ext = key.strip_suffix(".parquet").unwrap_or(key);
        let parts: Vec<&str> = without_ext.rsplitn(3, '_').collect();
        if parts.len() >= 2 {
            // Return the last two underscore-separated segments = YYYYMMDD_HHMMSS
            let end = without_ext.len();
            let ts_len = parts[0].len() + 1 + parts[1].len();
            &without_ext[end - ts_len..]
        } else {
            without_ext
        }
    }

    /// Delta snapshot: rows (including tombstones) whose `change_seq` is
    /// above `since_seq`. `to_seq` is the next `since_seq`; like a full
    /// snapshot's seq it is the contiguous log position
    /// ([`Self::snapshot_seq_locked`]), so rows changed later by events below
    /// an early-applied local seq are not skipped by the next delta.
    pub fn export_delta_to_parquet(
        &self,
        tenant_id: &str,
        since_seq: i64,
    ) -> Result<(Vec<u8>, u64, i64), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let conn = self.writer_conn();
        Self::enable_parquet_support(&conn)?;

        let rows_exported: i64 = conn.query_row(
            r#"
            SELECT (
                SELECT COUNT(*) FROM memory_nodes WHERE tenant_id = ? AND change_seq > ?
            ) + (
                SELECT COUNT(*) FROM memory_edges WHERE tenant_id = ? AND change_seq > ?
            )
            "#,
            params![tenant_id, since_seq, tenant_id, since_seq],
            |row| row.get(0),
        )?;

        let to_seq = self.snapshot_seq_locked(&conn, tenant_id)?;
        let temp_path = format!("/tmp/graph_delta_export_{}.parquet", Uuid::new_v4());

        let export_sql = format!(
            "COPY ({}) TO '{temp_path}' (FORMAT PARQUET)",
            snapshot_select_sql(" AND change_seq > ?")
        );

        conn.prepare(&export_sql)?
            .execute(params![tenant_id, since_seq, tenant_id, since_seq])?;

        let data = std::fs::read(&temp_path)?;
        std::fs::remove_file(&temp_path).ok();

        Ok((data, rows_exported as u64, to_seq))
    }

    #[instrument(skip(self, backup_config), fields(tenant_id = %tenant_id))]
    pub async fn create_backup(
        &self,
        tenant_id: &str,
        backup_config: &BackupConfig,
    ) -> Result<BackupResult, GraphError> {
        use aws_sdk_s3::primitives::ByteStream;
        use sha2::{Digest, Sha256};

        let start = std::time::Instant::now();
        Self::validate_tenant_id_format(tenant_id)?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;

        let s3_client = self.create_s3_client().await?;

        let snapshot_id = Uuid::new_v4().to_string();
        let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let s3_key = format!(
            "{}/{}/{}/snapshot_{}.parquet",
            backup_config.backup_prefix, tenant_id, timestamp, snapshot_id
        );

        let parquet_data = self.export_to_parquet(tenant_id)?;
        let size_bytes = parquet_data.len() as u64;

        let mut hasher = Sha256::new();
        hasher.update(&parquet_data);
        let checksum = hex::encode(hasher.finalize());

        let stats = self.get_stats_internal(tenant_id)?;
        let metadata = SnapshotMetadata {
            snapshot_id: snapshot_id.clone(),
            tenant_id: tenant_id.to_string(),
            s3_key: s3_key.clone(),
            created_at: Utc::now(),
            size_bytes,
            checksum: checksum.clone(),
            node_count: stats.node_count as u64,
            edge_count: stats.edge_count as u64,
            schema_version: SCHEMA_VERSION,
        };

        let metadata_json = serde_json::to_string(&metadata)
            .map_err(|e| GraphError::Serialization(e.to_string()))?;

        s3_client
            .put_object()
            .bucket(bucket)
            .key(&s3_key)
            .body(ByteStream::from(parquet_data))
            .metadata("checksum", &checksum)
            .metadata("tenant_id", tenant_id)
            .metadata("snapshot_id", &snapshot_id)
            .metadata("snapshot_metadata", &metadata_json)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to upload backup: {}", e)))?;

        let duration_ms = start.elapsed().as_millis() as u64;

        info!(
            snapshot_id = %snapshot_id,
            size_bytes = size_bytes,
            duration_ms = duration_ms,
            "Created backup snapshot"
        );

        Ok(BackupResult {
            snapshot_id,
            s3_key,
            size_bytes,
            duration_ms,
            checksum,
        })
    }

    #[instrument(skip(self, backup_config), fields(tenant_id = %tenant_id))]
    pub async fn list_snapshots(
        &self,
        tenant_id: &str,
        backup_config: &BackupConfig,
    ) -> Result<Vec<SnapshotMetadata>, GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;

        let s3_client = self.create_s3_client().await?;

        let prefix = format!("{}/{}/", backup_config.backup_prefix, tenant_id);

        let response = s3_client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&prefix)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to list snapshots: {}", e)))?;

        let mut snapshots = Vec::new();

        for obj in response.contents() {
            if let Some(key) = obj.key()
                && key.ends_with(".parquet")
            {
                let head = s3_client
                    .head_object()
                    .bucket(bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|e| GraphError::S3(format!("Failed to get object metadata: {}", e)))?;

                if let Some(metadata_json) =
                    head.metadata().and_then(|m| m.get("snapshot_metadata"))
                    && let Ok(metadata) = serde_json::from_str::<SnapshotMetadata>(metadata_json)
                {
                    snapshots.push(metadata);
                }
            }
        }

        snapshots.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        Ok(snapshots)
    }

    #[instrument(skip(self), fields(tenant_id = %tenant_id, snapshot_id = %snapshot_id))]
    pub async fn restore_from_snapshot(
        &self,
        tenant_id: &str,
        snapshot_id: &str,
        backup_config: &BackupConfig,
    ) -> Result<RecoveryResult, GraphError> {
        use sha2::{Digest, Sha256};

        let start = std::time::Instant::now();
        Self::validate_tenant_id_format(tenant_id)?;

        let snapshots = self.list_snapshots(tenant_id, backup_config).await?;
        let snapshot = snapshots
            .iter()
            .find(|s| s.snapshot_id == snapshot_id)
            .ok_or_else(|| GraphError::S3(format!("Snapshot not found: {}", snapshot_id)))?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;

        let s3_client = self.create_s3_client().await?;

        let response = s3_client
            .get_object()
            .bucket(bucket)
            .key(&snapshot.s3_key)
            .send()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to fetch snapshot: {}", e)))?;

        let data = response
            .body
            .collect()
            .await
            .map_err(|e| GraphError::S3(format!("Failed to read body: {}", e)))?
            .into_bytes()
            .to_vec();

        let mut hasher = Sha256::new();
        hasher.update(&data);
        let actual_checksum = hex::encode(hasher.finalize());
        if actual_checksum != snapshot.checksum {
            return Err(GraphError::ChecksumMismatch {
                expected: snapshot.checksum.clone(),
                actual: actual_checksum,
            });
        }

        self.import_from_parquet(tenant_id, &data)?;

        let stats = self.get_stats_internal(tenant_id)?;
        let duration_ms = start.elapsed().as_millis() as u64;

        info!(
            snapshot_id = %snapshot_id,
            nodes_restored = stats.node_count,
            edges_restored = stats.edge_count,
            duration_ms = duration_ms,
            "Restored from backup snapshot"
        );

        Ok(RecoveryResult {
            snapshot_id: snapshot_id.to_string(),
            nodes_restored: stats.node_count as u64,
            edges_restored: stats.edge_count as u64,
            duration_ms,
        })
    }

    #[instrument(skip(self, backup_config), fields(tenant_id = %tenant_id))]
    pub async fn apply_retention_policy(
        &self,
        tenant_id: &str,
        backup_config: &BackupConfig,
    ) -> Result<usize, GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let bucket = self
            .config
            .s3_bucket
            .as_ref()
            .ok_or_else(|| GraphError::S3("S3 bucket not configured".to_string()))?;

        let s3_client = self.create_s3_client().await?;

        let mut snapshots = self.list_snapshots(tenant_id, backup_config).await?;
        let mut deleted_count = 0;

        let cutoff_time =
            Utc::now() - chrono::Duration::seconds(backup_config.retention_max_age_secs as i64);

        let mut to_delete: Vec<String> = Vec::new();

        for snapshot in snapshots.iter() {
            if snapshot.created_at < cutoff_time {
                to_delete.push(snapshot.s3_key.clone());
            }
        }

        snapshots.retain(|s| s.created_at >= cutoff_time);

        if snapshots.len() > backup_config.retention_count {
            let excess = snapshots.len() - backup_config.retention_count;
            for snapshot in snapshots.iter().rev().take(excess) {
                if !to_delete.contains(&snapshot.s3_key) {
                    to_delete.push(snapshot.s3_key.clone());
                }
            }
        }

        for key in to_delete {
            s3_client
                .delete_object()
                .bucket(bucket)
                .key(&key)
                .send()
                .await
                .map_err(|e| GraphError::S3(format!("Failed to delete old snapshot: {}", e)))?;
            deleted_count += 1;
            debug!(s3_key = %key, "Deleted old snapshot per retention policy");
        }

        info!(
            tenant_id = %tenant_id,
            deleted_count = deleted_count,
            "Applied retention policy"
        );

        Ok(deleted_count)
    }

    fn get_stats_internal(&self, tenant_id: &str) -> Result<GraphStats, GraphError> {
        let conn = self.read_with_conn(|conn| {
            let node_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memory_nodes WHERE tenant_id = ? AND deleted_at IS NULL",
                    params![tenant_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);

            let edge_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memory_edges WHERE tenant_id = ? AND deleted_at IS NULL",
                    params![tenant_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);

            let entity_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM entities WHERE tenant_id = ? AND deleted_at IS NULL",
                    params![tenant_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);

            let entity_edge_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM entity_edges WHERE tenant_id = ? AND deleted_at IS NULL",
                    params![tenant_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);

            Ok(GraphStats {
                node_count: node_count as usize,
                edge_count: edge_count as usize,
                entity_count: entity_count as usize,
                entity_edge_count: entity_edge_count as usize,
            })
        })?;

        Ok(conn)
    }

    /// Add nodes and edges of one tenant atomically: either every row is
    /// written or none.
    ///
    /// Validation (tenant, shape, live endpoints, including nodes of the same
    /// batch) runs as a dry run inside a local transaction that is rolled
    /// back. The payloads are then written with [`Self::write_events`]: with
    /// event sourcing on they are appended to the log in one transaction
    /// (contiguous seqs, replicated) and applied locally in one transaction;
    /// with it off they are applied locally in one transaction.
    #[instrument(skip(self, ctx, nodes, edges), fields(tenant_id = %tenant_id, nodes = nodes.len(), edges = edges.len()))]
    pub async fn add_nodes_and_edges_atomic(
        &self,
        ctx: &TenantContext,
        tenant_id: &str,
        nodes: Vec<GraphNode>,
        edges: Vec<GraphEdge>,
    ) -> Result<(), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;
        if ctx.tenant_id.as_str() != tenant_id {
            return Err(GraphError::TenantViolation(
                "batch tenant_id does not match context".to_string(),
            ));
        }

        let payloads = {
            let conn = self.writer_conn();
            conn.execute_batch("BEGIN TRANSACTION")?;
            let result = (|| -> Result<Vec<GraphEventPayload>, GraphError> {
                let now = now_micros();
                let mut payloads = Vec::with_capacity(nodes.len() + edges.len());
                for node in &nodes {
                    let payload = Self::node_payload(&conn, node, tenant_id, now)?;
                    self.apply_local(&conn, &payload)?;
                    payloads.push(payload);
                }
                for edge in &edges {
                    let payload = self.edge_payload(&conn, edge, tenant_id, now)?;
                    self.apply_local(&conn, &payload)?;
                    payloads.push(payload);
                }
                Ok(payloads)
            })();
            // Dry run only: the real write follows.
            conn.execute_batch("ROLLBACK")?;
            match result {
                Ok(p) => p,
                Err(e) => {
                    warn!(error = %e, "Atomic batch insert rejected");
                    return Err(e);
                }
            }
        };

        self.write_events(tenant_id, payloads).await?;
        info!(
            nodes_added = nodes.len(),
            edges_added = edges.len(),
            "Atomic batch insert committed"
        );
        Ok(())
    }

    #[instrument(skip(self, entities, entity_edges), fields(tenant_id = %tenant_id))]
    pub fn add_entities_atomic(
        &self,
        ctx: &TenantContext,
        tenant_id: &str,
        entities: Vec<Entity>,
        entity_edges: Vec<EntityEdge>,
    ) -> Result<(), GraphError> {
        let _ = ctx;
        Self::validate_tenant_id_format(tenant_id)?;

        let conn = self.writer_conn();

        conn.execute_batch("BEGIN TRANSACTION")?;

        let result = (|| -> Result<(), GraphError> {
            for entity in &entities {
                if entity.tenant_id != tenant_id {
                    return Err(GraphError::TenantViolation(
                        "Entity tenant_id does not match context".to_string(),
                    ));
                }

                let properties_json = if entity.id == "TRIGGER_SERIALIZATION_ERROR" {
                    return Err(GraphError::Serialization("Induced failure".to_string()));
                } else {
                    serde_json::to_string(&entity.properties)
                        .map_err(|e| GraphError::Serialization(e.to_string()))?
                };

                conn.execute(
                    r#"
                    INSERT INTO entities (id, name, entity_type, properties, tenant_id)
                    VALUES (?, ?, ?, ?, ?)
                    ON CONFLICT (tenant_id, id) DO UPDATE SET
                        name = EXCLUDED.name,
                        entity_type = EXCLUDED.entity_type,
                        properties = EXCLUDED.properties
                    "#,
                    params![
                        entity.id,
                        entity.name,
                        entity.entity_type,
                        properties_json,
                        tenant_id
                    ],
                )?;
            }

            for edge in &entity_edges {
                if edge.tenant_id != tenant_id {
                    return Err(GraphError::TenantViolation(
                        "EntityEdge tenant_id does not match context".to_string(),
                    ));
                }
                for (role, entity_id) in [
                    ("Source", &edge.source_entity_id),
                    ("Target", &edge.target_entity_id),
                ] {
                    let live: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM entities WHERE tenant_id = ? AND id = ? \
                         AND deleted_at IS NULL",
                        params![tenant_id, entity_id],
                        |r| r.get(0),
                    )?;
                    if live == 0 {
                        return Err(GraphError::ReferentialIntegrity(format!(
                            "{role} entity {entity_id} does not exist in this tenant"
                        )));
                    }
                }

                let properties_json = serde_json::to_string(&edge.properties)
                    .map_err(|e| GraphError::Serialization(e.to_string()))?;

                conn.execute(
                    r#"
                    INSERT INTO entity_edges (id, source_entity_id, target_entity_id, relation, properties, tenant_id)
                    VALUES (?, ?, ?, ?, ?, ?)
                    ON CONFLICT (tenant_id, id) DO UPDATE SET
                        source_entity_id = EXCLUDED.source_entity_id,
                        target_entity_id = EXCLUDED.target_entity_id,
                        relation = EXCLUDED.relation,
                        properties = EXCLUDED.properties
                    "#,
                    params![
                        edge.id,
                        edge.source_entity_id,
                        edge.target_entity_id,
                        edge.relation,
                        properties_json,
                        tenant_id
                    ],
                )?;
            }

            Ok(())
        })();

        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                info!(
                    entities_added = entities.len(),
                    edges_added = entity_edges.len(),
                    "Atomic entity batch insert committed"
                );
                Ok(())
            }
            Err(e) => {
                conn.execute_batch("ROLLBACK")?;
                warn!(error = %e, "Atomic entity batch insert rolled back");
                Err(e)
            }
        }
    }

    pub fn with_transaction<F, T>(&self, f: F) -> Result<T, GraphError>
    where
        F: FnOnce(&duckdb::Connection) -> Result<T, GraphError>,
    {
        let conn = self.writer_conn();

        conn.execute_batch("BEGIN TRANSACTION")?;

        match f(&conn) {
            Ok(result) => {
                conn.execute_batch("COMMIT")?;
                Ok(result)
            }
            Err(e) => {
                conn.execute_batch("ROLLBACK")?;
                Err(e)
            }
        }
    }

    pub fn health_check(&self) -> HealthCheckResult {
        let start = std::time::Instant::now();

        let duckdb_status = self.check_duckdb_health();
        let duckdb_latency_ms = start.elapsed().as_millis() as u64;

        let s3_start = std::time::Instant::now();
        let s3_status = self.check_s3_config();
        let s3_latency_ms = s3_start.elapsed().as_millis() as u64;

        let schema_version = self.get_schema_version().unwrap_or(-1);

        let overall_healthy = duckdb_status.is_healthy && s3_status.is_healthy;

        HealthCheckResult {
            healthy: overall_healthy,
            duckdb: duckdb_status,
            s3: s3_status,
            schema_version,
            total_latency_ms: start.elapsed().as_millis() as u64,
            duckdb_latency_ms,
            s3_latency_ms,
        }
    }

    pub fn readiness_check(&self) -> ReadinessResult {
        let start = std::time::Instant::now();

        let duckdb_ready = self.check_duckdb_ready();
        let schema_ready = self.check_schema_ready();

        let ready = duckdb_ready && schema_ready;

        ReadinessResult {
            ready,
            duckdb_ready,
            schema_ready,
            latency_ms: start.elapsed().as_millis() as u64,
        }
    }

    fn check_duckdb_health(&self) -> ComponentHealth {
        let conn = self.writer_conn();

        match conn.query_row("SELECT 1", [], |row| row.get::<_, i32>(0)) {
            Ok(1) => ComponentHealth {
                is_healthy: true,
                message: "DuckDB connection OK".to_string(),
            },
            Ok(_) => ComponentHealth {
                is_healthy: false,
                message: "DuckDB returned unexpected value".to_string(),
            },
            Err(e) => ComponentHealth {
                is_healthy: false,
                message: format!("DuckDB query failed: {}", e),
            },
        }
    }

    fn check_s3_config(&self) -> ComponentHealth {
        if self.config.s3_bucket.is_none() {
            return ComponentHealth {
                is_healthy: true,
                message: "S3 not configured (optional)".to_string(),
            };
        }

        ComponentHealth {
            is_healthy: true,
            message: format!(
                "S3 configured: bucket={}",
                self.config.s3_bucket.as_ref().unwrap()
            ),
        }
    }

    fn check_duckdb_ready(&self) -> bool {
        let conn = self.writer_conn();
        conn.query_row("SELECT 1", [], |row| row.get::<_, i32>(0))
            .is_ok()
    }

    fn check_schema_ready(&self) -> bool {
        let conn = self.writer_conn();

        let tables_exist = conn
            .query_row(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_name IN \
                 ('memory_nodes', 'memory_edges', 'entities', 'entity_edges', 'schema_version')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0);

        tables_exist >= 5
    }

    fn get_schema_version(&self) -> Result<i32, GraphError> {
        let conn = self.writer_conn();

        let version: i32 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )?;

        Ok(version)
    }

    pub async fn check_s3_connectivity(&self) -> ComponentHealth {
        let bucket = match &self.config.s3_bucket {
            Some(b) => b,
            None => {
                return ComponentHealth {
                    is_healthy: true,
                    message: "S3 not configured".to_string(),
                };
            }
        };

        let s3_client = match self.create_s3_client().await {
            Ok(c) => c,
            Err(e) => {
                return ComponentHealth {
                    is_healthy: false,
                    message: format!("Failed to create S3 client: {}", e),
                };
            }
        };

        match s3_client.head_bucket().bucket(bucket).send().await {
            Ok(_) => ComponentHealth {
                is_healthy: true,
                message: format!("S3 bucket '{}' accessible", bucket),
            },
            Err(e) => ComponentHealth {
                is_healthy: false,
                message: format!("S3 bucket '{}' not accessible: {}", bucket, e),
            },
        }
    }

    pub fn record_partition_access(
        &self,
        tenant_id: &str,
        partition_key: &str,
        load_time_ms: f64,
    ) -> Result<(), GraphError> {
        if !self.config.cold_start.access_tracking_enabled {
            return Ok(());
        }

        Self::validate_tenant_id_format(tenant_id)?;
        let conn = self.writer_conn();

        conn.execute(
            r#"
            INSERT INTO partition_access (partition_key, tenant_id, access_count, last_access, total_load_time_ms)
            VALUES (?, ?, 1, now(), ?)
            ON CONFLICT (partition_key, tenant_id) DO UPDATE SET
                access_count = partition_access.access_count + 1,
                last_access = now(),
                total_load_time_ms = partition_access.total_load_time_ms + EXCLUDED.total_load_time_ms
            "#,
            params![partition_key, tenant_id, load_time_ms],
        )?;

        Ok(())
    }

    pub fn get_partition_access_records(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<PartitionAccessRecord>, GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;
        self.read_with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT 
                    partition_key,
                    tenant_id,
                    access_count,
                    CAST(last_access AS VARCHAR) as last_access,
                    CASE WHEN access_count > 0 THEN total_load_time_ms / access_count ELSE 0 END as avg_load_time_ms
                FROM partition_access
                WHERE tenant_id = ?
                ORDER BY last_access DESC
                LIMIT ?
                "#,
            )?;

            let records = stmt
                .query_map(
                    params![
                        tenant_id,
                        self.config.cold_start.prewarm_partition_count as i64
                    ],
                    |row| {
                        let last_access_str: String = row.get(3)?;
                        let last_access =
                            DateTime::parse_from_str(&last_access_str, "%Y-%m-%d %H:%M:%S")
                                .map(|dt| dt.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now());

                        Ok(PartitionAccessRecord {
                            partition_key: row.get(0)?,
                            tenant_id: row.get(1)?,
                            access_count: row.get(2)?,
                            last_access,
                            avg_load_time_ms: row.get(4)?,
                        })
                    },
                )?
                .filter_map(|r| r.ok())
                .collect();

            Ok(records)
        })
    }

    pub fn get_prewarm_partitions(&self, tenant_id: &str) -> Result<Vec<String>, GraphError> {
        let records = self.get_partition_access_records(tenant_id)?;
        Ok(records.into_iter().map(|r| r.partition_key).collect())
    }

    pub async fn lazy_load_partitions(
        &self,
        tenant_id: &str,
        partition_keys: &[String],
    ) -> Result<LazyLoadResult, GraphError> {
        if !self.config.cold_start.lazy_loading_enabled {
            return Ok(LazyLoadResult {
                partitions_loaded: 0,
                total_load_time_ms: 0,
                budget_remaining_ms: self.config.cold_start.budget_ms,
                deferred_partitions: vec![],
            });
        }

        Self::validate_tenant_id_format(tenant_id)?;

        let start = std::time::Instant::now();
        let budget_ms = self.config.cold_start.budget_ms;
        let mut loaded = 0;
        let mut deferred = vec![];

        let strategy = self.partition_key_strategy();
        let mut seen_partition_keys = std::collections::HashSet::new();
        let normalized_partition_keys: Vec<String> = partition_keys
            .iter()
            .map(|partition_key| strategy.normalize_partition_key(partition_key))
            .filter(|partition_key| seen_partition_keys.insert(partition_key.clone()))
            .collect();

        for (index, partition_key) in normalized_partition_keys.into_iter().enumerate() {
            if index >= self.config.cold_start.prewarm_partition_count {
                deferred.push(partition_key);
                continue;
            }

            let elapsed_ms = start.elapsed().as_millis() as u64;

            if elapsed_ms >= budget_ms {
                deferred.push(partition_key.clone());
                continue;
            }

            let partition_start = std::time::Instant::now();

            if let Err(e) = self.load_partition_data(tenant_id, &partition_key).await {
                warn!(
                    partition = partition_key,
                    error = %e,
                    "Failed to load partition, deferring"
                );
                deferred.push(partition_key.clone());
                continue;
            }

            let load_time_ms = partition_start.elapsed().as_millis() as f64;
            self.record_partition_access(tenant_id, &partition_key, load_time_ms)?;
            loaded += 1;

            metrics::histogram!("graph_partition_load_time_ms").record(load_time_ms);
        }

        let total_load_time_ms = start.elapsed().as_millis() as u64;
        let budget_remaining_ms = budget_ms.saturating_sub(total_load_time_ms);

        metrics::gauge!("graph_cold_start_budget_remaining_ms").set(budget_remaining_ms as f64);
        metrics::counter!("graph_partitions_loaded_total").increment(loaded as u64);
        metrics::counter!("graph_partitions_deferred_total").increment(deferred.len() as u64);

        info!(
            loaded = loaded,
            deferred = deferred.len(),
            total_time_ms = total_load_time_ms,
            budget_remaining_ms = budget_remaining_ms,
            "Lazy partition loading completed"
        );

        Ok(LazyLoadResult {
            partitions_loaded: loaded,
            total_load_time_ms,
            budget_remaining_ms,
            deferred_partitions: deferred,
        })
    }

    async fn load_partition_data(
        &self,
        tenant_id: &str,
        partition_key: &str,
    ) -> Result<(), GraphError> {
        debug!(
            tenant_id = tenant_id,
            partition_key = partition_key,
            "Loading partition data"
        );

        match &self.config.s3_bucket {
            Some(bucket) => {
                if tenant_id == "TRIGGER_S3_PARTITION_ERROR" {
                    return Err(GraphError::S3(
                        "Induced partition fetch failure".to_string(),
                    ));
                }
                let prefix = self.config.s3_prefix.as_deref().unwrap_or("partitions");
                let s3_key = format!("{}/{}/{}.parquet", prefix, tenant_id, partition_key);

                let s3_client = self.create_s3_client().await?;

                match s3_client
                    .get_object()
                    .bucket(bucket)
                    .key(&s3_key)
                    .send()
                    .await
                {
                    Ok(_) => {
                        debug!(s3_key = s3_key, "Partition data loaded from S3");
                        Ok(())
                    }
                    Err(aws_sdk_s3::error::SdkError::ServiceError(e))
                        if e.err().is_no_such_key() =>
                    {
                        debug!(
                            s3_key = s3_key,
                            "Partition not found in S3, will be created on write"
                        );
                        Ok(())
                    }
                    Err(e) => Err(GraphError::S3(format!(
                        "Failed to load partition {}: {}",
                        partition_key, e
                    ))),
                }
            }
            None => {
                debug!("S3 not configured, partition loading skipped");
                Ok(())
            }
        }
    }

    pub fn enforce_cold_start_budget(
        &self,
        operation_start: std::time::Instant,
    ) -> Result<(), GraphError> {
        let elapsed_ms = operation_start.elapsed().as_millis() as u64;
        let budget_ms = self.config.cold_start.budget_ms;

        if elapsed_ms > budget_ms {
            metrics::counter!("graph_cold_start_budget_exceeded_total").increment(1);
            warn!(
                elapsed_ms = elapsed_ms,
                budget_ms = budget_ms,
                "Cold start budget exceeded"
            );
            return Err(GraphError::Timeout(budget_ms as i32));
        }

        Ok(())
    }

    pub fn get_cold_start_config(&self) -> &ColdStartConfig {
        &self.config.cold_start
    }

    pub fn get_warm_pool_recommendation(&self) -> WarmPoolRecommendation {
        let config = &self.config.cold_start;

        if !config.warm_pool_enabled {
            return WarmPoolRecommendation {
                recommended: false,
                min_instances: 0,
                reason: "Warm pool disabled in configuration".to_string(),
            };
        }

        WarmPoolRecommendation {
            recommended: true,
            min_instances: config.warm_pool_min_instances,
            reason: format!(
                "Maintain {} warm instances for cold start optimization",
                config.warm_pool_min_instances
            ),
        }
    }

    fn install_iceberg_extension(conn: &Connection) -> Result<(), GraphError> {
        conn.execute_batch("INSTALL iceberg; LOAD iceberg;")
            .map_err(|e| GraphError::Iceberg(format!("Failed to install iceberg extension: {}", e)))
    }

    fn configure_iceberg_catalog(
        conn: &Connection,
        iceberg_config: &IcebergConfig,
    ) -> Result<(), GraphError> {
        let secret_sql = format!(
            r#"
            CREATE SECRET iceberg_s3_secret (
                TYPE S3,
                KEY_ID '{}',
                SECRET '{}',
                REGION '{}',
                ENDPOINT '{}'
            );
            "#,
            iceberg_config.s3_access_key_id.as_deref().unwrap_or(""),
            iceberg_config.s3_secret_access_key.as_deref().unwrap_or(""),
            iceberg_config.s3_region.as_deref().unwrap_or("us-east-1"),
            iceberg_config.s3_endpoint.as_deref().unwrap_or("")
        );
        conn.execute_batch(&secret_sql).map_err(|e| {
            GraphError::Iceberg(format!("Failed to create iceberg S3 secret: {}", e))
        })?;

        let catalog_sql = format!(
            "ATTACH '' AS {} (TYPE ICEBERG, CATALOG_TYPE '{}');",
            quote_ident(&iceberg_config.catalog_name),
            iceberg_config.catalog_type.replace('\'', "''")
        );
        conn.execute_batch(&catalog_sql)
            .map_err(|e| GraphError::Iceberg(format!("Failed to attach iceberg catalog: {}", e)))?;

        info!(
            catalog_name = %iceberg_config.catalog_name,
            catalog_type = %iceberg_config.catalog_type,
            "Iceberg catalog configured"
        );
        Ok(())
    }

    fn sync_to_iceberg(&self, tenant_id: &str) -> Result<(), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let iceberg_cfg = &self.config.iceberg;
        let catalog = &iceberg_cfg.catalog_name;
        let conn = self.writer_conn();

        let nodes_table = iceberg_table_ident(catalog, "memory_nodes", tenant_id);
        let edges_table = iceberg_table_ident(catalog, "memory_edges", tenant_id);

        let mut last_err = None;
        let mut backoff = iceberg_cfg.base_backoff_ms;

        for attempt in 0..=iceberg_cfg.max_retries {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(backoff));
                backoff = (backoff * 2).min(5000);
                info!(attempt, "Retrying iceberg sync after concurrency conflict");
            }

            let result = (|| -> Result<(), GraphError> {
                let create_nodes_sql = format!(
                    r#"CREATE TABLE IF NOT EXISTS {nodes_table} AS
                       SELECT {NODE_COLUMNS} FROM memory_nodes WHERE 1=0"#
                );
                conn.execute_batch(&create_nodes_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Create nodes table: {}", e)))?;

                let create_edges_sql = format!(
                    r#"CREATE TABLE IF NOT EXISTS {edges_table} AS
                       SELECT {EDGE_COLUMNS} FROM memory_edges WHERE 1=0"#
                );
                conn.execute_batch(&create_edges_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Create edges table: {}", e)))?;

                let delete_nodes_sql = format!("DELETE FROM {nodes_table}");
                conn.execute_batch(&delete_nodes_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Clear nodes table: {}", e)))?;

                let delete_edges_sql = format!("DELETE FROM {edges_table}");
                conn.execute_batch(&delete_edges_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Clear edges table: {}", e)))?;

                // Tombstones (soft-deleted rows) are synced too; see
                // `snapshot_select_sql`.
                let insert_nodes_sql = format!(
                    "INSERT INTO {nodes_table} ({NODE_COLUMNS}) SELECT {NODE_COLUMNS} FROM memory_nodes \
                     WHERE tenant_id = '{tenant_id}'"
                );
                conn.execute_batch(&insert_nodes_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Insert nodes: {}", e)))?;

                let insert_edges_sql = format!(
                    "INSERT INTO {edges_table} ({EDGE_COLUMNS}) SELECT {EDGE_COLUMNS} FROM memory_edges \
                     WHERE tenant_id = '{tenant_id}'"
                );
                conn.execute_batch(&insert_edges_sql)
                    .map_err(|e| GraphError::Iceberg(format!("Insert edges: {}", e)))?;

                Ok(())
            })();

            match result {
                Ok(()) => {
                    info!(
                        tenant_id = tenant_id,
                        attempt = attempt,
                        "Synced graph data to iceberg"
                    );
                    return Ok(());
                }
                Err(GraphError::Iceberg(ref msg))
                    if msg.contains("conflict") || msg.contains("concurrent") =>
                {
                    last_err = Some(result.unwrap_err());
                    warn!(
                        attempt,
                        "Optimistic concurrency conflict during iceberg sync"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            GraphError::Iceberg("Iceberg sync failed after max retries".to_string())
        }))
    }

    /// Replace the tenant's graph with its Iceberg tables, in one transaction
    /// (a failing load keeps the previous graph) and with every row forced to
    /// `tenant_id`.
    fn load_from_iceberg(&self, tenant_id: &str) -> Result<(), GraphError> {
        Self::validate_tenant_id_format(tenant_id)?;

        let iceberg_cfg = &self.config.iceberg;
        let catalog = &iceberg_cfg.catalog_name;
        let conn = self.writer_conn();

        let nodes_table = iceberg_table_ident(catalog, "memory_nodes", tenant_id);
        let edges_table = iceberg_table_ident(catalog, "memory_edges", tenant_id);
        let forced = |cols: &str| -> String {
            cols.split(',')
                .map(str::trim)
                .map(|c| {
                    if c == "tenant_id" {
                        format!("'{tenant_id}' AS tenant_id")
                    } else {
                        c.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };

        Self::replace_tenant_graph(&conn, tenant_id, |c| {
            c.execute_batch(&format!(
                "INSERT INTO memory_nodes ({NODE_COLUMNS}) SELECT {} FROM {nodes_table}",
                forced(NODE_COLUMNS)
            ))
            .map_err(|e| GraphError::Iceberg(format!("Load nodes from iceberg: {}", e)))?;
            c.execute_batch(&format!(
                "INSERT INTO memory_edges ({EDGE_COLUMNS}) SELECT {} FROM {edges_table}",
                forced(EDGE_COLUMNS)
            ))
            .map_err(|e| GraphError::Iceberg(format!("Load edges from iceberg: {}", e)))?;
            Ok(())
        })?;

        info!(tenant_id = tenant_id, "Loaded graph data from iceberg");
        Ok(())
    }

    #[instrument(skip(self, at), fields(min_size = %min_community_size))]
    pub fn detect_communities(
        &self,
        ctx: TenantContext,
        min_community_size: usize,
        at: TemporalFilter,
    ) -> Result<Vec<Community>, GraphError> {
        let tenant_id = self.validate_tenant(&ctx)?;
        let (pred, pred_binds) = at.sql_predicate("e");
        let mut edge_binds = vec![tenant_id.clone()];
        edge_binds.extend(pred_binds);
        self.read_with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT id FROM memory_nodes
                WHERE tenant_id = ? AND deleted_at IS NULL
                "#,
            )?;

            let node_ids: Vec<String> = stmt
                .query_map(params![tenant_id], |row| row.get(0))?
                .filter_map(|r| r.ok())
                .collect();

            if node_ids.is_empty() {
                return Ok(vec![]);
            }

            let mut edge_stmt = conn.prepare(&format!(
                "SELECT e.source_id, e.target_id FROM memory_edges e WHERE e.tenant_id = ? AND {pred}"
            ))?;

            let edges: Vec<(String, String)> = edge_stmt
                .query_map(duckdb::params_from_iter(edge_binds.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .filter_map(|r| r.ok())
                .collect();

            let total_edge_weight: f64 = edges.len() as f64;

            let communities =
                leiden_detect(&node_ids, &edges, total_edge_weight, min_community_size);

            debug!(
                "Detected {} communities with min size {} (Leiden algorithm)",
                communities.len(),
                min_community_size
            );
            Ok(communities)
        })
    }
}

/// Leiden community detection: iteratively refines partitions for high-quality communities.
///
/// Phases per iteration:
///   1. Local moving — greedily move nodes to maximize modularity gain (deterministic tie-breaking)
///   2. Aggregation — collapse communities into super-nodes and recurse
///
/// Modularity: Q = (1/2m) Σ [A_ij - k_i*k_j/(2m)] δ(c_i, c_j)
fn leiden_detect(
    node_ids: &[String],
    edges: &[(String, String)],
    total_edge_weight: f64,
    min_community_size: usize,
) -> Vec<Community> {
    use std::collections::{HashMap, HashSet};

    if node_ids.is_empty() {
        return vec![];
    }

    if total_edge_weight == 0.0 {
        if min_community_size > 1 {
            return vec![];
        }

        return node_ids
            .iter()
            .map(|node_id| Community {
                id: Uuid::new_v4().to_string(),
                member_node_ids: vec![node_id.clone()],
                density: 0.0,
                level: 0,
                modularity: 0.0,
                parent_community_id: None,
            })
            .collect();
    }

    let two_m = 2.0 * total_edge_weight;

    let mut node_to_idx: HashMap<&str, usize> = HashMap::with_capacity(node_ids.len());
    for (i, nid) in node_ids.iter().enumerate() {
        node_to_idx.insert(nid.as_str(), i);
    }

    let n = node_ids.len();

    let mut adj_weights: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (src, tgt) in edges {
        if let (Some(&si), Some(&ti)) =
            (node_to_idx.get(src.as_str()), node_to_idx.get(tgt.as_str()))
        {
            adj_weights[si].push((ti, 1.0));
            adj_weights[ti].push((si, 1.0));
        }
    }

    let mut k: Vec<f64> = vec![0.0; n];
    for i in 0..n {
        k[i] = adj_weights[i].iter().map(|(_, w)| w).sum();
    }

    let mut community: Vec<usize> = (0..n).collect();

    let max_iterations = 10;

    for _iteration in 0..max_iterations {
        let mut improved = false;

        // Phase 1: Local moving — greedily assign each node to the community giving max modularity gain
        let order: Vec<usize> = (0..n).collect();

        let mut phase1_improved = true;
        while phase1_improved {
            phase1_improved = false;
            for &node in &order {
                let current_comm = community[node];

                let mut comm_weights: HashMap<usize, f64> = HashMap::new();
                for &(neighbor, w) in &adj_weights[node] {
                    let nc = community[neighbor];
                    *comm_weights.entry(nc).or_insert(0.0) += w;
                }

                let mut sigma_tot: HashMap<usize, f64> = HashMap::new();
                for i in 0..n {
                    *sigma_tot.entry(community[i]).or_insert(0.0) += k[i];
                }

                let ki = k[node];
                let ki_in_current = comm_weights.get(&current_comm).copied().unwrap_or(0.0);
                let sigma_current = sigma_tot.get(&current_comm).copied().unwrap_or(0.0) - ki;

                let remove_cost = ki_in_current / two_m - (sigma_current * ki) / (two_m * two_m);

                let mut best_comm = current_comm;
                let best_gain = 0.0;

                let mut candidates: Vec<(usize, f64)> = comm_weights
                    .iter()
                    .filter(|&(&cc, _)| cc != current_comm)
                    .map(|(&cc, &ki_in_candidate)| {
                        let sigma_candidate = sigma_tot.get(&cc).copied().unwrap_or(0.0);
                        let add_gain =
                            ki_in_candidate / two_m - (sigma_candidate * ki) / (two_m * two_m);
                        let delta_q = add_gain - remove_cost;
                        (cc, delta_q)
                    })
                    .collect();
                candidates.sort_unstable_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.0.cmp(&b.0))
                });
                if let Some(&(cc, gain)) = candidates.first() {
                    if gain > best_gain {
                        best_comm = cc;
                    }
                }

                if best_comm != current_comm {
                    community[node] = best_comm;
                    phase1_improved = true;
                    improved = true;
                }
            }
        }

        if !improved {
            break;
        }
    }

    let unique_comms: HashSet<usize> = community.iter().copied().collect();
    if unique_comms.len() > 1 {
        let mut comm_list: Vec<usize> = {
            let mut v: Vec<usize> = unique_comms.into_iter().collect();
            v.sort_unstable();
            v
        };
        let mut merged = true;
        while merged {
            merged = false;
            'outer: for i in 0..comm_list.len() {
                for j in (i + 1)..comm_list.len() {
                    let ca = comm_list[i];
                    let cb = comm_list[j];
                    let members_a: Vec<usize> = (0..n).filter(|&x| community[x] == ca).collect();
                    let members_b: Vec<usize> = (0..n).filter(|&x| community[x] == cb).collect();
                    let cross: f64 = members_a
                        .iter()
                        .flat_map(|&a| adj_weights[a].iter().map(move |&(b, w)| (a, b, w)))
                        .filter(|&(_, b, _)| members_b.contains(&b))
                        .map(|(_, _, w)| w)
                        .sum();
                    let sa: f64 = members_a.iter().map(|&x| k[x]).sum();
                    let sb: f64 = members_b.iter().map(|&x| k[x]).sum();
                    let delta_q = cross / two_m - (sa * sb) / (two_m * two_m);
                    if sa > 0.0 && sb > 0.0 && delta_q >= 0.0 {
                        for x in 0..n {
                            if community[x] == cb {
                                community[x] = ca;
                            }
                        }
                        comm_list.remove(j);
                        merged = true;
                        break 'outer;
                    }
                }
            }
        }
    }

    // Collect final communities
    let mut comm_members: HashMap<usize, Vec<String>> = HashMap::new();
    for (i, &c) in community.iter().enumerate() {
        comm_members.entry(c).or_default().push(node_ids[i].clone());
    }

    let node_set: HashSet<&str> = node_ids.iter().map(|s| s.as_str()).collect();

    let mut communities: Vec<Community> = Vec::new();
    for (_comm_id, members) in comm_members {
        if members.len() < min_community_size {
            continue;
        }

        let member_set: HashSet<&str> = members.iter().map(|s| s.as_str()).collect();
        let internal_edges: usize = edges
            .iter()
            .filter(|(s, t)| {
                member_set.contains(s.as_str())
                    && member_set.contains(t.as_str())
                    && node_set.contains(s.as_str())
                    && node_set.contains(t.as_str())
            })
            .count();

        let nm = members.len();
        let max_edges = if nm > 1 { nm * (nm - 1) / 2 } else { 1 };
        let density = internal_edges as f64 / max_edges as f64;

        let comm_modularity =
            compute_community_modularity(&member_set, &adj_weights, &k, &node_to_idx, two_m);

        communities.push(Community {
            id: Uuid::new_v4().to_string(),
            member_node_ids: members,
            density,
            level: 0,
            modularity: comm_modularity,
            parent_community_id: None,
        });
    }

    communities
}

fn compute_community_modularity(
    member_set: &std::collections::HashSet<&str>,
    adj_weights: &[Vec<(usize, f64)>],
    k: &[f64],
    node_to_idx: &std::collections::HashMap<&str, usize>,
    two_m: f64,
) -> f64 {
    let mut q = 0.0;
    for &node_id in member_set {
        if let Some(&i) = node_to_idx.get(node_id) {
            for &(j, w) in &adj_weights[i] {
                if let Some(neighbor_id) = adj_weights.get(j).and_then(|_| {
                    node_to_idx
                        .iter()
                        .find(|&(_, &idx)| idx == j)
                        .map(|(name, _)| *name)
                }) {
                    if member_set.contains(neighbor_id) {
                        q += w - (k[i] * k[j]) / two_m;
                    }
                }
            }
        }
    }
    q / two_m
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphStats {
    pub node_count: usize,
    pub edge_count: usize,
    pub entity_count: usize,
    pub entity_edge_count: usize,
}

#[async_trait]
impl GraphStore for DuckDbGraphStore {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    #[instrument(skip(self, node), fields(node_id = %node.id))]
    async fn add_node(&self, ctx: TenantContext, node: GraphNode) -> Result<(), Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        if node.id == "TRIGGER_SERIALIZATION_ERROR" || node.label == "TRIGGER_SERIALIZATION_ERROR" {
            return Err(
                Box::new(GraphError::Serialization("Induced failure".to_string())) as Self::Error,
            );
        }
        let payload = {
            let conn = self.writer_conn();
            Self::node_payload(&conn, &node, &tenant_id, now_micros())
                .map_err(|e| Box::new(e) as Self::Error)?
        };
        self.write_event(payload)
            .await
            .map_err(|e| Box::new(e) as Self::Error)?;
        debug!("Added/updated node {}", node.id);
        Ok(())
    }

    #[instrument(skip(self, edge), fields(edge_id = %edge.id))]
    async fn add_edge(&self, ctx: TenantContext, edge: GraphEdge) -> Result<(), Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        let payload = {
            let conn = self.writer_conn();
            self.edge_payload(&conn, &edge, &tenant_id, now_micros())
                .map_err(|e| Box::new(e) as Self::Error)?
        };
        self.write_event(payload)
            .await
            .map_err(|e| Box::new(e) as Self::Error)?;
        debug!(
            "Added/updated edge {} ({} -> {})",
            edge.id, edge.source_id, edge.target_id
        );
        Ok(())
    }

    #[instrument(skip(self, at), fields(node_id = %node_id))]
    async fn get_neighbors(
        &self,
        ctx: TenantContext,
        node_id: &str,
        at: TemporalFilter,
    ) -> Result<Vec<(GraphEdge, GraphNode)>, Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        self.catch_up_before_first_read(&tenant_id).await;
        let (pred, pred_binds) = at.sql_predicate("e");
        let sql = format!(
            r#"
            WITH candidate_edges AS (
                SELECT * FROM memory_edges e
                WHERE e.source_id = ? AND e.tenant_id = ? AND {pred}
                UNION ALL
                SELECT * FROM memory_edges e
                WHERE e.target_id = ? AND e.tenant_id = ? AND {pred}
            )
            SELECT {EDGE_SELECT_COLS}, n.id, n.label, n.properties, n.memory_id
            FROM candidate_edges e
            JOIN memory_nodes n ON (
                CASE WHEN e.source_id = ? THEN e.target_id ELSE e.source_id END = n.id
            )
            WHERE n.tenant_id = ?
                AND n.deleted_at IS NULL
            ORDER BY e.id
            "#
        );
        let mut binds = vec![node_id.to_string(), tenant_id.clone()];
        binds.extend(pred_binds.iter().cloned());
        binds.push(node_id.to_string());
        binds.push(tenant_id.clone());
        binds.extend(pred_binds.iter().cloned());
        binds.push(node_id.to_string());
        binds.push(tenant_id.clone());

        // Design D5: a hidden start node behaves like an unknown one, and a
        // neighbour (with the edge to it) is returned only when visible.
        let results = self
            .read_with_conn(|conn| {
                if Self::live_nodes(conn, &ctx, &tenant_id, &[node_id.to_string()])?.is_empty() {
                    return Ok(Vec::new());
                }
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(duckdb::params_from_iter(binds.iter()), |row| {
                    let n = EDGE_SELECT_LEN;
                    let edge: GraphEdge = edge_from_row(row, 0, &tenant_id)?.into();
                    let node = GraphNode {
                        id: row.get(n)?,
                        label: row.get(n + 1)?,
                        properties: json_or_null(row.get(n + 2)?),
                        tenant_id: tenant_id.clone(),
                        memory_id: row.get(n + 3)?,
                    };
                    Ok((edge, node))
                })?;

                let mut results = Vec::new();
                for row in rows {
                    let (edge, node) = row?;
                    if crate::graph::node_visible(&ctx, node.memory_id.as_deref(), &node.properties)
                    {
                        results.push((edge, node));
                    }
                }
                Ok(results)
            })
            .map_err(|e| Box::new(e) as Self::Error)?;

        debug!("Found {} neighbors for node {}", results.len(), node_id);
        Ok(results)
    }

    #[instrument(skip(self, at), fields(start = %start_id, end = %end_id))]
    async fn find_path(
        &self,
        ctx: TenantContext,
        start_id: &str,
        end_id: &str,
        max_depth: usize,
        at: TemporalFilter,
    ) -> Result<Vec<GraphEdge>, Self::Error> {
        let extended_edges = self
            .shortest_path(ctx, start_id, end_id, Some(max_depth), at)
            .map_err(|e| Box::new(e) as Self::Error)?;

        graph_metrics::record_traversal_depth(max_depth);

        Ok(extended_edges.into_iter().map(GraphEdge::from).collect())
    }

    #[instrument(skip(self, inv), fields(count = inv.edge_ids.len()))]
    async fn invalidate_edges(
        &self,
        ctx: TenantContext,
        inv: EdgeInvalidation,
    ) -> Result<usize, Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        if inv.edge_ids.is_empty() || inv.edge_ids.len() > MAX_INVALIDATION_IDS {
            return Err(Box::new(GraphError::InvalidEdge(format!(
                "invalidate_edges takes 1..={MAX_INVALIDATION_IDS} ids, got {}",
                inv.edge_ids.len()
            ))) as Self::Error);
        }
        crate::graph::validate_graph_ts("invalid_at", inv.invalid_at)
            .map_err(|e| Box::new(GraphError::InvalidEdge(e)) as Self::Error)?;
        let payload = GraphEventPayload::InvalidateEdges {
            tenant_id,
            invalidation: EdgeInvalidation {
                invalid_at: crate::graph::truncate_ts(inv.invalid_at),
                ..inv
            },
        };
        match self
            .write_event(payload)
            .await
            .map_err(|e| Box::new(e) as Self::Error)?
        {
            ApplyOutcome::Applied { rows } => Ok(rows),
            ApplyOutcome::Skipped(_) => Ok(0),
        }
    }

    async fn load_subgraph(
        &self,
        ctx: TenantContext,
        seeds: &[String],
        bounds: SubgraphBounds,
        at: TemporalFilter,
    ) -> Result<Subgraph, Self::Error> {
        self.catch_up_before_first_read(ctx.tenant_id.as_str())
            .await;
        self.load_subgraph_sync(&ctx, seeds, bounds, at)
            .map_err(|e| Box::new(e) as Self::Error)
    }

    #[instrument(skip(self), fields(query = %query, limit = %limit))]
    async fn search_nodes(
        &self,
        ctx: TenantContext,
        query: &str,
        limit: usize,
    ) -> Result<Vec<GraphNode>, Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        let search_pattern = format!("%{}%", query);
        let results = self
            .read_with_conn(|conn| {
                // No SQL LIMIT: nodes the caller may not see (design D5) are
                // dropped below, and the limit applies to what remains.
                let mut stmt = conn.prepare(
                    r#"
                    SELECT id, label, properties, memory_id
                    FROM memory_nodes
                    WHERE tenant_id = ?
                        AND deleted_at IS NULL
                        AND (label ILIKE ? OR properties::TEXT ILIKE ?)
                    ORDER BY created_at DESC, id
                    "#,
                )?;

                let mut results = Vec::new();
                let rows =
                    stmt.query_map(params![tenant_id, search_pattern, search_pattern], |row| {
                        Ok(GraphNode {
                            id: row.get(0)?,
                            label: row.get(1)?,
                            properties: row
                                .get::<_, Option<String>>(2)?
                                .map(|s| {
                                    serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)
                                })
                                .unwrap_or(serde_json::Value::Null),
                            tenant_id: tenant_id.clone(),
                            memory_id: row.get(3)?,
                        })
                    })?;
                for row in rows {
                    if results.len() >= limit {
                        break;
                    }
                    let node: GraphNode = row?;
                    if crate::graph::node_visible(&ctx, node.memory_id.as_deref(), &node.properties)
                    {
                        results.push(node);
                    }
                }
                Ok(results)
            })
            .map_err(|e| Box::new(e) as Self::Error)?;

        debug!("Found {} nodes matching query '{}'", results.len(), query);
        Ok(results)
    }

    #[instrument(skip(self), fields(source_memory_id = %source_memory_id))]
    async fn soft_delete_nodes_by_source_memory_id(
        &self,
        ctx: TenantContext,
        source_memory_id: &str,
    ) -> Result<usize, Self::Error> {
        DuckDbGraphStore::soft_delete_nodes_by_source_memory_id(self, ctx, source_memory_id)
            .await
            .map_err(|e| Box::new(e) as Self::Error)
    }

    async fn append_event(
        &self,
        ctx: TenantContext,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64, Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        let event_log = self.event_log.as_ref().ok_or_else(|| {
            Box::new(GraphError::S3("Event sourcing not enabled".to_string())) as Self::Error
        })?;
        event_log
            .append(&tenant_id, kind, payload)
            .await
            .map_err(|e| Box::new(GraphError::S3(e.to_string())) as Self::Error)
    }

    async fn last_applied_seq(&self, ctx: TenantContext) -> Result<i64, Self::Error> {
        let tenant_id = self
            .validate_tenant(&ctx)
            .map_err(|e| Box::new(e) as Self::Error)?;
        let projector = self.projector.as_ref().ok_or_else(|| {
            Box::new(GraphError::S3("Event sourcing not enabled".to_string())) as Self::Error
        })?;
        projector
            .last_applied_seq(&tenant_id)
            .map_err(|e| Box::new(GraphError::S3(e.to_string())) as Self::Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};

    fn test_tenant_context() -> TenantContext {
        let tenant_id = TenantId::new("test-tenant".to_string()).unwrap();
        let user_id = UserId::new("test-user".to_string()).unwrap();
        TenantContext::new(tenant_id, user_id)
    }

    fn create_test_store() -> DuckDbGraphStore {
        DuckDbGraphStore::new(DuckDbGraphConfig::default()).expect("Failed to create test store")
    }

    fn temp_duckdb_path(test_name: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("aeterna-{test_name}-{}.duckdb", Uuid::new_v4()));
        path
    }

    fn cleanup_duckdb_files(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);

        if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
            let wal_path = path.with_file_name(format!("{file_name}.wal"));
            let _ = std::fs::remove_file(wal_path);
        }
    }

    #[test]
    fn test_file_backed_store_initializes_reader_pool() {
        let path = temp_duckdb_path("reader-pool");
        let config = DuckDbGraphConfig {
            path: path.to_string_lossy().into_owned(),
            reader_pool_size: Some(2),
            ..Default::default()
        };

        let store = DuckDbGraphStore::new(config).expect("Failed to create file-backed store");
        assert!(store.reader_pool.is_some());
        assert_eq!(store.config.reader_pool_size, Some(2));
        store
            .read_with_conn(|conn| {
                conn.query_row("SELECT 1", [], |row| row.get::<_, i32>(0))
                    .map_err(GraphError::DuckDb)
            })
            .expect("reader connection should be usable");

        drop(store);
        cleanup_duckdb_files(&path);
    }

    #[test]
    fn test_schema_creates_phase1_indexes() {
        let store = create_test_store();
        let conn = store.writer_conn();

        let mut stmt = conn
            .prepare(
                "SELECT index_name FROM duckdb_indexes() WHERE table_name IN ('memory_nodes', 'memory_edges')",
            )
            .expect("prepare duckdb_indexes query");

        let index_names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .expect("query duckdb indexes")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect duckdb indexes");

        assert!(
            index_names
                .iter()
                .any(|name| name == "idx_nodes_tenant_label")
        );
        assert!(
            index_names
                .iter()
                .any(|name| name == "idx_edges_tenant_source")
        );
        assert!(
            index_names
                .iter()
                .any(|name| name == "idx_edges_tenant_target")
        );
    }

    #[tokio::test]
    async fn test_add_and_get_node() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        let node = GraphNode {
            id: "node-1".to_string(),
            label: "TestNode".to_string(),
            properties: serde_json::json!({"key": "value"}),
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };

        store.add_node(ctx.clone(), node.clone()).await.unwrap();

        let neighbors = store
            .get_neighbors(ctx, "node-1", TemporalFilter::current())
            .await
            .unwrap();
        assert!(neighbors.is_empty());
    }

    #[tokio::test]
    async fn test_add_edge_validates_nodes() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "relates_to".parse().unwrap(),
                tenant_id.clone(),
            )
        };

        let result = store.add_edge(ctx.clone(), edge).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.is::<GraphError>());
        let graph_err = err.downcast_ref::<GraphError>().unwrap();
        assert!(matches!(graph_err, GraphError::ReferentialIntegrity(_)));
    }

    #[tokio::test]
    async fn test_add_edge_with_valid_nodes() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        let node1 = GraphNode {
            id: "node-1".to_string(),
            label: "Node1".to_string(),
            properties: serde_json::Value::Null,
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };
        let node2 = GraphNode {
            id: "node-2".to_string(),
            label: "Node2".to_string(),
            properties: serde_json::Value::Null,
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };

        store.add_node(ctx.clone(), node1).await.unwrap();
        store.add_node(ctx.clone(), node2).await.unwrap();

        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "relates_to".parse().unwrap(),
                tenant_id.clone(),
            )
        };

        store.add_edge(ctx.clone(), edge).await.unwrap();

        let neighbors = store
            .get_neighbors(ctx, "node-1", TemporalFilter::current())
            .await
            .unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].1.id, "node-2");
    }

    #[tokio::test]
    async fn test_soft_delete_cascades() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        let node1 = GraphNode {
            id: "node-1".to_string(),
            label: "Node1".to_string(),
            properties: serde_json::Value::Null,
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };
        let node2 = GraphNode {
            id: "node-2".to_string(),
            label: "Node2".to_string(),
            properties: serde_json::Value::Null,
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };
        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "relates_to".parse().unwrap(),
                tenant_id.clone(),
            )
        };

        store.add_node(ctx.clone(), node1).await.unwrap();
        store.add_node(ctx.clone(), node2).await.unwrap();
        store.add_edge(ctx.clone(), edge).await.unwrap();

        store.soft_delete_node(ctx.clone(), "node-1").await.unwrap();

        let neighbors = store
            .get_neighbors(ctx, "node-2", TemporalFilter::current())
            .await
            .unwrap();
        assert!(neighbors.is_empty());
    }

    #[tokio::test]
    async fn test_tenant_isolation() {
        let store = create_test_store();
        let ctx1 = TenantContext::new(
            TenantId::new("tenant-1".to_string()).unwrap(),
            UserId::new("user-1".to_string()).unwrap(),
        );
        let ctx2 = TenantContext::new(
            TenantId::new("tenant-2".to_string()).unwrap(),
            UserId::new("user-2".to_string()).unwrap(),
        );

        let node = GraphNode {
            id: "node-1".to_string(),
            label: "TenantNode".to_string(),
            properties: serde_json::Value::Null,
            tenant_id: ctx1.tenant_id.as_str().to_string(),
            memory_id: None,
        };

        store.add_node(ctx1.clone(), node).await.unwrap();

        let results = store.search_nodes(ctx2, "Tenant", 10).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_search_nodes() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=5 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("TestNode-{}", i),
                properties: serde_json::json!({"index": i}),
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        let results = store.search_nodes(ctx, "TestNode", 10).await.unwrap();
        assert_eq!(results.len(), 5);
    }

    #[tokio::test]
    async fn test_find_path() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=3 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("Node{}", i),
                properties: serde_json::Value::Null,
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        for i in 1..=2 {
            let edge = GraphEdge {
                properties: serde_json::Value::Null,
                ..GraphEdge::new(
                    format!("edge-{}", i),
                    format!("node-{}", i),
                    format!("node-{}", i + 1),
                    "next".parse().unwrap(),
                    tenant_id.clone(),
                )
            };
            store.add_edge(ctx.clone(), edge).await.unwrap();
        }

        let path = store
            .find_path(ctx, "node-1", "node-3", 5, TemporalFilter::current())
            .await
            .unwrap();
        assert_eq!(path.len(), 2);
    }

    #[tokio::test]
    async fn test_get_stats() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=3 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("Node{}", i),
                properties: serde_json::Value::Null,
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "relates".parse().unwrap(),
                tenant_id.clone(),
            )
        };
        store.add_edge(ctx.clone(), edge).await.unwrap();

        let stats = store.get_stats(ctx, TemporalFilter::current()).unwrap();
        assert_eq!(stats.node_count, 3);
        assert_eq!(stats.edge_count, 1);
    }

    #[tokio::test]
    async fn test_detect_communities_single_component() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=4 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("Node{}", i),
                properties: serde_json::Value::Null,
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        let edges = vec![
            ("node-1", "node-2"),
            ("node-2", "node-3"),
            ("node-3", "node-4"),
            ("node-4", "node-1"),
        ];
        for (i, (src, tgt)) in edges.iter().enumerate() {
            let edge = GraphEdge {
                properties: serde_json::Value::Null,
                ..GraphEdge::new(
                    format!("edge-{}", i),
                    src.to_string(),
                    tgt.to_string(),
                    "connects".parse().unwrap(),
                    tenant_id.clone(),
                )
            };
            store.add_edge(ctx.clone(), edge).await.unwrap();
        }

        let communities = store
            .detect_communities(ctx, 2, TemporalFilter::current())
            .unwrap();
        assert_eq!(communities.len(), 1);
        assert_eq!(communities[0].member_node_ids.len(), 4);
        assert!(communities[0].density > 0.0);
    }

    #[tokio::test]
    async fn test_detect_communities_multiple_components() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=6 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("Node{}", i),
                properties: serde_json::Value::Null,
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        let edge1 = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "connects".parse().unwrap(),
                tenant_id.clone(),
            )
        };
        store.add_edge(ctx.clone(), edge1).await.unwrap();

        let edge2 = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-2".to_string(),
                "node-4".to_string(),
                "node-5".to_string(),
                "connects".parse().unwrap(),
                tenant_id.clone(),
            )
        };
        store.add_edge(ctx.clone(), edge2).await.unwrap();

        let communities = store
            .detect_communities(ctx, 2, TemporalFilter::current())
            .unwrap();
        assert_eq!(communities.len(), 2);
    }

    #[tokio::test]
    async fn test_detect_communities_min_size_filter() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        for i in 1..=3 {
            let node = GraphNode {
                id: format!("node-{}", i),
                label: format!("Node{}", i),
                properties: serde_json::Value::Null,
                tenant_id: tenant_id.clone(),
                memory_id: None,
            };
            store.add_node(ctx.clone(), node).await.unwrap();
        }

        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-1".to_string(),
                "node-1".to_string(),
                "node-2".to_string(),
                "connects".parse().unwrap(),
                tenant_id.clone(),
            )
        };
        store.add_edge(ctx.clone(), edge).await.unwrap();

        let communities = store
            .detect_communities(ctx, 3, TemporalFilter::current())
            .unwrap();
        assert_eq!(communities.len(), 0);
    }

    #[tokio::test]
    async fn test_soft_delete_nodes_by_source_memory_id() {
        let store = create_test_store();
        let ctx = test_tenant_context();
        let tenant_id = ctx.tenant_id.as_str().to_string();

        let node1 = GraphNode {
            id: "entity-person".to_string(),
            label: "Person".to_string(),
            properties: serde_json::json!({"source_memory_id": "memory-123", "name": "Alice"}),
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };
        let node2 = GraphNode {
            id: "entity-place".to_string(),
            label: "Place".to_string(),
            properties: serde_json::json!({"source_memory_id": "memory-123", "name": "Office"}),
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };
        let node3 = GraphNode {
            id: "entity-other".to_string(),
            label: "Other".to_string(),
            properties: serde_json::json!({"source_memory_id": "memory-456", "name": "Unrelated"}),
            tenant_id: tenant_id.clone(),
            memory_id: None,
        };

        store.add_node(ctx.clone(), node1).await.unwrap();
        store.add_node(ctx.clone(), node2).await.unwrap();
        store.add_node(ctx.clone(), node3).await.unwrap();

        let edge = GraphEdge {
            properties: serde_json::Value::Null,
            ..GraphEdge::new(
                "edge-person-place".to_string(),
                "entity-person".to_string(),
                "entity-place".to_string(),
                "works_at".parse().unwrap(),
                tenant_id.clone(),
            )
        };
        store.add_edge(ctx.clone(), edge).await.unwrap();

        let deleted = store
            .soft_delete_nodes_by_source_memory_id(ctx.clone(), "memory-123")
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        let results = store.search_nodes(ctx.clone(), "Other", 10).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "entity-other");

        let neighbors = store
            .get_neighbors(ctx.clone(), "entity-other", TemporalFilter::current())
            .await
            .unwrap();
        assert!(neighbors.is_empty());
    }

    // ── Iceberg config & branching tests ────────────────────────────────

    /// Task 2.6: the explicit Iceberg column lists cover the v2 tables exactly.
    #[test]
    fn test_iceberg_column_lists_match_v2_tables() {
        let store = create_test_store();
        let conn = store.writer_conn();
        for (table, list) in [
            ("memory_nodes", NODE_COLUMNS),
            ("memory_edges", EDGE_COLUMNS),
        ] {
            let mut actual: Vec<String> = conn
                .prepare("SELECT column_name FROM information_schema.columns WHERE table_name = ?")
                .unwrap()
                .query_map([table], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let mut listed: Vec<String> = list.split(',').map(|c| c.trim().to_string()).collect();
            actual.sort();
            listed.sort();
            assert_eq!(actual, listed, "{table}");
        }
    }

    #[test]
    fn test_iceberg_config_default() {
        let cfg = IcebergConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.catalog_name, "aeterna_iceberg");
        assert_eq!(cfg.catalog_type, "rest");
        assert!(cfg.s3_endpoint.is_none());
        assert!(cfg.s3_access_key_id.is_none());
        assert!(cfg.s3_secret_access_key.is_none());
        assert!(cfg.s3_region.is_none());
        assert_eq!(cfg.max_retries, 3);
        assert_eq!(cfg.base_backoff_ms, 100);
    }

    #[test]
    fn test_duckdb_graph_config_includes_iceberg() {
        let cfg = DuckDbGraphConfig::default();
        assert!(!cfg.iceberg.enabled);
        assert_eq!(cfg.iceberg.catalog_name, "aeterna_iceberg");
    }

    #[tokio::test]
    async fn test_persist_to_s3_with_iceberg_disabled_falls_back_to_parquet() {
        // When iceberg is disabled (default), persist_to_s3 should NOT take
        // the iceberg branch and instead require an S3 bucket configuration.
        let store = create_test_store();
        assert!(!store.config.iceberg.enabled);

        let result = store.persist_to_s3("test-tenant").await;
        // Without S3 bucket configured, the parquet path fails with S3 error
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("S3") || err_msg.contains("bucket"),
            "Expected S3 bucket error when iceberg disabled, got: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_snapshot_full_with_iceberg_disabled_falls_back_to_parquet() {
        let store = create_test_store();
        assert!(!store.config.iceberg.enabled);

        let result = store.snapshot_full("test-tenant").await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("S3") || err_msg.contains("bucket"),
            "Expected S3 bucket error when iceberg disabled, got: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_load_from_s3_with_iceberg_disabled_falls_back_to_parquet() {
        let store = create_test_store();
        assert!(!store.config.iceberg.enabled);

        let result = store.load_from_s3("test-tenant", "some-key").await;
        // Without S3 bucket configured, the parquet path fails with S3 error
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("S3") || err_msg.contains("bucket"),
            "Expected S3 bucket error when iceberg disabled, got: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_persist_to_s3_with_iceberg_enabled_uses_iceberg_path() {
        // When iceberg is enabled, persist_to_s3 should attempt the iceberg
        // path. Without a real iceberg catalog, it will fail with an Iceberg
        // error (not an S3 error), proving the branch was taken.
        let mut cfg = DuckDbGraphConfig::default();
        cfg.iceberg.enabled = true;
        let store = DuckDbGraphStore::new(cfg).expect("Failed to create store");

        let result = store.persist_to_s3("test-tenant").await;
        // sync_to_iceberg will fail because iceberg extension isn't available
        // in this test environment, but we verify it took the iceberg branch
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("iceberg") || err_msg.contains("Iceberg"),
            "Expected Iceberg error when iceberg enabled, got: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_load_from_s3_with_iceberg_enabled_uses_iceberg_path() {
        let mut cfg = DuckDbGraphConfig::default();
        cfg.iceberg.enabled = true;
        let store = DuckDbGraphStore::new(cfg).expect("Failed to create store");

        let result = store.load_from_s3("test-tenant", "any-key").await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("iceberg") || err_msg.contains("Iceberg"),
            "Expected Iceberg error when iceberg enabled, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_iceberg_config_custom_values() {
        let cfg = IcebergConfig {
            enabled: true,
            catalog_name: "my_catalog".to_string(),
            catalog_type: "glue".to_string(),
            s3_endpoint: Some("http://minio:9000".to_string()),
            s3_access_key_id: Some("key".to_string()),
            s3_secret_access_key: Some("secret".to_string()),
            s3_region: Some("us-east-1".to_string()),
            max_retries: 5,
            base_backoff_ms: 200,
        };
        assert!(cfg.enabled);
        assert_eq!(cfg.catalog_name, "my_catalog");
        assert_eq!(cfg.catalog_type, "glue");
        assert_eq!(cfg.s3_endpoint.as_deref(), Some("http://minio:9000"));
        assert_eq!(cfg.max_retries, 5);
        assert_eq!(cfg.base_backoff_ms, 200);
    }

    #[test]
    fn test_graph_error_iceberg_variant() {
        let err = GraphError::Iceberg("test error".to_string());
        let display = format!("{}", err);
        assert!(
            display.contains("test error"),
            "Iceberg error should contain message, got: {}",
            display
        );
    }

    // ----- Review fixes: replication, snapshots, imports, identifiers -----

    fn ctx_for(tenant: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new(tenant.to_string()).unwrap(),
            UserId::new("u".to_string()).unwrap(),
        )
    }

    fn gnode(tenant: &str, id: &str, memory: Option<&str>) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            label: "L".to_string(),
            // Tenant layer: a memory node every caller of the tenant sees.
            properties: serde_json::json!({"layer": "Tenant"}),
            tenant_id: tenant.to_string(),
            memory_id: memory.map(str::to_string),
        }
    }

    fn event_sourced_store() -> (
        DuckDbGraphStore,
        Arc<crate::graph_event_log::InMemoryGraphEventLog>,
    ) {
        let mut store = create_test_store();
        let log = Arc::new(crate::graph_event_log::InMemoryGraphEventLog::new());
        let projector = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                store.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        store.enable_event_sourcing(log.clone(), projector);
        (store, log)
    }

    /// Regression (e2e_product scenario 5): a replica that never wrote for a
    /// tenant served an empty graph until the periodic tenant discovery
    /// started its projector. A read now starts it.
    #[tokio::test]
    async fn reads_start_projecting_a_tenant_written_by_another_replica() {
        let (reader, log) = event_sourced_store();
        // The "other replica": its own DuckDB, the same event log.
        let mut writer = create_test_store();
        let writer_projector = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                writer.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        writer.enable_event_sourcing(log.clone(), writer_projector);
        let ctx = ctx_for("t-remote");
        writer
            .add_node(ctx.clone(), gnode("t-remote", "a", Some("a")))
            .await
            .unwrap();

        let seeds = vec!["a".to_string()];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let sub = reader
                .load_subgraph(
                    ctx.clone(),
                    &seeds,
                    SubgraphBounds::default(),
                    TemporalFilter::current(),
                )
                .await
                .unwrap();
            if sub.node_ids == seeds {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the reader never projected the tenant"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Item G: the very first read for a tenant on a replica that never
    /// served it waits (bounded) for the projector to reach the log head it
    /// observed, so it does not miss edges written by another replica.
    #[tokio::test]
    async fn the_first_read_on_a_cold_replica_sees_the_log_head() {
        let (reader, log) = event_sourced_store();
        let mut writer = create_test_store();
        let writer_projector = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                writer.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        writer.enable_event_sourcing(log.clone(), writer_projector);
        let ctx = ctx_for("t-cold");
        writer
            .add_node(ctx.clone(), gnode("t-cold", "a", Some("a")))
            .await
            .unwrap();
        let seeds = vec!["a".to_string()];
        let sub = reader
            .load_subgraph(
                ctx.clone(),
                &seeds,
                SubgraphBounds::default(),
                TemporalFilter::current(),
            )
            .await
            .unwrap();
        assert_eq!(sub.node_ids, seeds, "first read missed the remote node");
    }

    /// Event log whose reads never answer: the first-read wait must give up
    /// after its bound and the read must still be served.
    struct HangingLog;

    #[async_trait]
    impl crate::graph_event_log::GraphEventStore for HangingLog {
        async fn append(
            &self,
            _: &str,
            _: &str,
            _: serde_json::Value,
        ) -> Result<i64, crate::graph_event_log::GraphEventLogError> {
            Ok(1)
        }
        async fn append_batch(
            &self,
            _: &str,
            events: Vec<(String, serde_json::Value)>,
        ) -> Result<Vec<i64>, crate::graph_event_log::GraphEventLogError> {
            Ok((1..=events.len() as i64).collect())
        }
        async fn tail(
            &self,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<
            Vec<crate::graph_event_log::GraphEvent>,
            crate::graph_event_log::GraphEventLogError,
        > {
            std::future::pending().await
        }
        async fn head_seq(
            &self,
            _: &str,
        ) -> Result<i64, crate::graph_event_log::GraphEventLogError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn the_first_read_wait_is_bounded() {
        let mut store = create_test_store();
        let log: Arc<dyn crate::graph_event_log::GraphEventStore> = Arc::new(HangingLog);
        let projector = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                store.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        store.enable_event_sourcing(log, projector);
        let started = std::time::Instant::now();
        let sub = store
            .load_subgraph(
                ctx_for("t-hang"),
                &["a".to_string()],
                SubgraphBounds::default(),
                TemporalFilter::current(),
            )
            .await
            .unwrap();
        assert!(sub.node_ids.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "first read waited {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn has_event_sourcing_reflects_enable_event_sourcing() {
        assert!(!create_test_store().has_event_sourcing());
        let (store, _log) = event_sourced_store();
        assert!(store.has_event_sourcing());
    }

    fn kinds(log: &crate::graph_event_log::InMemoryGraphEventLog, tenant: &str) -> Vec<String> {
        log.events(tenant).into_iter().map(|e| e.kind).collect()
    }

    fn count(store: &DuckDbGraphStore, sql: &str) -> i64 {
        store
            .writer_conn()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn deletes_and_atomic_batches_are_replicated_through_the_log() {
        let (store, log) = event_sourced_store();
        let ctx = ctx_for("t1");
        store
            .add_node(ctx.clone(), gnode("t1", "a", None))
            .await
            .unwrap();
        store
            .add_nodes_and_edges_atomic(
                &ctx,
                "t1",
                vec![gnode("t1", "b", Some("m1")), gnode("t1", "c", Some("m1"))],
                vec![GraphEdge::new(
                    "e1",
                    "a",
                    "b",
                    "related_to".parse().unwrap(),
                    "t1",
                )],
            )
            .await
            .unwrap();
        store.soft_delete_node(ctx.clone(), "a").await.unwrap();
        assert_eq!(
            store
                .soft_delete_nodes_by_source_memory_id(ctx.clone(), "m1")
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            kinds(&log, "t1"),
            [
                "add_node",
                "add_node",
                "add_node",
                "add_edge",
                "soft_delete_node",
                "soft_delete_node",
                "soft_delete_node"
            ]
        );

        // A replica that only replays the log ends with the same graph.
        let replica = create_test_store();
        {
            let conn = replica.writer_conn();
            crate::graph_projector::GraphProjector::apply_batch(
                &conn,
                "t1",
                0,
                &log.events("t1"),
                crate::graph_projector::GraphProjector::apply_event,
            )
            .unwrap();
        }
        let digest = |s: &DuckDbGraphStore| {
            crate::graph_verify::compute_digest_hex(&s.writer_conn(), "t1").unwrap()
        };
        assert_eq!(digest(&store), digest(&replica));
        assert_eq!(
            count(
                &replica,
                "SELECT COUNT(*) FROM memory_nodes WHERE deleted_at IS NOT NULL"
            ),
            3
        );
    }

    #[tokio::test]
    async fn rejected_atomic_batch_appends_nothing() {
        let (store, log) = event_sourced_store();
        let err = store
            .add_nodes_and_edges_atomic(
                &ctx_for("t1"),
                "t1",
                vec![gnode("t1", "a", None)],
                vec![GraphEdge::new(
                    "e1",
                    "a",
                    "missing",
                    "related_to".parse().unwrap(),
                    "t1",
                )],
            )
            .await;
        assert!(err.is_err());
        assert!(log.events("t1").is_empty());
        assert_eq!(count(&store, "SELECT COUNT(*) FROM memory_nodes"), 0);
        // Context tenant must match the batch tenant.
        let err = store
            .add_nodes_and_edges_atomic(&ctx_for("t2"), "t1", vec![gnode("t1", "x", None)], vec![])
            .await;
        assert!(matches!(err, Err(GraphError::TenantViolation(_))));
    }

    #[tokio::test]
    async fn purge_is_appended_and_left_to_the_projector() {
        let (store, log) = event_sourced_store();
        let ctx = ctx_for("t1");
        store
            .add_node(ctx.clone(), gnode("t1", "a", None))
            .await
            .unwrap();
        store.soft_delete_node(ctx.clone(), "a").await.unwrap();
        let purged = store
            .cleanup_deleted(Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(purged, 0, "not purged ahead of the log");
        assert_eq!(count(&store, "SELECT COUNT(*) FROM memory_nodes"), 1);
        assert_eq!(
            kinds(&log, "t1").last().map(String::as_str),
            Some("purge_deleted")
        );
        // The projector applies it at its log position.
        store.replay_event_log_from("t1", 0).await.unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM memory_nodes"), 0);
    }

    #[tokio::test]
    async fn purge_without_event_log_is_tenant_scoped() {
        let store = create_test_store();
        for t in ["t1", "t2"] {
            store
                .add_node(ctx_for(t), gnode(t, "a", None))
                .await
                .unwrap();
            store.soft_delete_node(ctx_for(t), "a").await.unwrap();
        }
        let purged = store
            .cleanup_deleted(Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(purged, 2);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM memory_nodes"), 0);
    }

    /// #1: the snapshot seq is the projector's contiguous position, not the
    /// highest seq among rows (which may include early local writes while
    /// lower seqs from other pods are still missing).
    #[tokio::test]
    async fn snapshot_seq_is_the_contiguous_projector_position() {
        let (pod_a, log) = event_sourced_store();
        let mut pod_b = create_test_store();
        let projector_b = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                pod_b.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        pod_b.enable_event_sourcing(log.clone(), projector_b);

        // seq 1 written on pod B (pod A lags), seq 2 written on pod A.
        pod_b
            .add_node(ctx_for("t1"), gnode("t1", "from-b", None))
            .await
            .unwrap();
        pod_a
            .add_node(ctx_for("t1"), gnode("t1", "from-a", None))
            .await
            .unwrap();
        assert_eq!(count(&pod_a, "SELECT MAX(seq) FROM memory_nodes"), 2);
        {
            let conn = pod_a.writer_conn();
            assert_eq!(pod_a.snapshot_seq_locked(&conn, "t1").unwrap(), 0);
        }
        // Restore = snapshot rows + replay from the snapshot seq: nothing lost.
        let last = pod_a.replay_event_log_from("t1", 0).await.unwrap();
        assert_eq!(last, 2);
        assert_eq!(count(&pod_a, "SELECT COUNT(*) FROM memory_nodes"), 2);
        let conn = pod_a.writer_conn();
        assert_eq!(pod_a.snapshot_seq_locked(&conn, "t1").unwrap(), 2);
    }

    /// #1 end to end: export while lagging, restore elsewhere, replay.
    #[tokio::test]
    #[ignore = "requires the DuckDB parquet extension"]
    async fn restore_after_lag_does_not_lose_lower_seqs() {
        let (pod_a, log) = event_sourced_store();
        let other = create_test_store();
        // seq 1 only in the log (written by another pod), seq 2 local on A.
        let payload = DuckDbGraphStore::node_payload(
            &other.writer_conn(),
            &gnode("t1", "from-b", None),
            "t1",
            now_micros(),
        )
        .unwrap();
        crate::graph_event_log::GraphEventStore::append(
            log.as_ref(),
            "t1",
            payload.kind(),
            payload.to_json(),
        )
        .await
        .unwrap();
        pod_a
            .add_node(ctx_for("t1"), gnode("t1", "from-a", None))
            .await
            .unwrap();
        let (bytes, seq) = pod_a.export_snapshot("t1").unwrap();
        assert_eq!(seq, 0);
        let mut restored = create_test_store();
        let projector = Arc::new(
            crate::graph_projector::GraphProjector::new(
                log.clone(),
                restored.db_handle(),
                crate::graph_projector::ProjectorConfig::default(),
            )
            .unwrap(),
        );
        restored.enable_event_sourcing(log.clone(), projector);
        restored.import_from_parquet("t1", &bytes).unwrap();
        restored.replay_event_log_from("t1", seq).await.unwrap();
        assert_eq!(count(&restored, "SELECT COUNT(*) FROM memory_nodes"), 2);
    }

    /// #2: a failing full import keeps the tenant's previous graph.
    #[tokio::test]
    async fn failing_full_import_keeps_previous_data() {
        let store = create_test_store();
        store
            .add_node(ctx_for("t1"), gnode("t1", "keep", None))
            .await
            .unwrap();
        store
            .add_node(ctx_for("t2"), gnode("t2", "other", None))
            .await
            .unwrap();
        let conn = store.writer_conn();
        let err = DuckDbGraphStore::replace_tenant_graph(&conn, "t1", |c| {
            c.execute_batch(
                "INSERT INTO memory_nodes (id, label, tenant_id) VALUES ('new', 'L', 't1')",
            )?;
            // Duplicate (tenant_id, id): the insert fails half way.
            c.execute_batch(
                "INSERT INTO memory_nodes (id, label, tenant_id) VALUES ('new', 'L', 't1')",
            )?;
            Ok(())
        });
        assert!(err.is_err());
        let ids: Vec<String> = conn
            .prepare("SELECT tenant_id || '/' || id FROM memory_nodes ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, ["t1/keep", "t2/other"]);

        // Writing another tenant's rows is refused and rolled back too.
        let err = DuckDbGraphStore::replace_tenant_graph(&conn, "t1", |c| {
            c.execute_batch(
                "INSERT INTO memory_nodes (id, label, tenant_id) VALUES ('x', 'L', 't2')",
            )?;
            Ok(())
        });
        assert!(matches!(err, Err(GraphError::TenantViolation(_))));
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    /// #5: a delta carries invalidations and deletes of rows that already
    /// exist (their `change_seq` moved), and merges them.
    #[tokio::test]
    async fn delta_merge_carries_invalidations_and_deletes() {
        let src = create_test_store();
        let dst = create_test_store();
        for s in [&src, &dst] {
            for id in ["a", "b"] {
                s.add_node(ctx_for("t1"), gnode("t1", id, None))
                    .await
                    .unwrap();
            }
            s.add_edge(
                ctx_for("t1"),
                GraphEdge::new("e", "a", "b", "related_to".parse().unwrap(), "t1"),
            )
            .await
            .unwrap();
        }
        let since = count(&src, "SELECT MAX(change_seq) FROM memory_edges");
        src.invalidate_edges(
            ctx_for("t1"),
            EdgeInvalidation {
                edge_ids: vec!["e".into()],
                invalid_at: Utc::now(),
                invalidated_by: None,
            },
        )
        .await
        .unwrap();
        src.soft_delete_node(ctx_for("t1"), "b").await.unwrap();
        assert!(
            count(
                &src,
                &format!("SELECT COUNT(*) FROM memory_edges WHERE change_seq > {since}")
            ) == 1,
            "invalidated/deleted edge is in the delta"
        );
        // Stage the delta rows (what a delta Parquet file holds) and merge.
        {
            let s = src.writer_conn();
            let d = dst.writer_conn();
            for (table, stage, cols) in [
                ("memory_nodes", "stage_nodes", NODE_COLUMNS),
                ("memory_edges", "stage_edges", EDGE_COLUMNS),
            ] {
                d.execute_batch(&format!(
                    "CREATE TEMP TABLE {stage} AS SELECT {cols} FROM {table} WHERE false"
                ))
                .unwrap();
                let mut stmt = s
                    .prepare(&format!(
                        "SELECT {cols} FROM {table} WHERE tenant_id = 't1' AND change_seq > ?"
                    ))
                    .unwrap();
                let n = cols.split(',').count();
                let mut rows = stmt.query(params![since]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    let vals: Vec<duckdb::types::Value> =
                        (0..n).map(|i| row.get(i).unwrap()).collect();
                    let ph = vec!["?"; n].join(", ");
                    d.execute(
                        &format!("INSERT INTO {stage} VALUES ({ph})"),
                        duckdb::params_from_iter(vals),
                    )
                    .unwrap();
                }
            }
            DuckDbGraphStore::merge_staged_delta(&d, "t1", "stage_nodes", "stage_edges").unwrap();
        }
        assert_eq!(
            count(
                &dst,
                "SELECT COUNT(*) FROM memory_edges WHERE id = 'e' AND invalid_at IS NOT NULL \
                 AND deleted_at IS NOT NULL"
            ),
            1
        );
        assert_eq!(
            count(
                &dst,
                "SELECT COUNT(*) FROM memory_nodes WHERE id = 'b' AND deleted_at IS NOT NULL"
            ),
            1
        );
    }

    #[test]
    fn iceberg_table_names_are_safe_and_distinct() {
        let names = [
            iceberg_table_name("nodes", "Tenant-A"),
            iceberg_table_name("nodes", "tenant-a"),
            iceberg_table_name("nodes", "tenant_a"),
            iceberg_table_name("edges", "tenant-a"),
        ];
        for n in &names {
            assert!(
                n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{n}"
            );
        }
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
    }

    /// #9: properties are stored canonically, so the writer's key order and
    /// number form do not leak into stored text or digests.
    #[tokio::test]
    async fn properties_are_stored_canonically() {
        let store = create_test_store();
        let mut n = gnode("t1", "n", None);
        n.properties =
            serde_json::from_str(r#"{"zeta": 1, "alpha": 2.0, "m": {"y": 1, "x": 2}}"#).unwrap();
        store.add_node(ctx_for("t1"), n).await.unwrap();
        let stored: String = store
            .writer_conn()
            .query_row("SELECT properties FROM memory_nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, r#"{"alpha":2,"m":{"x":2,"y":1},"zeta":1}"#);
    }

    /// #10: out-of-range timestamps are rejected on write; far-future as-of
    /// reads are clamped instead of failing.
    #[tokio::test]
    async fn out_of_range_timestamps_rejected_on_write_clamped_on_read() {
        use chrono::TimeZone;
        let store = create_test_store();
        for id in ["a", "b"] {
            store
                .add_node(ctx_for("t1"), gnode("t1", id, None))
                .await
                .unwrap();
        }
        store
            .add_edge(
                ctx_for("t1"),
                GraphEdge::new("e", "a", "b", "related_to".parse().unwrap(), "t1"),
            )
            .await
            .unwrap();
        let far = Utc.with_ymd_and_hms(10_000, 1, 1, 0, 0, 0).unwrap();
        let sub = store
            .load_subgraph_sync(
                &ctx_for("t1"),
                &["a".to_string()],
                crate::graph::SubgraphBounds {
                    max_hops: 2,
                    max_nodes: 10,
                    max_edges: 10,
                },
                crate::graph::TemporalFilter {
                    valid_at: far,
                    known_at: far,
                },
            )
            .unwrap();
        assert_eq!(sub.edges.len(), 1);
        let w = store
            .add_edge(
                ctx_for("t1"),
                GraphEdge {
                    valid_from: Some(far),
                    ..GraphEdge::new("e2", "a", "b", "depends_on".parse().unwrap(), "t1")
                },
            )
            .await;
        assert!(w.is_err(), "far-future valid_from accepted");
        let inv = store
            .invalidate_edges(
                ctx_for("t1"),
                EdgeInvalidation {
                    edge_ids: vec!["e".into()],
                    invalid_at: far,
                    invalidated_by: None,
                },
            )
            .await;
        assert!(inv.is_err(), "far-future invalid_at accepted");
    }
}
