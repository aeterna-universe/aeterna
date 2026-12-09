use crate::tools::Tool;
use async_trait::async_trait;
use mk_core::types::TenantContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use sync::bridge::SyncManager;
use validator::Validate;

pub struct SyncNowTool {
    sync_manager: Arc<SyncManager>,
}

impl SyncNowTool {
    pub fn new(sync_manager: Arc<SyncManager>) -> Self {
        Self { sync_manager }
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Validate)]
pub struct SyncNowparams {
    #[serde(default)]
    pub force: bool,
    #[serde(rename = "tenantContext")]
    pub tenant_context: Option<TenantContext>,
}

#[async_trait]
impl Tool for SyncNowTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Developer
    }

    fn name(&self) -> &str {
        "sync_now"
    }

    fn description(&self) -> &str {
        "Trigger manual synchronization between memory and knowledge systems."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "force": {
                    "type": "boolean",
                    "description": "Force full sync (ignore delta detection)",
                    "default": false
                },
                "tenantContext": { "$ref": "#/definitions/TenantContext" }
            }
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let p: SyncNowparams = serde_json::from_value(params)?;
        p.validate()?;

        let ctx = crate::tools::caller_context(p.tenant_context).ok_or("Missing tenant context")?;

        if p.force {
            self.sync_manager.sync_all(ctx).await?;
        } else {
            self.sync_manager.sync_incremental(ctx).await?;
        }

        Ok(json!({
            "success": true,
            "message": "Synchronization completed"
        }))
    }
}

pub struct SyncStatusTool {
    sync_manager: Arc<SyncManager>,
}

impl SyncStatusTool {
    pub fn new(sync_manager: Arc<SyncManager>) -> Self {
        Self { sync_manager }
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Validate)]
pub struct SyncStatusParams {
    #[serde(rename = "tenantContext")]
    pub tenant_context: Option<TenantContext>,
}

#[async_trait]
impl Tool for SyncStatusTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::Member
    }

    fn name(&self) -> &str {
        "sync_status"
    }

    fn description(&self) -> &str {
        "Check the current sync status, including last sync time and health."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "tenantContext": { "$ref": "#/definitions/TenantContext" }
            }
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let p: SyncStatusParams = serde_json::from_value(params)?;
        p.validate()?;

        let ctx = crate::tools::caller_context(p.tenant_context).ok_or("Missing tenant context")?;

        let state = self.sync_manager.get_state(&ctx.tenant_id).await?;

        Ok(json!({
            "success": true,
            "healthy": state.failed_items.is_empty() && state.federation_conflicts.is_empty(),
            "lastSyncAt": state.last_sync_at,
            "failedItems": state.failed_items.len(),
            "federationConflicts": state.federation_conflicts,
            "stats": {
                "totalSyncs": state.stats.total_syncs,
                "totalItemsSynced": state.stats.total_items_synced,
                "totalConflicts": state.stats.total_conflicts,
                "totalGovernanceBlocks": state.stats.total_governance_blocks,
                "avgSyncDurationMs": state.stats.avg_sync_duration_ms,
                "driftScore": state.stats.drift_score,
                "policyViolations": state.stats.policy_violations
            }
        }))
    }
}

pub struct ResolveFederationConflictTool {
    sync_manager: Arc<SyncManager>,
}

impl ResolveFederationConflictTool {
    pub fn new(sync_manager: Arc<SyncManager>) -> Self {
        Self { sync_manager }
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Validate)]
pub struct ResolveFederationConflictParams {
    pub upstream_id: String,
    pub resolution: String,
    #[serde(rename = "tenantContext")]
    pub tenant_context: Option<TenantContext>,
}

#[async_trait]
impl Tool for ResolveFederationConflictTool {
    fn required_role(&self) -> crate::tools::RoleFloor {
        crate::tools::RoleFloor::TenantAdmin
    }

    fn name(&self) -> &str {
        "knowledge_resolve_conflict"
    }

    fn description(&self) -> &str {
        "Resolve a federation conflict by choosing a resolution strategy (ours, theirs, manual)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "upstream_id": {
                    "type": "string",
                    "description": "ID of the upstream with conflict"
                },
                "resolution": {
                    "type": "string",
                    "description": "Resolution strategy: ours, theirs, or manual",
                    "enum": ["ours", "theirs", "manual"]
                },
                "tenantContext": { "$ref": "#/definitions/TenantContext" }
            },
            "required": ["upstream_id", "resolution"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let p: ResolveFederationConflictParams = serde_json::from_value(params)?;
        p.validate()?;

        let ctx = crate::tools::caller_context(p.tenant_context).ok_or("Missing tenant context")?;

        self.sync_manager
            .resolve_federation_conflict(ctx.tenant_id, &p.upstream_id, &p.resolution)
            .await?;

        Ok(json!({
            "success": true,
            "message": format!("Conflict for {} resolved as {}", p.upstream_id, p.resolution)
        }))
    }
}
