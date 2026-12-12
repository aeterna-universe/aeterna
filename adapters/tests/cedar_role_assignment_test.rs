//! Roles reach the Cedar evaluation through the request's context, which
//! the server resolves from Postgres for every request. The authorizer keeps
//! no role store of its own, so a grant or revocation made on one replica
//! applies on the next request on every replica.

use adapters::auth::cedar::CedarAuthorizer;
use mk_core::traits::AuthorizationService;
use mk_core::types::{Role, RoleIdentifier, TenantContext, TenantId, UserId};

const POLICY: &str = r#"
    permit(principal in Aeterna::Role::"Admin", action == Aeterna::Action::"View", resource == Unit::"data");
"#;

fn ctx(user: &str, roles: Vec<RoleIdentifier>) -> TenantContext {
    let mut ctx = TenantContext::new(
        TenantId::new("tenant-1".to_string()).unwrap(),
        UserId::new(user.to_string()).unwrap(),
    );
    ctx.roles = roles;
    ctx
}

#[tokio::test]
async fn roles_come_from_the_request_context() {
    let authorizer = CedarAuthorizer::new(POLICY, "{}").unwrap();
    let admin = ctx("user-1", vec![Role::Admin.into()]);
    assert!(
        authorizer
            .check_permission(&admin, "View", "Unit::\"data\"")
            .await
            .unwrap()
    );
    assert_eq!(
        authorizer.get_user_roles(&admin).await.unwrap(),
        vec![RoleIdentifier::Known(Role::Admin)]
    );
}

#[tokio::test]
async fn assign_role_on_the_authorizer_grants_nothing() {
    let authorizer = CedarAuthorizer::new(POLICY, "{}").unwrap();
    let user = ctx("user-2", vec![]);
    authorizer
        .assign_role(&user, &user.user_id, Role::Admin.into())
        .await
        .unwrap();
    assert!(
        !authorizer
            .check_permission(&user, "View", "Unit::\"data\"")
            .await
            .unwrap(),
        "an in-process grant must not authorise: Postgres holds the roles"
    );
    assert!(authorizer.get_user_roles(&user).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_revoked_role_is_gone_on_the_next_request() {
    let authorizer = CedarAuthorizer::new(POLICY, "{}").unwrap();
    let before = ctx("user-3", vec![Role::Admin.into()]);
    assert!(
        authorizer
            .check_permission(&before, "View", "Unit::\"data\"")
            .await
            .unwrap()
    );
    let after = ctx("user-3", vec![]);
    assert!(
        !authorizer
            .check_permission(&after, "View", "Unit::\"data\"")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn custom_roles_are_role_entities_too() {
    let policy = r#"
        permit(principal in Aeterna::Role::"billingOwner", action == Aeterna::Action::"View", resource == Unit::"finance");
    "#;
    let authorizer = CedarAuthorizer::new(policy, "{}").unwrap();
    let user = ctx(
        "user-4",
        vec![RoleIdentifier::Custom("billingOwner".into())],
    );
    assert!(
        authorizer
            .check_permission(&user, "View", "Unit::\"finance\"")
            .await
            .unwrap()
    );
}
