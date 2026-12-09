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

/// A change a caller asks to make to a layer, for [`may_write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOp<'a> {
    /// Add a new memory.
    Add,
    /// Change (feedback, uncompact) or delete an existing memory, written
    /// by `author` (its stamped `user_id`).
    Change {
        /// The memory's author, if stamped.
        author: Option<&'a str>,
    },
}

/// `true` when `ctx` may make `op` in `layer`, given that it can see the
/// memory concerned (visibility is checked separately).
///
/// - A service principal writes, changes and deletes only in the Agent
///   layer (its own memories, by visibility); it reads the Tenant layer.
/// - A context without a [`WriteGrant`](crate::types::WriteGrant) (internal
///   and system callers) is limited by visibility alone.
/// - Shared layers need a writing role (Developer and up): Project on the
///   project, its team or its org; Team and Org on that team or org itself
///   (a role on a project beneath is not enough); Tenant on some unit of
///   the tenant, and a change or delete there also the authorship. A
///   Viewer writes no shared layer. Tenant/platform administration writes
///   every layer.
/// - Agent, User and Session (private): visibility is enough.
#[must_use]
pub fn may_write(layer: MemoryLayer, ctx: &TenantContext, op: WriteOp<'_>) -> bool {
    if ctx.scope.service_principal {
        return layer == MemoryLayer::Agent;
    }
    let Some(grant) = ctx.scope.write_grant else {
        return true;
    };
    match layer {
        MemoryLayer::Project => grant.admin || grant.project,
        MemoryLayer::Team => grant.admin || grant.team,
        MemoryLayer::Org => grant.admin || grant.org,
        MemoryLayer::Tenant => match op {
            WriteOp::Add => grant.admin || grant.tenant,
            WriteOp::Change { author } => {
                grant.admin || (grant.tenant && author.is_some_and(|a| a == ctx.user_id.as_str()))
            }
        },
        MemoryLayer::Agent | MemoryLayer::User | MemoryLayer::Session => true,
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
    fn shared_layer_writes_need_the_unit_role_or_authorship() {
        use crate::types::WriteGrant;
        let change = |author| WriteOp::Change { author };
        // A read-only member (Viewer): private layers only.
        let mut viewer = ctx("user-a");
        viewer.scope.write_grant = Some(WriteGrant::default());
        for layer in [
            MemoryLayer::Project,
            MemoryLayer::Team,
            MemoryLayer::Org,
            MemoryLayer::Tenant,
        ] {
            assert!(!may_write(layer, &viewer, WriteOp::Add), "{layer:?}");
            assert!(
                !may_write(layer, &viewer, change(Some("user-a"))),
                "{layer:?}"
            );
        }
        for layer in [MemoryLayer::User, MemoryLayer::Session, MemoryLayer::Agent] {
            assert!(may_write(layer, &viewer, WriteOp::Add), "{layer:?}");
        }
        // A writer on the project (Developer and up) and in the tenant.
        let mut member = ctx("user-a");
        member.scope.write_grant = Some(WriteGrant {
            project: true,
            tenant: true,
            ..WriteGrant::default()
        });
        for layer in [MemoryLayer::Team, MemoryLayer::Org] {
            assert!(!may_write(layer, &member, WriteOp::Add));
            assert!(!may_write(layer, &member, change(Some("user-a"))));
        }
        assert!(may_write(MemoryLayer::Project, &member, WriteOp::Add));
        assert!(may_write(MemoryLayer::Tenant, &member, WriteOp::Add));
        assert!(may_write(
            MemoryLayer::Tenant,
            &member,
            change(Some("user-a"))
        ));
        assert!(!may_write(
            MemoryLayer::Tenant,
            &member,
            change(Some("user-b"))
        ));
        assert!(!may_write(MemoryLayer::Tenant, &member, change(None)));

        let mut team_member = member.clone();
        team_member.scope.write_grant = Some(WriteGrant {
            team: true,
            tenant: true,
            ..WriteGrant::default()
        });
        assert!(may_write(MemoryLayer::Team, &team_member, WriteOp::Add));
        assert!(!may_write(MemoryLayer::Org, &team_member, WriteOp::Add));

        let mut admin = member.clone();
        admin.scope.write_grant = Some(WriteGrant {
            admin: true,
            ..WriteGrant::default()
        });
        assert!(may_write(MemoryLayer::Org, &admin, WriteOp::Add));
        assert!(may_write(
            MemoryLayer::Tenant,
            &admin,
            change(Some("user-b"))
        ));

        // Internal callers: visibility alone.
        assert!(may_write(MemoryLayer::Org, &ctx("job"), change(None)));

        let mut svc = ctx("agent:a1");
        svc.scope.service_principal = true;
        assert!(may_write(MemoryLayer::Agent, &svc, WriteOp::Add));
        assert!(!may_write(MemoryLayer::Tenant, &svc, WriteOp::Add));
        assert!(!may_write(
            MemoryLayer::Tenant,
            &svc,
            change(Some("agent:a1"))
        ));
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
