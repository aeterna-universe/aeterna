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
//!   imports them.
//!
//! Each row is written in its own transaction: a row the target refuses
//! (e.g. a role of a user the instance does not know) is reported as a
//! `failed` conflict and the import goes on.

use std::collections::HashSet;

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
        "EXISTS (SELECT 1 FROM organizational_units o \
         WHERE o.id = r.unit_id AND o.tenant_id::text = $2)",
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
        TenantOf::Unit => "(SELECT o.tenant_id::text FROM organizational_units o \
                           WHERE o.id = t.unit_id)"
            .to_string(),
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
    /// Whether role assignments may grant PlatformAdmin.
    pub platform_admin: bool,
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
    let id = key_label(spec, &row);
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
    match write_row(pool, spec, columns, &row, &row_tenant, mode, dry_run).await {
        Ok(outcome) => match outcome {
            Ok(()) => RowOutcome::Written,
            Err((reason, resolution)) => conflict(spec, id, reason, resolution),
        },
        Err(e) => conflict(spec, id, e.to_string(), "failed"),
    }
}

async fn unit_tenant(pool: &PgPool, unit: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT tenant_id::text FROM organizational_units WHERE id = $1")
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
        TenantOf::Unit => "(SELECT o.tenant_id::text FROM organizational_units o \
                           WHERE o.id = t.unit_id)"
            .to_string(),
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

    let sql = format!(
        "SELECT {stored_tenant_expr}, {newer_expr} FROM {table} t, \
         json_populate_record(NULL::{table}, $1::json) r WHERE {key_match} FOR UPDATE OF t"
    );
    let stored: Option<(Option<String>, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(row)
        .fetch_optional(&mut *tx)
        .await?;
    let existed = stored.is_some();
    if let Some((stored_tenant, newer)) = stored {
        if stored_tenant.as_deref() != Some(row_tenant) {
            return Ok(Err((
                "the id belongs to another tenant".to_string(),
                "skipped",
            )));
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
    reader: &ArchiveReader,
    pool: &PgPool,
    spec: &TableSpec,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let Ok(rows) = reader.open_ndjson::<Value>(spec.file) else {
        return Ok((0, Vec::new()));
    };
    let rows: Vec<anyhow::Result<Value>> = rows.collect();
    import_rows(pool, spec, rows, target, mode, dry_run).await
}

/// [`import_table`] over rows already read.
pub(crate) async fn import_rows(
    pool: &PgPool,
    spec: &TableSpec,
    rows: Vec<anyhow::Result<Value>>,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let columns = writable_columns(pool, spec.table).await?;
    let mut written = 0u64;
    let mut conflicts = Vec::new();
    for (line, row) in rows.into_iter().enumerate() {
        let row = match row {
            Ok(row) => row,
            Err(e) => {
                conflicts.push(ImportConflict {
                    entity_type: spec.entity.to_string(),
                    entity_id: format!("{}:{}", spec.file, line + 1),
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
    Ok((written, conflicts))
}

/// Import the vector-store memories of the archive; returns how many were
/// (or would be) written and the conflicts.
///
/// # Errors
/// None for single memories (each failure is a conflict); the signature
/// leaves room for archive-level failures.
pub(crate) async fn import_vector_memories(
    reader: &ArchiveReader,
    memory: &MemoryManager,
    target: ImportTarget<'_>,
    mode: RestoreMode,
    dry_run: bool,
) -> anyhow::Result<(u64, Vec<ImportConflict>)> {
    let Ok(entries) = reader.open_ndjson::<MemoryEntry>(VECTOR_MEMORIES_FILE) else {
        return Ok((0, Vec::new()));
    };
    let mut written = 0u64;
    let mut conflicts = Vec::new();
    let mut report = |id: String, reason: String, resolution: &str| {
        conflicts.push(ImportConflict {
            entity_type: "vector_memory".to_string(),
            entity_id: id,
            reason,
            resolution: resolution.to_string(),
        });
    };
    for (line, entry) in entries.enumerate() {
        let entry = match entry.and_then(|v| Ok(serde_json::from_value::<MemoryEntry>(v)?)) {
            Ok(e) => e,
            Err(e) => {
                report(
                    format!("{VECTOR_MEMORIES_FILE}:{}", line + 1),
                    format!("unreadable record: {e}"),
                    "failed",
                );
                continue;
            }
        };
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
    tracing::info!(
        written,
        conflicts = conflicts.len(),
        dry_run,
        "Imported vector memories"
    );
    Ok((written, conflicts))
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
}
