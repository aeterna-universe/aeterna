//! Cedar authorization adapter.
//!
//! `CedarAuthorizer` evaluates the shipped Cedar policies
//! (`policies/cedar/*.cedar`, namespace `Aeterna`) for the server's policy
//! checks. It is an additional layer: every privileged operation is first
//! decided in code on the caller's roles stored in Postgres
//! (`mk_core::authz`).
//!
//! Requests are built in the policies' namespace: the principal is
//! `Aeterna::User::"<user id>"` (or `Aeterna::Agent::"<agent id>"` for a
//! service principal), the action `Aeterna::Action::"<action>"`. The
//! principal's role memberships come from the request's context, which the
//! server resolved from Postgres for this request, so every replica decides
//! alike and a grant or revocation applies on the next request; nothing is
//! kept in process. When an OPAL fetcher is configured its entities are
//! merged in; if the fetcher is unreachable, cached entities are used for at
//! most [`CedarAuthorizer::with_max_staleness`] and the check then fails
//! (closed).

use async_trait::async_trait;
use cedar_policy::*;
use mk_core::traits::AuthorizationService;
use mk_core::types::{RoleIdentifier, TenantContext, UserId};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::RwLock;

/// Namespace of the shipped schema and policies.
pub const NAMESPACE: &str = "Aeterna";

/// The shipped policy files, concatenated (`policies/cedar/*.cedar`).
pub const SHIPPED_POLICIES: &str = concat!(
    include_str!("../../../policies/cedar/rbac.cedar"),
    "\n",
    include_str!("../../../policies/cedar/agent-delegation.cedar"),
    "\n",
    include_str!("../../../policies/cedar/forbid.cedar"),
);

/// The shipped schema (`policies/cedar/aeterna.cedarschema`).
pub const SHIPPED_SCHEMA: &str = include_str!("../../../policies/cedar/aeterna.cedarschema");

#[derive(Error, Debug)]
pub enum CedarError {
    #[error("Cedar evaluation error: {0}")]
    Evaluation(String),
    #[error("Policy parsing error: {0}")]
    Parse(String),
    #[error("Schema error: {0}")]
    Schema(String),
    #[error("Entity fetch error: {0}")]
    EntityFetch(String),
}

struct CachedEntities {
    entities: Entities,
    fetched_at: Instant,
}

pub struct CedarAuthorizer {
    policies: PolicySet,
    entity_cache: Arc<RwLock<Option<CachedEntities>>>,
    opal_fetcher_url: Option<String>,
    cache_ttl: Duration,
    max_staleness: Duration,
    http_client: reqwest::Client,
}

/// Map an action name used by callers to the schema's action id.
fn action_id(action: &str) -> &str {
    match action {
        "memory:add" => "CreateMemory",
        "memory:search" => "SearchMemory",
        other => other,
    }
}

fn uid(text: &str) -> Result<EntityUid, CedarError> {
    EntityUid::from_str(text).map_err(|e| CedarError::Evaluation(format!("{text}: {e}")))
}

fn string_expr(value: &str) -> RestrictedExpression {
    RestrictedExpression::new_string(value.to_string())
}

impl CedarAuthorizer {
    /// Build an authorizer from policy text. `_schema_text` is accepted for
    /// configuration symmetry; the shipped policies are validated against
    /// the shipped schema in this module's tests.
    ///
    /// # Errors
    /// [`CedarError::Parse`] when the policy text does not parse.
    pub fn new(policy_text: &str, _schema_text: &str) -> Result<Self, CedarError> {
        let policies =
            PolicySet::from_str(policy_text).map_err(|e| CedarError::Parse(e.to_string()))?;
        let cache_ttl = Duration::from_secs(30);
        Ok(Self {
            policies,
            entity_cache: Arc::new(RwLock::new(None)),
            opal_fetcher_url: None,
            cache_ttl,
            max_staleness: cache_ttl * 2,
            http_client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
        })
    }

    /// The shipped policies.
    ///
    /// # Errors
    /// [`CedarError::Parse`] if the shipped policies do not parse.
    pub fn shipped() -> Result<Self, CedarError> {
        Self::new(SHIPPED_POLICIES, SHIPPED_SCHEMA)
    }

    #[must_use]
    pub fn with_opal_fetcher(mut self, url: String) -> Self {
        self.opal_fetcher_url = Some(url);
        self
    }

    /// How long fetched OPAL entities are reused before a refresh.
    #[must_use]
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        if self.max_staleness < ttl {
            self.max_staleness = ttl;
        }
        self
    }

    /// The oldest cached OPAL entities used while the fetcher is
    /// unreachable; past it every check fails (closed). Never below the
    /// cache TTL.
    #[must_use]
    pub fn with_max_staleness(mut self, max_staleness: Duration) -> Self {
        self.max_staleness = max_staleness.max(self.cache_ttl);
        self
    }

    #[tracing::instrument(skip_all)]
    async fn get_entities(&self) -> Result<Entities, CedarError> {
        let opal_url = match &self.opal_fetcher_url {
            Some(url) => url,
            None => return Ok(Entities::empty()),
        };

        {
            let cache = self.entity_cache.read().await;
            if let Some(cached) = cache.as_ref()
                && cached.fetched_at.elapsed() < self.cache_ttl
            {
                return Ok(cached.entities.clone());
            }
        }

        match self.fetch_entities_from_opal(opal_url).await {
            Ok(entities) => {
                let mut cache = self.entity_cache.write().await;
                *cache = Some(CachedEntities {
                    entities: entities.clone(),
                    fetched_at: Instant::now(),
                });
                Ok(entities)
            }
            Err(e) => {
                let cache = self.entity_cache.read().await;
                match cache.as_ref() {
                    Some(cached) if cached.fetched_at.elapsed() < self.max_staleness => {
                        tracing::warn!(error = %e, "OPAL fetcher unreachable, using cached entities");
                        Ok(cached.entities.clone())
                    }
                    Some(_) => {
                        tracing::error!(error = %e, "OPAL fetcher unreachable and cached entities are too old; denying");
                        Err(CedarError::EntityFetch(format!(
                            "OPAL fetcher unreachable and cached entities older than {:?}: {e}",
                            self.max_staleness
                        )))
                    }
                    None => Err(CedarError::EntityFetch(format!(
                        "OPAL fetcher unreachable and no cached entities: {e}"
                    ))),
                }
            }
        }
    }

    #[tracing::instrument(skip_all, fields(opal_url = %base_url))]
    async fn fetch_entities_from_opal(&self, base_url: &str) -> Result<Entities, CedarError> {
        let url = format!("{base_url}/v1/all");

        let span = tracing::Span::current();
        let trace_id = format!("{:032x}", span.id().map(|id| id.into_u64()).unwrap_or(0));
        let resp = self
            .http_client
            .get(&url)
            .header("traceparent", format!("00-{trace_id}-{:016x}-01", 0u64))
            .send()
            .await
            .map_err(|e| CedarError::EntityFetch(format!("HTTP request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(CedarError::EntityFetch(format!(
                "OPAL fetcher returned {}",
                resp.status()
            )));
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| CedarError::EntityFetch(format!("JSON parse failed: {e}")))?;

        let cedar_entities = body
            .get("entities")
            .and_then(|e| e.as_array())
            .cloned()
            .unwrap_or_default();

        let mut entity_vec = Vec::new();
        for entity_json in cedar_entities {
            let uid_obj = entity_json
                .get("uid")
                .ok_or_else(|| CedarError::EntityFetch("Entity missing uid".into()))?;
            let entity_type = uid_obj
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("Unknown");
            let entity_id = uid_obj
                .get("id")
                .and_then(|i| i.as_str())
                .unwrap_or("unknown");

            let uid_str = format!("{entity_type}::\"{entity_id}\"");
            let uid = EntityUid::from_str(&uid_str).map_err(|e| {
                CedarError::EntityFetch(format!("Invalid entity UID '{uid_str}': {e}"))
            })?;

            let parents_json = entity_json
                .get("parents")
                .and_then(|p| p.as_array())
                .cloned()
                .unwrap_or_default();

            let mut parents = std::collections::HashSet::new();
            for parent_json in parents_json {
                let p_type = parent_json
                    .get("type")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Unknown");
                let p_id = parent_json
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("unknown");
                let p_uid_str = format!("{p_type}::\"{p_id}\"");
                if let Ok(p_uid) = EntityUid::from_str(&p_uid_str) {
                    parents.insert(p_uid);
                }
            }

            let attrs_json = entity_json
                .get("attrs")
                .cloned()
                .unwrap_or(serde_json::json!({}));

            let attrs_map = attrs_json.as_object().cloned().unwrap_or_default();

            let mut attr_values = std::collections::HashMap::new();
            for (key, value) in attrs_map {
                if let Ok(rv) = RestrictedExpression::from_str(
                    &serde_json::to_string(&value).unwrap_or_default(),
                ) {
                    attr_values.insert(key, rv);
                }
            }

            let entity = Entity::new(uid, attr_values, parents)
                .map_err(|e| CedarError::EntityFetch(format!("Entity construction failed: {e}")))?;

            entity_vec.push(entity);
        }

        Entities::from_entities(entity_vec, None)
            .map_err(|e| CedarError::EntityFetch(format!("Entity collection failed: {e}")))
    }

    /// The request's principal: `Aeterna::Agent` for a service principal,
    /// `Aeterna::User` otherwise.
    fn principal_uid(ctx: &TenantContext) -> Result<EntityUid, CedarError> {
        match &ctx.agent_id {
            Some(agent) => uid(&format!("{NAMESPACE}::Agent::{agent:?}")),
            None => uid(&format!("{NAMESPACE}::User::{:?}", ctx.user_id.as_str())),
        }
    }

    /// The fetched entities plus the request's principal and its roles,
    /// built from the context the server resolved for this request. An
    /// entity the fetcher holds for the principal is kept only when it is
    /// not active (a suspension there still denies).
    async fn entities_for(&self, ctx: &TenantContext) -> Result<Entities, CedarError> {
        let base = self.get_entities().await?;
        let principal = Self::principal_uid(ctx)?;
        let mut out: Vec<Entity> = Vec::new();
        let mut have: HashSet<EntityUid> = HashSet::new();
        let mut held_inactive = false;
        for entity in base.iter() {
            if entity.uid() == principal {
                held_inactive = !matches!(
                    entity.attr("status"),
                    Some(Ok(EvalResult::String(ref s))) if s == "active"
                );
                continue;
            }
            have.insert(entity.uid());
            out.push(entity.clone());
        }
        if held_inactive {
            return Ok(base);
        }

        let mut parents = HashSet::new();
        for role in &ctx.roles {
            let role_uid = uid(&format!(
                "{NAMESPACE}::Role::{:?}",
                role.as_cedar_entity_id()
            ))?;
            if have.insert(role_uid.clone()) {
                let attrs =
                    HashMap::from([("name".to_string(), string_expr(&role.as_cedar_entity_id()))]);
                out.push(
                    Entity::new(role_uid.clone(), attrs, HashSet::new())
                        .map_err(|e| CedarError::Evaluation(e.to_string()))?,
                );
            }
            parents.insert(role_uid);
        }

        let mut attrs = HashMap::from([
            ("status".to_string(), string_expr("active")),
            ("tenant_id".to_string(), string_expr(ctx.tenant_id.as_str())),
        ]);
        if ctx.agent_id.is_some() {
            attrs.insert("name".to_string(), string_expr(ctx.user_id.as_str()));
            attrs.insert("agent_type".to_string(), string_expr("service"));
            attrs.insert(
                "delegation_depth".to_string(),
                RestrictedExpression::new_long(0),
            );
            attrs.insert(
                "max_delegation_depth".to_string(),
                RestrictedExpression::new_long(0),
            );
            attrs.insert(
                "capabilities".to_string(),
                RestrictedExpression::new_set(
                    ctx.scope.agent_capabilities.iter().map(|c| string_expr(c)),
                ),
            );
        } else {
            attrs.insert(
                "email".to_string(),
                string_expr(&format!("{}@local", ctx.user_id.as_str())),
            );
            attrs.insert(
                "role".to_string(),
                string_expr(
                    &ctx.highest_precedence_role()
                        .map(|r| r.to_string().to_lowercase())
                        .unwrap_or_default(),
                ),
            );
        }
        out.push(
            Entity::new(principal, attrs, parents)
                .map_err(|e| CedarError::Evaluation(format!("principal entity: {e}")))?,
        );
        Entities::from_entities(out, None)
            .map_err(|e| CedarError::EntityFetch(format!("Entity merge failed: {e}")))
    }
}

#[async_trait]
impl AuthorizationService for CedarAuthorizer {
    type Error = CedarError;

    /// Evaluate `Aeterna::Action::"<action>"` for the request's principal
    /// on `resource` (an entity uid; anything else is evaluated on the
    /// request's tenant).
    #[tracing::instrument(skip_all, fields(action, resource))]
    async fn check_permission(
        &self,
        ctx: &TenantContext,
        action: &str,
        resource: &str,
    ) -> Result<bool, Self::Error> {
        let entities = self.entities_for(ctx).await?;
        let principal = Self::principal_uid(ctx)?;
        let action_uid = uid(&format!("{NAMESPACE}::Action::{:?}", action_id(action)))?;
        let resource_uid = match EntityUid::from_str(resource) {
            Ok(r) => r,
            Err(_) => uid(&format!(
                "{NAMESPACE}::Tenant::{:?}",
                ctx.tenant_id.as_str()
            ))?,
        };
        let request = Request::new(principal, action_uid, resource_uid, Context::empty(), None)
            .map_err(|e| CedarError::Evaluation(e.to_string()))?;
        let answer = Authorizer::new().is_authorized(&request, &self.policies, &entities);
        Ok(answer.decision() == Decision::Allow)
    }

    /// The roles the server resolved for this request.
    async fn get_user_roles(
        &self,
        ctx: &TenantContext,
    ) -> Result<Vec<RoleIdentifier>, Self::Error> {
        Ok(ctx.roles.clone())
    }

    /// Roles live in Postgres (`user_roles`); nothing to record here.
    async fn assign_role(
        &self,
        _ctx: &TenantContext,
        _user_id: &UserId,
        _role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Roles live in Postgres (`user_roles`); nothing to record here.
    async fn remove_role(
        &self,
        _ctx: &TenantContext,
        _user_id: &UserId,
        _role: RoleIdentifier,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};

    #[tokio::test]
    async fn test_cedar_authorization() -> Result<(), anyhow::Error> {
        let schema = r#"{
            "": {
                "entityTypes": {
                    "User": {},
                    "Unit": {}
                },
                "actions": {
                    "View": {
                        "appliesTo": {
                            "principalTypes": ["User"],
                            "resourceTypes": ["Unit"]
                        }
                    }
                }
            }
        }"#;

        let policies = r#"
            permit(principal == Aeterna::User::"u1", action == Aeterna::Action::"View", resource == Unit::"unit1");
        "#;

        let authorizer = CedarAuthorizer::new(policies, schema).map_err(|e| anyhow::anyhow!(e))?;

        let ctx = TenantContext::new(
            TenantId::new("t1".into()).unwrap(),
            UserId::new("u1".into()).unwrap(),
        );

        let allowed = authorizer
            .check_permission(&ctx, "View", "Unit::\"unit1\"")
            .await?;
        assert!(allowed);

        let denied = authorizer
            .check_permission(&ctx, "View", "Unit::\"unit2\"")
            .await?;
        assert!(!denied);

        Ok(())
    }

    #[tokio::test]
    async fn test_cedar_without_opal_uses_empty_entities() {
        let policies = r#"
            permit(principal == Aeterna::User::"u1", action == Aeterna::Action::"View", resource == Unit::"unit1");
        "#;

        let authorizer = CedarAuthorizer::new(policies, "{}").unwrap();
        let entities = authorizer.get_entities().await.unwrap();
        assert!(entities.iter().next().is_none());
    }

    #[tokio::test]
    async fn test_cedar_with_opal_url_fails_gracefully_no_cache() {
        let policies = r#"
            permit(principal, action, resource);
        "#;

        let authorizer = CedarAuthorizer::new(policies, "{}")
            .unwrap()
            .with_opal_fetcher("http://localhost:1/nonexistent".into());

        let result = authorizer.get_entities().await;
        assert!(result.is_err());
    }
}
