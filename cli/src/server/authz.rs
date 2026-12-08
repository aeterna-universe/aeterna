//! HTTP side of the shared authorisation helper ([`mk_core::authz`]).
//!
//! Every privileged route resolves the caller with
//! [`authenticated_tenant_context`](super::authenticated_tenant_context) and
//! then calls one of the helpers below, which decide on the roles stored
//! for the caller in Postgres. The MCP governance tools use the same
//! [`mk_core::authz::Caller`] decisions. A policy engine check, where a
//! route has one, runs in addition and never instead.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mk_core::authz::{AuthzError, Caller};
use mk_core::types::TenantContext;
use serde_json::json;

use super::AppState;

/// Map an authorisation decision to an HTTP error response.
#[must_use]
pub fn authz_response(err: &AuthzError) -> Response {
    let status = match err {
        AuthzError::Forbidden(_) => StatusCode::FORBIDDEN,
        AuthzError::NotFound(_) => StatusCode::NOT_FOUND,
        AuthzError::Invalid(_) => StatusCode::BAD_REQUEST,
        AuthzError::Conflict(_) => StatusCode::CONFLICT,
        AuthzError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let code = match err {
        AuthzError::NotFound(_) => "resource_not_found",
        other => other.code(),
    };
    (
        status,
        Json(json!({ "error": code, "message": err.to_string() })),
    )
        .into_response()
}

/// Map a failed `user_roles` removal to a response: `409 last_tenant_admin`
/// when the database refused to leave the tenant without a TenantAdmin
/// (migration 059 serialises removals per tenant and checks at commit), else
/// `400` with `code`.
#[must_use]
pub fn role_removal_failed(err: &storage::postgres::PostgresError, code: &str) -> Response {
    if err.is_last_tenant_admin() {
        return authz_response(&AuthzError::Conflict(
            "refusing to remove the last TenantAdmin of the tenant".into(),
        ));
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": code, "message": err.to_string() })),
    )
        .into_response()
}

/// Map a failed role grant to a response: `409 not_a_member` when the
/// subject is not a member of the tenant (a grant never creates
/// membership), else `400` with `code`.
#[must_use]
pub fn role_grant_failed(err: &storage::postgres::PostgresError, code: &str) -> Response {
    if matches!(err, storage::postgres::PostgresError::NotAMember(_)) {
        return not_a_member();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": code, "message": err.to_string() })),
    )
        .into_response()
}

fn not_a_member() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "not_a_member",
            "message": "the user is not a member of this tenant: users join a tenant by \
                        registering in it, through an invitation it sent, through its \
                        identity provider, or by a platform administrator; a role grant \
                        never creates membership",
        })),
    )
        .into_response()
}

/// Require that `subject` is a member of the tenant of `ctx` before a role
/// is granted to them. A PlatformAdmin's grant admits the user (source
/// `platform`); anyone else gets `409 not_a_member`. The database refuses
/// the grant anyway ([`storage::postgres::PostgresBackend::assign_role`]);
/// this answers before anything is written.
///
/// # Errors
/// `409` for a non-member, `500` when membership cannot be read.
pub async fn admit_grantee(
    state: &AppState,
    caller: &Caller,
    ctx: &TenantContext,
    subject: &str,
) -> Result<(), Response> {
    let tenant = ctx
        .target_tenant_id
        .as_ref()
        .unwrap_or(&ctx.tenant_id)
        .as_str()
        .to_string();
    let store_failed = |e: storage::postgres::PostgresError| {
        tracing::error!(error = %e, "membership lookup failed");
        authz_response(&AuthzError::Store("membership lookup failed".into()))
    };
    if state
        .postgres
        .is_tenant_member_admin(&tenant, subject)
        .await
        .map_err(store_failed)?
    {
        return Ok(());
    }
    if caller.is_platform_admin() {
        return state
            .postgres
            .admit_member_admin(&tenant, subject, "platform")
            .await
            .map_err(store_failed);
    }
    Err(not_a_member())
}

/// The caller's stored roles in the tenant of `ctx`.
///
/// # Errors
/// `500` when the role store cannot be read (fail closed).
pub async fn caller_of(state: &AppState, ctx: &TenantContext) -> Result<Caller, Response> {
    if !(state.plugin_auth_state.config.enabled || state.k8s_auth_config.enabled) {
        // Dev-header mode (no authentication provider configured): the
        // request is trusted as a whole, so its `X-User-Role` is the role it
        // holds on the tenant. Production configures a provider, and roles
        // then come only from Postgres.
        let platform_admin = ctx.has_known_role(&mk_core::types::Role::PlatformAdmin);
        let grants = ctx
            .roles
            .iter()
            .map(|r| (ctx.tenant_id.as_str().to_string(), r.clone()))
            .collect();
        return Ok(Caller::from_parts(
            ctx.user_id.as_str(),
            ctx.tenant_id.as_str(),
            platform_admin,
            grants,
        ));
    }
    Caller::load(
        state.postgres.as_ref(),
        ctx.user_id.as_str(),
        ctx.tenant_id.as_str(),
    )
    .await
    .map_err(|e| authz_response(&e))
}

/// Require PlatformAdmin for an instance-scoped route (no tenant to
/// resolve): decided on the caller's instance-scope role as stored
/// ([`mk_core::authz::GrantStore::is_instance_platform_admin`]). Returns the
/// caller's user id.
///
/// # Errors
/// The authentication error, `403` when the caller is not a PlatformAdmin,
/// `500` when the role store cannot be read.
pub async fn require_platform_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<mk_core::types::UserId, Response> {
    use mk_core::authz::GrantStore;
    let (user_id, roles) = super::authenticated_platform_context(state, headers).await?;
    let platform_admin = if state.plugin_auth_state.config.enabled || state.k8s_auth_config.enabled
    {
        state
            .postgres
            .is_instance_platform_admin(user_id.as_str())
            .await
            .map_err(|e| authz_response(&e))?
    } else {
        // Dev-header mode: the request is trusted as a whole (see
        // `caller_of`).
        roles
            .iter()
            .any(|r| *r == mk_core::types::Role::PlatformAdmin.into())
    };
    Caller::from_parts(
        user_id.as_str(),
        mk_core::types::INSTANCE_SCOPE_TENANT_ID,
        platform_admin,
        Vec::new(),
    )
    .require_platform_admin()
    .map_err(|e| authz_response(&e))?;
    Ok(user_id)
}

/// Resolve the request's tenant context and the caller's stored roles.
///
/// # Errors
/// The context resolution error, or a store error.
pub async fn tenant_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(TenantContext, Caller), Response> {
    let ctx = super::tenant_scoped_context(state, headers).await?;
    let caller = caller_of(state, &ctx).await?;
    Ok((ctx, caller))
}

/// Require TenantAdmin of the request's tenant (or PlatformAdmin).
///
/// # Errors
/// `403` when the caller is not a TenantAdmin.
pub async fn require_tenant_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(TenantContext, Caller), Response> {
    let (ctx, caller) = tenant_caller(state, headers).await?;
    caller
        .require_tenant_admin()
        .map_err(|e| authz_response(&e))?;
    Ok((ctx, caller))
}

/// Require Admin on `unit_id` or one of its ancestors (TenantAdmin and
/// PlatformAdmin accepted) in the request's tenant. `unit_id` may be the
/// tenant id itself, which requires TenantAdmin.
///
/// # Errors
/// `404` when the unit is not in the tenant, `403` when the caller is not
/// an admin of it.
pub async fn require_unit_admin(
    state: &AppState,
    headers: &HeaderMap,
    unit_id: &str,
) -> Result<(TenantContext, Caller), Response> {
    let (ctx, caller) = tenant_caller(state, headers).await?;
    caller
        .require_unit_admin(state.postgres.as_ref(), unit_id)
        .await
        .map_err(|e| authz_response(&e))?;
    Ok((ctx, caller))
}

/// Require Admin on some unit of the tenant (or TenantAdmin): the bar for
/// listing routes whose rows are then filtered per unit.
///
/// # Errors
/// `403` when the caller administers nothing in the tenant.
pub async fn require_any_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(TenantContext, Caller), Response> {
    let (ctx, caller) = tenant_caller(state, headers).await?;
    if caller.administers_anything() {
        Ok((ctx, caller))
    } else {
        Err(authz_response(&AuthzError::Forbidden(
            "Admin role on a unit of this tenant, or TenantAdmin, required".into(),
        )))
    }
}

/// Whether `caller` is an Admin of `unit_id` (or an ancestor), or a
/// TenantAdmin. A unit outside the caller's tenant is never administered.
///
/// # Errors
/// `500` when the hierarchy cannot be read.
pub async fn administers(
    state: &AppState,
    caller: &Caller,
    unit_id: &str,
) -> Result<bool, Response> {
    if caller.is_tenant_admin() {
        return Ok(true);
    }
    match caller.chain_of(state.postgres.as_ref(), unit_id).await {
        Ok(chain) => Ok(caller.is_admin_on(&chain)),
        Err(AuthzError::NotFound(_)) => Ok(false),
        Err(e) => Err(authz_response(&e)),
    }
}

/// Require that `caller` administers `unit_id` (see [`administers`]).
///
/// # Errors
/// `404` when the unit is not in the tenant, `403` when not an admin.
pub async fn require_admin_on(
    state: &AppState,
    caller: &Caller,
    unit_id: &str,
) -> Result<(), Response> {
    caller
        .require_unit_admin(state.postgres.as_ref(), unit_id)
        .await
        .map(|_| ())
        .map_err(|e| authz_response(&e))
}

/// Require that `caller` may grant `role` on `unit_id`: Admin there (or
/// TenantAdmin) and `role` not above the caller's own.
///
/// # Errors
/// `403`/`404`/`400` per [`Caller::authorize_grant`].
pub async fn require_grant(
    state: &AppState,
    caller: &Caller,
    unit_id: &str,
    role: &mk_core::types::RoleIdentifier,
) -> Result<(), Response> {
    caller
        .authorize_grant(state.postgres.as_ref(), unit_id, role)
        .await
        .map(|_| ())
        .map_err(|e| authz_response(&e))
}

/// Require that `caller` may remove `role` from `subject` on `unit_id`.
///
/// # Errors
/// `403`/`404`/`400`/`409` per [`Caller::authorize_revoke`].
pub async fn require_revoke(
    state: &AppState,
    caller: &Caller,
    subject: &str,
    unit_id: &str,
    role: &mk_core::types::RoleIdentifier,
) -> Result<(), Response> {
    caller
        .authorize_revoke(state.postgres.as_ref(), subject, unit_id, role)
        .await
        .map(|_| ())
        .map_err(|e| authz_response(&e))
}

/// What a role change did, for [`audit_role_change`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleChange {
    Granted,
    Revoked,
}

impl RoleChange {
    /// The audit action recorded for the change.
    #[must_use]
    pub fn action(self) -> &'static str {
        match self {
            Self::Granted => "role_granted",
            Self::Revoked => "role_revoked",
        }
    }
}

/// Record a role grant or revoke in the governance audit log: the acting
/// user, the subject, the unit, the role and the tenant. Every route that
/// changes a role calls this after the change is written; a failure to
/// record is logged as an error.
pub async fn audit_role_change(
    state: &AppState,
    ctx: &TenantContext,
    change: RoleChange,
    subject: &str,
    unit_id: &str,
    role: &str,
) {
    let Some(storage) = &state.governance_storage else {
        tracing::error!(
            action = change.action(),
            "role change not audited: no governance storage"
        );
        return;
    };
    let actor_id = uuid::Uuid::parse_str(ctx.user_id.as_str()).ok();
    let acting_as = uuid::Uuid::parse_str(
        ctx.target_tenant_id
            .as_ref()
            .map_or(ctx.tenant_id.as_str(), mk_core::TenantId::as_str),
    )
    .ok();
    if let Err(err) = storage
        .log_audit(
            change.action(),
            None,
            Some("user"),
            Some(subject),
            storage::PrincipalType::User,
            actor_id,
            None,
            json!({
                "actorTenantId": ctx.tenant_id.as_str(),
                "unitId": unit_id,
                "role": role,
            }),
            acting_as,
        )
        .await
    {
        tracing::error!(error = %err, action = change.action(), "role change not audited");
    }
}
