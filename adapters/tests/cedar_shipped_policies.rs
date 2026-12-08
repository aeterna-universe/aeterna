//! The shipped Cedar policies (`policies/cedar/*.cedar`) evaluated through
//! [`CedarAuthorizer`] for every action the server checks.

use adapters::auth::cedar::{CedarAuthorizer, SHIPPED_POLICIES, SHIPPED_SCHEMA};
use mk_core::traits::AuthorizationService;
use mk_core::types::{Role, RoleIdentifier, TenantContext, TenantId, UserId};

/// Every MCP tool the dispatcher maps to a Cedar action.
const TOOLS: &[&str] = &[
    "memory_add",
    "memory_search",
    "memory_delete",
    "memory_reason",
    "memory_close",
    "memory_feedback",
    "memory_optimize",
    "aeterna_memory_promote",
    "aeterna_memory_auto_promote",
    "graph_query",
    "graph_neighbors",
    "graph_path",
    "graph_link",
    "graph_unlink",
    "graph_traverse",
    "graph_find_path",
    "graph_violations",
    "graph_implementations",
    "graph_context",
    "graph_related",
    "knowledge_get",
    "knowledge_list",
    "knowledge_query",
    "aeterna_knowledge_propose",
    "aeterna_knowledge_submit",
    "aeterna_knowledge_pending",
    "aeterna_knowledge_promotion_preview",
    "aeterna_knowledge_promote",
    "aeterna_knowledge_review_pending",
    "aeterna_knowledge_approve",
    "aeterna_knowledge_reject",
    "aeterna_knowledge_link",
    "sync_now",
    "sync_status",
    "knowledge_resolve_conflict",
    "context_assemble",
    "note_capture",
    "hindsight_query",
    "meta_loop_status",
    "governance_unit_create",
    "governance_policy_add",
    "governance_role_assign",
    "governance_role_remove",
    "governance_hierarchy_navigate",
    "governance_configure",
    "governance_config_get",
    "governance_request_create",
    "governance_approve",
    "governance_reject",
    "governance_request_list",
    "governance_request_get",
    "governance_audit_list",
    "governance_principal_role_assign",
    "governance_role_revoke",
    "governance_role_list",
    "aeterna_policy_propose",
    "aeterna_policy_list_pending",
    "codesearch_search",
];

fn ctx(roles: &[Role]) -> TenantContext {
    let mut ctx = TenantContext::new(
        TenantId::new("t1".into()).unwrap(),
        UserId::new("u1".into()).unwrap(),
    );
    ctx.roles = roles.iter().cloned().map(RoleIdentifier::from).collect();
    ctx
}

/// Actions that change who may do what, or decide on others' requests:
/// administrators only.
const ADMIN_ACTIONS: &[&str] = &[
    "AssignRoles",
    "CreateOrganization",
    "CreateProject",
    "ManageTeamAssignments",
    "EditPolicy",
    "ApproveGovernanceRequest",
    "RejectGovernanceRequest",
    "ViewAuditLog",
    "ApproveKnowledge",
];

/// Every action the server asks the policy engine about: the HTTP checks,
/// the memory manager's checks and the MCP dispatcher's tool mapping.
fn checked_actions() -> Vec<&'static str> {
    let mut actions: Vec<&'static str> = TOOLS
        .iter()
        .map(|t| tools::server::tool_to_cedar_action(t))
        .collect();
    actions.extend([
        "AssignRoles",
        "CreateProject",
        "ManageTeamAssignments",
        "ApproveKnowledge",
        "memory:add",
        "memory:search",
    ]);
    actions.sort_unstable();
    actions.dedup();
    actions
}

async fn allowed(authz: &CedarAuthorizer, roles: &[Role], action: &str) -> bool {
    authz
        .check_permission(&ctx(roles), action, "Aeterna::Tenant::\"t1\"")
        .await
        .expect("evaluates")
}

#[tokio::test]
async fn administrators_may_do_every_checked_action() {
    let authz = CedarAuthorizer::shipped().unwrap();
    for action in checked_actions() {
        for role in [Role::PlatformAdmin, Role::TenantAdmin, Role::Admin] {
            assert!(
                allowed(&authz, std::slice::from_ref(&role), action).await,
                "{role} denied {action}"
            );
        }
    }
}

#[tokio::test]
async fn members_are_denied_the_administrative_actions() {
    let authz = CedarAuthorizer::shipped().unwrap();
    for action in ADMIN_ACTIONS {
        for role in [Role::Developer, Role::Viewer, Role::Agent] {
            assert!(
                !allowed(&authz, std::slice::from_ref(&role), action).await,
                "{role} allowed {action}"
            );
        }
    }
    for action in checked_actions() {
        assert!(
            !allowed(&authz, &[], action).await,
            "no role allowed {action}"
        );
    }
}

#[tokio::test]
async fn developers_and_leads_may_do_every_member_action() {
    let authz = CedarAuthorizer::shipped().unwrap();
    for action in checked_actions() {
        if ADMIN_ACTIONS.contains(&action) {
            continue;
        }
        for role in [Role::Developer, Role::TechLead, Role::Architect] {
            assert!(
                allowed(&authz, std::slice::from_ref(&role), action).await,
                "{role} denied {action}"
            );
        }
    }
}

#[tokio::test]
async fn viewers_may_read_but_not_write_memory() {
    let authz = CedarAuthorizer::shipped().unwrap();
    assert!(allowed(&authz, &[Role::Viewer], "memory:search").await);
    assert!(allowed(&authz, &[Role::Viewer], "SearchKnowledge").await);
    assert!(!allowed(&authz, &[Role::Viewer], "memory:add").await);
    assert!(!allowed(&authz, &[Role::Viewer], "DeleteMemory").await);
}

#[tokio::test]
async fn a_service_principal_needs_the_capability() {
    let authz = CedarAuthorizer::shipped().unwrap();
    let mut svc = ctx(&[]);
    svc.agent_id = Some("svc-agent".into());
    svc.scope.service_principal = true;
    svc.scope.agent_capabilities = vec!["memory:read".into()];
    let res = "Aeterna::Tenant::\"t1\"";
    assert!(
        authz
            .check_permission(&svc, "memory:search", res)
            .await
            .unwrap(),
        "memory:read covers search"
    );
    assert!(
        !authz
            .check_permission(&svc, "memory:add", res)
            .await
            .unwrap()
    );
    assert!(
        !authz
            .check_permission(&svc, "AssignRoles", res)
            .await
            .unwrap()
    );
    svc.scope.agent_capabilities.push("memory:write".into());
    assert!(
        authz
            .check_permission(&svc, "memory:add", res)
            .await
            .unwrap()
    );
    svc.scope.agent_capabilities = vec!["memory:write".into()];
    assert!(
        !authz
            .check_permission(&svc, "memory:search", res)
            .await
            .unwrap(),
        "search needs memory:read"
    );
}

/// An agent holding every capability, acting for a user who is an
/// administrator, is still refused the user-only actions: no permit names
/// an agent for them, and the agent does not inherit its user's roles.
#[tokio::test]
async fn an_agent_never_gets_the_user_only_actions() {
    let authz = CedarAuthorizer::shipped().unwrap();
    let mut svc = ctx(&[Role::TenantAdmin, Role::PlatformAdmin]);
    svc.agent_id = Some("svc-agent".into());
    svc.scope.service_principal = true;
    svc.scope.agent_capabilities = [
        "memory:read",
        "memory:write",
        "memory:delete",
        "memory:promote",
        "knowledge:read",
        "knowledge:propose",
        "knowledge:edit",
        "policy:read",
        "policy:create",
        "governance:submit",
        "governance:read",
        "agent:register",
        "agent:delegate",
        "org:read",
    ]
    .iter()
    .map(|c| (*c).to_string())
    .collect();
    for action in ADMIN_ACTIONS.iter().chain(&[
        "ManageMembers",
        "RevokeAgent",
        "ConfigureGovernance",
        "ExportData",
        "ImportData",
        "ListTenants",
        "CreateTenant",
        "DeprecateKnowledge",
        "ApprovePolicy",
    ]) {
        assert!(
            !authz
                .check_permission(&svc, action, "Aeterna::Tenant::\"t1\"")
                .await
                .unwrap(),
            "an agent must not be allowed {action}"
        );
    }
}

/// The shipped policies type-check against the shipped schema, so the
/// entity and action names the adapter builds exist there.
#[test]
fn shipped_policies_validate_against_the_shipped_schema() {
    use cedar_policy::{PolicySet, Schema, ValidationMode, Validator};
    use std::str::FromStr;
    let (schema, _) = Schema::from_cedarschema_str(SHIPPED_SCHEMA).unwrap();
    let policies = PolicySet::from_str(SHIPPED_POLICIES).unwrap();
    let result = Validator::new(schema).validate(&policies, ValidationMode::default());
    let errors: Vec<String> = result
        .validation_errors()
        .map(ToString::to_string)
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
}

/// Every action the server checks is declared in the schema.
#[test]
fn every_checked_action_is_in_the_schema() {
    let schema = SHIPPED_SCHEMA;
    for action in checked_actions() {
        let id = match action {
            "memory:add" => "CreateMemory",
            "memory:search" => "SearchMemory",
            other => other,
        };
        assert!(
            schema.contains(&format!("action {id} ")),
            "action {id} is not declared in the schema"
        );
    }
}
