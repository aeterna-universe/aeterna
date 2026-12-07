//! The memory visibility rule below the tenant (design D5).
//!
//! A memory stored in layer `L` is visible only to a context whose
//! identifier for `L`'s scope matches the one stamped on the memory, always
//! within the same tenant:
//!
//! | Layer   | Visible to a context with the same         |
//! |---------|--------------------------------------------|
//! | Agent   | user and agent (no agent matches no agent) |
//! | User    | user                                       |
//! | Session | user and session                           |
//! | Project | project                                    |
//! | Team    | team                                       |
//! | Org     | org                                        |
//! | Tenant  | tenant only                                |
//!
//! The rule lives here, next to [`TenantContext`], so that every store that
//! holds something derived from a memory (the memory providers, the memory
//! graph) applies the same rule. `memory::scope` re-exports it and adds the
//! stamping helpers.

use crate::types::{MemoryLayer, TenantContext};

/// Payload / metadata key of the tenant.
pub const TENANT_KEY: &str = "tenant_id";
/// Payload / metadata key of the owning user.
pub const USER_KEY: &str = "user_id";
/// Payload / metadata key of the owning agent.
pub const AGENT_KEY: &str = "agent_id";
/// Payload / metadata key of the owning session.
pub const SESSION_KEY: &str = "session_id";
/// Payload / metadata key of the owning project.
pub const PROJECT_KEY: &str = "project_id";
/// Payload / metadata key of the owning team.
pub const TEAM_KEY: &str = "team_id";
/// Payload / metadata key of the owning org.
pub const ORG_KEY: &str = "org_id";

/// Prefix of the user id of a service principal: a service token's agent
/// `a` acts as user `agent:a` (human user ids never take this form).
pub const SERVICE_USER_PREFIX: &str = "agent:";

/// The user id a service token's agent `agent` acts as.
#[must_use]
pub fn service_user_id(agent: &str) -> String {
    format!("{SERVICE_USER_PREFIX}{agent}")
}

/// `true` when `user_id` is a service principal's ([`service_user_id`]).
#[must_use]
pub fn is_service_user_id(user_id: &str) -> bool {
    user_id.starts_with(SERVICE_USER_PREFIX)
}

/// The owner identifiers below the tenant, stamped on every memory.
pub const OWNER_KEYS: [&str; 6] = [
    USER_KEY,
    AGENT_KEY,
    SESSION_KEY,
    PROJECT_KEY,
    TEAM_KEY,
    ORG_KEY,
];

/// Every memory layer, most specific first.
pub const ALL_LAYERS: [MemoryLayer; 7] = [
    MemoryLayer::Agent,
    MemoryLayer::User,
    MemoryLayer::Session,
    MemoryLayer::Project,
    MemoryLayer::Team,
    MemoryLayer::Org,
    MemoryLayer::Tenant,
];

/// One owner condition of a layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerCondition {
    /// The memory's `key` equals the value.
    Equals(&'static str, String),
    /// The memory has no `key` (missing, null or empty).
    Absent(&'static str),
}

/// The conditions a memory of `layer` must meet to be visible to `ctx`
/// (besides the tenant). `None`: no memory of `layer` is visible to `ctx`.
/// An empty list: every memory of `layer` in the tenant is visible.
#[must_use]
pub fn layer_conditions(layer: MemoryLayer, ctx: &TenantContext) -> Option<Vec<OwnerCondition>> {
    use OwnerCondition::{Absent, Equals};
    if ctx.scope.all_owners {
        return Some(Vec::new());
    }
    if service_principal_excluded(layer, ctx) {
        return None;
    }
    let user = || Equals(USER_KEY, ctx.user_id.as_str().to_string());
    let id = |key: &'static str, value: &Option<String>| {
        value
            .as_ref()
            .filter(|v| !v.is_empty())
            .map(|v| vec![Equals(key, v.clone())])
    };
    match layer {
        MemoryLayer::Agent => Some(vec![
            user(),
            match ctx.agent_id.as_ref().filter(|a| !a.is_empty()) {
                Some(agent) => Equals(AGENT_KEY, agent.clone()),
                None => Absent(AGENT_KEY),
            },
        ]),
        MemoryLayer::User => Some(vec![user()]),
        MemoryLayer::Session => id(SESSION_KEY, &ctx.scope.session_id).map(|mut c| {
            c.insert(0, user());
            c
        }),
        MemoryLayer::Project => id(PROJECT_KEY, &ctx.scope.project_id),
        MemoryLayer::Team => id(TEAM_KEY, &ctx.scope.team_id),
        MemoryLayer::Org => id(ORG_KEY, &ctx.scope.org_id),
        MemoryLayer::Tenant => Some(Vec::new()),
    }
}

/// The scope identifier a write to `layer` needs and `ctx` lacks, if any.
///
/// A context with `all_owners` cannot write at all (it has no single
/// owner): reported as `"owner"`.
#[must_use]
pub fn missing_identifier(layer: MemoryLayer, ctx: &TenantContext) -> Option<&'static str> {
    if ctx.scope.all_owners {
        return Some("owner");
    }
    if service_principal_excluded(layer, ctx) {
        return Some(USER_KEY);
    }
    let lacks = |v: &Option<String>| v.as_ref().is_none_or(String::is_empty);
    match layer {
        MemoryLayer::Session if lacks(&ctx.scope.session_id) => Some(SESSION_KEY),
        MemoryLayer::Project if lacks(&ctx.scope.project_id) => Some(PROJECT_KEY),
        MemoryLayer::Team if lacks(&ctx.scope.team_id) => Some(TEAM_KEY),
        MemoryLayer::Org if lacks(&ctx.scope.org_id) => Some(ORG_KEY),
        _ => None,
    }
}

/// A service principal reaches only the Agent and Tenant layers: it has no
/// human user, session, project, team or org.
fn service_principal_excluded(layer: MemoryLayer, ctx: &TenantContext) -> bool {
    ctx.scope.service_principal && !matches!(layer, MemoryLayer::Agent | MemoryLayer::Tenant)
}

/// `true` when something of `layer` whose stamped owner identifiers are
/// read through `owner` (missing or empty: `None`) meets `ctx`'s owner
/// conditions for `layer`. The tenant is not checked here.
#[must_use]
pub fn owner_visible<'a>(
    layer: MemoryLayer,
    ctx: &TenantContext,
    owner: impl Fn(&str) -> Option<&'a str>,
) -> bool {
    let Some(conditions) = layer_conditions(layer, ctx) else {
        return false;
    };
    conditions.iter().all(|c| match c {
        OwnerCondition::Equals(key, value) => owner(key) == Some(value.as_str()),
        OwnerCondition::Absent(key) => owner(key).is_none(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{TenantId, UserId};

    fn ctx(user: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new("t".to_string()).expect("tenant"),
            UserId::new(user.to_string()).expect("user"),
        )
    }

    #[test]
    fn owner_visible_applies_the_layer_conditions() {
        let mut a = ctx("user-a");
        a.scope.project_id = Some("px".to_string());
        let px = |k: &str| (k == PROJECT_KEY).then_some("px");
        let py = |k: &str| (k == PROJECT_KEY).then_some("py");
        assert!(owner_visible(MemoryLayer::Project, &a, px));
        assert!(!owner_visible(MemoryLayer::Project, &a, py));
        assert!(!owner_visible(MemoryLayer::Project, &ctx("user-a"), px));
        let mine = |k: &str| (k == USER_KEY).then_some("user-a");
        assert!(owner_visible(MemoryLayer::User, &a, mine));
        assert!(!owner_visible(MemoryLayer::User, &ctx("user-b"), mine));
    }

    #[test]
    fn a_service_principal_reaches_only_agent_and_tenant() {
        let mut svc = ctx("agent:a1");
        svc.agent_id = Some("a1".to_string());
        svc.scope.service_principal = true;
        // Even with identifiers present, the other layers stay closed.
        svc.scope.project_id = Some("px".to_string());
        svc.scope.session_id = Some("s1".to_string());
        for layer in ALL_LAYERS {
            let open = matches!(layer, MemoryLayer::Agent | MemoryLayer::Tenant);
            assert_eq!(layer_conditions(layer, &svc).is_some(), open, "{layer:?}");
            assert_eq!(missing_identifier(layer, &svc).is_none(), open, "{layer:?}");
        }
    }
}
