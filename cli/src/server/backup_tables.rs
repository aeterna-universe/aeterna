//! The relational tables and the vector memories carried in a backup
//! archive, and how each is exported and imported.
//!
//! Every relational table is exported whole (`row_to_json`, so the owner
//! columns of `memory_entries` and any column added later travel with the
//! row) and imported through `json_populate_record`, which reads the
//! archived row with the target table's own column types. An import never
//! writes into another tenant:
//!
//! - the tenant of every row is the importing tenant (a PlatformAdmin
//!   restoring a full-instance archive keeps the archived tenants);
//! - a key already stored for another tenant is reported as a conflict and
//!   left alone (and the upsert itself only updates rows of the same
//!   tenant, so a row taken over concurrently is not overwritten either);
//! - references to units (a unit's parent, a policy's unit, a role's
//!   scope) must name units of the same tenant;
//! - role assignments cannot grant `PlatformAdmin` unless a PlatformAdmin
//!   imports them;
//! - an archive this server did not sign (see
//!   [`aeterna_backup::manifest::BackupManifest::signature`]) is treated as
//!   made by the importer: it may write shared-layer memories (Tenant, Org,
//!   Team, Project) of units of the importing tenant, but no private-layer
//!   memory (User, Agent, Session) and no audit event, unless a
//!   PlatformAdmin imports it. A TenantAdmin could otherwise plant text in
//!   a user's private memory that the user's agent takes for its own.
//!
//! Each row is written in its own transaction: a row the target refuses
//! (e.g. a role of a user the instance does not know) is reported as a
//! `failed` conflict and the import goes on.

use std::collections::HashSet;
use std::sync::Arc;

use aeterna_backup::archive::{ArchiveReader, ArchiveWriter};
use memory::manager::MemoryManager;
use mk_core::types::{
    MemoryEntry, MemoryLayer, MemoryScope, RestoreMode, RestoreOutcome, TenantContext, TenantId,
    UserId,
};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};

use super::backup_api::{EntityCountsResponse, ImportConflict};

/// Where a table's rows get their tenant from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantOf {
    /// The row's own `tenant_id` column.
    Column,
    /// The tenant of the organizational unit named by `unit_id`.
    Unit,
}

/// A relational table carried in an archive.
#[derive(Debug)]
pub(crate) struct TableSpec {
    /// NDJSON file of the archive.
    pub file: &'static str,
    pub table: &'static str,
    /// Entity type reported in import conflicts.
    pub entity: &'static str,
    /// Primary key columns.
    pub keys: &'static [&'static str],
    pub tenant: TenantOf,
    /// Column compared by a merge import (newer wins); without one, merge
    /// keeps the stored row.
    pub updated_at: Option<&'static str>,
    /// Incremental export condition on `t` with the epoch seconds in `$2`.
    pub since: Option<&'static str>,
    /// Condition on the archived row `r` (and the importing tenant `$2`)
    /// that its references stay inside the tenant.
    pub references: Option<&'static str>,
}

/// Units a role may be scoped to inside tenant `$2`: the tenant itself,
/// the instance scope (PlatformAdmin imports only, see
/// [`role_grants_platform_admin`]) or one of the tenant's units.
const ROLE_SCOPE_IN_TENANT: &str = "(r.unit_id = $2 OR r.unit_id = '__root__' \
     OR EXISTS (SELECT 1 FROM organizational_units o WHERE o.id = r.unit_id AND o.tenant_id::text = $2))";

pub(crate) const MEMORY_ENTRIES: TableSpec = TableSpec {
    file: "memories.ndjson",
    table: "memory_entries",
    entity: "memory",
    keys: &["tenant_id", "id"],
    tenant: TenantOf::Column,
    updated_at: Some("updated_at"),
    since: Some("t.updated_at >= $2"),
    references: None,
};

pub(crate) const KNOWLEDGE_ITEMS: TableSpec = TableSpec {
    file: "knowledge.ndjson",
    table: "knowledge_items",
    entity: "knowledge",
    keys: &["id"],
    tenant: TenantOf::Column,
    updated_at: Some("updated_at"),
    since: Some("t.updated_at >= $2"),
    references: None,
};

pub(crate) const ORG_UNITS: TableSpec = TableSpec {
    file: "org_units.ndjson",
    table: "organizational_units",
    entity: "org_unit",
    keys: &["id"],
    tenant: TenantOf::Column,
    updated_at: Some("updated_at"),
    since: None,
    references: Some(
        "(r.parent_id IS NULL OR EXISTS (SELECT 1 FROM organizational_units o \
         WHERE o.id = r.parent_id AND o.tenant_id::text = $2))",
    ),
};

pub(crate) const UNIT_POLICIES: TableSpec = TableSpec {
    file: "policies.ndjson",
    table: "unit_policies",
    entity: "policy",
    keys: &["id"],
    tenant: TenantOf::Unit,
    updated_at: Some("updated_at"),
    since: None,
    references: Some(
        "(r.unit_id = $2 OR EXISTS (SELECT 1 FROM organizational_units o \
         WHERE o.id = r.unit_id AND o.tenant_id::text = $2))",
    ),
};

pub(crate) const USER_ROLES: TableSpec = TableSpec {
    file: "role_assignments.ndjson",
    table: "user_roles",
    entity: "role_assignment",
    keys: &["user_id", "tenant_id", "unit_id", "role"],
    tenant: TenantOf::Column,
    updated_at: None,
    since: None,
    references: Some(ROLE_SCOPE_IN_TENANT),
};

pub(crate) const GOVERNANCE_EVENTS: TableSpec = TableSpec {
    file: "governance_events.ndjson",
    table: "governance_events",
    entity: "governance_event",
    keys: &["id"],
    tenant: TenantOf::Column,
    updated_at: None,
    since: Some("t.created_at >= to_timestamp($2::bigint)"),
    references: None,
};

/// Every relational table, in import order (units before the policies and
/// roles that name them).
pub(crate) const TABLES: [&TableSpec; 6] = [
    &MEMORY_ENTRIES,
    &KNOWLEDGE_ITEMS,
    &ORG_UNITS,
    &UNIT_POLICIES,
    &USER_ROLES,
    &GOVERNANCE_EVENTS,
];

/// NDJSON file of the vector-store memories.
pub(crate) const VECTOR_MEMORIES_FILE: &str = "vector_memories.ndjson";

/// The counter of `counts` that `spec`'s rows add to.
pub(crate) fn count_of<'a>(counts: &'a mut EntityCountsResponse, spec: &TableSpec) -> &'a mut u64 {
    match spec.table {
        "memory_entries" => &mut counts.memories,
        "knowledge_items" => &mut counts.knowledge_items,
        "organizational_units" => &mut counts.org_units,
        "unit_policies" => &mut counts.policies,
        "user_roles" => &mut counts.role_assignments,
        _ => &mut counts.governance_events,
    }
}

/// The tenant of `t.unit_id`: the unit's tenant, or the tenant itself for
/// a tenant-level row (`unit_id` = the tenant id).
const UNIT_TENANT_OF_T: &str = "COALESCE((SELECT o.tenant_id::text FROM organizational_units o \
     WHERE o.id = t.unit_id), (SELECT tn.id::text FROM tenants tn WHERE tn.id::text = t.unit_id))";

fn quoted(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// The rows of `spec` of `tenant` (every tenant when `None`), changed since
/// `since` (epoch seconds) when the table supports it, oldest first.
async fn table_rows(
    pool: &PgPool,
    spec: &TableSpec,
    tenant: Option<&str>,
    since: Option<i64>,
) -> Result<Vec<Value>, sqlx::Error> {
    let tenant_expr = match spec.tenant {
        TenantOf::Column => "t.tenant_id::text".to_string(),
        TenantOf::Unit => UNIT_TENANT_OF_T.to_string(),
    };
    let since_clause = match (spec.since, since) {
        (Some(cond), Some(_)) => format!(" AND {cond}"),
        // `$2` is bound either way; this keeps its type known.
        _ => " AND ($2::bigint IS NULL OR $2::bigint IS NOT NULL)".to_string(),
    };
    let sql = format!(
        "SELECT row_to_json(t)::jsonb FROM {table} t \
         WHERE ($1::text IS NULL OR {tenant_expr} = $1){since_clause} \
         ORDER BY t.created_at",
        table = quoted(spec.table),
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(tenant)
        .bind(since)
        .fetch_all(pool)
        .await
}

/// Write the rows of `spec` of `tenant` (all tenants when `None`) to the
/// archive; returns how many.
///
/// # Errors
/// A query or archive write failure (never a silently empty file).
pub(crate) async fn export_table(
    writer: &mut ArchiveWriter,
    pool: &PgPool,
    spec: &TableSpec,
    tenant: Option<&str>,
    since: Option<i64>,
) -> anyhow::Result<u64> {
    let rows = table_rows(pool, spec, tenant, since).await?;
    if !rows.is_empty() {
        let mut ndjson = writer.create_ndjson_writer(spec.file)?;
        for row in &rows {
            ndjson.write_record(row)?;
        }
        ndjson.finish()?;
    }
    tracing::info!(table = spec.table, count = rows.len(), "Exported table");
    Ok(rows.len() as u64)
}

/// The tenant ids whose vector memories a full-instance export carries.
async fn all_tenant_ids(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id::text FROM tenants ORDER BY created_at")
        .fetch_all(pool)
        .await
}

/// A context that reads every owner's memories of `tenant` (it cannot
/// write).
fn all_owners_ctx(tenant: &str) -> anyhow::Result<TenantContext> {
    let tenant = TenantId::new(tenant.to_string())
        .ok_or_else(|| anyhow::anyhow!("invalid tenant id {tenant:?}"))?;
    let user = UserId::new("system:backup".to_string())
        .ok_or_else(|| anyhow::anyhow!("invalid backup user id"))?;
    let mut ctx = TenantContext::new(tenant, user);
    ctx.scope = MemoryScope::all_owners();
    Ok(ctx)
}

/// Layers whose memories an export lists (those without a provider are
/// skipped).
const VECTOR_LAYERS: [MemoryLayer; 7] = [
    MemoryLayer::Agent,
    MemoryLayer::Session,
    MemoryLayer::User,
    MemoryLayer::Project,
    MemoryLayer::Team,
    MemoryLayer::Org,
    MemoryLayer::Tenant,
];

/// Page size of the vector-store listing.
const VECTOR_PAGE: usize = 256;

/// Write the vector-store memories of `tenant` (every tenant when `None`)
/// of every layer with a provider, with their owner stamps and embeddings;
/// returns how many.
///
/// # Errors
/// A provider, query or archive write failure.
pub(crate) async fn export_vector_memories(
    writer: &mut ArchiveWriter,
    pool: &PgPool,
    memory: &MemoryManager,
    tenant: Option<&str>,
) -> anyhow::Result<u64> {
    let tenants = match tenant {
        Some(t) => vec![t.to_string()],
        None => all_tenant_ids(pool).await?,
    };
    let mut ndjson = None;
    let mut count = 0u64;
    for tenant in &tenants {
        let ctx = all_owners_ctx(tenant)?;
        for layer in VECTOR_LAYERS {
            if !memory.has_provider(layer).await {
                continue;
            }
            let mut cursor = None;
            loop {
                let (entries, next) = memory
                    .list_page_from_layer(ctx.clone(), layer, VECTOR_PAGE, cursor)
                    .await
                    .map_err(|e| anyhow::anyhow!("listing {layer:?} memories: {e}"))?;
                for mut entry in entries {
                    entry.metadata.remove("score");
                    if ndjson.is_none() {
                        ndjson = Some(writer.create_ndjson_writer(VECTOR_MEMORIES_FILE)?);
                    }
                    if let Some(w) = ndjson.as_mut() {
                        w.write_record(&entry)?;
                    }
                    count += 1;
                }
                match next {
                    Some(c) if !c.is_empty() => cursor = Some(c),
                    _ => break,
                }
            }
        }
    }
    if let Some(w) = ndjson {
        w.finish()?;
    }
    tracing::info!(count, "Exported vector memories");
    Ok(count)
}

/// Who an import writes for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImportTarget<'a> {
    /// The importing tenant: every row is written for it, unless
    /// `keep_archived_tenants`.
    pub tenant: &'a str,
    /// A PlatformAdmin restoring a full-instance archive: rows keep the
    /// tenant they were exported from.
    pub keep_archived_tenants: bool,
    /// Whether role assignments may grant PlatformAdmin (and, for an
    /// unsigned archive, whether private records are imported anyway).
    pub platform_admin: bool,
    /// The archive carries a valid signature of this server's key.
    pub signed: bool,
    /// The tenant a tenant-scope archive was exported from: tenant-level
    /// policies attached to it move to the importing tenant.
    pub archived_tenant: Option<&'a str>,
    /// The subjects erased (GDPR) since: their records are not restored,
    /// and their ids in other records become their pseudonyms.
    pub tombstones: Option<&'a storage::gdpr::ErasureTombstones>,
}

impl ImportTarget<'_> {
    /// Whether records the importer could have made up are limited to the
    /// shared layers.
    fn untrusted(&self) -> bool {
        !self.signed && !self.platform_admin
    }
}

/// Why an unsigned archive's private-layer record is skipped.
const UNSIGNED_PRIVATE: &str =
    "a private-layer record needs an archive this server signed (or a PlatformAdmin import)";

/// Whether `layer` (a stored or archived layer name) is private to a user,
/// agent or session.
fn is_private_layer(layer: &str) -> bool {
    matches!(
        layer.to_ascii_lowercase().as_str(),
        "user" | "agent" | "session"
    )
}

/// The first unit stamp (`project_id`, `team_id`, `org_id`) among `stamps`
/// that is not a unit of `tenant`.
async fn foreign_unit_stamp(
    pool: &PgPool,
    tenant: &str,
    stamps: [Option<&str>; 3],
) -> Result<Option<String>, sqlx::Error> {
    for unit in stamps.into_iter().flatten() {
        if unit_tenant(pool, unit).await?.as_deref() != Some(tenant) {
            return Ok(Some(unit.to_string()));
        }
    }
    Ok(None)
}

/// Conflicts reported per table (or for the vector memories); past it only
/// the number of further conflicts is reported, so a crafted archive cannot
/// grow the job record without bound.
pub(crate) const MAX_REPORTED_CONFLICTS: usize = 1000;

/// Conflicts of one table, capped at [`MAX_REPORTED_CONFLICTS`].
struct ConflictList {
    entity: String,
    kept: Vec<ImportConflict>,
    dropped: u64,
}

impl ConflictList {
    fn new(entity: &str) -> Self {
        Self {
            entity: entity.to_string(),
            kept: Vec::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, conflict: ImportConflict) {
        if self.kept.len() < MAX_REPORTED_CONFLICTS {
            self.kept.push(conflict);
        } else {
            self.dropped += 1;
        }
    }

    fn len(&self) -> u64 {
        self.kept.len() as u64 + self.dropped
    }

    fn into_vec(mut self) -> Vec<ImportConflict> {
        if self.dropped > 0 {
            self.kept.push(ImportConflict {
                entity_type: self.entity,
                entity_id: String::new(),
                reason: format!("{} further conflicts not listed", self.dropped),
                resolution: "truncated".to_string(),
            });
        }
        self.kept
    }
}

/// What erased subjects mean for an archived record of `tenant`: `Err`
/// with the reason when the record is the subject's own (dropped), else
/// the record with every value naming an erased subject replaced by the
/// subject's pseudonym.
fn apply_tombstones(
    tombstones: &storage::gdpr::ErasureTombstones,
    tenant: &str,
    owner: Option<&str>,
    record: &mut Value,
) -> Result<(), String> {
    if tombstones.is_empty() {
        return Ok(());
    }
    if owner.is_some_and(|o| tombstones.pseudonym_if_erased(tenant, o).is_some()) {
        return Err("the record's subject was erased (data-subject request)".to_string());
    }
    fn walk(t: &storage::gdpr::ErasureTombstones, tenant: &str, v: &mut Value) {
        match v {
            Value::String(s) => {
                if let Some(p) = t.pseudonym_if_erased(tenant, s) {
                    *s = p;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|i| walk(t, tenant, i)),
            Value::Object(map) => map.values_mut().for_each(|i| walk(t, tenant, i)),
            _ => {}
        }
    }
    walk(tombstones, tenant, record);
    Ok(())
}

/// Validate and normalise an archived role assignment of `tenant` through
/// the same rules as a grant ([`mk_core::authz::Caller::authorize_grant`],
/// with the importer acting as the tenant's TenantAdmin, or PlatformAdmin):
/// a known role, TenantAdmin only on the tenant itself, PlatformAdmin only
/// in the instance scope and only by a PlatformAdmin, a unit of the tenant.
/// The stored role is the canonical lower-case name (what a grant writes).
async fn normalise_role_row(
    pool: &PgPool,
    tenant: &str,
    platform_admin: bool,
    row: &mut Value,
) -> Result<(), String> {
    let role_text = row["role"].as_str().unwrap_or_default().to_string();
    let unit = row["unit_id"].as_str().unwrap_or_default().to_string();
    let role = mk_core::types::RoleIdentifier::from_str_flexible(&role_text);
    if !matches!(role, mk_core::types::RoleIdentifier::Known(_)) {
        return Err(format!("unknown role '{role_text}'"));
    }
    let importer = mk_core::authz::Caller::from_parts(
        "system:archive-import",
        tenant,
        platform_admin,
        vec![(tenant.to_string(), mk_core::types::Role::TenantAdmin.into())],
    );
    let store = storage::postgres::PostgresBackend::from_pool(pool.clone());
    importer
        .authorize_grant(&store, &unit, &role)
        .await
        .map_err(|e| format!("the role assignment is not valid here: {e}"))?;
    if let Some(obj) = row.as_object_mut() {
        obj.insert(
            "role".to_string(),
            Value::String(role.to_string().to_lowercase()),
        );
    }
    Ok(())
}

/// What importing one row did.
#[derive(Debug, Clone)]
pub(crate) enum RowOutcome {
    Written,
    Conflict(ImportConflict),
}

fn conflict(
    spec: &TableSpec,
    id: String,
    reason: impl Into<String>,
    resolution: &str,
) -> RowOutcome {
    RowOutcome::Conflict(ImportConflict {
        entity_type: spec.entity.to_string(),
        entity_id: id,
        reason: reason.into(),
        resolution: resolution.to_string(),
    })
}

/// The row's key as `a/b/c`, for reports.
fn key_label(spec: &TableSpec, row: &Value) -> String {
    spec.keys
        .iter()
        .map(|k| match &row[*k] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether role row `row` grants PlatformAdmin.
fn role_grants_platform_admin(row: &Value) -> bool {
    let role = row["role"].as_str().unwrap_or_default();
    let unit = row["unit_id"].as_str().unwrap_or_default();
    role.replace(['_', '-'], "")
        .eq_ignore_ascii_case("platformadmin")
        || unit == mk_core::types::INSTANCE_SCOPE_TENANT_ID
}

/// The columns of `table` that an import may write.
async fn writable_columns(pool: &PgPool, table: &str) -> Result<HashSet<String>, sqlx::Error> {
    let cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = $1 AND is_generated = 'NEVER'",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;
    Ok(cols.into_iter().collect())
}

/// Import one archived row of `spec` (see the module docs).
async fn import_row(
    pool: &PgPool,
    spec: &TableSpec,
    columns: &HashSet<String>,
    mut row: Value,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> RowOutcome {
    let Some(obj) = row.as_object_mut() else {
        return conflict(
            spec,
            String::new(),
            "archived row is not an object",
            "failed",
        );
    };
    if spec.tenant == TenantOf::Column && !target.keep_archived_tenants {
        obj.insert(
            "tenant_id".to_string(),
            Value::String(target.tenant.to_string()),
        );
    }
    // A tenant-level policy or role of the archived tenant belongs to the
    // importing tenant.
    if (spec.table == UNIT_POLICIES.table || spec.table == USER_ROLES.table)
        && !target.keep_archived_tenants
        && target.archived_tenant.is_some()
        && obj.get("unit_id").and_then(Value::as_str) == target.archived_tenant
    {
        obj.insert(
            "unit_id".to_string(),
            Value::String(target.tenant.to_string()),
        );
    }
    let id = key_label(spec, &row);
    if target.untrusted() {
        if spec.table == GOVERNANCE_EVENTS.table {
            return conflict(
                spec,
                id,
                "audit events need an archive this server signed (or a PlatformAdmin import)",
                "skipped",
            );
        }
        if spec.table == MEMORY_ENTRIES.table {
            if is_private_layer(row["memory_layer"].as_str().unwrap_or("user")) {
                return conflict(spec, id, UNSIGNED_PRIVATE, "skipped");
            }
            let stamps = [
                row["project_id"].as_str(),
                row["team_id"].as_str(),
                row["org_id"].as_str(),
            ];
            match foreign_unit_stamp(pool, target.tenant, stamps).await {
                Ok(None) => {}
                Ok(Some(unit)) => {
                    return conflict(
                        spec,
                        id,
                        format!("unit {unit} is not a unit of the importing tenant"),
                        "skipped",
                    );
                }
                Err(e) => return conflict(spec, id, e.to_string(), "failed"),
            }
        }
    }
    // The tenant the row is written for.
    let row_tenant = match spec.tenant {
        TenantOf::Column => row["tenant_id"].as_str().unwrap_or_default().to_string(),
        TenantOf::Unit if target.keep_archived_tenants => {
            match unit_tenant(pool, row["unit_id"].as_str().unwrap_or_default()).await {
                Ok(Some(t)) => t,
                Ok(None) => {
                    return conflict(spec, id, "the policy's unit does not exist", "failed");
                }
                Err(e) => return conflict(spec, id, e.to_string(), "failed"),
            }
        }
        TenantOf::Unit => target.tenant.to_string(),
    };
    if spec.table == USER_ROLES.table && !target.platform_admin && role_grants_platform_admin(&row)
    {
        return conflict(
            spec,
            id,
            "only a PlatformAdmin may import a PlatformAdmin assignment",
            "skipped",
        );
    }
    if let Some(tombstones) = target.tombstones {
        let owner = if spec.table == MEMORY_ENTRIES.table || spec.table == USER_ROLES.table {
            row["user_id"].as_str().map(str::to_string)
        } else {
            None
        };
        if let Err(reason) = apply_tombstones(tombstones, &row_tenant, owner.as_deref(), &mut row) {
            return conflict(spec, id, reason, "skipped");
        }
    }
    if spec.table == USER_ROLES.table {
        if let Err(reason) =
            normalise_role_row(pool, &row_tenant, target.platform_admin, &mut row).await
        {
            return conflict(spec, id, reason, "skipped");
        }
    }
    match write_row(pool, spec, columns, &row, &row_tenant, mode, dry_run).await {
        Ok(outcome) => match outcome {
            Ok(()) => RowOutcome::Written,
            Err((reason, resolution)) => conflict(spec, id, reason, resolution),
        },
        Err(e) => conflict(spec, id, e.to_string(), "failed"),
    }
}

/// The tenant of `unit` (a unit, or a tenant id for a tenant-level row).
async fn unit_tenant(pool: &PgPool, unit: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT tenant_id::text FROM organizational_units WHERE id = $1 \
         UNION ALL SELECT id::text FROM tenants WHERE id::text = $1 LIMIT 1",
    )
    .bind(unit)
    .fetch_optional(pool)
    .await
}

/// `Ok(Ok(()))` when the row was (or, dry run, would be) written,
/// `Ok(Err((reason, resolution)))` when it was not.
async fn write_row(
    pool: &PgPool,
    spec: &TableSpec,
    columns: &HashSet<String>,
    row: &Value,
    row_tenant: &str,
    mode: RestoreMode,
    dry_run: bool,
) -> Result<Result<(), (String, &'static str)>, sqlx::Error> {
    let table = quoted(spec.table);
    let key_match = spec
        .keys
        .iter()
        .map(|k| format!("t.{c} = r.{c}", c = quoted(k)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let stored_tenant_expr = match spec.tenant {
        TenantOf::Column => "t.tenant_id::text".to_string(),
        TenantOf::Unit => UNIT_TENANT_OF_T.to_string(),
    };
    let newer_expr = spec.updated_at.map_or_else(
        || "FALSE".to_string(),
        |c| format!("(r.{c} > t.{c})", c = quoted(c)),
    );

    let mut tx = pool.begin().await?;
    // Tables under row-level security see the importing tenant.
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(row_tenant)
        .execute(&mut *tx)
        .await?;

    if let Some(cond) = spec.references {
        let sql = format!("SELECT {cond} FROM json_populate_record(NULL::{table}, $1::json) r");
        let inside: bool = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(row)
            .bind(row_tenant)
            .fetch_one(&mut *tx)
            .await?;
        if !inside {
            return Ok(Err((
                "the row refers to a unit outside the importing tenant".to_string(),
                "skipped",
            )));
        }
    }

    // The archived columns this table has, in a stable order.
    let mut cols: Vec<&str> = row
        .as_object()
        .map(|o| {
            o.keys()
                .map(String::as_str)
                .filter(|k| columns.contains(*k))
                .collect()
        })
        .unwrap_or_default();
    cols.sort_unstable();
    // Whether the stored row already holds exactly the archived values
    // (e.g. written by an earlier run of this same import, resumed on
    // another replica): then there is nothing to restore and nothing to
    // report.
    let identical_expr = if cols.is_empty() {
        "FALSE".to_string()
    } else {
        cols.iter()
            .map(|c| format!("t.{q} IS NOT DISTINCT FROM r.{q}", q = quoted(c)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let sql = format!(
        "SELECT {stored_tenant_expr}, {newer_expr}, {identical_expr} FROM {table} t, \
         json_populate_record(NULL::{table}, $1::json) r WHERE {key_match} FOR UPDATE OF t"
    );
    let stored: Option<(Option<String>, bool, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(row)
        .fetch_optional(&mut *tx)
        .await?;
    let existed = stored.is_some();
    if let Some((stored_tenant, newer, identical)) = stored {
        if stored_tenant.as_deref() != Some(row_tenant) {
            return Ok(Err((
                "the id belongs to another tenant".to_string(),
                "skipped",
            )));
        }
        if identical {
            return Ok(Ok(()));
        }
        match mode {
            RestoreMode::SkipExisting => {
                return Ok(Err(("the row already exists".to_string(), "skipped")));
            }
            RestoreMode::Merge if !newer => {
                return Ok(Err((
                    "the stored row is at least as recent".to_string(),
                    "kept_newer",
                )));
            }
            RestoreMode::Merge | RestoreMode::Replace => {}
        }
    }
    if dry_run {
        return Ok(Ok(()));
    }

    let col_list = cols
        .iter()
        .map(|c| quoted(c))
        .collect::<Vec<_>>()
        .join(", ");
    let updates = cols
        .iter()
        .filter(|c| !spec.keys.contains(c))
        .map(|c| format!("{q} = EXCLUDED.{q}", q = quoted(c)))
        .collect::<Vec<_>>();
    let conflict_keys = spec
        .keys
        .iter()
        .map(|k| quoted(k))
        .collect::<Vec<_>>()
        .join(", ");
    let on_conflict = if updates.is_empty() {
        "DO NOTHING".to_string()
    } else {
        // Never update a row of another tenant, even one inserted after
        // the check above.
        let guard = match spec.tenant {
            TenantOf::Column => {
                format!(" WHERE {table}.tenant_id::text = EXCLUDED.tenant_id::text")
            }
            TenantOf::Unit => String::new(),
        };
        format!("DO UPDATE SET {}{guard}", updates.join(", "))
    };
    let sql = format!(
        "INSERT INTO {table} ({col_list}) SELECT {col_list} FROM \
         json_populate_record(NULL::{table}, $1::json) ON CONFLICT ({conflict_keys}) {on_conflict}"
    );
    let written = sqlx::query(AssertSqlSafe(sql))
        .bind(row)
        .execute(&mut *tx)
        .await?;
    if written.rows_affected() == 0 && !existed {
        return Ok(Err((
            "the id belongs to another tenant".to_string(),
            "skipped",
        )));
    }
    tx.commit().await?;
    Ok(Ok(()))
}

/// Import the rows of `spec` from `reader`; returns how many were (or,
/// dry run, would be) written and the conflicts.
///
/// # Errors
/// The table's columns cannot be read. Rows the target refuses are
/// conflicts, not errors.
pub(crate) async fn import_table(
    reader: &Arc<ArchiveReader>,
    pool: &PgPool,
    spec: &TableSpec,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let Some(rows) = ndjson_records(reader, spec.file) else {
        return Ok((0, Vec::new()));
    };
    import_stream(pool, spec, rows, target, mode, dry_run).await
}

/// The records of data file `file` of `reader`, read and parsed on a
/// blocking thread and handed over a bounded channel (the file is never
/// held in memory whole); `None` when the archive has no such file.
pub(crate) fn ndjson_records(
    reader: &Arc<ArchiveReader>,
    file: &str,
) -> Option<tokio::sync::mpsc::Receiver<anyhow::Result<Value>>> {
    let path = reader.data_file(file)?;
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    // The reader owns the extracted files: keep it alive while reading.
    let keep = Arc::clone(reader);
    tokio::task::spawn_blocking(move || {
        let _keep = keep;
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.blocking_send(Err(e.into()));
                return;
            }
        };
        let records = aeterna_backup::ndjson::NdjsonReader::new(std::io::BufReader::new(file));
        for record in records {
            if tx.blocking_send(record).is_err() {
                break;
            }
        }
    });
    Some(rx)
}

/// [`import_table`] over rows already read.
#[cfg(test)]
pub(crate) async fn import_rows(
    pool: &PgPool,
    spec: &TableSpec,
    rows: Vec<anyhow::Result<Value>>,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let (tx, rx) = tokio::sync::mpsc::channel(rows.len().max(1));
    for row in rows {
        let _ = tx.send(row).await;
    }
    drop(tx);
    import_stream(pool, spec, rx, target, mode, dry_run).await
}

/// Import the rows received on `rows`.
async fn import_stream(
    pool: &PgPool,
    spec: &TableSpec,
    mut rows: tokio::sync::mpsc::Receiver<anyhow::Result<Value>>,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let columns = writable_columns(pool, spec.table).await?;
    let mut written = 0u64;
    let mut conflicts = ConflictList::new(spec.entity);
    let mut line = 0usize;
    while let Some(row) = rows.recv().await {
        line += 1;
        let row = match row {
            Ok(row) => row,
            Err(e) => {
                conflicts.push(ImportConflict {
                    entity_type: spec.entity.to_string(),
                    entity_id: format!("{}:{line}", spec.file),
                    reason: format!("unreadable record: {e}"),
                    resolution: "failed".to_string(),
                });
                continue;
            }
        };
        match import_row(pool, spec, &columns, row, target, mode, dry_run).await {
            RowOutcome::Written => written += 1,
            RowOutcome::Conflict(c) => conflicts.push(c),
        }
    }
    tracing::info!(
        table = spec.table,
        written,
        conflicts = conflicts.len(),
        dry_run,
        "Imported table"
    );
    Ok((written, conflicts.into_vec()))
}

/// Import the vector-store memories of the archive; returns how many were
/// (or would be) written and the conflicts.
///
/// # Errors
/// None for single memories (each failure is a conflict); the signature
/// leaves room for archive-level failures.
pub(crate) async fn import_vector_memories(
    reader: &Arc<ArchiveReader>,
    pool: &PgPool,
    memory: &MemoryManager,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let Some(mut entries) = ndjson_records(reader, VECTOR_MEMORIES_FILE) else {
        return Ok((0, Vec::new()));
    };
    let mut written = 0u64;
    let mut conflicts = ConflictList::new("vector_memory");
    let mut report = |id: String, reason: String, resolution: &str| {
        conflicts.push(ImportConflict {
            entity_type: "vector_memory".to_string(),
            entity_id: id,
            reason,
            resolution: resolution.to_string(),
        });
    };
    let mut line = 0usize;
    while let Some(entry) = entries.recv().await {
        line += 1;
        let entry = match entry.and_then(|v| Ok(serde_json::from_value::<MemoryEntry>(v)?)) {
            Ok(e) => e,
            Err(e) => {
                report(
                    format!("{VECTOR_MEMORIES_FILE}:{line}"),
                    format!("unreadable record: {e}"),
                    "failed",
                );
                continue;
            }
        };
        if target.untrusted() {
            if is_private_layer(&entry.layer.to_string()) {
                report(entry.id.clone(), UNSIGNED_PRIVATE.to_string(), "skipped");
                continue;
            }
            let stamp = |key: &str| entry.metadata.get(key).and_then(Value::as_str);
            let stamps = [
                stamp(mk_core::visibility::PROJECT_KEY),
                stamp(mk_core::visibility::TEAM_KEY),
                stamp(mk_core::visibility::ORG_KEY),
            ];
            match foreign_unit_stamp(pool, target.tenant, stamps).await {
                Ok(None) => {}
                Ok(Some(unit)) => {
                    report(
                        entry.id.clone(),
                        format!("unit {unit} is not a unit of the importing tenant"),
                        "skipped",
                    );
                    continue;
                }
                Err(e) => {
                    report(entry.id.clone(), e.to_string(), "failed");
                    continue;
                }
            }
        }
        let tenant = if target.keep_archived_tenants {
            entry
                .metadata
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or(target.tenant)
                .to_string()
        } else {
            target.tenant.to_string()
        };
        let mut entry = entry;
        if let Some(tombstones) = target.tombstones {
            let owner = entry
                .metadata
                .get(mk_core::visibility::USER_KEY)
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut metadata = Value::Object(entry.metadata.clone().into_iter().collect());
            if let Err(reason) =
                apply_tombstones(tombstones, &tenant, owner.as_deref(), &mut metadata)
            {
                report(entry.id.clone(), reason, "skipped");
                continue;
            }
            if let Value::Object(map) = metadata {
                entry.metadata = map.into_iter().collect();
            }
        }
        let Some(tenant) = TenantId::new(tenant) else {
            report(entry.id.clone(), "invalid tenant id".to_string(), "failed");
            continue;
        };
        let id = entry.id.clone();
        match memory.restore_to_layer(&tenant, entry, mode, dry_run).await {
            Ok(RestoreOutcome::Written { .. }) => written += 1,
            Ok(RestoreOutcome::KeptExisting) => report(
                id,
                "the stored memory was kept".to_string(),
                if mode == RestoreMode::Merge {
                    "kept_newer"
                } else {
                    "skipped"
                },
            ),
            Ok(RestoreOutcome::ForeignTenant) => {
                report(
                    id,
                    "the id belongs to another tenant".to_string(),
                    "skipped",
                );
            }
            Ok(RestoreOutcome::Unsupported) => report(
                id,
                "the layer's store cannot restore memories".to_string(),
                "failed",
            ),
            Err(e) => report(id, e.to_string(), "failed"),
        }
    }
    let reported = conflicts.len();
    tracing::info!(
        written,
        conflicts = reported,
        dry_run,
        "Imported vector memories"
    );
    Ok((written, conflicts.into_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn platform_admin_grants_are_recognised_in_any_spelling() {
        for role in [
            "PlatformAdmin",
            "platformadmin",
            "platform_admin",
            "PLATFORM-ADMIN",
        ] {
            assert!(role_grants_platform_admin(
                &json!({"role": role, "unit_id": "t"})
            ));
        }
        assert!(role_grants_platform_admin(
            &json!({"role": "developer", "unit_id": "__root__"})
        ));
        assert!(!role_grants_platform_admin(
            &json!({"role": "tenantadmin", "unit_id": "t"})
        ));
    }

    #[test]
    fn key_labels_join_composite_keys() {
        let row = json!({"user_id": "u", "tenant_id": "t", "unit_id": "x", "role": "developer"});
        assert_eq!(key_label(&USER_ROLES, &row), "u/t/x/developer");
        assert_eq!(
            key_label(&MEMORY_ENTRIES, &json!({"tenant_id": "t", "id": 7})),
            "t/7"
        );
    }

    async fn pool() -> Option<PgPool> {
        let fx = testing::postgres().await?;
        sqlx::PgPool::connect(fx.url()).await.ok()
    }

    fn admin_of(tenant: &str) -> ImportTarget<'_> {
        ImportTarget {
            tenant,
            keep_archived_tenants: false,
            platform_admin: false,
            signed: true,
            archived_tenant: None,
            tombstones: None,
        }
    }

    /// The importing tenant's admin with an archive the server did not sign.
    fn unsigned_admin_of<'a>(tenant: &'a str, archived: &'a str) -> ImportTarget<'a> {
        ImportTarget {
            signed: false,
            archived_tenant: Some(archived),
            ..admin_of(tenant)
        }
    }

    async fn seed_memory(pool: &PgPool, id: &str, tenant: &str, content: &str, updated_at: i64) {
        sqlx::query(
            "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, created_at, \
             updated_at, user_id, project_id) VALUES ($1, $2, $3, 'project', 1, $4, 'alice', 'px')",
        )
        .bind(id)
        .bind(tenant)
        .bind(content)
        .bind(updated_at)
        .execute(pool)
        .await
        .expect("seed memory");
    }

    async fn content_of(pool: &PgPool, id: &str) -> (String, String, Option<String>) {
        sqlx::query_as(
            "SELECT tenant_id, content, user_id FROM memory_entries \
             WHERE id = $1 AND tenant_id = 't-a'",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("memory row")
    }

    /// An import that is run again (a job resumed on another replica after
    /// its first replica died) does not report the rows it wrote itself as
    /// conflicts, in skip or merge mode; a row that differs still does.
    #[tokio::test]
    async fn a_resumed_import_does_not_report_its_own_rows_as_conflicts() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        seed_memory(pool, "m-resume-1", "t-r", "one", 10).await;
        seed_memory(pool, "m-resume-2", "t-r", "two", 10).await;
        let rows = table_rows(pool, &MEMORY_ENTRIES, Some("t-r"), None)
            .await
            .expect("export");
        sqlx::query("DELETE FROM memory_entries WHERE tenant_id = 't-r'")
            .execute(pool)
            .await
            .expect("clear");
        for mode in [RestoreMode::SkipExisting, RestoreMode::Merge] {
            let run = || {
                import_rows(
                    pool,
                    &MEMORY_ENTRIES,
                    rows.iter().cloned().map(Ok).collect(),
                    admin_of("t-r"),
                    mode,
                    false,
                )
            };
            let (written, conflicts) = run().await.expect("first run");
            assert_eq!(conflicts.len(), 0, "{mode:?} first run: {conflicts:?}");
            assert!(written <= 2);
            let (written, conflicts) = run().await.expect("resumed run");
            assert_eq!(
                (written, conflicts.len()),
                (2, 0),
                "{mode:?}: the resumed run reported its own rows: {conflicts:?}"
            );
        }
        // A row that differs from the stored one is still a conflict.
        let mut changed = rows[0].clone();
        changed["content"] = json!("changed");
        let (_, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(changed)],
            admin_of("t-r"),
            RestoreMode::SkipExisting,
            false,
        )
        .await
        .expect("skip changed");
        assert_eq!(conflicts.len(), 1, "a differing row was not reported");
    }

    /// Rows exported for tenant `t-a` and imported by another tenant's
    /// admin never change `t-a`'s rows; within one tenant the modes
    /// decide, and owner columns survive the round trip.
    #[tokio::test]
    async fn table_import_respects_tenants_modes_and_owner_columns() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        seed_memory(pool, "m-shared", "t-a", "original", 10).await;
        let rows = table_rows(pool, &MEMORY_ENTRIES, Some("t-a"), None)
            .await
            .expect("export");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["user_id"], "alice", "owner columns are exported");

        // Another tenant's admin imports t-a's archive, even in replace mode.
        let mut changed = rows[0].clone();
        changed["content"] = json!("hijacked");
        changed["updated_at"] = json!(99);
        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(changed.clone())],
            admin_of("t-b"),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("import");
        // Ids are per tenant: the row lands in t-b, t-a's is untouched.
        assert_eq!((written, conflicts.len()), (1, 0), "{conflicts:?}");
        assert_eq!(content_of(pool, "m-shared").await.1, "original");
        let in_b: String = sqlx::query_scalar(
            "SELECT content FROM memory_entries WHERE id = 'm-shared' AND tenant_id = 't-b'",
        )
        .fetch_one(pool)
        .await
        .expect("t-b row");
        assert_eq!(in_b, "hijacked");

        // Same tenant: skip keeps, merge takes the newer row (dry run first).
        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(changed.clone())],
            admin_of("t-a"),
            RestoreMode::SkipExisting,
            false,
        )
        .await
        .expect("skip");
        assert_eq!((written, conflicts.len()), (0, 1));
        let (written, _) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(changed.clone())],
            admin_of("t-a"),
            RestoreMode::Merge,
            true,
        )
        .await
        .expect("dry merge");
        assert_eq!(written, 1);
        assert_eq!(content_of(pool, "m-shared").await.1, "original", "dry run");
        let (written, _) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(changed.clone())],
            admin_of("t-a"),
            RestoreMode::Merge,
            false,
        )
        .await
        .expect("merge");
        assert_eq!(written, 1);
        assert_eq!(
            content_of(pool, "m-shared").await,
            (
                "t-a".to_string(),
                "hijacked".to_string(),
                Some("alice".to_string())
            )
        );

        // A deleted row comes back with its owner, under the importing
        // tenant whatever the archive says.
        sqlx::query("DELETE FROM memory_entries WHERE id = 'm-shared' AND tenant_id = 't-a'")
            .execute(pool)
            .await
            .expect("delete");
        let mut foreign = rows[0].clone();
        foreign["tenant_id"] = json!("t-z");
        let (written, _) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![Ok(foreign)],
            admin_of("t-a"),
            RestoreMode::Merge,
            false,
        )
        .await
        .expect("restore");
        assert_eq!(written, 1);
        assert_eq!(
            content_of(pool, "m-shared").await,
            (
                "t-a".to_string(),
                "original".to_string(),
                Some("alice".to_string())
            )
        );
    }

    #[tokio::test]
    async fn role_and_unit_imports_stay_inside_the_tenant() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        sqlx::query(
            "INSERT INTO organizational_units (id, name, type, tenant_id) \
             VALUES ('unit-a', 'a', 'organization', 't-a')",
        )
        .execute(pool)
        .await
        .expect("seed unit");
        let role = |unit: &str, role: &str| {
            Ok(json!({"user_id": "u1", "tenant_id": "t-b", "unit_id": unit, "role": role}))
        };
        let (written, conflicts) = import_rows(
            pool,
            &USER_ROLES,
            vec![
                role("unit-a", "tenantadmin"),
                role("__root__", "platformadmin"),
                role("t-b", "PlatformAdmin"),
                role("t-b", "tenantadmin"),
            ],
            admin_of("t-b"),
            RestoreMode::Merge,
            false,
        )
        .await
        .expect("import roles");
        assert_eq!(written, 1, "{conflicts:?}");
        assert_eq!(conflicts.len(), 3);
        let stored: Vec<(String, String)> =
            sqlx::query_as("SELECT unit_id, role FROM user_roles WHERE user_id = 'u1'")
                .fetch_all(pool)
                .await
                .expect("roles");
        assert_eq!(stored, vec![("t-b".to_string(), "tenantadmin".to_string())]);

        // A unit under another tenant's parent is refused.
        let (written, conflicts) = import_rows(
            pool,
            &ORG_UNITS,
            vec![Ok(json!({
                "id": "unit-b", "name": "b", "type": "team", "parent_id": "unit-a",
                "tenant_id": "t-b"
            }))],
            admin_of("t-b"),
            RestoreMode::Merge,
            false,
        )
        .await
        .expect("import unit");
        assert_eq!((written, conflicts.len()), (0, 1));
    }

    /// An unsigned archive writes shared-layer rows of the tenant's units
    /// only, and no audit event; signed or PlatformAdmin imports restore
    /// private rows too.
    #[tokio::test]
    async fn unsigned_archives_write_only_shared_rows_of_the_tenant() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        sqlx::query(
            "INSERT INTO organizational_units (id, name, type, tenant_id) VALUES \
             ('proj-u', 'p', 'project', 't-u'), ('proj-x', 'x', 'project', 't-x')",
        )
        .execute(pool)
        .await
        .expect("seed units");
        let row = |id: &str, layer: &str, project: Option<&str>| {
            Ok(json!({
                "id": id, "tenant_id": "t-u", "content": format!("{layer} {id}"),
                "memory_layer": layer, "created_at": 1, "updated_at": 1,
                "user_id": "victim", "project_id": project,
            }))
        };
        let rows = || {
            vec![
                row("u-1", "user", None),
                row("a-1", "agent", None),
                row("s-1", "session", None),
                row("p-1", "project", Some("proj-u")),
                row("p-x", "project", Some("proj-x")),
            ]
        };
        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            rows(),
            unsigned_admin_of("t-u", "t-u"),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("unsigned import");
        assert_eq!(written, 1, "{conflicts:?}");
        let reasons: Vec<&str> = conflicts.iter().map(|c| c.reason.as_str()).collect();
        assert_eq!(
            reasons.iter().filter(|r| r.contains("signed")).count(),
            3,
            "{reasons:?}"
        );
        assert!(reasons.iter().any(|r| r.contains("proj-x")), "{reasons:?}");
        let (written, _) = import_rows(
            pool,
            &GOVERNANCE_EVENTS,
            vec![Ok(json!({"id": "ev-1", "tenant_id": "t-u"}))],
            unsigned_admin_of("t-u", "t-u"),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("events");
        assert_eq!(written, 0, "audit events need a signed archive");

        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![row("u-2", "user", None)],
            ImportTarget {
                platform_admin: true,
                ..unsigned_admin_of("t-u", "t-u")
            },
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("platform admin import");
        assert_eq!(written, 1, "{conflicts:?}");
        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![row("u-3", "user", None)],
            admin_of("t-u"),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("signed import");
        assert_eq!(written, 1, "{conflicts:?}");
    }

    /// Archived role assignments pass the grant rules and are stored under
    /// the canonical role name; erased subjects' records are not restored
    /// and their ids elsewhere become pseudonyms; conflict lists are capped.
    #[tokio::test]
    async fn imported_roles_are_validated_and_erased_subjects_stay_erased() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        sqlx::query(
            "INSERT INTO organizational_units (id, name, type, tenant_id) VALUES \
             ('proj-r', 'p', 'project', 't-r'), ('proj-o', 'o', 'project', 't-o')",
        )
        .execute(pool)
        .await
        .expect("seed units");
        let role = |user: &str, unit: &str, role: &str| {
            Ok(
                json!({"user_id": user, "tenant_id": "t-r", "unit_id": unit, "role": role,
                      "created_at": "2026-01-01T00:00:00Z"}),
            )
        };
        let (written, conflicts) = import_rows(
            pool,
            &USER_ROLES,
            vec![
                role("ru1", "proj-r", "Developer"),
                role("ru2", "proj-r", "TenantAdmin"),
                role("ru3", "proj-r", "overlord"),
                role("ru4", "proj-o", "developer"),
                role("ru5", "t-r", "TenantAdmin"),
            ],
            admin_of("t-r"),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("roles");
        assert_eq!(written, 2, "{conflicts:?}");
        let stored: Vec<(String, String)> = sqlx::query_as(
            "SELECT user_id, role FROM user_roles WHERE tenant_id = 't-r' ORDER BY user_id",
        )
        .fetch_all(pool)
        .await
        .expect("stored roles");
        assert_eq!(
            stored,
            vec![
                ("ru1".to_string(), "developer".to_string()),
                ("ru5".to_string(), "tenantadmin".to_string()),
            ]
        );

        // Erase "gone" in t-r, then import records naming them.
        let gdpr = storage::gdpr::PostgresGdprStorage::new(pool.clone());
        gdpr.initialize().await.expect("gdpr tables");
        let pseudonym = gdpr.pseudonym("t-r", "gone").await.expect("pseudonym");
        sqlx::query("INSERT INTO gdpr_erasures (tenant_id, pseudonym) VALUES ('t-r', $1)")
            .bind(&pseudonym)
            .execute(pool)
            .await
            .expect("tombstone");
        let tombstones = gdpr.tombstones().await.expect("tombstones");
        let target = ImportTarget {
            tombstones: Some(&tombstones),
            ..admin_of("t-r")
        };
        let (written, conflicts) = import_rows(
            pool,
            &USER_ROLES,
            vec![role("gone", "proj-r", "developer")],
            target,
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("erased role");
        assert_eq!(written, 0, "{conflicts:?}");
        let (written, conflicts) = import_rows(
            pool,
            &MEMORY_ENTRIES,
            vec![
                Ok(json!({"id": "m-gone", "tenant_id": "t-r", "content": "x",
                          "memory_layer": "project", "created_at": 1, "updated_at": 1,
                          "user_id": "gone", "project_id": "proj-r"})),
                Ok(json!({"id": "m-other", "tenant_id": "t-r", "content": "y",
                          "memory_layer": "project", "created_at": 1, "updated_at": 1,
                          "user_id": "kept", "project_id": "proj-r",
                          "properties": {"reviewer": "gone"}})),
            ],
            target,
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("memories");
        assert_eq!(written, 1, "{conflicts:?}");
        let metadata: Value =
            sqlx::query_scalar("SELECT properties FROM memory_entries WHERE id = 'm-other'")
                .fetch_one(pool)
                .await
                .expect("kept row");
        assert_eq!(metadata["reviewer"], json!(pseudonym));

        let many = (0..MAX_REPORTED_CONFLICTS + 5)
            .map(|i| role(&format!("x{i}"), "proj-r", "overlord"))
            .collect();
        let (_, conflicts) = import_rows(
            pool,
            &USER_ROLES,
            many,
            admin_of("t-r"),
            RestoreMode::Replace,
            true,
        )
        .await
        .expect("many");
        assert_eq!(conflicts.len(), MAX_REPORTED_CONFLICTS + 1);
        assert!(
            conflicts[MAX_REPORTED_CONFLICTS]
                .reason
                .contains("5 further")
        );
    }

    /// Tenant-level policies (`unit_id` = the tenant id) are exported and
    /// move to the importing tenant.
    #[tokio::test]
    async fn tenant_level_policies_travel_with_the_tenant() {
        let Some(pool) = pool().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = &pool;
        let (a, b): (String, String) = sqlx::query_as(
            "WITH ins AS (INSERT INTO tenants (slug, name) VALUES ('pol-a', 'a'), ('pol-b', 'b') \
             RETURNING id::text, slug) \
             SELECT (SELECT id FROM ins WHERE slug = 'pol-a'), (SELECT id FROM ins WHERE slug = 'pol-b')",
        )
        .fetch_one(pool)
        .await
        .expect("tenants");
        sqlx::query(
            "INSERT INTO unit_policies (id, unit_id, policy, created_at, updated_at) \
             VALUES ('pol-1', $1, '{\"rules\": []}', 1, 1)",
        )
        .bind(&a)
        .execute(pool)
        .await
        .expect("seed policy");
        let rows = table_rows(pool, &UNIT_POLICIES, Some(&a), None)
            .await
            .expect("export");
        assert_eq!(rows.len(), 1, "the tenant-level policy is exported");
        let mut moved = rows[0].clone();
        moved["id"] = json!("pol-2");
        let (written, conflicts) = import_rows(
            pool,
            &UNIT_POLICIES,
            vec![Ok(moved)],
            unsigned_admin_of(&b, &a),
            RestoreMode::Replace,
            false,
        )
        .await
        .expect("import");
        assert_eq!(written, 1, "{conflicts:?}");
        let unit: String =
            sqlx::query_scalar("SELECT unit_id FROM unit_policies WHERE id = 'pol-2'")
                .fetch_one(pool)
                .await
                .expect("imported policy");
        assert_eq!(unit, b);
    }
}
