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
    pub deleted_knowledge_count: u64,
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

#[async_trait]
impl GdprOperations for PostgresGdprStorage {
    async fn delete_user_data(
        &self,
        tenant_id: &str,
        user_id: &str,
        redis: Option<&redis::aio::ConnectionManager>,
    ) -> Result<GdprDeleteResult, GdprError> {
        // RLS activation via `with_tenant_context` is deferred to Bundle A.3
        // Wave 5 (issue #58). Every query below filters by `tenant_id`
        // explicitly, which is the real defense-in-depth mechanism. See the
        // module-level INVARIANT comment for rationale.

        self.log_data_access(
            tenant_id,
            user_id,
            "right_to_be_forgotten",
            "user_data",
            Some(user_id),
            None,
            None,
        )
        .await?;

        let memory_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM memory_entries WHERE tenant_id = $1 AND user_id = $2",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        let deleted_memory_count =
            sqlx::query("DELETE FROM memory_entries WHERE tenant_id = $1 AND user_id = $2")
                .bind(tenant_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?
                .rows_affected();

        let deleted_knowledge_count = sqlx::query(
            "DELETE FROM knowledge_items WHERE tenant_id = $1 \
             AND (properties->>'created_by' = $2 OR properties->>'author' = $2)",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?
        .rows_affected();

        let deleted_trajectory_event_count = sqlx::query(
            "DELETE FROM memory_trajectory_events WHERE tenant_id = $1 AND user_id = $2",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?
        .rows_affected();

        sqlx::query(
            "UPDATE gdpr_consents SET granted = false, revoked_at = NOW() \
             WHERE tenant_id = $1 AND user_id = $2 AND granted = true",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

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
            deleted_knowledge_count,
            deleted_trajectory_event_count,
            deleted_cache_key_count,
        })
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
            deleted_knowledge_count: 1,
            deleted_trajectory_event_count: 0,
            deleted_cache_key_count: 5,
        };

        assert_eq!(result.user_id, "user-123");
        assert_eq!(result.tenant_id, "tenant-456");
        assert_eq!(result.deleted_memory_ids.len(), 2);
        assert_eq!(result.deleted_memory_count, 2);
        assert_eq!(result.deleted_knowledge_count, 1);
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
