//! Service-token validation pipeline (B2 §10.3 + §10.5).
//!
//! Service tokens are minted by §10.2 (`POST /api/v1/auth/tokens`) as
//! `agents` rows with `agent_type='service'`. This module is the READ
//! side of that lifecycle: given a decoded [`PluginIdentity`] whose
//! `token_type == "service"`, it converts the identity into a
//! [`ServicePrincipal`] that downstream middleware (§10.5,
//! [`require_capability`]) can use for capability checks.
//!
//! ## Validation pipeline
//!
//! 1. Short-circuit on non-service tokens (`token_type != "service"`).
//! 2. Extract the agent UUID from the `sub` claim.
//! 3. Read the `agents` row from Postgres and branch on its status,
//!    expiry and tenant.
//!
//! ## Revocation across replicas
//!
//! There is no cache: every request bearing a service token reads its
//! `agents` row (one primary-key lookup in the database every replica
//! shares). A revocation (`agents.status = 'revoked'`) therefore takes
//! effect on every replica for the next request, with or without Redis.
//! An earlier per-replica cache let a revoked token keep working for up
//! to 60s on replicas that had just seen it (and indefinitely racy with
//! Redis: a replica re-warming the entry after the revoke's `DEL`).
//!
//! ## What this module does NOT do
//!
//! - JWT decode — that's `plugin_auth::validate_plugin_bearer`; we
//!   accept already-decoded [`PluginIdentity`].
//! - Capability enforcement is right here: [`require_capability`].
//! - Issuance — that's `service_tokens::mint_handler`.
//! - Revocation write — that's `service_tokens::revoke_handler`.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::server::AppState;
use crate::server::plugin_auth::{PluginIdentity, PluginTokenClaims};

/// The `agents` columns that gate a request.
#[derive(Debug, Clone)]
pub struct AgentRecord {
    pub status: AgentStatus,
    pub tenant_id: Uuid,
    pub capabilities: Vec<String>,
    pub expires_at: DateTime<Utc>,
}

/// Normalized agent status. `agents.status` is a `TEXT` column in
/// Postgres; we only care about the two terminal values for gating
/// and collapse anything else into `Unknown` so a bad write cannot
/// accidentally grant access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Active,
    Revoked,
    Unknown,
}

impl AgentStatus {
    pub fn from_db(s: &str) -> Self {
        match s {
            "active" => AgentStatus::Active,
            "revoked" => AgentStatus::Revoked,
            _ => AgentStatus::Unknown,
        }
    }
}

/// Fully-validated service principal. Produced only when the token
/// passed every §10.5 check: signature, `token_type='service'`,
/// agent row exists, `status='active'`, not expired, and the stored
/// `tenant_id` matches the claim's `tenant_id`.
#[derive(Debug, Clone)]
pub struct ServicePrincipal {
    pub agent_id: Uuid,
    pub tenant_id: Uuid,
    pub scopes: Vec<String>,
}

impl ServicePrincipal {
    /// Whether the token was minted instance-scoped
    /// ([`crate::server::service_tokens::INSTANCE_CAPABILITY`]).
    #[must_use]
    pub fn is_instance(&self) -> bool {
        self.scopes
            .iter()
            .any(|s| s == crate::server::service_tokens::INSTANCE_CAPABILITY)
    }
}

/// Validate a pre-decoded service-token identity.
///
/// Returns `Ok(Some(principal))` for a live service token, `Ok(None)`
/// when the identity describes a non-service token (caller should
/// fall through to the user pipeline), and `Err(response)` for any
/// rejection — revoked, expired, missing, tenant mismatch, malformed
/// `sub`, or a DB error.
///
/// For service tokens the `sub` claim \[carried as `identity.github_login`\]
/// is the agent UUID string set by `service_tokens::mint_handler`.
pub async fn validate_service_token(
    state: &AppState,
    identity: &PluginIdentity,
) -> Result<Option<ServicePrincipal>, Response> {
    if identity.token_type != PluginTokenClaims::TOKEN_TYPE_SERVICE {
        return Ok(None);
    }

    let agent_id = Uuid::parse_str(&identity.github_login).map_err(|_| {
        error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_service_token",
            "service token `sub` is not a valid agent id",
        )
    })?;

    let tenant_claim = Uuid::parse_str(&identity.tenant_id).map_err(|_| {
        error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_service_token",
            "service token `tenant_id` is not a valid uuid",
        )
    })?;

    let snapshot = read_agent_from_db(state, agent_id).await?;

    match snapshot.status {
        AgentStatus::Revoked => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "token_revoked",
            "service token has been revoked",
        )),
        AgentStatus::Unknown => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_service_token",
            "service token agent is in an unexpected state",
        )),
        AgentStatus::Active => {
            if snapshot.expires_at <= Utc::now() {
                return Err(error_response(
                    StatusCode::UNAUTHORIZED,
                    "token_expired",
                    "service token has expired",
                ));
            }
            if snapshot.tenant_id != tenant_claim {
                return Err(error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid_service_token",
                    "service token `tenant_id` does not match the agent record",
                ));
            }
            Ok(Some(ServicePrincipal {
                agent_id,
                tenant_id: snapshot.tenant_id,
                scopes: snapshot.capabilities,
            }))
        }
    }
}

/// Header-based entry point used by request handlers.
///
/// Returns:
/// - `Ok(Some(principal))` — valid live service token.
/// - `Ok(None)` — no bearer token, or token is not a service token;
///   caller should fall through to the existing user-auth pipeline
///   (`authenticated_tenant_context`).
/// - `Err(response)` — token claimed to be a service token but
///   failed validation. Fail-closed; caller propagates.
pub async fn validate_service_token_from_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<ServicePrincipal>, Response> {
    let secret = match state.plugin_auth_state.config.jwt_secret.as_deref() {
        Some(s) => s,
        None => return Ok(None),
    };

    let identity = match crate::server::plugin_auth::validate_plugin_bearer(headers, secret) {
        Some(id) => id,
        None => return Ok(None),
    };

    validate_service_token(state, &identity).await
}

/// Enforce the route's required capability against a service principal.
///
/// - `Some(principal)` + scope present → `Ok(())`
/// - `Some(principal)` + scope missing → `Err(403 missing_capability)`
/// - `None` (user caller) → `Ok(())` \[B2 §10.5: "fall back to role
///   check for user callers" — the role check is the existing Cedar
///   enforcement inside each handler, not this function's job\]
pub fn require_capability(principal: Option<&ServicePrincipal>, cap: &str) -> Result<(), Response> {
    let Some(principal) = principal else {
        return Ok(());
    };
    if principal.scopes.iter().any(|s| s == cap) {
        Ok(())
    } else {
        Err(error_response(
            StatusCode::FORBIDDEN,
            "missing_capability",
            &format!("service token lacks required capability `{cap}`"),
        ))
    }
}

async fn read_agent_from_db(state: &AppState, agent_id: Uuid) -> Result<AgentRecord, Response> {
    let row = sqlx::query(
        r#"
        SELECT status, tenant_id, capabilities, expires_at
        FROM agents
        WHERE id = $1 AND agent_type = 'service'
        "#,
    )
    .bind(agent_id)
    .fetch_optional(state.postgres.pool())
    .await
    .map_err(|e| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent_lookup_failed",
            &e.to_string(),
        )
    })?;

    let row = row.ok_or_else(|| {
        error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_service_token",
            "service token references an unknown agent",
        )
    })?;

    let status_str: String = row.try_get("status").unwrap_or_default();
    let tenant_id: Uuid = row.try_get("tenant_id").map_err(|e| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent_row_malformed",
            &e.to_string(),
        )
    })?;
    let capabilities_json: Value = row.try_get("capabilities").unwrap_or(Value::Null);
    let expires_at: DateTime<Utc> = row.try_get("expires_at").map_err(|e| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent_row_malformed",
            &e.to_string(),
        )
    })?;

    let capabilities = match capabilities_json {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };

    Ok(AgentRecord {
        status: AgentStatus::from_db(&status_str),
        tenant_id,
        capabilities,
        expires_at,
    })
}

fn error_response(status: StatusCode, error: &str, message: &str) -> Response {
    let body = json!({ "error": error, "message": message });
    (status, Json(body)).into_response()
}

// ============================================================================
// Tests — revocation across replicas is covered by the e2e suite
// (`s10_service_token_revocation_reaches_every_replica_at_once`).
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_status_from_db_is_strict() {
        assert_eq!(AgentStatus::from_db("active"), AgentStatus::Active);
        assert_eq!(AgentStatus::from_db("revoked"), AgentStatus::Revoked);
        // Fail-closed: anything else — typos, future values, empty,
        // different casing — must NOT be treated as active.
        assert_eq!(AgentStatus::from_db(""), AgentStatus::Unknown);
        assert_eq!(AgentStatus::from_db("pending"), AgentStatus::Unknown);
        assert_eq!(AgentStatus::from_db("Active"), AgentStatus::Unknown);
        assert_eq!(AgentStatus::from_db("disabled"), AgentStatus::Unknown);
    }

    fn make_principal(scopes: Vec<&str>) -> ServicePrincipal {
        ServicePrincipal {
            agent_id: Uuid::new_v4(),
            tenant_id: Uuid::new_v4(),
            scopes: scopes.into_iter().map(str::to_owned).collect(),
        }
    }

    #[test]
    fn require_capability_passes_for_user_caller() {
        // `None` principal means "no service token detected" —
        // user flow. §10.5 fallback: role check is elsewhere.
        assert!(require_capability(None, "memory:write").is_ok());
        assert!(require_capability(None, "anything:at:all").is_ok());
    }

    #[test]
    fn require_capability_passes_when_scope_is_granted() {
        let p = make_principal(vec!["memory:read", "memory:write"]);
        assert!(require_capability(Some(&p), "memory:write").is_ok());
        assert!(require_capability(Some(&p), "memory:read").is_ok());
    }

    #[test]
    fn require_capability_rejects_missing_scope() {
        let p = make_principal(vec!["memory:read"]);
        let err =
            require_capability(Some(&p), "memory:write").expect_err("missing scope must deny");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn require_capability_rejects_empty_scopes() {
        let p = make_principal(vec![]);
        let err = require_capability(Some(&p), "memory:write")
            .expect_err("empty scopes must deny everything");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn require_capability_is_case_sensitive() {
        // Scope strings are exact-match — "Memory:Write" does NOT
        // satisfy "memory:write". Matches the mint-side allow-list.
        let p = make_principal(vec!["Memory:Write"]);
        assert!(require_capability(Some(&p), "memory:write").is_err());
    }
}
