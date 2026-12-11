//! Core traits for memory-knowledge system

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Storage backend trait for extensible storage implementations
#[async_trait]
pub trait StorageBackend: Send + Sync {
    type Error;

    /// The role store used to authorise privileged operations
    /// ([`crate::authz`]). `None` (the default) makes every privileged
    /// operation through this backend fail closed.
    fn grant_store(&self) -> Option<&dyn crate::authz::GrantStore> {
        None
    }

    async fn store(
        &self,
        ctx: crate::types::TenantContext,
        key: &str,
        value: &[u8],
    ) -> Result<(), Self::Error>;

    async fn retrieve(
        &self,
        ctx: crate::types::TenantContext,
        key: &str,
    ) -> Result<Option<Vec<u8>>, Self::Error>;

    async fn delete(&self, ctx: crate::types::TenantContext, key: &str) -> Result<(), Self::Error>;

    async fn exists(
        &self,
        ctx: crate::types::TenantContext,
        key: &str,
    ) -> Result<bool, Self::Error>;

    async fn get_ancestors(
        &self,
        ctx: crate::types::TenantContext,
        unit_id: &str,
    ) -> Result<Vec<crate::types::OrganizationalUnit>, Self::Error>;

    async fn get_descendants(
        &self,
        ctx: crate::types::TenantContext,
        unit_id: &str,
    ) -> Result<Vec<crate::types::OrganizationalUnit>, Self::Error>;

    async fn get_unit_policies(
        &self,
        ctx: crate::types::TenantContext,
        unit_id: &str,
    ) -> Result<Vec<crate::types::Policy>, Self::Error>;

    async fn create_unit(&self, unit: &crate::types::OrganizationalUnit)
    -> Result<(), Self::Error>;

    async fn get_unit_by_id(
        &self,
        unit_id: &str,
        tenant_id: &str,
    ) -> Result<Option<crate::types::OrganizationalUnit>, Self::Error>;

    async fn update_unit(&self, unit: &crate::types::OrganizationalUnit)
    -> Result<(), Self::Error>;

    async fn delete_unit(&self, unit_id: &str, tenant_id: &str) -> Result<(), Self::Error>;

    async fn list_unit_members(
        &self,
        unit_id: &str,
        tenant_id: &str,
    ) -> Result<Vec<(crate::types::UserId, crate::types::RoleIdentifier)>, Self::Error>;

    async fn assign_team_to_project(
        &self,
        project_id: &str,
        team_id: &str,
        tenant_id: &str,
        assignment_type: &str,
    ) -> Result<(), Self::Error>;

    async fn remove_team_from_project(
        &self,
        project_id: &str,
        team_id: &str,
        tenant_id: &str,
    ) -> Result<(), Self::Error>;

    async fn list_project_team_assignments(
        &self,
        project_id: &str,
        tenant_id: &str,
    ) -> Result<Vec<(String, String)>, Self::Error>;

    async fn get_effective_roles_at_scope(
        &self,
        user_id: &crate::types::UserId,
        tenant_id: &crate::types::TenantId,
        unit_id: &str,
    ) -> Result<Vec<crate::types::RoleIdentifier>, Self::Error>;

    async fn add_unit_policy(
        &self,
        ctx: &crate::types::TenantContext,
        unit_id: &str,
        policy: &crate::types::Policy,
    ) -> Result<(), Self::Error>;

    async fn assign_role(
        &self,
        user_id: &crate::types::UserId,
        tenant_id: &crate::types::TenantId,
        unit_id: &str,
        role: crate::types::RoleIdentifier,
    ) -> Result<(), Self::Error>;

    async fn remove_role(
        &self,
        user_id: &crate::types::UserId,
        tenant_id: &crate::types::TenantId,
        unit_id: &str,
        role: crate::types::RoleIdentifier,
    ) -> Result<(), Self::Error>;

    async fn store_drift_result(
        &self,
        result: crate::types::DriftResult,
    ) -> Result<(), Self::Error>;

    async fn get_latest_drift_result(
        &self,
        ctx: crate::types::TenantContext,
        project_id: &str,
    ) -> Result<Option<crate::types::DriftResult>, Self::Error>;

    async fn list_all_units(&self) -> Result<Vec<crate::types::OrganizationalUnit>, Self::Error>;
    async fn record_job_status(
        &self,
        job_name: &str,
        tenant_id: &str,
        status: &str,
        message: Option<&str>,
        started_at: i64,
        finished_at: Option<i64>,
    ) -> Result<(), Self::Error>;

    async fn get_governance_events(
        &self,
        ctx: crate::types::TenantContext,
        since_timestamp: i64,
        limit: usize,
    ) -> Result<Vec<crate::types::GovernanceEvent>, Self::Error>;

    async fn create_suppression(
        &self,
        suppression: crate::types::DriftSuppression,
    ) -> Result<(), Self::Error>;

    async fn list_suppressions(
        &self,
        ctx: crate::types::TenantContext,
        project_id: &str,
    ) -> Result<Vec<crate::types::DriftSuppression>, Self::Error>;

    async fn delete_suppression(
        &self,
        ctx: crate::types::TenantContext,
        suppression_id: &str,
    ) -> Result<(), Self::Error>;

    async fn get_drift_config(
        &self,
        ctx: crate::types::TenantContext,
        project_id: &str,
    ) -> Result<Option<crate::types::DriftConfig>, Self::Error>;

    async fn save_drift_config(&self, config: crate::types::DriftConfig)
    -> Result<(), Self::Error>;

    async fn persist_event(&self, event: crate::types::PersistentEvent) -> Result<(), Self::Error>;

    async fn get_pending_events(
        &self,
        ctx: crate::types::TenantContext,
        limit: usize,
    ) -> Result<Vec<crate::types::PersistentEvent>, Self::Error>;

    async fn update_event_status(
        &self,
        event_id: &str,
        status: crate::types::EventStatus,
        error: Option<String>,
    ) -> Result<(), Self::Error>;

    async fn get_dead_letter_events(
        &self,
        ctx: crate::types::TenantContext,
        limit: usize,
    ) -> Result<Vec<crate::types::PersistentEvent>, Self::Error>;

    async fn check_idempotency(
        &self,
        consumer_group: &str,
        idempotency_key: &str,
    ) -> Result<bool, Self::Error>;

    async fn record_consumer_state(
        &self,
        state: crate::types::ConsumerState,
    ) -> Result<(), Self::Error>;

    async fn get_event_metrics(
        &self,
        ctx: crate::types::TenantContext,
        period_start: i64,
        period_end: i64,
    ) -> Result<Vec<crate::types::EventDeliveryMetrics>, Self::Error>;

    async fn record_event_metrics(
        &self,
        metrics: crate::types::EventDeliveryMetrics,
    ) -> Result<(), Self::Error>;
}

/// Health check capability for service monitoring
pub trait HealthCheck: Send + Sync {
    fn health_check(&self) -> Result<HealthStatus, Box<dyn std::error::Error + Send + Sync>>;
}

/// Health status for service monitoring
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HealthStatus {
    Healthy,
    Degraded,
    Unhealthy,
}

#[async_trait]
pub trait MemoryProviderAdapter: Send + Sync {
    type Error;

    async fn add(
        &self,
        ctx: crate::types::TenantContext,
        entry: crate::types::MemoryEntry,
    ) -> Result<String, Self::Error>;

    async fn search(
        &self,
        ctx: crate::types::TenantContext,
        query_vector: Vec<f32>,
        limit: usize,
        filters: std::collections::HashMap<String, serde_json::Value>,
    ) -> Result<Vec<crate::types::MemoryEntry>, Self::Error>;

    async fn get(
        &self,
        ctx: crate::types::TenantContext,
        id: &str,
    ) -> Result<Option<crate::types::MemoryEntry>, Self::Error>;

    async fn update(
        &self,
        ctx: crate::types::TenantContext,
        entry: crate::types::MemoryEntry,
    ) -> Result<(), Self::Error>;

    async fn delete(&self, ctx: crate::types::TenantContext, id: &str) -> Result<(), Self::Error>;

    async fn list(
        &self,
        ctx: crate::types::TenantContext,
        layer: crate::types::MemoryLayer,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<(Vec<crate::types::MemoryEntry>, Option<String>), Self::Error>;

    /// Change only the fields named in `patch` on entry `id`; a missing
    /// entry, or one that fails `patch.condition`, is left alone (`Ok`).
    ///
    /// Providers whose store can update fields in place should override
    /// this so that concurrent patches of different fields cannot overwrite
    /// each other. The default is a read-modify-write through [`get`] and
    /// [`update`], which is only safe with a single writer per entry.
    ///
    /// [`get`]: MemoryProviderAdapter::get
    /// [`update`]: MemoryProviderAdapter::update
    async fn patch(
        &self,
        ctx: crate::types::TenantContext,
        id: &str,
        patch: crate::types::MemoryPatch,
    ) -> Result<(), Self::Error> {
        if patch.is_empty() {
            return Ok(());
        }
        let Some(mut entry) = self.get(ctx.clone(), id).await? else {
            return Ok(());
        };
        if !patch.matches(&entry) {
            return Ok(());
        }
        patch.apply_to(&mut entry);
        self.update(ctx, entry).await
    }

    /// Write an archived memory back for `tenant_id` (backup import),
    /// keeping the owner stamps it carries. The entry's tenant is set to
    /// `tenant_id` whatever the archive says, and an id stored for another
    /// tenant is never overwritten ([`RestoreOutcome::ForeignTenant`]). With
    /// `dry_run` nothing is written; the outcome says what would happen.
    ///
    /// The default reports [`RestoreOutcome::Unsupported`].
    ///
    /// [`RestoreOutcome::ForeignTenant`]: crate::types::RestoreOutcome::ForeignTenant
    /// [`RestoreOutcome::Unsupported`]: crate::types::RestoreOutcome::Unsupported
    async fn restore(
        &self,
        tenant_id: &crate::types::TenantId,
        entry: crate::types::MemoryEntry,
        mode: crate::types::RestoreMode,
        dry_run: bool,
    ) -> Result<crate::types::RestoreOutcome, Self::Error> {
        let _ = (tenant_id, entry, mode, dry_run);
        Ok(crate::types::RestoreOutcome::Unsupported)
    }
}

#[async_trait]
pub trait KnowledgeRepository: Send + Sync {
    type Error;

    async fn get(
        &self,
        ctx: crate::types::TenantContext,
        layer: crate::types::KnowledgeLayer,
        path: &str,
    ) -> Result<Option<crate::types::KnowledgeEntry>, Self::Error>;

    async fn store(
        &self,
        ctx: crate::types::TenantContext,
        entry: crate::types::KnowledgeEntry,
        message: &str,
    ) -> Result<String, Self::Error>;

    async fn list(
        &self,
        ctx: crate::types::TenantContext,
        layer: crate::types::KnowledgeLayer,
        prefix: &str,
    ) -> Result<Vec<crate::types::KnowledgeEntry>, Self::Error>;

    async fn delete(
        &self,
        ctx: crate::types::TenantContext,
        layer: crate::types::KnowledgeLayer,
        path: &str,
        message: &str,
    ) -> Result<String, Self::Error>;

    async fn get_head_commit(
        &self,
        ctx: crate::types::TenantContext,
    ) -> Result<Option<String>, Self::Error>;

    async fn get_affected_items(
        &self,
        ctx: crate::types::TenantContext,
        since_commit: &str,
    ) -> Result<Vec<(crate::types::KnowledgeLayer, String)>, Self::Error>;

    async fn search(
        &self,
        ctx: crate::types::TenantContext,
        query: &str,
        layers: Vec<crate::types::KnowledgeLayer>,
        limit: usize,
    ) -> Result<Vec<crate::types::KnowledgeEntry>, Self::Error>;

    async fn update_status(
        &self,
        _ctx: crate::types::TenantContext,
        _layer: crate::types::KnowledgeLayer,
        _path: &str,
        _new_status: crate::types::KnowledgeStatus,
        _message: &str,
    ) -> Result<String, Self::Error> {
        panic!("KnowledgeRepository::update_status is not implemented")
    }

    async fn promote(
        &self,
        _ctx: crate::types::TenantContext,
        _source_layer: crate::types::KnowledgeLayer,
        _target_layer: crate::types::KnowledgeLayer,
        _path: &str,
        _message: &str,
    ) -> Result<String, Self::Error> {
        panic!("KnowledgeRepository::promote is not implemented")
    }

    fn root_path(&self) -> Option<std::path::PathBuf>;

    async fn store_promotion_request(
        &self,
        _ctx: crate::types::TenantContext,
        _request: crate::types::PromotionRequest,
    ) -> Result<crate::types::PromotionRequest, Self::Error> {
        panic!("KnowledgeRepository::store_promotion_request is not implemented")
    }

    async fn get_promotion_request(
        &self,
        _ctx: crate::types::TenantContext,
        _id: &str,
    ) -> Result<Option<crate::types::PromotionRequest>, Self::Error> {
        panic!("KnowledgeRepository::get_promotion_request is not implemented")
    }

    async fn update_promotion_request(
        &self,
        _ctx: crate::types::TenantContext,
        _request: crate::types::PromotionRequest,
    ) -> Result<crate::types::PromotionRequest, Self::Error> {
        panic!("KnowledgeRepository::update_promotion_request is not implemented")
    }

    async fn list_promotion_requests(
        &self,
        _ctx: crate::types::TenantContext,
        _status: Option<crate::types::PromotionRequestStatus>,
    ) -> Result<Vec<crate::types::PromotionRequest>, Self::Error> {
        panic!("KnowledgeRepository::list_promotion_requests is not implemented")
    }

    async fn store_relation(
        &self,
        _ctx: crate::types::TenantContext,
        _relation: crate::types::KnowledgeRelation,
    ) -> Result<crate::types::KnowledgeRelation, Self::Error> {
        panic!("KnowledgeRepository::store_relation is not implemented")
    }

    async fn get_relations_for_item(
        &self,
        _ctx: crate::types::TenantContext,
        _item_id: &str,
    ) -> Result<Vec<crate::types::KnowledgeRelation>, Self::Error> {
        panic!("KnowledgeRepository::get_relations_for_item is not implemented")
    }
}

#[async_trait]
pub trait AuthorizationService: Send + Sync {
    type Error;

    async fn check_permission(
        &self,
        ctx: &crate::types::TenantContext,
        action: &str,
        resource: &str,
    ) -> Result<bool, Self::Error>;

    async fn get_user_roles(
        &self,
        ctx: &crate::types::TenantContext,
    ) -> Result<Vec<crate::types::RoleIdentifier>, Self::Error>;

    async fn assign_role(
        &self,
        ctx: &crate::types::TenantContext,
        user_id: &crate::types::UserId,
        role: crate::types::RoleIdentifier,
    ) -> Result<(), Self::Error>;

    async fn remove_role(
        &self,
        ctx: &crate::types::TenantContext,
        user_id: &crate::types::UserId,
        role: crate::types::RoleIdentifier,
    ) -> Result<(), Self::Error>;
}

#[async_trait]
pub trait ContextHooks: Send + Sync {
    async fn on_session_start(
        &self,
        ctx: crate::types::TenantContext,
        session_id: &str,
    ) -> anyhow::Result<()>;
    async fn on_session_end(
        &self,
        ctx: crate::types::TenantContext,
        session_id: &str,
    ) -> anyhow::Result<()>;
    async fn on_message(
        &self,
        ctx: crate::types::TenantContext,
        session_id: &str,
        message: &str,
    ) -> anyhow::Result<()>;
    async fn on_tool_use(
        &self,
        ctx: crate::types::TenantContext,
        session_id: &str,
        tool_name: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<()>;
}

#[async_trait]
pub trait EmbeddingService: Send + Sync {
    type Error;

    async fn embed(&self, text: &str) -> Result<Vec<f32>, Self::Error>;

    fn dimension(&self) -> usize;

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, Self::Error> {
        let mut results = Vec::with_capacity(texts.len());
        for text in texts {
            results.push(self.embed(text).await?);
        }
        Ok(results)
    }
}

#[async_trait]
pub trait EventPublisher: Send + Sync {
    type Error;

    async fn publish(&self, event: crate::types::GovernanceEvent) -> Result<(), Self::Error>;

    async fn subscribe(
        &self,
        channels: &[&str],
    ) -> Result<tokio::sync::mpsc::Receiver<crate::types::GovernanceEvent>, Self::Error>;
}

/// LLM service trait for text generation and reasoning
#[async_trait]
pub trait LlmService: Send + Sync {
    type Error;

    /// Generates text based on a prompt
    async fn generate(&self, prompt: &str) -> Result<String, Self::Error>;

    /// Analyzes content against a set of policies
    async fn analyze_drift(
        &self,
        content: &str,
        policies: &[crate::types::Policy],
    ) -> Result<crate::types::ValidationResult, Self::Error>;
}

/// Result from RLM-based context assembly
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RlmAssemblyResult {
    /// Assembled content from RLM execution
    pub content: String,
    /// Memory IDs involved in the assembly
    pub involved_memory_ids: Vec<String>,
    /// Whether the result was synthesized via RLM
    pub rlm_synthesized: bool,
    /// Number of decomposition steps taken
    pub steps: usize,
    /// Total reward from the trajectory (for training feedback)
    pub total_reward: f32,
}

/// RLM Assembly Service trait for complex context assembly
///
/// This trait abstracts the RLM (Recursive Language Model) execution
/// for the ContextAssembler, allowing the knowledge crate to use RLM
/// functionality without depending on the memory crate directly.
#[async_trait]
pub trait RlmAssemblyService: Send + Sync {
    /// Checks if a query should be routed to RLM based on complexity
    fn should_use_rlm(&self, query_text: &str) -> bool;

    /// Computes the complexity score of a query (0.0 to 1.0)
    fn compute_complexity(&self, query_text: &str) -> f32;

    /// Executes RLM-based assembly for a complex query
    ///
    /// # Arguments
    /// * `query_text` - The search/assembly query
    /// * `tenant` - The tenant context for scoping
    ///
    /// # Returns
    /// Result containing the assembled content and metadata
    async fn execute_assembly(
        &self,
        query_text: &str,
        tenant: &crate::types::TenantContext,
    ) -> Result<RlmAssemblyResult, anyhow::Error>;
}

#[async_trait]
pub trait TenantConfigProvider: Send + Sync {
    type Error;

    async fn get_config(
        &self,
        tenant_id: &crate::types::TenantId,
    ) -> Result<Option<crate::types::TenantConfigDocument>, Self::Error>;

    async fn list_configs(&self) -> Result<Vec<crate::types::TenantConfigDocument>, Self::Error>;

    async fn upsert_config(
        &self,
        config: crate::types::TenantConfigDocument,
    ) -> Result<crate::types::TenantConfigDocument, Self::Error>;

    async fn set_secret_entry(
        &self,
        tenant_id: &crate::types::TenantId,
        secret: crate::types::TenantSecretEntry,
    ) -> Result<crate::types::TenantSecretReference, Self::Error>;

    async fn delete_secret_entry(
        &self,
        tenant_id: &crate::types::TenantId,
        logical_name: &str,
    ) -> Result<bool, Self::Error>;

    /// Retrieve the plaintext bytes of a tenant secret by its logical name.
    ///
    /// Returns `None` if no secret with the given logical name exists for
    /// this tenant. The returned [`crate::SecretBytes`] zeroizes on drop and
    /// never leaks through `Debug` / `Display` / `Serialize` \u2014 callers MUST
    /// consume the value directly and drop it; they MUST NOT copy it into
    /// `String`, log it, or serialize it to another transport.
    async fn get_secret_bytes(
        &self,
        tenant_id: &crate::types::TenantId,
        logical_name: &str,
    ) -> Result<Option<crate::SecretBytes>, Self::Error>;

    async fn validate(
        &self,
        config: &crate::types::TenantConfigDocument,
    ) -> Result<(), Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEmbeddingService;

    #[async_trait]
    impl EmbeddingService for TestEmbeddingService {
        type Error = Box<dyn std::error::Error + Send + Sync>;

        async fn embed(&self, text: &str) -> Result<Vec<f32>, Self::Error> {
            Ok(vec![text.len() as f32; 128])
        }

        fn dimension(&self) -> usize {
            128
        }
    }

    #[tokio::test]
    async fn test_embedding_service_default_embed_batch() {
        let service = TestEmbeddingService;

        let texts = vec![
            "short".to_string(),
            "medium text".to_string(),
            "this is a longer text".to_string(),
        ];

        let embeddings = service.embed_batch(&texts).await.unwrap();

        assert_eq!(embeddings.len(), 3);
        assert_eq!(embeddings[0].len(), 128);
        assert_eq!(embeddings[1].len(), 128);
        assert_eq!(embeddings[2].len(), 128);

        assert_eq!(embeddings[0][0], 5.0);
        assert_eq!(embeddings[1][0], 11.0);
        assert_eq!(embeddings[2][0], 21.0);
    }

    #[tokio::test]
    async fn test_embedding_service_dimension() {
        let service = TestEmbeddingService;
        assert_eq!(service.dimension(), 128);
    }

    #[tokio::test]
    async fn test_embedding_service_embed_batch_empty() {
        let service = TestEmbeddingService;
        let texts: Vec<String> = vec![];
        let embeddings = service.embed_batch(&texts).await.unwrap();
        assert!(embeddings.is_empty());
    }

    #[test]
    fn test_health_status_derive() {
        let healthy = HealthStatus::Healthy;
        let degraded = HealthStatus::Degraded;
        let unhealthy = HealthStatus::Unhealthy;

        assert_eq!(healthy.clone(), HealthStatus::Healthy);
        assert_ne!(healthy, degraded);
        assert_ne!(degraded, unhealthy);

        let json = serde_json::to_string(&healthy).unwrap();
        assert!(json.contains("Healthy"));
    }
}

/// Registry of platform-owned Git provider connections.
///
/// A connection stores GitHub App identity (app_id, installation_id, PEM ref)
/// once at the platform level.  Tenants are granted visibility by a
/// PlatformAdmin and reference the connection by ID in their repository
/// binding.  No certificate material is duplicated per tenant.
#[async_trait]
pub trait GitProviderConnectionRegistry: Send + Sync {
    type Error;

    /// Create a new platform-owned connection.
    async fn create_connection(
        &self,
        connection: crate::types::GitProviderConnection,
    ) -> Result<crate::types::GitProviderConnection, Self::Error>;

    /// Fetch a connection by its stable ID.
    async fn get_connection(
        &self,
        id: &str,
    ) -> Result<Option<crate::types::GitProviderConnection>, Self::Error>;

    /// List all platform-owned connections (PlatformAdmin view).
    async fn list_connections(
        &self,
    ) -> Result<Vec<crate::types::GitProviderConnection>, Self::Error>;

    /// List connections visible to a specific tenant.
    async fn list_connections_for_tenant(
        &self,
        tenant_id: &crate::types::TenantId,
    ) -> Result<Vec<crate::types::GitProviderConnection>, Self::Error>;

    /// Grant a tenant visibility of a connection.
    async fn grant_tenant_visibility(
        &self,
        connection_id: &str,
        tenant_id: &crate::types::TenantId,
    ) -> Result<(), Self::Error>;

    /// Revoke a tenant's visibility of a connection.
    async fn revoke_tenant_visibility(
        &self,
        connection_id: &str,
        tenant_id: &crate::types::TenantId,
    ) -> Result<(), Self::Error>;

    /// Returns `true` when the tenant is allowed to use the connection.
    async fn tenant_can_use(
        &self,
        connection_id: &str,
        tenant_id: &crate::types::TenantId,
    ) -> Result<bool, Self::Error>;
}

// ── Task 9.8: Promotion Notification Service ─────────────────────────────────

/// A promotion lifecycle notification event sent to interested parties.
#[derive(Debug, Clone)]
pub struct PromotionNotification {
    /// The kind of lifecycle event that triggered this notification.
    pub event_type: PromotionNotificationEventType,
    /// The promotion request identifier.
    pub promotion_id: String,
    /// The source item that was nominated for promotion.
    pub source_item_id: String,
    /// The user who originated the promotion request (the proposer).
    pub proposer_id: crate::types::UserId,
    /// Optional human-readable reason / decision comment.
    pub reason: Option<String>,
    /// Tenant this notification belongs to.
    pub tenant_id: crate::types::TenantId,
}

/// Discriminant for a `PromotionNotification`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionNotificationEventType {
    /// The promotion request was submitted and is awaiting review.
    Requested,
    /// The promotion request was approved by a reviewer.
    Approved,
    /// The promotion request was rejected by a reviewer.
    Rejected,
    /// The promotion was retargeted to a different layer.
    Retargeted,
    /// The promotion was applied and the promoted item was stored.
    Applied,
}

/// Delivers promotion lifecycle notifications to interested parties.
///
/// Implementations are responsible for routing the notification to proposers,
/// reviewers, and any impacted dependents (task 9.8).  The default no-op
/// implementation is used when no notification service is wired in.
#[async_trait]
pub trait NotificationService: Send + Sync {
    /// Called after a promotion lifecycle event occurs.
    ///
    /// Implementations SHOULD NOT block — fire-and-forget delivery is preferred.
    /// Returning an error is logged but does not fail the originating request.
    async fn notify_promotion(&self, notification: PromotionNotification) -> anyhow::Result<()>;
}

/// No-op implementation used when no `NotificationService` is configured.
pub struct NoOpNotificationService;

#[async_trait]
impl NotificationService for NoOpNotificationService {
    async fn notify_promotion(&self, _notification: PromotionNotification) -> anyhow::Result<()> {
        Ok(())
    }
}
