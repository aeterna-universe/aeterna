//! Memory visibility below the tenant.
//!
//! Every memory is stamped on write with the identifiers of the context that
//! wrote it (`tenant_id`, `user_id`, `agent_id`, `session_id`, `project_id`,
//! `team_id`, `org_id`). A memory stored in layer `L` is visible only to a
//! context whose identifier for `L`'s scope matches the stamped one, always
//! within the same tenant:
//!
//! | Layer   | Visible to a context with the same        |
//! |---------|-------------------------------------------|
//! | Agent   | user and agent (no agent matches no agent) |
//! | User    | user                                      |
//! | Session | user and session                          |
//! | Project | project                                   |
//! | Team    | team                                      |
//! | Org     | org                                       |
//! | Tenant  | tenant only                               |
//!
//! A context that lacks the identifier of a layer sees nothing of that
//! layer, and cannot write to it ([`missing_identifier`]). A memory that
//! lacks the stamped identifier (written before stamping existed) is visible
//! only through the Tenant layer rule, i.e. not at all outside the Tenant
//! layer.
//!
//! The Agent layer treats "no agent" as an agent of its own: a user acting
//! without an agent identity (the HTTP API today) reads and writes the
//! agent-layer memories that also carry no agent, and only its own.
//!
//! Providers apply [`layer_conditions`] in every read path (the Qdrant
//! provider as a payload filter, the in-memory provider through
//! [`is_visible`]). System jobs read with [`MemoryScope::all_owners`] to find
//! a memory's owner and then act through [`owner_context`].

use mk_core::types::{MemoryEntry, MemoryLayer, MemoryScope, TenantContext, UserId};

pub use mk_core::visibility::{
    AGENT_KEY, ALL_LAYERS, ORG_KEY, OWNER_KEYS, OwnerCondition, PROJECT_KEY, SESSION_KEY, TEAM_KEY,
    TENANT_KEY, USER_KEY, layer_conditions, missing_identifier,
};

fn metadata_str<'a>(entry: &'a MemoryEntry, key: &str) -> Option<&'a str> {
    entry
        .metadata
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `true` when `entry` belongs to `ctx`'s tenant and meets the owner
/// conditions of its layer for `ctx`.
#[must_use]
pub fn is_visible(entry: &MemoryEntry, ctx: &TenantContext) -> bool {
    metadata_str(entry, TENANT_KEY) == Some(ctx.tenant_id.as_str())
        && mk_core::visibility::owner_visible(entry.layer, ctx, |key| metadata_str(entry, key))
}

/// Stamp `ctx`'s tenant and owner identifiers on `entry` (the provider's
/// write path). Project, team and org come only from the context; a session
/// from the context replaces a caller-supplied `session_id`, otherwise the
/// caller's stays.
pub fn stamp(entry: &mut MemoryEntry, ctx: &TenantContext) {
    let meta = &mut entry.metadata;
    meta.insert(
        TENANT_KEY.to_string(),
        serde_json::json!(ctx.tenant_id.as_str()),
    );
    meta.insert(
        USER_KEY.to_string(),
        serde_json::json!(ctx.user_id.as_str()),
    );
    let mut set = |key: &str, value: Option<&String>| match value.filter(|v| !v.is_empty()) {
        Some(v) => {
            meta.insert(key.to_string(), serde_json::json!(v));
        }
        None => {
            meta.remove(key);
        }
    };
    set(AGENT_KEY, ctx.agent_id.as_ref());
    set(PROJECT_KEY, ctx.scope.project_id.as_ref());
    set(TEAM_KEY, ctx.scope.team_id.as_ref());
    set(ORG_KEY, ctx.scope.org_id.as_ref());
    if let Some(session) = ctx.scope.session_id.as_ref().filter(|s| !s.is_empty()) {
        meta.insert(SESSION_KEY.to_string(), serde_json::json!(session));
    }
}

/// Copy the tenant and owner identifiers of `from` onto `to`, removing those
/// `from` lacks: an update keeps the owner of the memory it replaces.
pub fn copy_owner(from: &MemoryEntry, to: &mut MemoryEntry) {
    for key in std::iter::once(TENANT_KEY).chain(OWNER_KEYS) {
        match from.metadata.get(key) {
            Some(v) => {
                to.metadata.insert(key.to_string(), v.clone());
            }
            None => {
                to.metadata.remove(key);
            }
        }
    }
}

/// The context that owns `entry`, for work a system job does on the owner's
/// behalf (linking, compaction, replay): `base`'s tenant and roles, the
/// entry's stamped user, agent, session, project, team and org.
///
/// An entry without a stamped user keeps `base`'s user (a system user,
/// which owns no memory).
#[must_use]
pub fn owner_context(base: &TenantContext, entry: &MemoryEntry) -> TenantContext {
    let owned = |key: &str| metadata_str(entry, key).map(str::to_string);
    let mut ctx = base.clone();
    if let Some(user) = metadata_str(entry, USER_KEY).and_then(|u| UserId::new(u.to_string())) {
        ctx.user_id = user;
    }
    ctx.agent_id = owned(AGENT_KEY);
    ctx.scope = MemoryScope {
        session_id: owned(SESSION_KEY),
        project_id: owned(PROJECT_KEY),
        team_id: owned(TEAM_KEY),
        org_id: owned(ORG_KEY),
        all_owners: false,
        service_principal: false,
        agent_capabilities: Vec::new(),
        // A system job acting for the owner: visibility alone limits it.
        write_grant: None,
    };
    ctx
}

/// `true` when each of `a` and `b` is visible to the other's owner: the
/// rule for putting two memories into one LLM prompt, one link or one
/// compaction cluster. A private-layer memory (Agent, User, Session) thus
/// pairs only with memories of the same owner; a shared-layer memory
/// (Project, Team, Org) only with memories its scope's members can all see.
#[must_use]
pub fn mutually_visible(base: &TenantContext, a: &MemoryEntry, b: &MemoryEntry) -> bool {
    is_visible(b, &owner_context(base, a)) && is_visible(a, &owner_context(base, b))
}

/// `true` for the layers private to one user (Agent, User, Session).
#[must_use]
pub fn is_private_layer(layer: MemoryLayer) -> bool {
    matches!(
        layer,
        MemoryLayer::Agent | MemoryLayer::User | MemoryLayer::Session
    )
}

/// `true` when the graph linker may put `a` and `b` into one prompt and
/// connect them with an edge: they are [`mutually_visible`] and both in
/// private layers (then of one user) or both in shared layers. A private
/// memory is thus never linked to a shared one, so no member of a shared
/// scope finds a private memory's id behind an edge.
#[must_use]
pub fn link_allowed(base: &TenantContext, a: &MemoryEntry, b: &MemoryEntry) -> bool {
    is_private_layer(a.layer) == is_private_layer(b.layer) && mutually_visible(base, a, b)
}

/// A key identifying the owner of `entry` within its layer: entries with the
/// same key are visible to exactly the same contexts. Used to partition
/// system work (compaction clusters) by owner.
#[must_use]
pub fn owner_key(entry: &MemoryEntry) -> String {
    let get = |key: &str| metadata_str(entry, key).unwrap_or("");
    let parts: Vec<&str> = match entry.layer {
        MemoryLayer::Agent => vec![get(USER_KEY), get(AGENT_KEY)],
        MemoryLayer::User => vec![get(USER_KEY)],
        MemoryLayer::Session => vec![get(USER_KEY), get(SESSION_KEY)],
        MemoryLayer::Project => vec![get(PROJECT_KEY)],
        MemoryLayer::Team => vec![get(TEAM_KEY)],
        MemoryLayer::Org => vec![get(ORG_KEY)],
        MemoryLayer::Tenant => vec![],
    };
    format!("{}|{}", entry.layer, parts.join("|"))
}

/// The owner identifiers stamped on `entry` (those it has), keyed as in
/// [`OWNER_KEYS`]. The graph linker copies them onto the memory's graph
/// node, so graph reads apply the same visibility rule as the providers.
#[must_use]
pub fn owner_ids(entry: &MemoryEntry) -> std::collections::BTreeMap<String, String> {
    OWNER_KEYS
        .iter()
        .filter_map(|key| metadata_str(entry, key).map(|v| ((*key).to_string(), v.to_string())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::TenantId;

    fn ctx(user: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new("tenant-a".to_string()).expect("tenant"),
            UserId::new(user.to_string()).expect("user"),
        )
    }

    fn with_project(mut c: TenantContext, project: &str, team: &str, org: &str) -> TenantContext {
        c.scope.project_id = Some(project.to_string());
        c.scope.team_id = Some(team.to_string());
        c.scope.org_id = Some(org.to_string());
        c
    }

    fn written(layer: MemoryLayer, by: &TenantContext) -> MemoryEntry {
        let mut e = MemoryEntry {
            id: "m".to_string(),
            layer,
            ..MemoryEntry::default()
        };
        stamp(&mut e, by);
        e
    }

    #[test]
    fn user_layer_is_private_to_its_user() {
        let a = ctx("user-a");
        let b = ctx("user-b");
        let e = written(MemoryLayer::User, &a);
        assert!(is_visible(&e, &a));
        assert!(!is_visible(&e, &b));
    }

    #[test]
    fn agent_layer_needs_the_same_user_and_agent() {
        let a1 = TenantContext::with_agent(
            TenantId::new("tenant-a".to_string()).expect("t"),
            UserId::new("user-a".to_string()).expect("u"),
            "agent-1".to_string(),
        );
        let mut a2 = a1.clone();
        a2.agent_id = Some("agent-2".to_string());
        let mut b1 = a1.clone();
        b1.user_id = UserId::new("user-b".to_string()).expect("u");
        let no_agent = ctx("user-a");
        let e = written(MemoryLayer::Agent, &a1);
        assert!(is_visible(&e, &a1));
        assert!(!is_visible(&e, &a2), "another agent of the same user");
        assert!(!is_visible(&e, &b1), "the same agent id under another user");
        assert!(!is_visible(&e, &no_agent), "the user without an agent");
        // No agent is an agent of its own, private to the user.
        let plain = written(MemoryLayer::Agent, &no_agent);
        assert!(is_visible(&plain, &no_agent));
        assert!(!is_visible(&plain, &a1));
        assert!(!is_visible(&plain, &ctx("user-b")));
    }

    #[test]
    fn session_layer_needs_the_same_user_and_session() {
        let mut a = ctx("user-a");
        a.scope.session_id = Some("s1".to_string());
        let mut a2 = a.clone();
        a2.scope.session_id = Some("s2".to_string());
        let mut b = ctx("user-b");
        b.scope.session_id = Some("s1".to_string());
        let e = written(MemoryLayer::Session, &a);
        assert!(is_visible(&e, &a));
        assert!(!is_visible(&e, &a2));
        assert!(!is_visible(&e, &b));
        assert!(!is_visible(&e, &ctx("user-a")), "no session: layer skipped");
    }

    #[test]
    fn shared_layers_need_the_same_scope_whoever_wrote_them() {
        let a = with_project(ctx("user-a"), "px", "t1", "o1");
        let b_same = with_project(ctx("user-b"), "px", "t1", "o1");
        let b_other = with_project(ctx("user-b"), "py", "t2", "o2");
        let b_none = ctx("user-b");
        for layer in [MemoryLayer::Project, MemoryLayer::Team, MemoryLayer::Org] {
            let e = written(layer, &a);
            assert!(is_visible(&e, &a), "{layer}");
            assert!(is_visible(&e, &b_same), "{layer}");
            assert!(!is_visible(&e, &b_other), "{layer}");
            assert!(!is_visible(&e, &b_none), "{layer}");
        }
        // A sibling project in the same team shares the team, not the project.
        let sibling = with_project(ctx("user-c"), "pz", "t1", "o1");
        assert!(!is_visible(&written(MemoryLayer::Project, &a), &sibling));
        assert!(is_visible(&written(MemoryLayer::Team, &a), &sibling));
    }

    #[test]
    fn tenant_layer_is_shared_but_never_across_tenants() {
        let a = ctx("user-a");
        let e = written(MemoryLayer::Tenant, &a);
        assert!(is_visible(&e, &ctx("user-b")));
        let mut other = ctx("user-a");
        other.tenant_id = TenantId::new("tenant-b".to_string()).expect("t");
        assert!(!is_visible(&e, &other));
    }

    #[test]
    fn entries_without_owner_fields_are_visible_only_in_the_tenant_layer() {
        let a = with_project(ctx("user-a"), "px", "t1", "o1");
        for layer in ALL_LAYERS {
            let mut e = MemoryEntry {
                layer,
                ..MemoryEntry::default()
            };
            e.metadata
                .insert(TENANT_KEY.to_string(), serde_json::json!("tenant-a"));
            let mut with_agent = a.clone();
            with_agent.agent_id = Some("agent-1".to_string());
            let visible = is_visible(&e, &a) || is_visible(&e, &with_agent);
            assert_eq!(visible, layer == MemoryLayer::Tenant, "{layer}");
        }
    }

    #[test]
    fn all_owners_sees_every_owner_but_cannot_write() {
        let mut system = ctx("system");
        system.scope = MemoryScope::all_owners();
        for layer in ALL_LAYERS {
            assert!(is_visible(&written(layer, &ctx("user-a")), &system));
            assert_eq!(missing_identifier(layer, &system), Some("owner"));
        }
    }

    #[test]
    fn writes_need_the_layer_identifier() {
        let a = ctx("user-a");
        assert_eq!(missing_identifier(MemoryLayer::User, &a), None);
        assert_eq!(missing_identifier(MemoryLayer::Agent, &a), None);
        assert_eq!(missing_identifier(MemoryLayer::Tenant, &a), None);
        assert_eq!(
            missing_identifier(MemoryLayer::Session, &a),
            Some(SESSION_KEY)
        );
        assert_eq!(
            missing_identifier(MemoryLayer::Project, &a),
            Some(PROJECT_KEY)
        );
        assert_eq!(missing_identifier(MemoryLayer::Team, &a), Some(TEAM_KEY));
        assert_eq!(missing_identifier(MemoryLayer::Org, &a), Some(ORG_KEY));
        let p = with_project(a, "px", "t1", "o1");
        for layer in [MemoryLayer::Project, MemoryLayer::Team, MemoryLayer::Org] {
            assert_eq!(missing_identifier(layer, &p), None);
        }
    }

    #[test]
    fn stamp_takes_scope_from_the_context_only() {
        let mut e = MemoryEntry::default();
        for key in [PROJECT_KEY, TEAM_KEY, ORG_KEY, AGENT_KEY, USER_KEY] {
            e.metadata
                .insert(key.to_string(), serde_json::json!("forged"));
        }
        e.metadata
            .insert(SESSION_KEY.to_string(), serde_json::json!("caller-session"));
        stamp(&mut e, &ctx("user-a"));
        assert_eq!(e.metadata[USER_KEY], serde_json::json!("user-a"));
        for key in [PROJECT_KEY, TEAM_KEY, ORG_KEY, AGENT_KEY] {
            assert!(!e.metadata.contains_key(key), "{key} kept");
        }
        assert_eq!(e.metadata[SESSION_KEY], serde_json::json!("caller-session"));
        let mut s = ctx("user-a");
        s.scope.session_id = Some("ctx-session".to_string());
        stamp(&mut e, &s);
        assert_eq!(e.metadata[SESSION_KEY], serde_json::json!("ctx-session"));
    }

    #[test]
    fn owner_context_round_trips_the_stamp() {
        let mut a = with_project(ctx("user-a"), "px", "t1", "o1");
        a.agent_id = Some("agent-1".to_string());
        a.scope.session_id = Some("s1".to_string());
        let mut system = ctx("system");
        system.scope = MemoryScope::all_owners();
        for layer in ALL_LAYERS {
            let e = written(layer, &a);
            let owner = owner_context(&system, &e);
            assert!(!owner.scope.all_owners);
            assert!(is_visible(&e, &owner), "{layer}");
            assert_eq!(missing_identifier(layer, &owner), None, "{layer}");
        }
    }

    #[test]
    fn mutual_visibility_keeps_private_memories_with_their_owner() {
        let base = ctx("system");
        let a = with_project(ctx("user-a"), "px", "t1", "o1");
        let b = with_project(ctx("user-b"), "px", "t1", "o1");
        let ua = written(MemoryLayer::User, &a);
        let ub = written(MemoryLayer::User, &b);
        let pa = written(MemoryLayer::Project, &a);
        let pb = written(MemoryLayer::Project, &b);
        let ta = written(MemoryLayer::Tenant, &a);
        assert!(
            !mutually_visible(&base, &ua, &ub),
            "two users' private notes"
        );
        assert!(
            !mutually_visible(&base, &ua, &pb),
            "a's note and b's project memory"
        );
        assert!(
            mutually_visible(&base, &ua, &pa),
            "a's note and a's project memory"
        );
        assert!(mutually_visible(&base, &pa, &pb), "one project");
        assert!(mutually_visible(&base, &pa, &ta));
        let py = written(
            MemoryLayer::Project,
            &with_project(ctx("user-a"), "py", "t1", "o1"),
        );
        assert!(!mutually_visible(&base, &pa, &py), "two projects");
    }

    #[test]
    fn links_stay_private_or_shared() {
        let base = ctx("system");
        let a = with_project(ctx("user-a"), "px", "t1", "o1");
        let ua = written(MemoryLayer::User, &a);
        let ua2 = written(MemoryLayer::Agent, &a);
        let pa = written(MemoryLayer::Project, &a);
        let ta = written(MemoryLayer::Team, &a);
        assert!(link_allowed(&base, &ua, &ua2));
        assert!(link_allowed(&base, &pa, &ta));
        assert!(!link_allowed(&base, &ua, &pa), "private to shared");
        assert!(!link_allowed(
            &base,
            &ua,
            &written(MemoryLayer::User, &ctx("user-b"))
        ));
    }

    #[test]
    fn owner_key_partitions_by_layer_scope() {
        let a = with_project(ctx("user-a"), "px", "t1", "o1");
        let b = with_project(ctx("user-b"), "px", "t1", "o1");
        assert_ne!(
            owner_key(&written(MemoryLayer::User, &a)),
            owner_key(&written(MemoryLayer::User, &b))
        );
        assert_eq!(
            owner_key(&written(MemoryLayer::Project, &a)),
            owner_key(&written(MemoryLayer::Project, &b))
        );
        assert_ne!(
            owner_key(&written(MemoryLayer::Project, &a)),
            owner_key(&written(
                MemoryLayer::Project,
                &with_project(ctx("user-a"), "py", "t1", "o1")
            ))
        );
    }
}
