//! Graph storage abstractions for the memory graph (`memory_edges`/`memory_nodes`).
//!
//! This module owns the typed relation vocabulary ([`EdgeRelation`]), the
//! bi-temporal edge model ([`GraphEdge`], [`TemporalFilter`]) and the
//! [`GraphStore`] trait implemented by the DuckDB store.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, SubsecRound, Utc};
use mk_core::types::TenantContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Relations
// ---------------------------------------------------------------------------

/// Error returned by strict relation parsing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RelationError {
    /// The string is not a canonical name, an alias or a valid custom name.
    #[error("invalid relation '{0}': expected a canonical relation or ^[a-z][a-z0-9_]{{0,63}}$")]
    Invalid(String),
    /// A custom relation name collides with a canonical name or an alias.
    #[error("custom relation '{0}' collides with a canonical relation or alias")]
    ReservedName(String),
    /// The alias implies an endpoint swap, which a bare relation value cannot express.
    #[error("relation alias '{0}' swaps endpoints and is only accepted at the edge write boundary")]
    DirectionalAlias(String),
}

/// A validated integrator-defined relation name (`^[a-z][a-z0-9_]{0,63}$`)
/// that is neither a canonical name nor an alias.
///
/// ```
/// use storage::graph::CustomRelation;
/// assert!(CustomRelation::new("works_at").is_ok());
/// assert!(CustomRelation::new("supersedes").is_err());
/// assert!(CustomRelation::new("Bad-Name").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CustomRelation(String);

impl CustomRelation {
    /// Validate and wrap a custom relation name.
    ///
    /// # Errors
    /// [`RelationError::Invalid`] if the name does not match the pattern,
    /// [`RelationError::ReservedName`] if it is canonical or an alias.
    pub fn new(name: &str) -> Result<Self, RelationError> {
        if EdgeRelation::canonical_from_str(name).is_some() || ALIASES.contains(&name) {
            return Err(RelationError::ReservedName(name.to_string()));
        }
        if !is_valid_custom_name(name) {
            return Err(RelationError::Invalid(name.to_string()));
        }
        Ok(Self(name.to_string()))
    }

    /// The custom relation name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_valid_custom_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Input aliases accepted at the write boundary (never stored).
const ALIASES: [&str; 3] = ["contradicts", "generalizes", "relates_to"];

/// Typed edge relation. Storage, events and the digest only ever see the
/// canonical strings returned by [`EdgeRelation::as_str`].
///
/// ```
/// use storage::graph::EdgeRelation;
/// let p = EdgeRelation::parse("generalizes").unwrap();
/// assert_eq!(p.relation, EdgeRelation::Specializes);
/// assert!(p.swap_endpoints);
/// assert_eq!(EdgeRelation::parse("supersedes").unwrap().relation.as_str(), "supersedes");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum EdgeRelation {
    /// `related_to` (symmetric).
    RelatedTo,
    /// `references`.
    References,
    /// `depends_on`.
    DependsOn,
    /// `promotes_to`.
    PromotesTo,
    /// `supersedes`: source (newer) supersedes target (older).
    Supersedes,
    /// `specializes`: source is a special case of target.
    Specializes,
    /// `conflicts_with` (symmetric).
    ConflictsWith,
    /// `caused_by`: source was caused by target.
    CausedBy,
    /// A validated integrator-defined relation.
    Custom(CustomRelation),
}

/// Result of parsing a relation string at the write boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRelation {
    /// Canonical relation.
    pub relation: EdgeRelation,
    /// `true` when the input alias implies swapping source and target
    /// (`generalizes(A, B)` is stored as `specializes(B, A)`).
    pub swap_endpoints: bool,
    /// Original input when lenient parsing fell back to `related_to`.
    pub legacy: Option<String>,
}

impl EdgeRelation {
    /// The canonical relation names, in declaration order.
    pub const CANONICAL: [&'static str; 8] = [
        "related_to",
        "references",
        "depends_on",
        "promotes_to",
        "supersedes",
        "specializes",
        "conflicts_with",
        "caused_by",
    ];

    fn canonical_from_str(s: &str) -> Option<Self> {
        Some(match s {
            "related_to" => Self::RelatedTo,
            "references" => Self::References,
            "depends_on" => Self::DependsOn,
            "promotes_to" => Self::PromotesTo,
            "supersedes" => Self::Supersedes,
            "specializes" => Self::Specializes,
            "conflicts_with" => Self::ConflictsWith,
            "caused_by" => Self::CausedBy,
            _ => return None,
        })
    }

    fn alias_from_str(s: &str) -> Option<(Self, bool)> {
        match s {
            "contradicts" => Some((Self::ConflictsWith, false)),
            "generalizes" => Some((Self::Specializes, true)),
            "relates_to" => Some((Self::RelatedTo, false)),
            _ => None,
        }
    }

    /// Canonical string form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::RelatedTo => "related_to",
            Self::References => "references",
            Self::DependsOn => "depends_on",
            Self::PromotesTo => "promotes_to",
            Self::Supersedes => "supersedes",
            Self::Specializes => "specializes",
            Self::ConflictsWith => "conflicts_with",
            Self::CausedBy => "caused_by",
            Self::Custom(c) => c.as_str(),
        }
    }

    /// Strict parse: canonical names, aliases and valid custom names.
    ///
    /// # Errors
    /// [`RelationError::Invalid`] for anything else.
    pub fn parse(s: &str) -> Result<ParsedRelation, RelationError> {
        if let Some(relation) = Self::canonical_from_str(s) {
            return Ok(ParsedRelation {
                relation,
                swap_endpoints: false,
                legacy: None,
            });
        }
        if let Some((relation, swap_endpoints)) = Self::alias_from_str(s) {
            return Ok(ParsedRelation {
                relation,
                swap_endpoints,
                legacy: None,
            });
        }
        let custom = CustomRelation::new(s)?;
        Ok(ParsedRelation {
            relation: Self::Custom(custom),
            swap_endpoints: false,
            legacy: None,
        })
    }

    /// Lenient parse for pre-v2 data (migration, v1 event replay, v1 snapshots):
    /// lowercases, maps canonical names and aliases, and returns `RelatedTo`
    /// with `legacy = Some(original)` for anything else.
    #[must_use]
    pub fn parse_lenient(s: &str) -> ParsedRelation {
        let lowered = s.trim().to_ascii_lowercase();
        if let Some(relation) = Self::canonical_from_str(&lowered) {
            return ParsedRelation {
                relation,
                swap_endpoints: false,
                legacy: None,
            };
        }
        if let Some((relation, swap_endpoints)) = Self::alias_from_str(&lowered) {
            return ParsedRelation {
                relation,
                swap_endpoints,
                legacy: None,
            };
        }
        ParsedRelation {
            relation: Self::RelatedTo,
            swap_endpoints: false,
            legacy: Some(s.to_string()),
        }
    }

    /// Parse a v2 value strictly, falling back to [`Self::parse_lenient`].
    /// Returns the parsed relation and whether the fallback was used.
    #[must_use]
    pub fn parse_or_lenient(s: &str) -> (ParsedRelation, bool) {
        match Self::parse(s) {
            Ok(p) => (p, false),
            Err(_) => (Self::parse_lenient(s), true),
        }
    }

    /// `true` for `conflicts_with` and `related_to`.
    #[must_use]
    pub fn is_symmetric(&self) -> bool {
        matches!(self, Self::ConflictsWith | Self::RelatedTo)
    }

    /// Key used by relation weight tables: the canonical name, or `"custom"`.
    #[must_use]
    pub fn weight_key(&self) -> &str {
        match self {
            Self::Custom(_) => "custom",
            other => other.as_str(),
        }
    }
}

impl fmt::Display for EdgeRelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<EdgeRelation> for String {
    fn from(r: EdgeRelation) -> Self {
        r.as_str().to_string()
    }
}

impl TryFrom<String> for EdgeRelation {
    type Error = RelationError;

    /// Accepts canonical names, non-directional aliases and custom names.
    /// `generalizes` is rejected because a bare value cannot swap endpoints.
    fn try_from(s: String) -> Result<Self, Self::Error> {
        let parsed = Self::parse(&s)?;
        if parsed.swap_endpoints {
            return Err(RelationError::DirectionalAlias(s));
        }
        Ok(parsed.relation)
    }
}

impl std::str::FromStr for EdgeRelation {
    type Err = RelationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s.to_string())
    }
}

/// Deterministic edge id for linker-written edges (design D7):
/// `"e2:" + hex(sha256(tenant ‖ 0 ‖ src ‖ 0 ‖ dst ‖ 0 ‖ relation))[..32]`,
/// with endpoints sorted first for symmetric relations.
///
/// ```
/// use storage::graph::{EdgeRelation, deterministic_edge_id};
/// let a = deterministic_edge_id("t", "x", "y", &EdgeRelation::RelatedTo);
/// let b = deterministic_edge_id("t", "y", "x", &EdgeRelation::RelatedTo);
/// assert_eq!(a, b);
/// assert!(a.starts_with("e2:") && a.len() == 35);
/// ```
#[must_use]
pub fn deterministic_edge_id(
    tenant_id: &str,
    source_id: &str,
    target_id: &str,
    relation: &EdgeRelation,
) -> String {
    let (a, b) = if relation.is_symmetric() && target_id < source_id {
        (target_id, source_id)
    } else {
        (source_id, target_id)
    };
    let mut h = Sha256::new();
    h.update(tenant_id.as_bytes());
    h.update([0u8]);
    h.update(a.as_bytes());
    h.update([0u8]);
    h.update(b.as_bytes());
    h.update([0u8]);
    h.update(relation.as_str().as_bytes());
    let hex = hex::encode(h.finalize());
    format!("e2:{}", &hex[..32])
}

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

/// Earliest timestamp accepted by graph writes: `0001-01-01T00:00:00Z`.
/// Timestamps are inlined as `TIMESTAMP` literals (`%Y-%m-%d ...`) and
/// carried as RFC 3339 in events; both need a four-digit, non-negative year.
pub const MIN_GRAPH_TS_SECS: i64 = -62_135_596_800;
/// Latest timestamp accepted by graph writes: `9999-12-31T23:59:59.999999Z`.
pub const MAX_GRAPH_TS_SECS: i64 = 253_402_300_799;

/// `[MIN_GRAPH_TS_SECS, MAX_GRAPH_TS_SECS]` as timestamps.
#[must_use]
pub fn graph_ts_range() -> (DateTime<Utc>, DateTime<Utc>) {
    let min =
        DateTime::<Utc>::from_timestamp(MIN_GRAPH_TS_SECS, 0).unwrap_or(DateTime::<Utc>::MIN_UTC);
    let max = DateTime::<Utc>::from_timestamp(MAX_GRAPH_TS_SECS, 999_999_000)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    (min, max)
}

/// Reject a timestamp outside the range that storage, the event log and the
/// digest can represent (years 1 to 9999). Used at the write boundary.
///
/// # Errors
/// A message naming `field` when `ts` is out of range.
///
/// ```
/// use chrono::{TimeZone, Utc};
/// use storage::graph::validate_graph_ts;
/// assert!(validate_graph_ts("valid_from", Utc::now()).is_ok());
/// let far = Utc.with_ymd_and_hms(10_000, 1, 1, 0, 0, 0).unwrap();
/// assert!(validate_graph_ts("valid_from", far).is_err());
/// ```
pub fn validate_graph_ts(field: &str, ts: DateTime<Utc>) -> Result<(), String> {
    let (min, max) = graph_ts_range();
    if ts < min || ts > max {
        return Err(format!(
            "{field} {ts} is outside the supported range 0001-01-01..9999-12-31"
        ));
    }
    Ok(())
}

/// Clamp a read-side timestamp (an "as of" filter) into the supported range.
/// No stored row can lie outside it, so clamping does not change results.
#[must_use]
pub fn clamp_graph_ts(ts: DateTime<Utc>) -> DateTime<Utc> {
    let (min, max) = graph_ts_range();
    ts.clamp(min, max)
}

// ---------------------------------------------------------------------------
// Canonical JSON
// ---------------------------------------------------------------------------

/// Canonical JSON text for graph properties: object keys sorted (recursively,
/// independent of serde_json's `preserve_order` feature, which is enabled in
/// this workspace), integral floats within `±2^53` written as integers (a JSONB
/// round trip may turn `1.0` into `1`), other numbers in serde_json's
/// shortest round-trip form. Two semantically equal values yield identical
/// text, so stored properties and digests do not depend on key order or on
/// which pod decoded the event.
///
/// ```
/// use serde_json::json;
/// use storage::graph::canonical_json;
/// assert_eq!(
///     canonical_json(&json!({"b": 1, "a": {"y": 2.0, "x": [1.5]}})),
///     r#"{"a":{"x":[1.5],"y":2},"b":1}"#
/// );
/// ```
#[must_use]
pub fn canonical_json(value: &Value) -> String {
    canonicalize_json(value).to_string()
}

/// The canonical form of `value` (see [`canonical_json`]).
#[must_use]
pub fn canonicalize_json(value: &Value) -> Value {
    const MAX_EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::with_capacity(map.len());
            for k in keys {
                if let Some(v) = map.get(k) {
                    out.insert(k.clone(), canonicalize_json(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        Value::Number(n) if n.is_f64() => match n.as_f64() {
            Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() <= MAX_EXACT => {
                Value::Number(serde_json::Number::from(f as i64))
            }
            _ => value.clone(),
        },
        other => other.clone(),
    }
}

/// Truncate to the microsecond precision of DuckDB `TIMESTAMP`, so values
/// round-trip exactly through storage, events and the digest.
#[must_use]
pub fn truncate_ts(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.trunc_subsecs(6)
}

/// Current time truncated to microseconds.
#[must_use]
pub fn now_micros() -> DateTime<Utc> {
    truncate_ts(Utc::now())
}

/// Render a UTC timestamp as a DuckDB `TIMESTAMP` literal (naive UTC).
#[must_use]
pub fn format_sql_ts(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// Parse a `CAST(ts AS VARCHAR)` value (naive UTC) back into a UTC timestamp.
///
/// # Errors
/// Returns the chrono parse error for malformed input.
pub fn parse_sql_ts(s: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").map(|n| n.and_utc())
}

// ---------------------------------------------------------------------------
// Nodes, edges, filters
// ---------------------------------------------------------------------------

/// A node in the memory graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub label: String,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    /// Memory this node represents (design D6), if any.
    #[serde(default)]
    pub memory_id: Option<String>,
}

fn default_weight() -> f64 {
    1.0
}

/// A memory-graph edge with valid time (design D2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub id: String,
    pub source_id: String,
    pub target_id: String,
    pub relation: EdgeRelation,
    pub properties: serde_json::Value,
    pub tenant_id: String,
    /// Edge weight; finite and in `[0, 1e6]`. Default `1.0`.
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// When the relationship became true. `None` on add means the writer's now.
    #[serde(default)]
    pub valid_from: Option<DateTime<Utc>>,
    /// When the relationship stopped being true. Read-only: must be `None` on add.
    #[serde(default)]
    pub invalid_at: Option<DateTime<Utc>>,
}

/// Upper bound for [`GraphEdge::weight`].
pub const MAX_EDGE_WEIGHT: f64 = 1e6;

impl GraphEdge {
    /// Edge with empty properties, weight 1.0 and no explicit valid time.
    ///
    /// ```
    /// use storage::graph::{EdgeRelation, GraphEdge};
    /// let e = GraphEdge::new("e1", "a", "b", EdgeRelation::References, "t1");
    /// assert_eq!(e.weight, 1.0);
    /// assert!(e.valid_from.is_none() && e.invalid_at.is_none());
    /// ```
    pub fn new(
        id: impl Into<String>,
        source_id: impl Into<String>,
        target_id: impl Into<String>,
        relation: EdgeRelation,
        tenant_id: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            source_id: source_id.into(),
            target_id: target_id.into(),
            relation,
            properties: Value::Object(serde_json::Map::new()),
            tenant_id: tenant_id.into(),
            weight: 1.0,
            valid_from: None,
            invalid_at: None,
        }
    }

    /// Validate the write-time invariants (weight range, `invalid_at` unset).
    ///
    /// # Errors
    /// Returns a description of the first violated invariant.
    pub fn validate_for_add(&self) -> Result<(), String> {
        if !self.weight.is_finite() || !(0.0..=MAX_EDGE_WEIGHT).contains(&self.weight) {
            return Err(format!(
                "edge weight must be finite and in [0, {MAX_EDGE_WEIGHT}], got {}",
                self.weight
            ));
        }
        if self.invalid_at.is_some() {
            return Err("invalid_at must be None on add; use invalidate_edges".to_string());
        }
        if let Some(v) = self.valid_from {
            validate_graph_ts("valid_from", v)?;
        }
        Ok(())
    }
}

/// Bi-temporal visibility filter (design D2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemporalFilter {
    /// Valid-time instant: the edge must be valid at this time.
    pub valid_at: DateTime<Utc>,
    /// Transaction-time instant: the store must have known the edge at this time.
    pub known_at: DateTime<Utc>,
}

impl TemporalFilter {
    /// Currently valid and not deleted (`valid_at = known_at = now`).
    #[must_use]
    pub fn current() -> Self {
        let now = now_micros();
        Self {
            valid_at: now,
            known_at: now,
        }
    }

    /// Valid at `valid_at`, as currently known.
    #[must_use]
    pub fn as_of(valid_at: DateTime<Utc>) -> Self {
        Self {
            valid_at: truncate_ts(valid_at),
            known_at: now_micros(),
        }
    }

    /// The filter with both instants clamped into the supported range
    /// (years 1 to 9999). No stored row lies outside it, so the visible set
    /// is unchanged, and the SQL literals stay well-formed.
    #[must_use]
    pub fn clamped(&self) -> Self {
        Self {
            valid_at: clamp_graph_ts(self.valid_at),
            known_at: clamp_graph_ts(self.known_at),
        }
    }

    /// SQL predicate over edge alias `alias` plus its four bind values, in order.
    #[must_use]
    pub fn sql_predicate(&self, alias: &str) -> (String, [String; 4]) {
        let c = self.clamped();
        let v = format_sql_ts(c.valid_at);
        let k = format_sql_ts(c.known_at);
        (
            format!(
                "({a}.valid_from <= CAST(? AS TIMESTAMP) \
                 AND ({a}.invalid_at IS NULL OR {a}.invalid_at > CAST(? AS TIMESTAMP)) \
                 AND {a}.created_at <= CAST(? AS TIMESTAMP) \
                 AND ({a}.deleted_at IS NULL OR {a}.deleted_at > CAST(? AS TIMESTAMP)))",
                a = alias
            ),
            [v.clone(), v, k.clone(), k],
        )
    }

    /// [`Self::sql_predicate`] with the instants inlined as `TIMESTAMP '...'`
    /// literals (formatted from `DateTime`, so nothing user-supplied reaches
    /// the SQL text). DuckDB folds literals but re-casts bound strings per
    /// row, which dominates large scans such as subgraph loading.
    #[must_use]
    pub fn sql_predicate_inline(&self, alias: &str) -> String {
        let c = self.clamped();
        let v = format_sql_ts(c.valid_at);
        let k = format_sql_ts(c.known_at);
        format!(
            "({a}.valid_from <= TIMESTAMP '{v}' \
             AND ({a}.invalid_at IS NULL OR {a}.invalid_at > TIMESTAMP '{v}') \
             AND {a}.created_at <= TIMESTAMP '{k}' \
             AND ({a}.deleted_at IS NULL OR {a}.deleted_at > TIMESTAMP '{k}'))",
            a = alias
        )
    }

    /// Cheaper current-state predicate (one bind value: now). Equivalent to
    /// [`Self::sql_predicate`] with `valid_at = known_at = now` whenever no row
    /// has `created_at` or `deleted_at` in the future (writers stamp both with
    /// their own clock before the append).
    #[must_use]
    pub fn current_state_predicate(alias: &str) -> String {
        format!(
            "({a}.deleted_at IS NULL AND {a}.valid_from <= CAST(? AS TIMESTAMP) \
             AND ({a}.invalid_at IS NULL OR {a}.invalid_at > CAST(? AS TIMESTAMP)))",
            a = alias
        )
    }
}

/// Request to mark edges invalid (design D5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeInvalidation {
    /// 1..=500 edge ids.
    pub edge_ids: Vec<String>,
    pub invalid_at: DateTime<Utc>,
    pub invalidated_by: Option<String>,
}

/// Maximum ids per [`EdgeInvalidation`].
pub const MAX_INVALIDATION_IDS: usize = 500;

/// Bounds for [`GraphStore::load_subgraph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubgraphBounds {
    pub max_hops: u8,
    pub max_nodes: usize,
    pub max_edges: usize,
}

impl Default for SubgraphBounds {
    fn default() -> Self {
        Self {
            max_hops: 3,
            max_nodes: 5_000,
            max_edges: 50_000,
        }
    }
}

/// An edge in a [`Subgraph`], endpoints as dense node indices.
#[derive(Debug, Clone, PartialEq)]
pub struct SubgraphEdge {
    pub src: u32,
    pub dst: u32,
    pub relation: EdgeRelation,
    pub weight: f64,
}

/// Key of a memory node's memory layer in [`GraphNode::properties`].
pub const NODE_LAYER_KEY: &str = "layer";
/// Key of a memory node's owner ids in [`GraphNode::properties`]: an object
/// with the memory's stamped `user_id`, `agent_id`, `session_id`,
/// `project_id`, `team_id` and `org_id` (those it has).
pub const NODE_OWNER_KEY: &str = "owner";

/// `true` when `ctx` may see a graph node (design D5).
///
/// A node that represents a memory (`memory_id` set) is visible exactly
/// when that memory is: its `properties.layer` and `properties.owner` are
/// checked with [`mk_core::visibility::owner_visible`]. A memory node
/// without a layer is visible to no one but system jobs, one without owner
/// ids only in the Tenant layer (as for memories written before owner
/// stamping). Nodes that represent no memory carry no owner and are visible
/// tenant-wide. An edge is visible when both its endpoints are.
///
/// The owner ids travel in the node's `add_node` event, so every replica
/// applies the same rule to the same data.
#[must_use]
pub fn node_visible(ctx: &TenantContext, memory_id: Option<&str>, properties: &Value) -> bool {
    if memory_id.is_none() || ctx.scope.all_owners {
        return true;
    }
    let Some(layer) = properties
        .get(NODE_LAYER_KEY)
        .and_then(Value::as_str)
        .and_then(|l| l.parse::<mk_core::types::MemoryLayer>().ok())
    else {
        return false;
    };
    let owner = properties.get(NODE_OWNER_KEY);
    mk_core::visibility::owner_visible(layer, ctx, |key| {
        owner
            .and_then(|o| o.get(key))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    })
}

/// A bounded, tenant-scoped, temporally filtered subgraph.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Subgraph {
    /// Index = dense id; sorted lexicographically.
    pub node_ids: Vec<String>,
    /// Sorted by `(src, dst, relation)`.
    pub edges: Vec<SubgraphEdge>,
    /// `true` when a node or edge bound was hit.
    pub truncated: bool,
}

impl Subgraph {
    /// Dense index of `node_id`, if present.
    #[must_use]
    pub fn index_of(&self, node_id: &str) -> Option<u32> {
        self.node_ids
            .binary_search_by(|n| n.as_str().cmp(node_id))
            .ok()
            .and_then(|i| u32::try_from(i).ok())
    }
}

/// Returned by trait methods a backend does not implement.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("graph operation not supported by this backend: {0}")]
pub struct UnsupportedOperation(pub &'static str);

#[async_trait]
pub trait GraphStore: Send + Sync {
    type Error: From<UnsupportedOperation>;

    async fn add_node(&self, ctx: TenantContext, node: GraphNode) -> Result<(), Self::Error>;
    async fn add_edge(&self, ctx: TenantContext, edge: GraphEdge) -> Result<(), Self::Error>;
    /// Sets `invalid_at = min(existing, given)`. Idempotent. Unknown ids are
    /// ignored; returns the number of known edges the request matched.
    async fn invalidate_edges(
        &self,
        ctx: TenantContext,
        inv: EdgeInvalidation,
    ) -> Result<usize, Self::Error>;
    async fn get_neighbors(
        &self,
        ctx: TenantContext,
        node_id: &str,
        at: TemporalFilter,
    ) -> Result<Vec<(GraphEdge, GraphNode)>, Self::Error>;
    async fn find_path(
        &self,
        ctx: TenantContext,
        start_id: &str,
        end_id: &str,
        max_depth: usize,
        at: TemporalFilter,
    ) -> Result<Vec<GraphEdge>, Self::Error>;
    /// BFS-bounded, tenant-scoped, temporally filtered subgraph around `seeds`.
    async fn load_subgraph(
        &self,
        ctx: TenantContext,
        seeds: &[String],
        bounds: SubgraphBounds,
        at: TemporalFilter,
    ) -> Result<Subgraph, Self::Error>;
    async fn search_nodes(
        &self,
        ctx: TenantContext,
        query: &str,
        limit: usize,
    ) -> Result<Vec<GraphNode>, Self::Error>;
    async fn soft_delete_nodes_by_source_memory_id(
        &self,
        ctx: TenantContext,
        source_memory_id: &str,
    ) -> Result<usize, Self::Error>;

    /// Append a graph mutation event to the event log and return its seq.
    /// The default returns [`UnsupportedOperation`].
    async fn append_event(
        &self,
        _ctx: TenantContext,
        _kind: &str,
        _payload: Value,
    ) -> Result<i64, Self::Error> {
        Err(UnsupportedOperation("append_event").into())
    }

    /// Last applied event sequence for a tenant on this pod.
    /// The default returns [`UnsupportedOperation`].
    async fn last_applied_seq(&self, _ctx: TenantContext) -> Result<i64, Self::Error> {
        Err(UnsupportedOperation("last_applied_seq").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn canonical_round_trip() {
        for name in EdgeRelation::CANONICAL {
            let p = EdgeRelation::parse(name).expect("canonical parses");
            assert_eq!(p.relation.as_str(), name);
            assert!(!p.swap_endpoints);
            assert!(p.legacy.is_none());
            let json = serde_json::to_string(&p.relation).expect("ser");
            assert_eq!(json, format!("\"{name}\""));
            let back: EdgeRelation = serde_json::from_str(&json).expect("de");
            assert_eq!(back, p.relation);
        }
    }

    #[test]
    fn aliases_normalise() {
        let c = EdgeRelation::parse("contradicts").expect("alias");
        assert_eq!(c.relation, EdgeRelation::ConflictsWith);
        assert!(!c.swap_endpoints);
        let g = EdgeRelation::parse("generalizes").expect("alias");
        assert_eq!(g.relation, EdgeRelation::Specializes);
        assert!(g.swap_endpoints);
        let r = EdgeRelation::parse("relates_to").expect("alias");
        assert_eq!(r.relation, EdgeRelation::RelatedTo);
        // A bare value cannot carry the swap.
        assert_eq!(
            EdgeRelation::try_from("generalizes".to_string()),
            Err(RelationError::DirectionalAlias("generalizes".into()))
        );
        assert_eq!(
            EdgeRelation::try_from("contradicts".to_string()),
            Ok(EdgeRelation::ConflictsWith)
        );
    }

    #[test]
    fn invalid_custom_names_rejected() {
        for bad in [
            "",
            "Works_at",
            "1abc",
            "_x",
            "has-dash",
            "has space",
            "RELATED_TO",
            &"a".repeat(65),
        ] {
            assert!(EdgeRelation::parse(bad).is_err(), "{bad:?} should fail");
        }
        assert!(EdgeRelation::parse(&"a".repeat(64)).is_ok());
        let c = EdgeRelation::parse("works_at").expect("custom");
        assert!(matches!(c.relation, EdgeRelation::Custom(_)));
        assert_eq!(c.relation.weight_key(), "custom");
    }

    #[test]
    fn custom_names_colliding_with_canonical_or_alias_rejected() {
        for reserved in EdgeRelation::CANONICAL.iter().chain(ALIASES.iter()) {
            assert_eq!(
                CustomRelation::new(reserved),
                Err(RelationError::ReservedName((*reserved).to_string()))
            );
        }
    }

    #[test]
    fn lenient_parse() {
        let p = EdgeRelation::parse_lenient("RELATED_TO");
        assert_eq!(p.relation, EdgeRelation::RelatedTo);
        assert!(p.legacy.is_none());
        let p = EdgeRelation::parse_lenient("RELATES_TO");
        assert_eq!(p.relation, EdgeRelation::RelatedTo);
        assert!(p.legacy.is_none());
        let p = EdgeRelation::parse_lenient("has");
        assert_eq!(p.relation, EdgeRelation::RelatedTo);
        assert_eq!(p.legacy.as_deref(), Some("has"));
        let p = EdgeRelation::parse_lenient("Generalizes");
        assert_eq!(p.relation, EdgeRelation::Specializes);
        assert!(p.swap_endpoints);
        let (p, fell_back) = EdgeRelation::parse_or_lenient("works_at");
        assert!(!fell_back);
        assert_eq!(p.relation.as_str(), "works_at");
        let (p, fell_back) = EdgeRelation::parse_or_lenient("Bad Relation");
        assert!(fell_back);
        assert_eq!(p.legacy.as_deref(), Some("Bad Relation"));
    }

    #[test]
    fn symmetry() {
        assert!(EdgeRelation::RelatedTo.is_symmetric());
        assert!(EdgeRelation::ConflictsWith.is_symmetric());
        assert!(!EdgeRelation::Supersedes.is_symmetric());
        assert!(
            !EdgeRelation::parse("works_at")
                .expect("c")
                .relation
                .is_symmetric()
        );
    }

    #[test]
    fn deterministic_id_stable_sorted_and_tenant_scoped() {
        let s = EdgeRelation::Supersedes;
        let a = deterministic_edge_id("t1", "new", "old", &s);
        assert_eq!(a, deterministic_edge_id("t1", "new", "old", &s));
        assert!(a.starts_with("e2:"));
        assert_eq!(a.len(), 3 + 32);
        // Directed: order matters.
        assert_ne!(a, deterministic_edge_id("t1", "old", "new", &s));
        // Symmetric: endpoints sorted.
        let c = EdgeRelation::ConflictsWith;
        assert_eq!(
            deterministic_edge_id("t1", "x", "y", &c),
            deterministic_edge_id("t1", "y", "x", &c)
        );
        // Tenant separation and relation separation.
        assert_ne!(a, deterministic_edge_id("t2", "new", "old", &s));
        assert_ne!(
            deterministic_edge_id("t1", "x", "y", &c),
            deterministic_edge_id("t1", "x", "y", &EdgeRelation::RelatedTo)
        );
        // Separator prevents concatenation collisions.
        assert_ne!(
            deterministic_edge_id("t1", "ab", "c", &s),
            deterministic_edge_id("t1", "a", "bc", &s)
        );
    }

    #[test]
    fn graph_edge_defaults_and_validation() {
        let mut e = GraphEdge::new("e", "a", "b", EdgeRelation::References, "t");
        assert!(e.validate_for_add().is_ok());
        e.weight = f64::NAN;
        assert!(e.validate_for_add().is_err());
        e.weight = -0.1;
        assert!(e.validate_for_add().is_err());
        e.weight = 2e6;
        assert!(e.validate_for_add().is_err());
        e.weight = 0.5;
        e.invalid_at = Some(Utc::now());
        assert!(e.validate_for_add().is_err());
        // Old JSON without the new fields still deserialises.
        let old = serde_json::json!({
            "id": "e", "source_id": "a", "target_id": "b", "relation": "references",
            "properties": {}, "tenant_id": "t"
        });
        let e: GraphEdge = serde_json::from_value(old).expect("old json");
        assert_eq!(e.weight, 1.0);
    }

    #[test]
    fn sql_ts_round_trip() {
        let ts = now_micros();
        assert_eq!(parse_sql_ts(&format_sql_ts(ts)).expect("parse"), ts);
        assert!(parse_sql_ts("2025-01-02 03:04:05").is_ok());
    }

    fn any_relation() -> impl Strategy<Value = EdgeRelation> {
        prop_oneof![
            (0usize..8).prop_map(|i| EdgeRelation::parse(EdgeRelation::CANONICAL[i])
                .map(|p| p.relation)
                .unwrap_or(EdgeRelation::RelatedTo)),
            "[a-z][a-z0-9_]{0,63}".prop_filter_map("reserved", |s| CustomRelation::new(&s)
                .ok()
                .map(EdgeRelation::Custom)),
        ]
    }

    proptest! {
        #[test]
        fn parse_to_string_round_trips(r in any_relation()) {
            let parsed = EdgeRelation::parse(&r.to_string()).expect("round trip parses");
            prop_assert_eq!(parsed.relation, r);
            prop_assert!(!parsed.swap_endpoints);
        }
    }
}
