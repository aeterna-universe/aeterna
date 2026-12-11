/// GDPR Compliance Module
///
/// This module provides functionality to comply with GDPR requirements:
/// - Right to be forgotten (hard deletion across PostgreSQL + Redis)
/// - Data export (data portability)
/// - Consent management
/// - Audit trail for data access
///
/// # INVARIANT — transaction-scoped GUC hygiene
///
/// Every RLS-protected query in this module MUST rely on one of two
/// isolation mechanisms:
///
///   1. An explicit `WHERE tenant_id = $1` (and, where applicable,
///      `user_id = $2`) clause on the query itself. This is the current
///      defense-in-depth in every method below. Do not remove it.
///
///   2. (Future, Bundle A.3 Wave 5) a `with_tenant_context(&ctx, |tx| …)`
///      wrapper that opens a transaction, sets `app.tenant_id` on that
///      transaction only, and runs every subsequent query through `&mut *tx`
///      so they all share the same RLS-protected connection.
///
/// What this module MUST NOT do is call `SELECT set_config('app.tenant_id',
/// …, true)` against `&self.pool` directly. `SET LOCAL` outside an active
/// transaction is a silent no-op (H1 in the RLS enforcement RFC), and even
/// if it weren't, the next query acquires a different pooled connection
/// that has never seen the setting. Three such calls previously lived at
/// lines 407, 490, 580 of this file and were removed in the A.1 hazard-fix
/// bundle (issue #58) — exactly as the analogous call in `backup_api.rs`
/// was removed in issue #57. The explicit `WHERE` clauses in every method
/// were always the real isolation mechanism; the `set_config` lines were
/// dead code.
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

#[derive(Error, Debug)]
pub enum GdprError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("User not found: {0}")]
    UserNotFound(String),

    #[error("Export failed: {0}")]
    ExportFailed(String),

    #[error("Anonymization failed: {0}")]
    AnonymizationFailed(String),

    #[error("Consent error: {0}")]
    ConsentError(String),

    #[error("Cache deletion error: {0}")]
    CacheDeletion(String),

    /// The subject is the tenant's last TenantAdmin (migration 059).
    #[error("refusing to erase the last TenantAdmin of the tenant")]
    LastTenantAdmin,
}

impl GdprError {
    fn from_commit(err: sqlx::Error) -> Self {
        if crate::postgres::is_last_tenant_admin(&err) {
            Self::LastTenantAdmin
        } else {
            Self::Database(err)
        }
    }
}

/// Result of a GDPR right-to-be-forgotten deletion
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GdprDeleteResult {
    pub user_id: String,
    pub tenant_id: String,
    pub deleted_at: DateTime<Utc>,
    /// Memory IDs deleted from PostgreSQL — callers must also delete these from Qdrant
    pub deleted_memory_ids: Vec<String>,
    pub deleted_memory_count: u64,
    /// Knowledge items (`knowledge_items`) the user authored, now attributed
    /// to the pseudonym.
    pub reassigned_knowledge_count: u64,
    /// The pseudonym the subject's id was replaced with in the audit trail:
    /// a keyed HMAC of (tenant, user id), so the same on every erasure of the
    /// subject in the tenant.
    #[serde(default)]
    pub pseudonym: String,
    /// Rows of `memory_trajectory_events` (the user's retrieval and reward
    /// history) deleted.
    #[serde(default)]
    pub deleted_trajectory_event_count: u64,
    pub deleted_cache_key_count: u64,
}

/// GDPR consent record
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct GdprConsent {
    pub id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
    pub purpose: String,
    pub granted: bool,
    pub granted_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// GDPR audit log entry
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct GdprAuditLog {
    pub id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
    pub action: String,
    pub resource_type: String,
    pub resource_id: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// User data export format
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserDataExport {
    pub user_id: String,
    pub tenant_id: String,
    pub exported_at: DateTime<Utc>,
    /// The user's rows of `memory_entries` (the sync store), every column.
    pub memories: Vec<serde_json::Value>,
    /// Knowledge items whose `properties.created_by` (or `author`) is the
    /// user.
    pub knowledge_items: Vec<serde_json::Value>,
    /// The user's retrieval and reward history (`memory_trajectory_events`).
    #[serde(default)]
    pub trajectory_events: Vec<serde_json::Value>,
    /// The user's role assignments in the tenant (`user_roles`).
    #[serde(default)]
    pub role_assignments: Vec<serde_json::Value>,
    /// The user's vector-store memories (filled by the server, which owns
    /// the vector store; empty from this module alone).
    #[serde(default)]
    pub vector_memories: Vec<serde_json::Value>,
    pub consents: Vec<GdprConsent>,
    pub audit_logs: Vec<GdprAuditLog>,
}

/// Anonymization strategy for different data types
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AnonymizationStrategy {
    /// Replace with fixed value
    Replace(String),

    /// Hash the value
    Hash,

    /// Delete/null the value
    Delete,

    /// Redact (replace with [REDACTED])
    Redact,
}

impl Default for AnonymizationStrategy {
    fn default() -> Self {
        Self::Redact
    }
}

/// GDPR operations trait
#[async_trait]
pub trait GdprOperations: Send + Sync {
    /// Hard-delete the user's data (right-to-be-forgotten) from PostgreSQL
    /// and, when given, Redis. The vector store (Qdrant) is not reachable
    /// from this crate: the server erases the user's vector memories with
    /// `memory::owner_data::erase_memories_of_user`.
    async fn delete_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
        redis: Option<&redis::aio::ConnectionManager>,
    ) -> Result<GdprDeleteResult, GdprError>;

    /// Export all user data in JSON format
    async fn export_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<UserDataExport, GdprError>;

    /// Anonymize user data (right to be forgotten)
    async fn anonymize_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
        strategy: AnonymizationStrategy,
    ) -> Result<(), GdprError>;

    /// Record consent
    async fn record_consent(
        &self,
        tenant_id: &str,
        user_id: &str,
        purpose: &str,
        granted: bool,
    ) -> Result<GdprConsent, GdprError>;

    /// Get user consents
    async fn get_user_consents(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<Vec<GdprConsent>, GdprError>;

    /// Revoke consent
    async fn revoke_consent(
        &self,
        tenant_id: &str,
        user_id: &str,
        purpose: &str,
    ) -> Result<(), GdprError>;

    /// Log data access for audit trail
    async fn log_data_access(
        &self,
        tenant_id: &str,
        user_id: &str,
        action: &str,
        resource_type: &str,
        resource_id: Option<&str>,
        ip_address: Option<&str>,
        user_agent: Option<&str>,
    ) -> Result<(), GdprError>;

    /// Get audit logs for a user
    async fn get_audit_logs(
        &self,
        tenant_id: &str,
        user_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<GdprAuditLog>, GdprError>;
}

/// PostgreSQL implementation of GDPR operations
pub struct PostgresGdprStorage {
    pool: PgPool,
}

impl PostgresGdprStorage {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Initialize GDPR tables
    pub async fn initialize(&self) -> Result<(), GdprError> {
        // The same script as migration 052, for callers that do not run the
        // migrations. Serialised by an advisory lock so that replicas
        // initialising at once do not race on the policies.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('aeterna.gdpr.initialize'))")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(include_str!("../migrations/052_gdpr_tables.sql"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delete_redis_user_keys(
        redis: &redis::aio::ConnectionManager,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<u64, GdprError> {
        let mut conn = redis.clone();
        let pattern = format!("{}:*:{}:*", tenant_id, user_id);
        let mut cursor: u64 = 0;
        let mut deleted: u64 = 0;

        loop {
            let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(100u64)
                .query_async(&mut conn)
                .await
                .map_err(|e| GdprError::CacheDeletion(format!("SCAN failed: {e}")))?;

            if !keys.is_empty() {
                let count = keys.len() as u64;
                redis::cmd("DEL")
                    .arg(&keys)
                    .query_async::<()>(&mut conn)
                    .await
                    .map_err(|e| GdprError::CacheDeletion(format!("DEL failed: {e}")))?;
                deleted += count;
            }

            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }

        let emb_pattern = format!("{}:emb:*", tenant_id);
        cursor = 0;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&emb_pattern)
                .arg("COUNT")
                .arg(100u64)
                .query_async(&mut conn)
                .await
                .map_err(|e| GdprError::CacheDeletion(format!("SCAN emb failed: {e}")))?;

            let user_keys: Vec<String> = keys.into_iter().filter(|k| k.contains(user_id)).collect();

            if !user_keys.is_empty() {
                let count = user_keys.len() as u64;
                redis::cmd("DEL")
                    .arg(&user_keys)
                    .query_async::<()>(&mut conn)
                    .await
                    .map_err(|e| GdprError::CacheDeletion(format!("DEL emb failed: {e}")))?;
                deleted += count;
            }

            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }

        Ok(deleted)
    }

    /// Anonymize memories for a user
    async fn anonymize_memories(
        &self,
        tenant_id: &str,
        user_id: &str,
        strategy: &AnonymizationStrategy,
    ) -> Result<(), GdprError> {
        let replacement = match strategy {
            AnonymizationStrategy::Replace(val) => val.clone(),
            AnonymizationStrategy::Hash => format!("ANON_{}", Uuid::new_v4()),
            AnonymizationStrategy::Delete => String::new(),
            AnonymizationStrategy::Redact => "[REDACTED]".to_string(),
        };

        // Anonymize memory entries
        sqlx::query(
            r#"
            UPDATE memory_entries
            SET content = $1,
                properties = jsonb_set(
                    COALESCE(properties, '{}'::jsonb),
                    '{anonymized}',
                    'true'::jsonb
                ),
                updated_at = GREATEST(
                    updated_at + 1,
                    (EXTRACT(EPOCH FROM NOW()) * 1000)::bigint
                )
            WHERE tenant_id = $2
                AND user_id = $3
                AND NOT (properties->>'anonymized')::boolean IS TRUE
            "#,
        )
        .bind(&replacement)
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        // The user's queries recorded in the trajectory history.
        sqlx::query(
            "UPDATE memory_trajectory_events SET query_text = $1, reasoning = NULL \
             WHERE tenant_id = $2 AND user_id = $3 AND query_text IS NOT NULL",
        )
        .bind(&replacement)
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Anonymize knowledge items for a user
    async fn anonymize_knowledge(
        &self,
        tenant_id: &str,
        user_id: &str,
        strategy: &AnonymizationStrategy,
    ) -> Result<(), GdprError> {
        let replacement = match strategy {
            AnonymizationStrategy::Replace(val) => val.clone(),
            AnonymizationStrategy::Hash => format!("ANON_{}", Uuid::new_v4()),
            AnonymizationStrategy::Delete => String::new(),
            AnonymizationStrategy::Redact => "[REDACTED]".to_string(),
        };

        // Anonymize knowledge items
        sqlx::query(
            r#"
            UPDATE knowledge_items
            SET content = $1,
                properties = jsonb_set(
                    COALESCE(properties, '{}'::jsonb),
                    '{anonymized}',
                    'true'::jsonb
                ),
                updated_at = GREATEST(
                    updated_at + 1,
                    (EXTRACT(EPOCH FROM NOW()) * 1000)::bigint
                )
            WHERE tenant_id = $2
                AND (properties->>'created_by' = $3 OR properties->>'author' = $3)
                AND NOT (properties->>'anonymized')::boolean IS TRUE
            "#,
        )
        .bind(&replacement)
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }
}

/// Audit and governance tables whose records keep the trail of who did
/// what. An erasure rewrites the subject's id in them to a pseudonym, in
/// the erasing tenant's records; a table without a `tenant_id` column only
/// when the subject's identity is erased everywhere.
const AUDIT_TABLES: [&str; 5] = [
    "governance_events",
    "governance_audit_log",
    "referential_audit_log",
    "gdpr_audit_logs",
    "approval_requests",
];

/// Rewrite every value equal to `subject` in the audit tables (text, JSON,
/// text-array and UUID columns) to `pseudonym`. Only whole values change:
/// text equal to the id, JSON string values equal to it
/// (`aeterna_jsonb_replace_value`, migration 060), array elements equal to
/// it; never substrings or JSON keys.
async fn pseudonymise_records(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: &str,
    subject: &str,
    pseudonym: &str,
    identity_erased: bool,
) -> Result<(), GdprError> {
    let subject_is_uuid = Uuid::parse_str(subject).is_ok();
    let pseudonym_is_uuid = Uuid::parse_str(pseudonym).is_ok();
    for table in AUDIT_TABLES {
        let columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT column_name::text, udt_name::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1",
        )
        .bind(table)
        .fetch_all(&mut **tx)
        .await?;
        // Only the erasing tenant's records change: by `tenant_id`, or for
        // the instance-wide logs by the tenant the action was recorded for
        // (`acting_as_tenant_id`). Instance-wide rows recorded for no tenant
        // change only when the identity itself is erased (no tenant holds
        // the user any more). A table with neither column is never
        // rewritten: its rows may belong to another tenant.
        let has_tenant = columns.iter().any(|(c, _)| c == "tenant_id");
        let has_acting_as = columns.iter().any(|(c, _)| c == "acting_as_tenant_id");
        if columns.is_empty() || (!has_tenant && !has_acting_as) {
            continue;
        }
        let tenant_filter = if has_tenant {
            " AND tenant_id::text = $3"
        } else {
            " AND (acting_as_tenant_id::text = $3 OR ($4 AND acting_as_tenant_id IS NULL))"
        };
        for (column, udt) in columns {
            if column == "tenant_id" || column == "id" || column == "acting_as_tenant_id" {
                continue;
            }
            let col = format!("\"{}\"", column.replace('"', "\"\""));
            let set = match udt.as_str() {
                "text" | "varchar" => format!("{col} = $2 WHERE {col} = $1"),
                "jsonb" => format!(
                    "{col} = aeterna_jsonb_replace_value({col}, $1, $2) \
                     WHERE strpos({col}::text, to_jsonb($1::text)::text) > 0"
                ),
                "json" => format!(
                    "{col} = aeterna_jsonb_replace_value({col}::jsonb, $1, $2)::json \
                     WHERE strpos({col}::text, to_jsonb($1::text)::text) > 0"
                ),
                "uuid" if subject_is_uuid && pseudonym_is_uuid => {
                    format!("{col} = $2::uuid WHERE {col}::text = $1")
                }
                "_text" | "_varchar" => format!(
                    "{col} = array_replace({col}, $1::{elem}, $2::{elem}) WHERE $1::{elem} = ANY({col})",
                    elem = &udt[1..]
                ),
                "_uuid" if subject_is_uuid && pseudonym_is_uuid => format!(
                    "{col} = array_replace({col}, $1::uuid, $2::uuid) WHERE $1 = ANY({col}::text[])"
                ),
                _ => continue,
            };
            let sql = format!("UPDATE \"{table}\" SET {set}{tenant_filter}");
            let query = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(subject)
                .bind(pseudonym)
                .bind(tenant);
            let query = if has_tenant {
                query
            } else {
                query.bind(identity_erased)
            };
            query.execute(&mut **tx).await?;
        }
    }
    if identity_erased {
        // The audit trigger of `users` (migration 009) copied the whole row
        // (name, email, IdP subject, settings) into `old_values` and
        // `new_values` on every change, including the deletion above. Those
        // copies are the identity itself: only the pseudonymous id stays.
        sqlx::query(
            "UPDATE referential_audit_log SET \
                 old_values = CASE WHEN old_values IS NULL THEN NULL \
                                   ELSE jsonb_build_object('id', $2::text, 'erased', true) END, \
                 new_values = CASE WHEN new_values IS NULL THEN NULL \
                                   ELSE jsonb_build_object('id', $2::text, 'erased', true) END, \
                 actor_email = NULL, \
                 entity_id = CASE WHEN $3 THEN $2::uuid ELSE entity_id END \
             WHERE entity_type = 'users' AND (entity_id::text = $1 OR entity_id::text = $2)",
        )
        .bind(subject)
        .bind(pseudonym)
        .bind(pseudonym_is_uuid)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// The erasures recorded in `gdpr_erasures`, for archive import: an archive
/// made before an erasure still names the subject, and its records must not
/// bring the subject back.
/// `Debug` shows the number of tombstones only, never the key.
pub struct ErasureTombstones {
    key: Vec<u8>,
    erased: std::collections::HashSet<(String, String)>,
}

impl std::fmt::Debug for ErasureTombstones {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErasureTombstones")
            .field("erased", &self.erased.len())
            .finish_non_exhaustive()
    }
}

impl ErasureTombstones {
    /// No subject was ever erased.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.erased.is_empty()
    }

    /// The pseudonym of `subject` when it was erased from `tenant`.
    #[must_use]
    pub fn pseudonym_if_erased(&self, tenant: &str, subject: &str) -> Option<String> {
        if self.erased.is_empty() || subject.is_empty() {
            return None;
        }
        let pseudonym = pseudonym_of(&self.key, tenant, subject).ok()?;
        self.erased
            .contains(&(tenant.to_string(), pseudonym.clone()))
            .then_some(pseudonym)
    }
}

/// The instance's pseudonym key, created by the first caller (migration
/// 060).
async fn pseudonym_key(conn: &mut sqlx::PgConnection) -> Result<Vec<u8>, GdprError> {
    let fresh: [u8; 32] = rand::random();
    sqlx::query(
        "INSERT INTO gdpr_pseudonym_key (id, key) VALUES (TRUE, $1) ON CONFLICT (id) DO NOTHING",
    )
    .bind(fresh.as_slice())
    .execute(&mut *conn)
    .await?;
    Ok(
        sqlx::query_scalar("SELECT key FROM gdpr_pseudonym_key WHERE id")
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// HMAC-SHA256 of (tenant, subject) under `key`, as a UUID (the first 16
/// bytes, version and variant bits set), so it fits the UUID columns that
/// hold user ids.
fn pseudonym_of(key: &[u8], tenant: &str, subject: &str) -> Result<String, GdprError> {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key)
        .map_err(|e| GdprError::AnonymizationFailed(e.to_string()))?;
    mac.update(tenant.as_bytes());
    mac.update(&[0]);
    mac.update(subject.as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string())
}

impl PostgresGdprStorage {
    /// The pseudonym of `subject` in `tenant` (see [`GdprDeleteResult::pseudonym`]).
    ///
    /// # Errors
    /// The key cannot be read or created.
    pub async fn pseudonym(&self, tenant_id: &str, subject: &str) -> Result<String, GdprError> {
        let mut conn = self.pool.acquire().await?;
        let key = pseudonym_key(&mut conn).await?;
        pseudonym_of(&key, tenant_id, subject)
    }

    /// Whether `subject` was erased from `tenant_id` (a tombstone exists).
    ///
    /// # Errors
    /// The key or the tombstones cannot be read.
    pub async fn is_erased(&self, tenant_id: &str, subject: &str) -> Result<bool, GdprError> {
        let pseudonym = self.pseudonym(tenant_id, subject).await?;
        let found: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM gdpr_erasures WHERE tenant_id = $1 AND pseudonym = $2",
        )
        .bind(tenant_id)
        .bind(&pseudonym)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// Every erasure tombstone of the instance, with the key to test
    /// subjects against them (archive import).
    ///
    /// # Errors
    /// The key or the tombstones cannot be read.
    pub async fn tombstones(&self) -> Result<ErasureTombstones, GdprError> {
        let mut conn = self.pool.acquire().await?;
        let key = pseudonym_key(&mut conn).await?;
        let erased: Vec<(String, String)> =
            sqlx::query_as("SELECT tenant_id, pseudonym FROM gdpr_erasures")
                .fetch_all(&mut *conn)
                .await?;
        Ok(ErasureTombstones {
            key,
            erased: erased.into_iter().collect(),
        })
    }

    /// Whether `subject` is a member of `tenant_id`: holds a role there or
    /// has a membership record (migration 064), which outlives the roles,
    /// so a tenant can still erase a former member whose roles were revoked.
    ///
    /// # Errors
    /// The role table cannot be read.
    pub async fn is_member(&self, tenant_id: &str, subject: &str) -> Result<bool, GdprError> {
        let found: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM users u \
              WHERE u.id::text = $2 AND u.deleted_at IS NULL \
                AND (EXISTS (SELECT 1 FROM user_roles r WHERE r.tenant_id = $1 AND r.user_id = $2) \
                  OR EXISTS (SELECT 1 FROM tenant_members m WHERE m.tenant_id = $1 AND m.user_id = $2)) \
              LIMIT 1",
        )
        .bind(tenant_id)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// Whether erasing `subject` would leave `tenant_id` without a
    /// TenantAdmin. Advisory: the database refuses it at commit anyway
    /// (migration 059); this lets the caller refuse before touching other
    /// stores.
    ///
    /// # Errors
    /// The role table cannot be read.
    pub async fn is_last_tenant_admin(
        &self,
        tenant_id: &str,
        subject: &str,
    ) -> Result<bool, GdprError> {
        let (subject_is_admin, others): (bool, i64) = sqlx::query_as(
            "SELECT bool_or(r.user_id = $2), \
                    COUNT(DISTINCT r.user_id) FILTER (WHERE r.user_id <> $2 \
                        AND u.status = 'active' AND u.is_active \
                        AND u.deleted_at IS NULL) \
               FROM user_roles r LEFT JOIN users u ON u.id::text = r.user_id \
              WHERE r.tenant_id = $1 AND r.unit_id = r.tenant_id \
                AND lower(r.role) = 'tenantadmin'",
        )
        .bind(tenant_id)
        .bind(subject)
        .fetch_one(&self.pool)
        .await
        .map(|(a, n): (Option<bool>, i64)| (a.unwrap_or(false), n))?;
        Ok(subject_is_admin && others == 0)
    }
    /// Erase `user_id` in `tenant_id` (the right to be forgotten), as
    /// `actor` (recorded on the `role_revoked` audit rows of the roles the
    /// erasure removes).
    ///
    /// Only the tenant's records change: its rows, its membership, and the
    /// audit records it owns (`tenant_id`, or `acting_as_tenant_id` for the
    /// instance-wide logs). The `users` identity is deleted only when no
    /// other tenant holds a membership or a role of the user and the user's
    /// home tenant is this tenant, unknown, or gone.
    ///
    /// # Errors
    /// [`GdprError::LastTenantAdmin`] when the subject is the tenant's last
    /// TenantAdmin, or a database error (nothing is changed).
    pub async fn erase_subject(
        &self,
        tenant_id: &str,
        user_id: &str,
        actor: Option<&str>,
        redis: Option<&redis::aio::ConnectionManager>,
    ) -> Result<GdprDeleteResult, GdprError> {
        // RLS activation via `with_tenant_context` is deferred to Bundle A.3
        // Wave 5 (issue #58). Every query below filters by `tenant_id`
        // explicitly, which is the real defense-in-depth mechanism. See the
        // module-level INVARIANT comment for rationale.
        //
        // One transaction: the subject's rows go, then every audit and
        // governance record of the tenant that names the subject is
        // rewritten to a random pseudonym (consistent within this erasure,
        // so the trail still links, but not linkable to the subject), and
        // the erasure itself is logged under the pseudonym.
        let mut tx = self.pool.begin().await?;
        let key = pseudonym_key(&mut *tx).await?;
        let pseudonym = pseudonym_of(&key, tenant_id, user_id)?;

        let memory_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM memory_entries WHERE tenant_id = $1 AND user_id = $2",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;

        let deleted_memory_count =
            sqlx::query("DELETE FROM memory_entries WHERE tenant_id = $1 AND user_id = $2")
                .bind(tenant_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();

        // Knowledge the user authored is the tenant's: it stays, attributed
        // to the pseudonym.
        let reassigned_knowledge_count = sqlx::query(
            "UPDATE knowledge_items SET properties = properties \
                 || CASE WHEN properties->>'created_by' = $2 \
                         THEN jsonb_build_object('created_by', $3::text) ELSE '{}'::jsonb END \
                 || CASE WHEN properties->>'author' = $2 \
                         THEN jsonb_build_object('author', $3::text) ELSE '{}'::jsonb END \
             WHERE tenant_id = $1 \
               AND (properties->>'created_by' = $2 OR properties->>'author' = $2)",
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(&pseudonym)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        let deleted_trajectory_event_count = sqlx::query(
            "DELETE FROM memory_trajectory_events WHERE tenant_id = $1 AND user_id = $2",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // Rows that exist only because of the subject, each by its owner
        // column, in this tenant: link jobs of the user's memories, the
        // hindsight notes and error signatures derived from the user's
        // episodes, consents and role assignments.
        let removed_roles: Vec<(String, String)> = sqlx::query_as(
            "SELECT unit_id, role FROM user_roles WHERE tenant_id = $1 AND user_id = $2 \
              ORDER BY unit_id, role",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        for sql in [
            "DELETE FROM tenant_members WHERE tenant_id = $1 AND user_id = $2",
            "DELETE FROM graph_link_jobs WHERE tenant_id = $1 AND user_id = $2",
            "DELETE FROM hindsight_notes WHERE tenant_id = $1 AND user_id = $2",
            "DELETE FROM error_signatures WHERE tenant_id = $1 AND user_id = $2",
            "DELETE FROM gdpr_consents WHERE tenant_id = $1 AND user_id = $2",
            "DELETE FROM user_roles WHERE tenant_id = $1 AND user_id = $2",
        ] {
            sqlx::query(sql)
                .bind(tenant_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }

        // The identity itself is shared by every tenant the user belongs
        // to: it goes only when no other tenant holds a membership or a
        // role of the user, and the user's home tenant (which registered or
        // invited them) is this tenant, unknown, or no longer exists.
        let identity_erased: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM user_roles WHERE user_id = $1) \
                AND NOT EXISTS (SELECT 1 FROM tenant_members WHERE user_id = $1) \
                AND NOT EXISTS ( \
                    SELECT 1 FROM users u JOIN tenants t ON t.id::text = u.home_tenant_id \
                     WHERE u.id::text = $1 AND u.home_tenant_id <> $2)",
        )
        .bind(user_id)
        .bind(tenant_id)
        .fetch_one(&mut *tx)
        .await?;
        if identity_erased {
            sqlx::query("DELETE FROM users WHERE id::text = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }

        pseudonymise_records(&mut tx, tenant_id, user_id, &pseudonym, identity_erased).await?;

        // Every role the erasure removed is audited like a revoke, under the
        // pseudonym.
        let acting_as = Uuid::parse_str(tenant_id).ok();
        let actor_id = actor.and_then(|a| Uuid::parse_str(a).ok());
        for (unit_id, role) in &removed_roles {
            sqlx::query(
                "INSERT INTO governance_audit_log \
                     (action, target_type, target_id, actor_type, actor_id, details, acting_as_tenant_id) \
                 VALUES ('role_revoked', 'user', $1, $2, $3, $4, $5)",
            )
            .bind(&pseudonym)
            .bind(if actor_id.is_some() { "user" } else { "system" })
            .bind(actor_id)
            .bind(serde_json::json!({
                "actorTenantId": tenant_id,
                "unitId": unit_id,
                "role": role,
                "reason": "gdpr_erasure",
            }))
            .bind(acting_as)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "INSERT INTO gdpr_audit_logs (tenant_id, user_id, action, resource_type, resource_id) \
             VALUES ($1, $2, 'right_to_be_forgotten', 'user_data', $2)",
        )
        .bind(tenant_id)
        .bind(&pseudonym)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO gdpr_erasures (tenant_id, pseudonym) VALUES ($1, $2) \
             ON CONFLICT (tenant_id, pseudonym) DO UPDATE SET erased_at = NOW()",
        )
        .bind(tenant_id)
        .bind(&pseudonym)
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(GdprError::from_commit)?;

        let deleted_cache_key_count = match redis {
            Some(redis) => Self::delete_redis_user_keys(redis, tenant_id, user_id).await?,
            None => 0,
        };

        Ok(GdprDeleteResult {
            user_id: user_id.to_string(),
            tenant_id: tenant_id.to_string(),
            deleted_at: Utc::now(),
            deleted_memory_ids: memory_ids,
            deleted_memory_count,
            reassigned_knowledge_count,
            pseudonym,
            deleted_trajectory_event_count,
            deleted_cache_key_count,
        })
    }
}

#[async_trait]
impl GdprOperations for PostgresGdprStorage {
    async fn delete_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
        redis: Option<&redis::aio::ConnectionManager>,
    ) -> Result<GdprDeleteResult, GdprError> {
        self.erase_subject(tenant_id, user_id, None, redis).await
    }

    async fn export_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<UserDataExport, GdprError> {
        // RLS activation via `with_tenant_context` is deferred to Bundle A.3
        // Wave 5 (issue #58). Every query below filters by `tenant_id`
        // explicitly. See the module-level INVARIANT comment.

        let rows = |sql: &'static str| {
            sqlx::query_scalar::<_, serde_json::Value>(sql)
                .bind(tenant_id)
                .bind(user_id)
                .fetch_all(&self.pool)
        };
        let memories = rows(
            "SELECT row_to_json(t)::jsonb FROM memory_entries t \
             WHERE tenant_id = $1 AND user_id = $2 ORDER BY created_at",
        )
        .await?;
        let knowledge_items = rows(
            "SELECT row_to_json(t)::jsonb FROM knowledge_items t WHERE tenant_id = $1 \
             AND (properties->>'created_by' = $2 OR properties->>'author' = $2) \
             ORDER BY created_at",
        )
        .await?;
        let trajectory_events = rows(
            "SELECT row_to_json(t)::jsonb FROM memory_trajectory_events t \
             WHERE tenant_id = $1 AND user_id = $2 ORDER BY id",
        )
        .await?;
        let role_assignments = rows(
            "SELECT row_to_json(t)::jsonb FROM user_roles t \
             WHERE tenant_id = $1 AND user_id = $2 ORDER BY created_at",
        )
        .await?;

        // Export consents
        let consents = self.get_user_consents(tenant_id, user_id).await?;

        // Export audit logs (last 90 days)
        let from = Utc::now() - chrono::Duration::days(90);
        let to = Utc::now();
        let audit_logs = self.get_audit_logs(tenant_id, user_id, from, to).await?;

        Ok(UserDataExport {
            user_id: user_id.to_string(),
            tenant_id: tenant_id.to_string(),
            exported_at: Utc::now(),
            memories,
            knowledge_items,
            trajectory_events,
            role_assignments,
            vector_memories: Vec::new(),
            consents,
            audit_logs,
        })
    }

    async fn anonymize_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
        strategy: AnonymizationStrategy,
    ) -> Result<(), GdprError> {
        // RLS activation via `with_tenant_context` is deferred to Bundle A.3
        // Wave 5 (issue #58). Every query below filters by `tenant_id`
        // explicitly. See the module-level INVARIANT comment.

        // Log the anonymization action
        self.log_data_access(
            tenant_id,
            user_id,
            "anonymize",
            "user_data",
            Some(user_id),
            None,
            None,
        )
        .await?;

        // Anonymize different data types
        self.anonymize_memories(tenant_id, user_id, &strategy)
            .await?;
        self.anonymize_knowledge(tenant_id, user_id, &strategy)
            .await?;

        // Revoke all consents
        sqlx::query(
            r#"
            UPDATE gdpr_consents
            SET granted = false,
                revoked_at = NOW()
            WHERE tenant_id = $1 AND user_id = $2 AND granted = true
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn record_consent(
        &self,
        tenant_id: &str,
        user_id: &str,
        purpose: &str,
        granted: bool,
    ) -> Result<GdprConsent, GdprError> {
        let consent = sqlx::query_as::<_, GdprConsent>(
            r#"
            INSERT INTO gdpr_consents 
                (tenant_id, user_id, purpose, granted, granted_at)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (tenant_id, user_id, purpose)
            DO UPDATE SET
                granted = $4,
                granted_at = CASE WHEN $4 THEN NOW() ELSE gdpr_consents.granted_at END,
                revoked_at = CASE WHEN NOT $4 THEN NOW() ELSE NULL END
            RETURNING *
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(purpose)
        .bind(granted)
        .bind(if granted { Some(Utc::now()) } else { None })
        .fetch_one(&self.pool)
        .await?;

        Ok(consent)
    }

    async fn get_user_consents(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<Vec<GdprConsent>, GdprError> {
        let consents = sqlx::query_as::<_, GdprConsent>(
            r#"
            SELECT * FROM gdpr_consents
            WHERE tenant_id = $1 AND user_id = $2
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(consents)
    }

    async fn revoke_consent(
        &self,
        tenant_id: &str,
        user_id: &str,
        purpose: &str,
    ) -> Result<(), GdprError> {
        sqlx::query(
            r#"
            UPDATE gdpr_consents
            SET granted = false,
                revoked_at = NOW()
            WHERE tenant_id = $1 AND user_id = $2 AND purpose = $3
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(purpose)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn log_data_access(
        &self,
        tenant_id: &str,
        user_id: &str,
        action: &str,
        resource_type: &str,
        resource_id: Option<&str>,
        ip_address: Option<&str>,
        user_agent: Option<&str>,
    ) -> Result<(), GdprError> {
        sqlx::query(
            r#"
            INSERT INTO gdpr_audit_logs
                (tenant_id, user_id, action, resource_type, resource_id, ip_address, user_agent)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(action)
        .bind(resource_type)
        .bind(resource_id)
        .bind(ip_address)
        .bind(user_agent)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn get_audit_logs(
        &self,
        tenant_id: &str,
        user_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<GdprAuditLog>, GdprError> {
        let logs = sqlx::query_as::<_, GdprAuditLog>(
            r#"
            SELECT * FROM gdpr_audit_logs
            WHERE tenant_id = $1 
                AND user_id = $2
                AND created_at >= $3
                AND created_at <= $4
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;

        Ok(logs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anonymization_strategy() {
        let strategy = AnonymizationStrategy::default();
        assert!(matches!(strategy, AnonymizationStrategy::Redact));
    }

    #[test]
    fn test_user_data_export_structure() {
        let export = UserDataExport {
            user_id: "user-123".to_string(),
            tenant_id: "tenant-456".to_string(),
            exported_at: Utc::now(),
            memories: vec![],
            knowledge_items: vec![],
            trajectory_events: vec![],
            role_assignments: vec![],
            vector_memories: vec![],
            consents: vec![],
            audit_logs: vec![],
        };

        assert_eq!(export.user_id, "user-123");
        assert_eq!(export.tenant_id, "tenant-456");
    }

    #[test]
    fn test_gdpr_delete_result_structure() {
        let result = GdprDeleteResult {
            user_id: "user-123".to_string(),
            tenant_id: "tenant-456".to_string(),
            deleted_at: Utc::now(),
            deleted_memory_ids: vec!["mem-1".to_string(), "mem-2".to_string()],
            deleted_memory_count: 2,
            reassigned_knowledge_count: 1,
            pseudonym: "p".to_string(),
            deleted_trajectory_event_count: 0,
            deleted_cache_key_count: 5,
        };

        assert_eq!(result.user_id, "user-123");
        assert_eq!(result.tenant_id, "tenant-456");
        assert_eq!(result.deleted_memory_ids.len(), 2);
        assert_eq!(result.deleted_memory_count, 2);
        assert_eq!(result.reassigned_knowledge_count, 1);
        assert_eq!(result.deleted_cache_key_count, 5);
    }

    #[test]
    fn test_gdpr_error_variants() {
        let cache_err = GdprError::CacheDeletion("SCAN failed: connection refused".to_string());
        assert!(cache_err.to_string().contains("SCAN failed"));

        let not_found = GdprError::UserNotFound("user-xyz".to_string());
        assert!(not_found.to_string().contains("user-xyz"));
    }
}
