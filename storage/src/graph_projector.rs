use crate::graph::{
    EdgeInvalidation, EdgeRelation, MAX_EDGE_WEIGHT, format_sql_ts, parse_sql_ts, truncate_ts,
};
use crate::graph_duckdb::{DuckDbGraphStore, GraphError};
use crate::graph_event_log::{GraphEvent, GraphEventLogError, GraphEventStore};
use crate::observability::graph_metrics;
use chrono::{DateTime, Utc};
use duckdb::{Connection, OptionalExt, params};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{self, Duration};
use tracing::{debug, error, info, warn};

#[derive(Debug, Error)]
pub enum ProjectorError {
    #[error("Event log error: {0}")]
    EventLog(#[from] GraphEventLogError),
    #[error("DuckDB error: {0}")]
    DuckDb(#[from] duckdb::Error),
    #[error("Projector not running for tenant: {0}")]
    NotRunning(String),
}

/// Version written into every event payload produced by this code (D8).
/// Payloads without `v` are v1 and are decoded leniently.
pub const PAYLOAD_VERSION: u64 = 2;

/// `add_node` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct NodePayload {
    pub id: String,
    pub label: String,
    pub properties: Value,
    pub tenant_id: String,
    pub memory_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `add_edge` payload. `relation` is canonical; endpoint swaps for aliases
/// such as `generalizes` are already applied.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgePayload {
    pub id: String,
    pub source_id: String,
    pub target_id: String,
    pub relation: EdgeRelation,
    pub properties: Value,
    pub tenant_id: String,
    pub weight: f64,
    pub created_at: DateTime<Utc>,
    pub valid_from: DateTime<Utc>,
}

/// A decoded graph event. Every timestamp is produced by the writer before the
/// append; [`apply_event`] never reads the clock.
#[derive(Debug, Clone, PartialEq)]
pub enum GraphEventPayload {
    AddNode(NodePayload),
    AddEdge(EdgePayload),
    InvalidateEdges {
        tenant_id: String,
        invalidation: EdgeInvalidation,
    },
    SoftDeleteNode {
        tenant_id: String,
        node_id: String,
        deleted_at: DateTime<Utc>,
    },
    SoftDeleteEdge {
        tenant_id: String,
        edge_id: String,
        deleted_at: DateTime<Utc>,
    },
    /// Hard-delete the tenant's soft-deleted rows whose `deleted_at` is older
    /// than `before` (retention purge, design D19/E). Replicated through the
    /// log so every pod purges the same rows at the same log position; the
    /// write path never applies it ahead of the projector.
    PurgeDeleted {
        tenant_id: String,
        before: DateTime<Utc>,
    },
}

/// Why an event did not change the projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The row already carries this or a newer `seq`.
    StaleSeq,
    UnknownKind,
    /// The payload names another tenant than the log row it was read from.
    TenantMismatch,
    /// Required fields are missing or invalid.
    Malformed,
}

impl SkipReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaleSeq => "stale_seq",
            Self::UnknownKind => "unknown_kind",
            Self::TenantMismatch => "tenant_mismatch",
            Self::Malformed => "malformed",
        }
    }
}

/// Result of [`apply_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied; `rows` is the number of rows written.
    Applied {
        rows: usize,
    },
    Skipped(SkipReason),
}

#[derive(Debug, Error, PartialEq)]
pub enum PayloadError {
    #[error("unknown event kind: {0}")]
    UnknownKind(String),
    #[error("malformed {kind} payload: {reason}")]
    Malformed { kind: String, reason: String },
}

/// A decoded event plus decode notes.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedEvent {
    pub payload: GraphEventPayload,
    /// The relation was not recognised and was mapped to `related_to` with
    /// `properties.legacy_relation` (counted as `invalid_relation`).
    pub lenient_relation: bool,
}

fn ts_json(ts: DateTime<Utc>) -> Value {
    Value::String(ts.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

impl GraphEventPayload {
    /// Event-log `kind` for this payload.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AddNode(_) => "add_node",
            Self::AddEdge(_) => "add_edge",
            Self::InvalidateEdges { .. } => "invalidate_edges",
            Self::SoftDeleteNode { .. } => "soft_delete_node",
            Self::SoftDeleteEdge { .. } => "soft_delete_edge",
            Self::PurgeDeleted { .. } => "purge_deleted",
        }
    }

    #[must_use]
    pub fn tenant_id(&self) -> &str {
        match self {
            Self::AddNode(n) => &n.tenant_id,
            Self::AddEdge(e) => &e.tenant_id,
            Self::InvalidateEdges { tenant_id, .. }
            | Self::SoftDeleteNode { tenant_id, .. }
            | Self::SoftDeleteEdge { tenant_id, .. }
            | Self::PurgeDeleted { tenant_id, .. } => tenant_id,
        }
    }

    /// The v2 JSON payload appended to the event log.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::AddNode(n) => json!({
                "v": PAYLOAD_VERSION, "id": n.id, "label": n.label, "properties": n.properties,
                "tenant_id": n.tenant_id, "memory_id": n.memory_id,
                "created_at": ts_json(n.created_at), "updated_at": ts_json(n.updated_at),
            }),
            Self::AddEdge(e) => json!({
                "v": PAYLOAD_VERSION, "id": e.id, "source_id": e.source_id,
                "target_id": e.target_id, "relation": e.relation.as_str(),
                "properties": e.properties, "tenant_id": e.tenant_id, "weight": e.weight,
                "created_at": ts_json(e.created_at), "valid_from": ts_json(e.valid_from),
            }),
            Self::InvalidateEdges {
                tenant_id,
                invalidation,
            } => json!({
                "v": PAYLOAD_VERSION, "tenant_id": tenant_id, "edge_ids": invalidation.edge_ids,
                "invalid_at": ts_json(invalidation.invalid_at),
                "invalidated_by": invalidation.invalidated_by,
            }),
            Self::SoftDeleteNode {
                tenant_id,
                node_id,
                deleted_at,
            } => json!({
                "v": PAYLOAD_VERSION, "tenant_id": tenant_id, "node_id": node_id,
                "deleted_at": ts_json(*deleted_at),
            }),
            Self::SoftDeleteEdge {
                tenant_id,
                edge_id,
                deleted_at,
            } => json!({
                "v": PAYLOAD_VERSION, "tenant_id": tenant_id, "edge_id": edge_id,
                "deleted_at": ts_json(*deleted_at),
            }),
            Self::PurgeDeleted { tenant_id, before } => json!({
                "v": PAYLOAD_VERSION, "tenant_id": tenant_id, "before": ts_json(*before),
            }),
        }
    }

    /// Decode a log row. v2 payloads (`"v": 2`) are strict: every field and
    /// timestamp is required, and only an unrecognised relation falls back to
    /// [`EdgeRelation::parse_lenient`]. v1 payloads (no `v`) are lenient:
    /// missing tenant, timestamps and weight default to the log row's tenant,
    /// the log row's `created_at` and `1.0`.
    ///
    /// # Errors
    /// [`PayloadError`] for unknown kinds and malformed payloads.
    pub fn decode(
        kind: &str,
        payload: &Value,
        log_tenant: &str,
        log_created_at: DateTime<Utc>,
    ) -> Result<DecodedEvent, PayloadError> {
        let d = Decoder::new(kind, payload, log_tenant, log_created_at)?;
        let mut lenient_relation = false;
        let decoded = match kind {
            "add_node" => Self::AddNode(NodePayload {
                id: d.string("id")?,
                label: d.string("label")?,
                properties: d.properties(),
                tenant_id: d.tenant()?,
                memory_id: d.opt_string("memory_id"),
                created_at: d.ts("created_at")?,
                updated_at: d.ts("updated_at")?,
            }),
            "add_edge" => {
                let raw = d.string("relation")?;
                let parsed = if d.v2 {
                    EdgeRelation::parse_or_lenient(&raw).0
                } else {
                    EdgeRelation::parse_lenient(&raw)
                };
                let mut properties = d.properties();
                if let Some(legacy) = &parsed.legacy {
                    lenient_relation = true;
                    if !properties.is_object() {
                        properties = json!({});
                    }
                    if let Some(obj) = properties.as_object_mut() {
                        obj.insert("legacy_relation".to_string(), json!(legacy));
                    }
                }
                let (mut source_id, mut target_id) =
                    (d.string("source_id")?, d.string("target_id")?);
                if parsed.swap_endpoints {
                    std::mem::swap(&mut source_id, &mut target_id);
                }
                let weight = match payload.get("weight").and_then(Value::as_f64) {
                    Some(w) => w,
                    None if !d.v2 => 1.0,
                    None => return Err(d.malformed("missing weight")),
                };
                if !weight.is_finite() || !(0.0..=MAX_EDGE_WEIGHT).contains(&weight) {
                    return Err(d.malformed("weight out of range"));
                }
                let created_at = d.ts("created_at")?;
                let valid_from = if d.v2 {
                    d.ts("valid_from")?
                } else {
                    d.opt_ts("valid_from")?.unwrap_or(created_at)
                };
                Self::AddEdge(EdgePayload {
                    id: d.string("id")?,
                    source_id,
                    target_id,
                    relation: parsed.relation,
                    properties,
                    tenant_id: d.tenant()?,
                    weight,
                    created_at,
                    valid_from,
                })
            }
            "invalidate_edges" => {
                let edge_ids = payload
                    .get("edge_ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| d.malformed("missing edge_ids"))?
                    .iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| d.malformed("edge_ids must be strings"))?;
                Self::InvalidateEdges {
                    tenant_id: d.tenant()?,
                    invalidation: EdgeInvalidation {
                        edge_ids,
                        invalid_at: d.ts("invalid_at")?,
                        invalidated_by: d.opt_string("invalidated_by"),
                    },
                }
            }
            "soft_delete_node" => Self::SoftDeleteNode {
                tenant_id: d.tenant()?,
                node_id: d.string("node_id")?,
                deleted_at: d.ts("deleted_at")?,
            },
            "soft_delete_edge" => Self::SoftDeleteEdge {
                tenant_id: d.tenant()?,
                edge_id: d.string("edge_id")?,
                deleted_at: d.ts("deleted_at")?,
            },
            "purge_deleted" => {
                if !d.v2 {
                    return Err(d.malformed("purge_deleted requires a v2 payload"));
                }
                Self::PurgeDeleted {
                    tenant_id: d.tenant()?,
                    before: d.ts("before")?,
                }
            }
            other => return Err(PayloadError::UnknownKind(other.to_string())),
        };
        Ok(DecodedEvent {
            payload: decoded,
            lenient_relation,
        })
    }
}

struct Decoder<'a> {
    kind: &'a str,
    payload: &'a Value,
    log_tenant: &'a str,
    log_created_at: DateTime<Utc>,
    v2: bool,
}

impl<'a> Decoder<'a> {
    fn new(
        kind: &'a str,
        payload: &'a Value,
        log_tenant: &'a str,
        log_created_at: DateTime<Utc>,
    ) -> Result<Self, PayloadError> {
        let v2 = match payload.get("v") {
            None | Some(Value::Null) => false,
            Some(v) if v.as_u64() == Some(PAYLOAD_VERSION) => true,
            Some(other) => {
                return Err(PayloadError::Malformed {
                    kind: kind.to_string(),
                    reason: format!("unsupported payload version {other}"),
                });
            }
        };
        Ok(Self {
            kind,
            payload,
            log_tenant,
            log_created_at,
            v2,
        })
    }

    fn malformed(&self, reason: &str) -> PayloadError {
        PayloadError::Malformed {
            kind: self.kind.to_string(),
            reason: reason.to_string(),
        }
    }

    fn opt_string(&self, field: &str) -> Option<String> {
        self.payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn string(&self, field: &str) -> Result<String, PayloadError> {
        self.opt_string(field)
            .ok_or_else(|| self.malformed(&format!("missing {field}")))
    }

    fn tenant(&self) -> Result<String, PayloadError> {
        match self.opt_string("tenant_id") {
            Some(t) => Ok(t),
            None if !self.v2 => Ok(self.log_tenant.to_string()),
            None => Err(self.malformed("missing tenant_id")),
        }
    }

    /// v1 producers sometimes stored properties as a JSON-encoded string.
    fn properties(&self) -> Value {
        match self.payload.get("properties") {
            None | Some(Value::Null) => json!({}),
            Some(Value::String(s)) if !self.v2 => {
                serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
            }
            Some(v) => v.clone(),
        }
    }

    fn opt_ts(&self, field: &str) -> Result<Option<DateTime<Utc>>, PayloadError> {
        match self.payload.get(field).and_then(Value::as_str) {
            None => Ok(None),
            Some(s) => {
                let t = DateTime::parse_from_rfc3339(s)
                    .map(|t| truncate_ts(t.with_timezone(&Utc)))
                    .map_err(|_| self.malformed(&format!("{field} is not RFC 3339")))?;
                crate::graph::validate_graph_ts(field, t).map_err(|e| self.malformed(&e))?;
                Ok(Some(t))
            }
        }
    }

    fn ts(&self, field: &str) -> Result<DateTime<Utc>, PayloadError> {
        match self.opt_ts(field)? {
            Some(t) => Ok(t),
            None if !self.v2 => Ok(truncate_ts(self.log_created_at)),
            None => Err(self.malformed(&format!("missing {field}"))),
        }
    }
}

fn tenant_mismatch(event_seq: i64, log_tenant: &str) -> ApplyOutcome {
    warn!(
        target: "security_audit",
        action = "BLOCKED",
        event_type = "cross_tenant_apply",
        tenant_id = %log_tenant,
        "graph event seq {event_seq} names another tenant than its log; event skipped"
    );
    ApplyOutcome::Skipped(SkipReason::TenantMismatch)
}

/// `(seq, deleted_at)` of the row `(tenant_id, id)` (design D19: identity is
/// tenant-scoped, so another tenant's row with the same id is never seen).
fn existing_row(
    conn: &Connection,
    table: &str,
    tenant_id: &str,
    id: &str,
) -> Result<Option<(i64, Option<DateTime<Utc>>)>, GraphError> {
    let row: Option<(Option<i64>, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT seq, CAST(deleted_at AS VARCHAR) FROM {table} \
                 WHERE tenant_id = ? AND id = ?"
            ),
            params![tenant_id, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(seq, del)| (seq.unwrap_or(0), del.and_then(|d| parse_sql_ts(&d).ok()))))
}

fn min_opt(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Earliest `deleted_at` among the edge's endpoint nodes in this tenant. An
/// edge applied after its endpoint was soft-deleted inherits the deletion, so
/// the cascade does not depend on apply order.
fn endpoint_deleted_at(
    conn: &Connection,
    tenant_id: &str,
    source_id: &str,
    target_id: &str,
) -> Result<Option<DateTime<Utc>>, GraphError> {
    let v: Option<String> = conn.query_row(
        "SELECT CAST(MIN(deleted_at) AS VARCHAR) FROM memory_nodes \
         WHERE tenant_id = ? AND id IN (?, ?) AND deleted_at IS NOT NULL",
        params![tenant_id, source_id, target_id],
        |r| r.get(0),
    )?;
    Ok(v.and_then(|d| parse_sql_ts(&d).ok()))
}

fn opt_sql_ts(ts: Option<DateTime<Utc>>) -> Option<String> {
    ts.map(format_sql_ts)
}

/// Min-merge `deleted_at` on the row `(tenant_id, id)` of `table` and raise
/// its `change_seq` to `seq`. Returns 1 when `deleted_at` changed.
fn merge_deleted_at(
    conn: &Connection,
    table: &str,
    id: &str,
    tenant_id: &str,
    current: Option<DateTime<Utc>>,
    given: DateTime<Utc>,
    seq: i64,
) -> Result<usize, GraphError> {
    let merged = min_opt(current, Some(given));
    conn.execute(
        &format!(
            "UPDATE {table} SET deleted_at = CAST(? AS TIMESTAMP), \
             change_seq = GREATEST(change_seq, ?) WHERE tenant_id = ? AND id = ?"
        ),
        params![opt_sql_ts(merged), seq, tenant_id, id],
    )?;
    Ok(usize::from(merged != current))
}

/// The single deterministic apply (D8), used by the projector, the local write
/// path and event replay. Rows are identified by `(tenant_id, id)` (D19), so
/// events of different tenants never touch each other's rows. Semantics:
/// - `add_node`/`add_edge`: last writer wins by `seq`; an event whose `seq` is
///   not newer than the row's is a `stale_seq` skip. Never touches
///   `invalid_at`, `invalidated_by` or `deleted_at` (except that a new edge
///   inherits an endpoint's deletion).
/// - `invalidate_edges`: min-merge of `(invalid_at, invalidated_by)`.
/// - `soft_delete_*`: min-merge of `deleted_at`, cascading to incident edges.
/// - `purge_deleted`: hard-deletes the tenant's rows with `deleted_at < before`.
/// - Every event raises `change_seq` of the rows it touches to its `seq`, so
///   delta snapshots (`change_seq > since`) carry invalidations and deletes.
/// - `properties` are stored as [`crate::graph::canonical_json`].
///
/// Only payload timestamps are written; the clock is never read.
///
/// # Errors
/// DuckDB errors.
pub(crate) fn apply_event(
    conn: &Connection,
    seq: i64,
    event: &GraphEventPayload,
) -> Result<ApplyOutcome, GraphError> {
    match event {
        GraphEventPayload::AddNode(n) => {
            let props = crate::graph::canonical_json(&n.properties);
            match existing_row(conn, "memory_nodes", &n.tenant_id, &n.id)? {
                Some((row_seq, _)) if row_seq >= seq => {
                    Ok(ApplyOutcome::Skipped(SkipReason::StaleSeq))
                }
                Some(_) => {
                    let rows = conn.execute(
                        "UPDATE memory_nodes SET label = ?, properties = ?, memory_id = ?, \
                         created_at = CAST(? AS TIMESTAMP), updated_at = CAST(? AS TIMESTAMP), \
                         seq = ?, change_seq = GREATEST(change_seq, ?) \
                         WHERE tenant_id = ? AND id = ?",
                        params![
                            n.label,
                            props,
                            n.memory_id,
                            format_sql_ts(n.created_at),
                            format_sql_ts(n.updated_at),
                            seq,
                            seq,
                            n.tenant_id,
                            n.id
                        ],
                    )?;
                    Ok(ApplyOutcome::Applied { rows })
                }
                None => {
                    let rows = conn.execute(
                        "INSERT INTO memory_nodes (id, label, properties, tenant_id, memory_id, \
                         created_at, updated_at, seq, change_seq) \
                         VALUES (?, ?, ?, ?, ?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), ?, ?)",
                        params![
                            n.id,
                            n.label,
                            props,
                            n.tenant_id,
                            n.memory_id,
                            format_sql_ts(n.created_at),
                            format_sql_ts(n.updated_at),
                            seq,
                            seq
                        ],
                    )?;
                    Ok(ApplyOutcome::Applied { rows })
                }
            }
        }
        GraphEventPayload::AddEdge(e) => {
            let props = crate::graph::canonical_json(&e.properties);
            let inherited = endpoint_deleted_at(conn, &e.tenant_id, &e.source_id, &e.target_id)?;
            match existing_row(conn, "memory_edges", &e.tenant_id, &e.id)? {
                Some((row_seq, _)) if row_seq >= seq => {
                    Ok(ApplyOutcome::Skipped(SkipReason::StaleSeq))
                }
                Some((_, deleted)) => {
                    let rows = conn.execute(
                        "UPDATE memory_edges SET source_id = ?, target_id = ?, relation = ?, \
                         properties = ?, weight = ?, created_at = CAST(? AS TIMESTAMP), \
                         valid_from = CAST(? AS TIMESTAMP), deleted_at = CAST(? AS TIMESTAMP), \
                         seq = ?, change_seq = GREATEST(change_seq, ?) \
                         WHERE tenant_id = ? AND id = ?",
                        params![
                            e.source_id,
                            e.target_id,
                            e.relation.as_str(),
                            props,
                            e.weight,
                            format_sql_ts(e.created_at),
                            format_sql_ts(e.valid_from),
                            opt_sql_ts(min_opt(deleted, inherited)),
                            seq,
                            seq,
                            e.tenant_id,
                            e.id
                        ],
                    )?;
                    Ok(ApplyOutcome::Applied { rows })
                }
                None => {
                    let rows = conn.execute(
                        "INSERT INTO memory_edges (id, source_id, target_id, relation, properties, \
                         tenant_id, weight, created_at, valid_from, deleted_at, seq, change_seq) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), \
                         CAST(? AS TIMESTAMP), ?, ?)",
                        params![
                            e.id,
                            e.source_id,
                            e.target_id,
                            e.relation.as_str(),
                            props,
                            e.tenant_id,
                            e.weight,
                            format_sql_ts(e.created_at),
                            format_sql_ts(e.valid_from),
                            opt_sql_ts(inherited),
                            seq,
                            seq
                        ],
                    )?;
                    Ok(ApplyOutcome::Applied { rows })
                }
            }
        }
        GraphEventPayload::InvalidateEdges {
            tenant_id,
            invalidation,
        } => {
            let rows = DuckDbGraphStore::apply_invalidation(conn, tenant_id, invalidation, seq)?;
            Ok(ApplyOutcome::Applied { rows })
        }
        GraphEventPayload::SoftDeleteNode {
            tenant_id,
            node_id,
            deleted_at,
        } => {
            let Some((_, current)) = existing_row(conn, "memory_nodes", tenant_id, node_id)? else {
                return Ok(ApplyOutcome::Applied { rows: 0 });
            };
            let mut rows = merge_deleted_at(
                conn,
                "memory_nodes",
                node_id,
                tenant_id,
                current,
                *deleted_at,
                seq,
            )?;
            let edges: Vec<(String, Option<String>)> = {
                let mut stmt = conn.prepare(
                    "SELECT id, CAST(deleted_at AS VARCHAR) FROM memory_edges \
                     WHERE tenant_id = ? AND (source_id = ? OR target_id = ?) ORDER BY id",
                )?;
                stmt.query_map(params![tenant_id, node_id, node_id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<Result<_, _>>()?
            };
            for (edge_id, current) in edges {
                let current = current.and_then(|d| parse_sql_ts(&d).ok());
                rows += merge_deleted_at(
                    conn,
                    "memory_edges",
                    &edge_id,
                    tenant_id,
                    current,
                    *deleted_at,
                    seq,
                )?;
            }
            Ok(ApplyOutcome::Applied { rows })
        }
        GraphEventPayload::SoftDeleteEdge {
            tenant_id,
            edge_id,
            deleted_at,
        } => match existing_row(conn, "memory_edges", tenant_id, edge_id)? {
            None => Ok(ApplyOutcome::Applied { rows: 0 }),
            Some((_, current)) => {
                let rows = merge_deleted_at(
                    conn,
                    "memory_edges",
                    edge_id,
                    tenant_id,
                    current,
                    *deleted_at,
                    seq,
                )?;
                Ok(ApplyOutcome::Applied { rows })
            }
        },
        GraphEventPayload::PurgeDeleted { tenant_id, before } => {
            let before = format_sql_ts(*before);
            let mut rows = 0usize;
            // Edges before nodes; entities are pod-local (not event-sourced)
            // but are purged with the same tenant-scoped cutoff.
            for table in ["memory_edges", "memory_nodes", "entity_edges", "entities"] {
                rows += conn.execute(
                    &format!(
                        "DELETE FROM {table} WHERE tenant_id = ? AND deleted_at IS NOT NULL \
                         AND deleted_at < CAST(? AS TIMESTAMP)"
                    ),
                    params![tenant_id, before],
                )?;
            }
            Ok(ApplyOutcome::Applied { rows })
        }
    }
}

/// Result of [`GraphProjector::apply_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// New contiguous position (persisted).
    pub last_applied_seq: i64,
    pub applied: usize,
    /// Events skipped because they can never apply.
    pub skipped_permanent: usize,
    /// Set when the batch stopped at a transient error (retried later).
    pub transient_error: Option<String>,
}

/// Whether an apply error is permanent for that event (retrying the same
/// event can never succeed), as opposed to transient (I/O, lock contention,
/// out of memory, catalog/schema problems that an operator or a restart can
/// fix). Permanent errors are DuckDB constraint, conversion, invalid-input,
/// out-of-range and type-mismatch errors, and the store's own validation
/// errors. Unknown errors are treated as transient: stalling is visible
/// (readiness lag) and loses nothing, while skipping loses the event.
#[must_use]
pub fn is_permanent_apply_error(e: &GraphError) -> bool {
    const PERMANENT_PREFIXES: [&str; 5] = [
        "Constraint Error",
        "Conversion Error",
        "Invalid Input Error",
        "Out of Range Error",
        "Mismatch Type Error",
    ];
    match e {
        GraphError::DuckDb(err) => {
            let msg = err.to_string();
            PERMANENT_PREFIXES.iter().any(|p| msg.contains(p))
        }
        GraphError::InvalidEdge(_)
        | GraphError::Serialization(_)
        | GraphError::ReferentialIntegrity(_)
        | GraphError::TenantViolation(_)
        | GraphError::InvalidTenantIdFormat(_) => true,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct ProjectorConfig {
    pub poll_interval: Duration,
    pub batch_size: i64,
    pub lag_threshold: i64,
    pub checkpoint_interval: Duration,
}

impl Default for ProjectorConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(100),
            batch_size: 1000,
            lag_threshold: 100,
            checkpoint_interval: Duration::from_secs(10),
        }
    }
}

struct TenantProjectorState {
    last_applied_seq: i64,
    _task_handle: tokio::task::JoinHandle<()>,
}

pub struct GraphProjector {
    event_log: Arc<dyn GraphEventStore>,
    writer: Arc<Mutex<Connection>>,
    config: ProjectorConfig,
    tenants: Arc<Mutex<HashMap<String, TenantProjectorState>>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

impl GraphProjector {
    pub fn new(
        event_log: Arc<dyn GraphEventStore>,
        writer: Arc<Mutex<Connection>>,
        config: ProjectorConfig,
    ) -> Result<Self, ProjectorError> {
        Self::ensure_projector_state_table(&writer.lock())?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Ok(Self {
            event_log,
            writer,
            config,
            tenants: Arc::new(Mutex::new(HashMap::new())),
            shutdown_tx,
            shutdown_rx,
        })
    }

    fn ensure_projector_state_table(conn: &Connection) -> Result<(), ProjectorError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS graph_projector_state (
                tenant_id VARCHAR PRIMARY KEY,
                last_applied_seq BIGINT NOT NULL DEFAULT 0
            )
            "#,
        )?;
        Ok(())
    }

    /// The persisted contiguous position of the tenant's projection: every
    /// event with `seq <= last_applied_seq` has been applied (or skipped as
    /// permanently bad) on this database. Events above it may also have been
    /// applied early by the local write path; they are applied again, which
    /// is idempotent (D8). 0 when the projector never ran for the tenant.
    ///
    /// # Errors
    /// DuckDB errors.
    pub fn persisted_last_applied_seq(
        conn: &Connection,
        tenant_id: &str,
    ) -> Result<i64, GraphError> {
        Ok(conn
            .query_row(
                "SELECT last_applied_seq FROM graph_projector_state WHERE tenant_id = ?",
                params![tenant_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    fn load_last_applied_seq(conn: &Connection, tenant_id: &str) -> i64 {
        Self::persisted_last_applied_seq(conn, tenant_id).unwrap_or(0)
    }

    /// Persist the contiguous position (see [`Self::persisted_last_applied_seq`]).
    ///
    /// # Errors
    /// DuckDB errors.
    pub fn save_last_applied_seq(
        conn: &Connection,
        tenant_id: &str,
        seq: i64,
    ) -> Result<(), GraphError> {
        conn.execute(
            r#"
            INSERT INTO graph_projector_state (tenant_id, last_applied_seq)
            VALUES (?, ?)
            ON CONFLICT (tenant_id) DO UPDATE SET last_applied_seq =
                GREATEST(graph_projector_state.last_applied_seq, excluded.last_applied_seq)
            "#,
            params![tenant_id, seq],
        )?;
        Ok(())
    }

    /// Apply a batch of the tenant's events in seq order, starting after
    /// `from_seq`, and persist the new contiguous position in the same
    /// critical section (the caller holds the writer lock), so a snapshot
    /// taken under that lock records a position consistent with its rows.
    ///
    /// Each event runs in its own transaction. A **permanent** error (the
    /// event can never apply: constraint, conversion or invalid-input errors)
    /// rolls the event back, is logged, counted as
    /// `graph_projector_apply_skipped_total{reason="apply_error"}` and
    /// skipped, so one bad event cannot stall the tenant forever. A
    /// **transient** error (I/O, lock, catalog, out of memory, ...) stops the
    /// batch before that event; it is retried on the next poll.
    ///
    /// `apply` is the per-event apply (normally [`Self::apply_event`]);
    /// tests inject failures through it.
    ///
    /// # Errors
    /// Only errors persisting the position. Apply errors are reported in
    /// [`BatchOutcome`].
    pub fn apply_batch<F>(
        conn: &Connection,
        tenant_id: &str,
        from_seq: i64,
        events: &[GraphEvent],
        mut apply: F,
    ) -> Result<BatchOutcome, GraphError>
    where
        F: FnMut(&Connection, &GraphEvent) -> Result<ApplyOutcome, GraphError>,
    {
        let mut out = BatchOutcome {
            last_applied_seq: from_seq,
            applied: 0,
            skipped_permanent: 0,
            transient_error: None,
        };
        for event in events {
            if event.seq <= out.last_applied_seq {
                continue;
            }
            conn.execute_batch("BEGIN TRANSACTION")?;
            match apply(conn, event) {
                Ok(_) => {
                    conn.execute_batch("COMMIT")?;
                    out.applied += 1;
                }
                Err(e) => {
                    conn.execute_batch("ROLLBACK")?;
                    if is_permanent_apply_error(&e) {
                        error!(
                            tenant_id = %tenant_id,
                            seq = event.seq,
                            kind = %event.kind,
                            error = %e,
                            "graph event can never apply; skipped"
                        );
                        graph_metrics::record_projector_apply_skipped("apply_error");
                        out.skipped_permanent += 1;
                    } else {
                        warn!(
                            tenant_id = %tenant_id,
                            seq = event.seq,
                            error = %e,
                            "transient error applying graph event; will retry"
                        );
                        out.transient_error = Some(e.to_string());
                        break;
                    }
                }
            }
            out.last_applied_seq = event.seq;
        }
        if out.last_applied_seq > from_seq {
            Self::save_last_applied_seq(conn, tenant_id, out.last_applied_seq)?;
        }
        Ok(out)
    }

    /// Decode a log row and apply it with [`apply_event`]. Unknown kinds,
    /// malformed payloads and tenant mismatches are skipped (and counted in
    /// `graph_projector_apply_skipped_total{reason}`) so the projector never
    /// stops on a bad event; an unrecognised relation is applied as
    /// `related_to` and counted as `invalid_relation`.
    ///
    /// # Errors
    /// DuckDB errors only.
    pub fn apply_event(conn: &Connection, event: &GraphEvent) -> Result<ApplyOutcome, GraphError> {
        let decoded = match GraphEventPayload::decode(
            &event.kind,
            &event.payload,
            &event.tenant_id,
            event.created_at,
        ) {
            Ok(d) => d,
            Err(e) => {
                let reason = match e {
                    PayloadError::UnknownKind(_) => SkipReason::UnknownKind,
                    PayloadError::Malformed { .. } => SkipReason::Malformed,
                };
                warn!(seq = event.seq, error = %e, "graph event skipped");
                graph_metrics::record_projector_apply_skipped(reason.as_str());
                return Ok(ApplyOutcome::Skipped(reason));
            }
        };
        if decoded.lenient_relation {
            graph_metrics::record_projector_apply_skipped("invalid_relation");
        }
        if decoded.payload.tenant_id() != event.tenant_id {
            graph_metrics::record_projector_apply_skipped(SkipReason::TenantMismatch.as_str());
            return Ok(tenant_mismatch(event.seq, &event.tenant_id));
        }
        let outcome = apply_event(conn, event.seq, &decoded.payload)?;
        if let ApplyOutcome::Skipped(reason) = outcome {
            graph_metrics::record_projector_apply_skipped(reason.as_str());
        }
        Ok(outcome)
    }

    /// `true` when a projector task for `tenant_id` was started.
    #[must_use]
    pub fn is_running(&self, tenant_id: &str) -> bool {
        self.tenants.lock().contains_key(tenant_id)
    }

    /// Apply `events` on the writer connection, then record the new position
    /// in `tenants`. The writer is released before `tenants` is locked:
    /// [`Self::start_tenant`] holds `tenants` while it takes the writer, so
    /// holding both here in the other order deadlocks, and since both are
    /// blocking locks taken on runtime threads, the whole server stops.
    fn apply_and_record(
        writer: &Mutex<Connection>,
        tenants: &Mutex<HashMap<String, TenantProjectorState>>,
        tenant_id: &str,
        from_seq: i64,
        events: &[GraphEvent],
    ) -> Result<i64, GraphError> {
        let batch = {
            let conn = writer.lock();
            Self::apply_batch(&conn, tenant_id, from_seq, events, Self::apply_event)?
        };
        if let Some(state) = tenants.lock().get_mut(tenant_id) {
            state.last_applied_seq = batch.last_applied_seq;
        }
        Ok(batch.last_applied_seq)
    }

    pub fn start_tenant(&self, tenant_id: String) {
        let mut tenants = self.tenants.lock();
        if tenants.contains_key(&tenant_id) {
            return;
        }

        let initial_seq = Self::load_last_applied_seq(&self.writer.lock(), &tenant_id);

        let event_log = Arc::clone(&self.event_log);
        let writer = Arc::clone(&self.writer);
        let config = self.config.clone();
        let tid = tenant_id.clone();
        let tenants_map = Arc::clone(&self.tenants);
        let mut shutdown_rx = self.shutdown_rx.clone();

        let handle = tokio::spawn(async move {
            let mut current_seq = initial_seq;
            // The first tail runs at once, so a tenant started by a read
            // catches up without waiting a poll interval.
            let mut delay = Duration::ZERO;

            loop {
                let wait = delay;
                delay = config.poll_interval;
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            let conn = writer.lock();
                            if let Err(e) = Self::save_last_applied_seq(&conn, &tid, current_seq) {
                                warn!("Failed to persist projector position for tenant {}: {}", tid, e);
                            }
                            info!("Projector for tenant {} shutting down at seq {}", tid, current_seq);
                            break;
                        }
                    }
                    _ = time::sleep(wait) => {
                        match event_log.tail(&tid, current_seq, config.batch_size).await {
                            Ok(events) if !events.is_empty() => {
                                match Self::apply_and_record(&writer, &tenants_map, &tid, current_seq, &events) {
                                    Ok(seq) => current_seq = seq,
                                    Err(e) => {
                                        error!("Failed to persist projector position for tenant {}: {}", tid, e);
                                    }
                                }
                                debug!("Projector for tenant {} at seq {}", tid, current_seq);
                            }
                            Ok(_) => {}
                            Err(e) => {
                                warn!("Projector tail error for tenant {}: {}", tid, e);
                            }
                        }
                    }
                }
            }
        });

        tenants.insert(
            tenant_id,
            TenantProjectorState {
                last_applied_seq: initial_seq,
                _task_handle: handle,
            },
        );
    }

    pub fn last_applied_seq(&self, tenant_id: &str) -> Result<i64, ProjectorError> {
        let tenants = self.tenants.lock();
        tenants
            .get(tenant_id)
            .map(|s| s.last_applied_seq)
            .ok_or_else(|| ProjectorError::NotRunning(tenant_id.to_string()))
    }

    /// Check if all active tenants are within the lag threshold.
    pub async fn is_ready(&self) -> bool {
        let tenant_seqs: Vec<(String, i64)> = {
            let tenants = self.tenants.lock();
            tenants
                .iter()
                .map(|(tid, state)| (tid.clone(), state.last_applied_seq))
                .collect()
        };

        for (tenant_id, applied_seq) in tenant_seqs {
            match self.event_log.head_seq(&tenant_id).await {
                Ok(head) => {
                    if head - applied_seq > self.config.lag_threshold {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }

        true
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn active_tenant_count(&self) -> usize {
        self.tenants.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
    use chrono::TimeZone;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    const T: &str = "proj-tenant";

    fn at(sec: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, sec)
            .single()
            .unwrap()
    }

    fn event(seq: i64, kind: &str, payload: Value) -> GraphEvent {
        GraphEvent {
            id: seq,
            tenant_id: T.to_string(),
            seq,
            kind: kind.to_string(),
            payload,
            created_at: at(seq as u32),
        }
    }

    fn add_edge_v2(seq: i64, id: &str, relation: &str) -> GraphEvent {
        event(
            seq,
            "add_edge",
            json!({"v": 2, "id": id, "source_id": "a", "target_id": "b", "relation": relation,
                   "properties": {}, "tenant_id": T, "weight": 1.0,
                   "created_at": "2025-01-01T00:00:01Z", "valid_from": "2025-01-01T00:00:01Z"}),
        )
    }

    fn skipped_counts(recorder: &DebuggingRecorder) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        for (ck, _, _, val) in recorder.snapshotter().snapshot().into_vec() {
            let key = ck.key();
            if key.name() != "graph_projector_apply_skipped_total" {
                continue;
            }
            let reason = key
                .labels()
                .find(|l| l.key() == "reason")
                .map(|l| l.value().to_string())
                .unwrap_or_default();
            if let DebugValue::Counter(c) = val {
                out.insert(reason, c);
            }
        }
        out
    }

    /// Three runtime threads of a benchmark server were found parked: one in
    /// `start_tenant` (holding `tenants`, waiting for the writer), one in a
    /// projector task (holding the writer, waiting for `tenants`), one in
    /// `is_running`. A batch must let go of the writer before it records its
    /// position.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_projector_batch_releases_the_writer_before_it_records_its_position() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let writer = store.db_handle();
        GraphProjector::ensure_projector_state_table(&writer.lock()).unwrap();
        let tenants: Arc<Mutex<HashMap<String, TenantProjectorState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        tenants.lock().insert(
            T.to_string(),
            TenantProjectorState {
                last_applied_seq: 0,
                _task_handle: tokio::spawn(async {}),
            },
        );

        // Hold `tenants` as `start_tenant` does, and let a batch run meanwhile.
        let held = tenants.lock();
        let (w, t) = (Arc::clone(&writer), Arc::clone(&tenants));
        let batch = std::thread::spawn(move || {
            GraphProjector::apply_and_record(&w, &t, T, 0, &[add_edge_v2(1, "e1", "depends_on")])
        });
        std::thread::sleep(Duration::from_millis(200));
        // `start_tenant` next takes the writer: it must not be held by the batch.
        assert!(
            writer.try_lock_for(Duration::from_secs(2)).is_some(),
            "the batch still holds the writer while it waits for `tenants`"
        );
        drop(held);
        assert_eq!(batch.join().unwrap().unwrap(), 1);
        assert_eq!(tenants.lock()[T].last_applied_seq, 1);
    }

    #[test]
    fn invalid_relation_applies_leniently_and_is_counted() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let recorder = DebuggingRecorder::new();
        let outcomes = metrics::with_local_recorder(&recorder, || {
            let conn = handle.lock();
            vec![
                GraphProjector::apply_event(&conn, &add_edge_v2(1, "e1", "Not A Relation!"))
                    .unwrap(),
                GraphProjector::apply_event(&conn, &event(2, "rename_galaxy", json!({}))).unwrap(),
                GraphProjector::apply_event(&conn, &add_edge_v2(3, "e2", "depends_on")).unwrap(),
            ]
        });
        assert_eq!(outcomes[0], ApplyOutcome::Applied { rows: 1 });
        assert_eq!(outcomes[1], ApplyOutcome::Skipped(SkipReason::UnknownKind));
        assert_eq!(
            outcomes[2],
            ApplyOutcome::Applied { rows: 1 },
            "later events still apply"
        );
        let conn = handle.lock();
        let (relation, props): (String, String) = conn
            .query_row(
                "SELECT relation, properties FROM memory_edges WHERE id = 'e1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(relation, "related_to");
        let props: Value = serde_json::from_str(&props).unwrap();
        assert_eq!(props["legacy_relation"], json!("Not A Relation!"));
        let counts = skipped_counts(&recorder);
        assert_eq!(counts.get("invalid_relation"), Some(&1));
        assert_eq!(counts.get("unknown_kind"), Some(&1));
    }

    #[test]
    fn v2_payload_requires_timestamps_v1_defaults_them() {
        let missing = json!({"v": 2, "id": "n", "label": "n", "properties": {}, "tenant_id": T});
        assert!(matches!(
            GraphEventPayload::decode("add_node", &missing, T, at(9)),
            Err(PayloadError::Malformed { .. })
        ));
        let v1 = json!({"id": "n", "label": "n", "properties": "{\"k\":1}"});
        let decoded = GraphEventPayload::decode("add_node", &v1, T, at(9)).unwrap();
        let GraphEventPayload::AddNode(n) = decoded.payload else {
            panic!("expected add_node");
        };
        assert_eq!(n.tenant_id, T);
        assert_eq!(n.created_at, at(9));
        assert_eq!(n.properties, json!({"k": 1}));
    }

    #[test]
    fn v2_strict_relation_keeps_custom_names_and_swaps_generalizes() {
        let p = |rel: &str| {
            json!({"v": 2, "id": "e", "source_id": "a", "target_id": "b", "relation": rel,
                   "properties": {}, "tenant_id": T, "weight": 0.5,
                   "created_at": "2025-01-01T00:00:00Z", "valid_from": "2025-01-01T00:00:00Z"})
        };
        let custom = GraphEventPayload::decode("add_edge", &p("works_at"), T, at(0)).unwrap();
        assert!(!custom.lenient_relation);
        let GraphEventPayload::AddEdge(e) = custom.payload else {
            panic!("expected add_edge");
        };
        assert_eq!(e.relation.as_str(), "works_at");
        let general = GraphEventPayload::decode("add_edge", &p("generalizes"), T, at(0)).unwrap();
        let GraphEventPayload::AddEdge(e) = general.payload else {
            panic!("expected add_edge");
        };
        assert_eq!(
            (e.relation.as_str(), e.source_id.as_str()),
            ("specializes", "b")
        );
    }

    #[test]
    fn payload_json_round_trips() {
        let payloads = vec![
            GraphEventPayload::AddNode(NodePayload {
                id: "n".into(),
                label: "l".into(),
                properties: json!({"a": 1}),
                tenant_id: T.into(),
                memory_id: Some("m".into()),
                created_at: at(1),
                updated_at: at(2),
            }),
            GraphEventPayload::InvalidateEdges {
                tenant_id: T.into(),
                invalidation: EdgeInvalidation {
                    edge_ids: vec!["e1".into(), "e2".into()],
                    invalid_at: at(3),
                    invalidated_by: None,
                },
            },
            GraphEventPayload::SoftDeleteEdge {
                tenant_id: T.into(),
                edge_id: "e1".into(),
                deleted_at: at(4),
            },
            GraphEventPayload::PurgeDeleted {
                tenant_id: T.into(),
                before: at(5),
            },
        ];
        for p in payloads {
            let back = GraphEventPayload::decode(p.kind(), &p.to_json(), "other", at(59)).unwrap();
            assert_eq!(back.payload, p);
        }
    }

    #[test]
    fn non_finite_or_out_of_range_weight_is_malformed() {
        let mut ev = add_edge_v2(1, "e", "depends_on");
        ev.payload["weight"] = json!(-1.0);
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let outcome = GraphProjector::apply_event(&handle.lock(), &ev).unwrap();
        assert_eq!(outcome, ApplyOutcome::Skipped(SkipReason::Malformed));
    }

    fn node_event(seq: i64, id: &str) -> GraphEvent {
        event(
            seq,
            "add_node",
            json!({"v": 2, "id": id, "label": id, "properties": {}, "tenant_id": T,
                   "memory_id": null, "created_at": "2025-01-01T00:00:01Z",
                   "updated_at": "2025-01-01T00:00:01Z"}),
        )
    }

    fn node_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM memory_nodes", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn permanent_apply_error_is_skipped_counted_and_position_advances() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let events = vec![
            node_event(1, "a"),
            node_event(2, "poison"),
            node_event(3, "c"),
        ];
        let recorder = DebuggingRecorder::new();
        let out = metrics::with_local_recorder(&recorder, || {
            let conn = handle.lock();
            GraphProjector::apply_batch(&conn, T, 0, &events, |c, ev| {
                if ev.seq == 2 {
                    // Partial write, then a permanent failure: must roll back.
                    GraphProjector::apply_event(c, ev)?;
                    return Err(GraphError::Serialization("bad payload".into()));
                }
                GraphProjector::apply_event(c, ev)
            })
            .unwrap()
        });
        assert_eq!(out.last_applied_seq, 3);
        assert_eq!((out.applied, out.skipped_permanent), (2, 1));
        assert!(out.transient_error.is_none());
        let conn = handle.lock();
        assert_eq!(node_count(&conn), 2, "the failed event was rolled back");
        assert_eq!(
            GraphProjector::persisted_last_applied_seq(&conn, T).unwrap(),
            3
        );
        assert_eq!(skipped_counts(&recorder).get("apply_error"), Some(&1));
    }

    #[test]
    fn transient_apply_error_stops_the_batch_and_is_retried() {
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let handle = store.db_handle();
        let events = vec![node_event(1, "a"), node_event(2, "b"), node_event(3, "c")];
        let conn = handle.lock();
        let out = GraphProjector::apply_batch(&conn, T, 0, &events, |c, ev| {
            if ev.seq == 2 {
                return Err(GraphError::Io(std::io::Error::other("disk hiccup")));
            }
            GraphProjector::apply_event(c, ev)
        })
        .unwrap();
        assert_eq!(out.last_applied_seq, 1);
        assert!(out.transient_error.is_some());
        assert_eq!(node_count(&conn), 1);
        assert_eq!(
            GraphProjector::persisted_last_applied_seq(&conn, T).unwrap(),
            1
        );
        // Next poll succeeds from the persisted position.
        let out =
            GraphProjector::apply_batch(&conn, T, 1, &events, GraphProjector::apply_event).unwrap();
        assert_eq!((out.last_applied_seq, out.applied), (3, 2));
        assert_eq!(node_count(&conn), 3);
    }

    #[test]
    fn duckdb_errors_are_classified_by_kind() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .unwrap();
        conn.execute_batch("INSERT INTO t VALUES (1)").unwrap();
        let constraint = conn.execute_batch("INSERT INTO t VALUES (1)").unwrap_err();
        assert!(is_permanent_apply_error(&GraphError::DuckDb(constraint)));
        let conversion = conn
            .execute_batch("SELECT CAST('x' AS INTEGER)")
            .unwrap_err();
        assert!(is_permanent_apply_error(&GraphError::DuckDb(conversion)));
        let catalog = conn.execute_batch("SELECT * FROM missing").unwrap_err();
        assert!(!is_permanent_apply_error(&GraphError::DuckDb(catalog)));
        assert!(!is_permanent_apply_error(&GraphError::Io(
            std::io::Error::other("x")
        )));
    }

    #[test]
    fn out_of_range_payload_timestamp_is_malformed() {
        let mut ev = add_edge_v2(1, "e", "depends_on");
        ev.payload["valid_from"] = json!("+10000-01-01T00:00:00Z");
        assert!(matches!(
            GraphEventPayload::decode(&ev.kind, &ev.payload, T, at(1)),
            Err(PayloadError::Malformed { .. })
        ));
        let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let outcome = GraphProjector::apply_event(&store.db_handle().lock(), &ev).unwrap();
        assert_eq!(outcome, ApplyOutcome::Skipped(SkipReason::Malformed));
    }

    /// Purge is applied in log order: add, delete, purge, re-add gives a
    /// live row whether or not the re-add was applied early (local write)
    /// before the projector replayed the purge.
    #[test]
    fn purge_then_readd_converges_with_early_local_apply() {
        let del = event(
            2,
            "soft_delete_node",
            json!({"v": 2, "tenant_id": T, "node_id": "n", "deleted_at": "2025-01-01T00:00:02Z"}),
        );
        let purge = event(
            3,
            "purge_deleted",
            json!({"v": 2, "tenant_id": T, "before": "2025-06-01T00:00:00Z"}),
        );
        let log = vec![node_event(1, "n"), del, purge, node_event(4, "n")];

        let in_order = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let early = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        {
            let conn = in_order.db_handle();
            let conn = conn.lock();
            GraphProjector::apply_batch(&conn, T, 0, &log, GraphProjector::apply_event).unwrap();
        }
        {
            let conn = early.db_handle();
            let conn = conn.lock();
            // Local write path applied 1, 2 and the re-add 4 before the
            // projector caught up; then the projector replays from 0.
            for i in [0, 1, 3] {
                GraphProjector::apply_event(&conn, &log[i]).unwrap();
            }
            GraphProjector::apply_batch(&conn, T, 0, &log, GraphProjector::apply_event).unwrap();
        }
        let live = |s: &DuckDbGraphStore| -> i64 {
            s.db_handle()
                .lock()
                .query_row(
                    "SELECT COUNT(*) FROM memory_nodes WHERE deleted_at IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!((live(&in_order), live(&early)), (1, 1));
        let d1 = crate::graph_verify::compute_digest_hex(&in_order.db_handle().lock(), T).unwrap();
        let d2 = crate::graph_verify::compute_digest_hex(&early.db_handle().lock(), T).unwrap();
        assert_eq!(d1, d2);
    }

    /// An invalidation or delete that reaches a pod before the row it targets
    /// (early local apply) is a no-op there, but the projector replays the
    /// whole log in order, so the result equals in-order application.
    #[test]
    fn early_invalidation_and_delete_converge_after_in_order_replay() {
        let inv = event(
            3,
            "invalidate_edges",
            json!({"v": 2, "tenant_id": T, "edge_ids": ["e"], "invalid_at": "2025-01-01T00:00:03Z",
                   "invalidated_by": null}),
        );
        let del = event(
            4,
            "soft_delete_edge",
            json!({"v": 2, "tenant_id": T, "edge_id": "e2", "deleted_at": "2025-01-01T00:00:04Z"}),
        );
        let log = vec![
            add_edge_v2(1, "e", "depends_on"),
            add_edge_v2(2, "e2", "depends_on"),
            inv,
            del,
        ];
        let in_order = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        let early = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
        {
            let h = in_order.db_handle();
            GraphProjector::apply_batch(&h.lock(), T, 0, &log, GraphProjector::apply_event)
                .unwrap();
        }
        {
            let h = early.db_handle();
            let conn = h.lock();
            GraphProjector::apply_event(&conn, &log[2]).unwrap();
            GraphProjector::apply_event(&conn, &log[3]).unwrap();
            GraphProjector::apply_batch(&conn, T, 0, &log, GraphProjector::apply_event).unwrap();
        }
        let state = |s: &DuckDbGraphStore| -> Vec<(String, bool, bool)> {
            let h = s.db_handle();
            let conn = h.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT id, invalid_at IS NOT NULL, deleted_at IS NOT NULL \
                     FROM memory_edges ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(
            state(&in_order),
            vec![
                ("e".to_string(), true, false),
                ("e2".to_string(), false, true)
            ]
        );
        assert_eq!(state(&in_order), state(&early));
    }
}
