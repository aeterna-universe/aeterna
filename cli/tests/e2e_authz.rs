//! End-to-end authorisation tests of the administration plane.
//!
//! Every request carries a real plugin bearer token (the production
//! authentication path, not dev headers) against the real `aeterna serve`
//! binary and real Postgres, Redis and Qdrant containers.
//!
//! World (built by [`World::build`]): tenant `acme` with `org1 > team1 >
//! {p1, p2}` and `org2 > team2 > p3`, tenant `other` with `orgb > teamb >
//! pb`. Users: alice (Developer on p1), bob (Developer on p2), carol (Admin
//! on p3 only), tadmin (TenantAdmin of acme), dave (Developer on pb), eve
//! (TenantAdmin of other), and the bootstrapped platform admin.
//!
//! ```text
//! cargo test -p aeterna --test e2e_authz -- --ignored --test-threads=1
//! # the same tests against the shipped Cedar policies:
//! AETERNA_E2E_AUTH_BACKEND=cedar cargo test -p aeterna --test e2e_authz -- --ignored --test-threads=1
//! ```

mod e2e_support;

use e2e_support::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

struct World {
    env: Env,
    server: Server,
    admin: Api,
    acme: String,
    other: String,
    org1: String,
    team1: String,
    p1: String,
    p2: String,
    org2: String,
    p3: String,
    pb: String,
    alice: String,
    bob: String,
    carol: String,
    dave: String,
    eve: String,
    tadmin: String,
    /// Viewer on p1.
    victor: String,
    /// A provisioned identity with no role anywhere.
    nobody: String,
}

impl World {
    async fn build(name: &str) -> Self {
        Self::build_with(name, &ServerOpts::default()).await
    }

    async fn build_with(name: &str, opts: &ServerOpts) -> Self {
        let env = Env::new(name).await;
        let server = env.server("server", opts).await;
        let admin = Api::new(&server, ADMIN_LOGIN);
        let acme = admin.create_tenant("acme").await;
        let other = admin.create_tenant("other").await;
        let org1 = admin
            .create_unit("acme", "/org", json!({"name": "org1"}))
            .await;
        let team1 = admin
            .create_unit("acme", "/team", json!({"name": "team1", "orgId": org1}))
            .await;
        let p1 = admin
            .create_unit("acme", "/project", json!({"name": "p1", "teamId": team1}))
            .await;
        let p2 = admin
            .create_unit("acme", "/project", json!({"name": "p2", "teamId": team1}))
            .await;
        let org2 = admin
            .create_unit("acme", "/org", json!({"name": "org2"}))
            .await;
        let team2 = admin
            .create_unit("acme", "/team", json!({"name": "team2", "orgId": org2}))
            .await;
        let p3 = admin
            .create_unit("acme", "/project", json!({"name": "p3", "teamId": team2}))
            .await;
        let orgb = admin
            .create_unit("other", "/org", json!({"name": "orgb"}))
            .await;
        let teamb = admin
            .create_unit("other", "/team", json!({"name": "teamb", "orgId": orgb}))
            .await;
        let pb = admin
            .create_unit("other", "/project", json!({"name": "pb", "teamId": teamb}))
            .await;
        let alice = provision_user(&env.pool, "alice").await;
        let bob = provision_user(&env.pool, "bob").await;
        let carol = provision_user(&env.pool, "carol").await;
        let dave = provision_user(&env.pool, "dave").await;
        let eve = provision_user(&env.pool, "eve").await;
        let tadmin = provision_user(&env.pool, "tadmin").await;
        let victor = provision_user(&env.pool, "victor").await;
        let nobody = provision_user(&env.pool, "nobody").await;
        admin.add_project_member("acme", &p1, &alice).await;
        admin.add_project_member("acme", &p2, &bob).await;
        admin.add_project_member("other", &pb, &dave).await;
        for (tenant, user, role, rtype, rid) in [
            ("acme", &carol, "Admin", "project", &p3),
            ("acme", &victor, "Viewer", "project", &p1),
            ("acme", &tadmin, "TenantAdmin", "tenant", &acme),
            ("other", &eve, "TenantAdmin", "tenant", &other),
        ] {
            let (s, b) = admin
                .post(
                    "/admin/roles/grant",
                    Some(tenant),
                    json!({"userId": user, "role": role, "resourceType": rtype, "resourceId": rid}),
                )
                .await;
            assert_eq!(s, StatusCode::OK, "grant {role} to {user}: {b}");
        }
        Self {
            env,
            server,
            admin,
            acme,
            other,
            org1,
            team1,
            p1,
            p2,
            org2,
            p3,
            pb,
            alice,
            bob,
            carol,
            dave,
            eve,
            tadmin,
            victor,
            nobody,
        }
    }

    fn api(&self, login: &str) -> Api {
        Api::new(&self.server, login).without_default_project()
    }

    async fn roles_of(&self, user: &str) -> Vec<(String, String, String)> {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT tenant_id, unit_id, lower(role) FROM user_roles WHERE user_id = $1 ORDER BY 1, 2, 3",
        )
        .bind(user)
        .fetch_all(&self.env.pool)
        .await
        .expect("roles")
    }

    async fn teardown(self) {
        drop(self.server);
        self.env.teardown().await;
    }
}

/// Whether a JSON-RPC response is an error (or a tool result marked failed).
fn mcp_refused(resp: &Value) -> bool {
    resp.get("error").is_some_and(|e| !e.is_null())
        || resp["result"]["isError"].as_bool() == Some(true)
        || resp["result"]["success"].as_bool() == Some(false)
}

fn ctx(tenant: &str) -> Value {
    json!({"tenant_id": tenant})
}

// ---------------------------------------------------------------------------
// F1 / F4: MCP governance tools
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_members_cannot_escalate_through_mcp_governance_tools() {
    let w = World::build("s10_mcp_governance").await;
    let bob = w.api("bob");
    let before = w.roles_of(&w.bob).await;

    // F1: PlatformAdmin, a role in another tenant's unit, Admin on a sibling project.
    for (unit, role) in [
        ("__root__", "PlatformAdmin"),
        (w.pb.as_str(), "admin"),
        (w.acme.as_str(), "TenantAdmin"),
        (w.p1.as_str(), "admin"),
        (w.p2.as_str(), "admin"),
    ] {
        let resp = bob
            .mcp_call(
                "governance_role_assign",
                ctx("acme"),
                json!({"user_id": w.bob, "unit_id": unit, "role": role}),
            )
            .await;
        assert!(mcp_refused(&resp), "bob assigned {role} on {unit}: {resp}");
    }
    let resp = bob
        .mcp_call(
            "governance_role_remove",
            ctx("acme"),
            json!({"user_id": w.tadmin, "unit_id": w.acme, "role": "TenantAdmin"}),
        )
        .await;
    assert!(mcp_refused(&resp), "bob removed tadmin's role: {resp}");
    assert_eq!(w.roles_of(&w.bob).await, before, "bob's roles changed");
    let (status, _) = bob
        .send(Method::GET, "/admin/tenants", Some("acme"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "bob lists tenants");

    // F4: unit creation, policy changes, audit reads.
    let resp = bob
        .mcp_call(
            "governance_unit_create",
            ctx("acme"),
            json!({"name": "rogue-org", "unit_type": "organization"}),
        )
        .await;
    assert!(mcp_refused(&resp), "bob created an org: {resp}");
    let resp = bob
        .mcp_call(
            "governance_unit_create",
            ctx("acme"),
            json!({"name": "rogue-team", "unit_type": "team", "parent_id": w.org1}),
        )
        .await;
    assert!(mcp_refused(&resp), "bob created a team: {resp}");
    for unit in [w.acme.as_str(), w.p1.as_str(), w.p2.as_str()] {
        let resp = bob
            .mcp_call(
                "governance_policy_add",
                ctx("acme"),
                json!({"unit_id": unit, "policy": {
                    "id": format!("rogue-{unit}"), "name": "rogue", "description": null,
                    "layer": "Project", "mode": "Optional", "merge_strategy": "Merge",
                    "rules": [], "metadata": {}
                }}),
            )
            .await;
        assert!(mcp_refused(&resp), "bob added a policy on {unit}: {resp}");
    }
    let resp = bob
        .mcp_call("governance_audit_list", ctx("acme"), json!({}))
        .await;
    assert!(mcp_refused(&resp), "bob listed the audit log: {resp}");
    let resp = bob
        .mcp_call(
            "governance_configure",
            ctx("acme"),
            json!({"tenant_id": w.acme, "approval_mode": "single", "min_approvers": 0}),
        )
        .await;
    assert!(mcp_refused(&resp), "bob configured governance: {resp}");
    let resp = bob
        .mcp_call(
            "governance_principal_role_assign",
            ctx("acme"),
            json!({"principal_type": "user", "principal_id": w.bob, "role": "admin",
                   "tenant_id": w.acme, "granted_by": w.bob}),
        )
        .await;
    assert!(mcp_refused(&resp), "bob assigned a governance role: {resp}");

    // The tenant admin may do all of it, in its own tenant only.
    let ta = w.api("tadmin");
    let resp = ta
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.bob, "unit_id": w.p2, "role": "techlead"}),
        )
        .await;
    assert!(!mcp_refused(&resp), "tenant admin assign: {resp}");
    let resp = ta
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.bob, "unit_id": "__root__", "role": "PlatformAdmin"}),
        )
        .await;
    assert!(
        mcp_refused(&resp),
        "tenant admin granted PlatformAdmin: {resp}"
    );
    let resp = ta
        .mcp_call(
            "governance_unit_create",
            ctx("acme"),
            json!({"name": "ta-org", "unit_type": "organization"}),
        )
        .await;
    assert!(!mcp_refused(&resp), "tenant admin unit create: {resp}");
    let resp = ta
        .mcp_call("governance_audit_list", ctx("acme"), json!({}))
        .await;
    assert!(!mcp_refused(&resp), "tenant admin audit list: {resp}");
    let resp = ta
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.bob, "unit_id": w.pb, "role": "developer"}),
        )
        .await;
    assert!(
        mcp_refused(&resp),
        "tenant admin reached another tenant: {resp}"
    );

    // A unit admin may grant on its own project, not elsewhere.
    let carol = w.api("carol");
    let resp = carol
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.alice, "unit_id": w.p3, "role": "developer"}),
        )
        .await;
    assert!(!mcp_refused(&resp), "carol on p3: {resp}");
    let resp = carol
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.carol, "unit_id": w.p1, "role": "developer"}),
        )
        .await;
    assert!(mcp_refused(&resp), "carol on p1: {resp}");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// F2 / F3: /admin/roles/*
// ---------------------------------------------------------------------------

fn grant_body(user: &str, role: &str, rtype: &str, rid: &str) -> Value {
    json!({"userId": user, "role": role, "resourceType": rtype, "resourceId": rid})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_role_grant_routes_require_admin_rights() {
    let w = World::build("s10_role_grants").await;
    let bob = w.api("bob");
    let eve = w.api("eve");
    let ta = w.api("tadmin");
    let carol = w.api("carol");

    // F2: a member grants himself TenantAdmin; a tenant admin of `other`
    // grants herself PlatformAdmin.
    let (s, b) = bob
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.bob, "TenantAdmin", "tenant", &w.acme),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob TenantAdmin: {b}");
    let (s, b) = eve
        .post(
            "/admin/roles/grant",
            Some("other"),
            grant_body(&w.eve, "PlatformAdmin", "instance", "__root__"),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "eve PlatformAdmin: {b}");
    // A PlatformAdmin row held in a tenant (as the old route wrote it)
    // confers nothing.
    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) VALUES ($1, $2, '__root__', 'platformadmin', NOW())",
    )
    .bind(&w.eve)
    .bind(&w.other)
    .execute(&w.env.pool)
    .await
    .expect("seed tenant-scope platformadmin row");
    for (method, path, body) in [
        (Method::GET, "/admin/tenants".to_string(), None),
        (
            Method::POST,
            "/admin/tenants".to_string(),
            Some(json!({"slug": "evil", "name": "evil"})),
        ),
        (
            Method::GET,
            "/admin/tenants/acme/manifest".to_string(),
            None,
        ),
        (
            Method::POST,
            "/admin/tenants/acme/deactivate".to_string(),
            None,
        ),
    ] {
        let (s, b) = eve.send(method.clone(), &path, Some("other"), body).await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
            "eve {method} {path}: {s} {b}"
        );
    }
    let roles: Vec<(String, String)> = sqlx::query_as(
        "SELECT tenant_id, lower(role) FROM user_roles WHERE user_id = $1 AND lower(role) IN ('platformadmin', 'tenantadmin') ORDER BY 1",
    )
    .bind(&w.bob)
    .fetch_all(&w.env.pool)
    .await
    .expect("roles");
    assert!(roles.is_empty(), "bob holds {roles:?}");

    // F3: a member revokes the tenant admin and lists others' grants.
    let (s, b) = bob
        .send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.tadmin, "TenantAdmin", "tenant", &w.acme)),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob revoke: {b}");
    let (s, b) = bob
        .send(
            Method::GET,
            &format!("/admin/roles/grants?userId={}", w.alice),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob lists alice: {b}");
    let (s, b) = bob
        .send(
            Method::GET,
            &format!("/admin/roles/grants?resourceId={}", w.acme),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob lists tenant grants: {b}");
    let (s, b) = bob
        .send(
            Method::GET,
            &format!("/admin/roles/grants?userId={}", w.bob),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "bob lists his own grants: {b}");
    assert_eq!(b.as_array().map(Vec::len), Some(1), "{b}");

    // The last TenantAdmin cannot be revoked, and a tenant admin cannot
    // grant PlatformAdmin.
    let (s, b) = ta
        .send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.tadmin, "TenantAdmin", "tenant", &w.acme)),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "last tenant admin: {b}");
    let (s, b) = ta
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.tadmin, "PlatformAdmin", "instance", "__root__"),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "tenant admin PlatformAdmin: {b}");
    let (s, b) = ta
        .send(
            Method::GET,
            &format!("/admin/roles/grants?userId={}", w.alice),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin lists alice: {b}");

    // A unit admin grants on its own unit, not elsewhere and not above itself.
    let (s, b) = carol
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.alice, "Developer", "project", &w.p3),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "carol on p3: {b}");
    let (s, b) = carol
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.carol, "Developer", "project", &w.p1),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "carol on p1: {b}");
    let (s, b) = carol
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.carol, "TenantAdmin", "tenant", &w.acme),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "carol TenantAdmin: {b}");

    // The platform admin grants PlatformAdmin; the row is instance-scoped.
    let (s, b) = w
        .admin
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.tadmin, "PlatformAdmin", "instance", "__root__"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "platform admin grant: {b}");
    assert!(
        w.roles_of(&w.tadmin).await.contains(&(
            "__root__".into(),
            "__root__".into(),
            "platformadmin".into()
        )),
        "{:?}",
        w.roles_of(&w.tadmin).await
    );
    let (s, _) = ta
        .send(Method::GET, "/admin/tenants", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "new platform admin lists tenants");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// F5: unit Admin rights stay on the unit
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_unit_admin_rights_do_not_cross_units() {
    let w = World::build("s10_unit_admin").await;
    let alice = w.api("alice");
    let carol = w.api("carol");
    let ta = w.api("tadmin");
    let secret = alice
        .post(
            "/memory/add",
            Some("acme"),
            json!({"content": "p1 launch codename bluefin", "layer": "project", "projectId": w.p1}),
        )
        .await;
    assert_eq!(secret.0, StatusCode::OK, "alice add: {}", secret.1);

    // carol is Admin on p3 only.
    let (s, b) = carol
        .post(
            &format!("/project/{}/members", w.p1),
            Some("acme"),
            json!({"userId": w.carol, "role": "developer"}),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "carol joins p1: {b}");
    let (s, b) = carol
        .post(
            "/memory/search",
            Some("acme"),
            json!({"query": "launch codename bluefin", "projectId": w.p1, "limit": 10}),
        )
        .await;
    assert!(
        !b.to_string().contains("bluefin"),
        "carol read p1 memories ({s}): {b}"
    );
    for path in [
        "/admin/tenant-config".to_string(),
        "/user".to_string(),
        format!("/project/{}", w.p1),
        format!("/project/{}/members", w.p1),
        format!("/team/{}", w.team1),
        format!("/org/{}", w.org1),
        "/govern/audit".to_string(),
        "/govern/config".to_string(),
    ] {
        let (s, b) = carol.send(Method::GET, &path, Some("acme"), None).await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
            "carol GET {path}: {s} {b}"
        );
    }
    let (s, b) = carol
        .post(
            "/project",
            Some("acme"),
            json!({"name": "rogue", "teamId": w.team1}),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "carol creates in team1: {b}");
    let (s, b) = carol
        .post("/org", Some("acme"), json!({"name": "rogue-org"}))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "carol creates an org: {b}");
    let (s, b) = carol
        .post(
            "/govern/policies",
            Some("acme"),
            json!({"name": "rogue", "layer": "tenant", "rules": []}),
        )
        .await;
    assert!(
        s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
        "carol tenant policy: {s} {b}"
    );

    // ... but administers p3.
    let (s, b) = carol
        .post(
            &format!("/project/{}/members", w.p3),
            Some("acme"),
            json!({"userId": w.alice, "role": "developer"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "carol on p3: {b}");
    let (s, b) = carol
        .send(
            Method::GET,
            &format!("/project/{}", w.p3),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "carol shows p3: {b}");

    // The tenant admin holds no unit Admin role and is accepted everywhere.
    let (s, b) = ta
        .post(
            &format!("/project/{}/members", w.p2),
            Some("acme"),
            json!({"userId": w.alice, "role": "developer"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "tenant admin adds a member: {b}");
    let (s, b) = ta
        .post("/org", Some("acme"), json!({"name": "ta-org"}))
        .await;
    assert_eq!(s, StatusCode::CREATED, "tenant admin creates an org: {b}");
    let (s, b) = ta.send(Method::GET, "/user", Some("acme"), None).await;
    assert_eq!(s, StatusCode::OK, "tenant admin lists users: {b}");
    let (s, b) = ta
        .send(Method::GET, "/govern/audit", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin audit: {b}");
    let _ = (&w.org2, &w.dave, &w.eve, &w.other, &w.pb);
    w.teardown().await;
}

/// F6: a service token acts on its own tenant only; instance-wide reads and
/// writes need an instance token (capability `instance`).
#[tokio::test]
#[ignore = "requires Docker"]
async fn s10_service_tokens_are_bound_to_their_tenant() {
    let w = World::build("s10-svc").await;
    let caps = [
        "tenants:read",
        "tenants:render",
        "tenants:diff",
        "tenants:provision",
        "tenants:watch",
    ];
    let token = w.admin.mint_service_token("acme", &caps).await;
    let svc = Api::with_token(&w.server, &token);

    let (s, b) = svc.send(Method::GET, "/admin/tenants", None, None).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "acme token lists all tenants: {b}"
    );
    let (s, b) = svc.send(Method::GET, "/admin/accounts", None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token lists accounts: {b}");
    let (s, b) = svc
        .send(Method::GET, "/admin/tenants/other", None, None)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token reads other: {b}");
    let (s, b) = svc
        .send(Method::GET, "/admin/tenants/acme", None, None)
        .await;
    assert_eq!(s, StatusCode::OK, "acme token reads acme: {b}");
    let (s, b) = svc
        .send(Method::GET, "/admin/tenants/other/manifest", None, None)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token renders other: {b}");
    let (s, b) = svc
        .send(Method::GET, "/admin/tenants/acme/manifest", None, None)
        .await;
    assert_eq!(s, StatusCode::OK, "acme token renders acme: {b}");

    // A manifest of `other` that makes bob its TenantAdmin.
    let (s, mut manifest) = w
        .admin
        .send(
            Method::GET,
            "/admin/tenants/other/manifest",
            Some("other"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "admin renders other: {manifest}");
    manifest["metadata"] = json!({});
    if let Some(roles) = manifest["roles"].as_array_mut() {
        roles.push(json!({"userId": w.bob, "role": "TenantAdmin"}));
    }
    let (s, b) = svc
        .send(
            Method::POST,
            "/admin/tenants/diff",
            None,
            Some(manifest.clone()),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token diffs other: {b}");
    let (s, b) = svc
        .send(
            Method::POST,
            "/admin/tenants/provision",
            None,
            Some(manifest.clone()),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token provisions other: {b}");
    assert!(
        !w.roles_of(&w.bob)
            .await
            .iter()
            .any(|(_, _, r)| r == "tenantadmin"),
        "bob became a TenantAdmin"
    );
    // A new tenant is an instance-wide operation.
    let mut fresh = manifest.clone();
    fresh["tenant"] = json!({"slug": "fresh", "name": "fresh"});
    fresh["roles"] = json!([]);
    let (s, b) = svc
        .send(Method::POST, "/admin/tenants/provision", None, Some(fresh))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "acme token creates a tenant: {b}");

    // An instance token reaches the instance-wide reads.
    let instance = w
        .admin
        .mint_service_token("acme", &["instance", "tenants:read"])
        .await;
    let inst = Api::with_token(&w.server, &instance);
    let (s, b) = inst.send(Method::GET, "/admin/tenants", None, None).await;
    assert_eq!(s, StatusCode::OK, "instance token lists tenants: {b}");
    let (s, b) = inst
        .send(Method::GET, "/admin/tenants/other", None, None)
        .await;
    assert_eq!(s, StatusCode::OK, "instance token reads other: {b}");
    w.teardown().await;
}

/// F11: `/admin/stats` needs TenantAdmin and shows only that tenant's
/// numbers; the instance's tenant count is for a PlatformAdmin.
#[tokio::test]
#[ignore = "requires Docker"]
async fn s10_admin_stats_need_a_tenant_admin() {
    let w = World::build("s10-stats").await;
    let (s, b) = w
        .api("bob")
        .send(Method::GET, "/admin/stats", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "member reads stats: {b}");
    let (s, b) = w
        .api("tadmin")
        .send(Method::GET, "/admin/stats", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin reads stats: {b}");
    assert!(b.get("tenantCount").is_none(), "instance count leaked: {b}");
    assert!(b["memoryCount"].is_number(), "{b}");
    let (s, b) = w
        .admin
        .send(Method::GET, "/admin/stats", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "platform admin reads stats: {b}");
    assert!(b["tenantCount"].as_i64().unwrap_or(0) >= 2, "{b}");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// F9 / F10 / sync timestamps
// ---------------------------------------------------------------------------

fn sync_entry(id: &str, layer: &str, content: &str, updated_ms: i64) -> Value {
    json!({
        "id": id, "content": content, "layer": layer,
        "created_at": updated_ms.to_string(), "updated_at": updated_ms.to_string(),
    })
}

async fn push(api: &Api, tenant: &str, project: Option<&str>, entries: Vec<Value>) -> Value {
    let mut body = json!({"entries": entries, "device_id": "dev-1"});
    if let Some(project) = project {
        body["projectId"] = json!(project);
    }
    let (s, b) = api
        .send(Method::POST, "/sync/push", Some(tenant), Some(body))
        .await;
    assert_eq!(s, StatusCode::OK, "push: {b}");
    b
}

/// F9: sync entry ids are per tenant. An id used in one tenant neither
/// tells another tenant it exists nor stops it from using the id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_sync_ids_are_per_tenant() {
    let w = World::build("s10_sync_ids").await;
    let now = chrono::Utc::now().timestamp_millis();
    let b = push(
        &w.api("alice"),
        "acme",
        None,
        vec![sync_entry("note-1", "user", "alice acme note", now)],
    )
    .await;
    assert_eq!(b["rejected"], json!([]), "{b}");
    let b = push(
        &w.api("dave"),
        "other",
        None,
        vec![sync_entry("note-1", "user", "dave other note", now)],
    )
    .await;
    assert_eq!(
        b["rejected"],
        json!([]),
        "the id is free in another tenant: {b}"
    );
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT tenant_id, content FROM memory_entries WHERE id = 'note-1' ORDER BY content",
    )
    .fetch_all(&w.env.pool)
    .await
    .expect("rows");
    assert_eq!(
        rows,
        vec![
            (w.acme.clone(), "alice acme note".to_string()),
            (w.other.clone(), "dave other note".to_string()),
        ]
    );
    w.teardown().await;
}

/// F10: a huge `limit` is clamped, not an overflow; sync push stamps the
/// server's time, so a client's future `updated_at` cannot move every
/// puller's cursor past later writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_sync_pull_limit_and_timestamps_are_the_servers() {
    let w = World::build("s10_sync_limit").await;
    let alice = w.api("alice");
    let (s, b) = alice
        .send(
            Method::GET,
            "/sync/pull?limit=9223372036854775807",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "huge limit: {b}");

    let far_future = chrono::Utc::now().timestamp_millis() + 10 * 365 * 24 * 3_600_000;
    let b = push(
        &alice,
        "acme",
        Some(&w.p1),
        vec![sync_entry(
            "future-1",
            "project",
            "from the future",
            far_future,
        )],
    )
    .await;
    assert_eq!(b["rejected"], json!([]), "{b}");
    let (s, first) = alice
        .send(
            Method::GET,
            &format!(
                "/sync/pull?since_cursor=0&layers=project&projectId={}",
                w.p1
            ),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{first}");
    let cursor = first["cursor"].as_str().unwrap_or_default().to_string();
    let cursor_ms: i64 = cursor.parse().unwrap_or(i64::MAX);
    assert!(
        cursor_ms <= chrono::Utc::now().timestamp_millis() + 60_000,
        "a client set the cursor into the future: {first}"
    );
    let now = chrono::Utc::now().timestamp_millis();
    push(
        &alice,
        "acme",
        Some(&w.p1),
        vec![sync_entry("later-1", "project", "written later", now)],
    )
    .await;
    let (_, next) = alice
        .send(
            Method::GET,
            &format!(
                "/sync/pull?since_cursor={cursor}&layers=project&projectId={}",
                w.p1
            ),
            Some("acme"),
            None,
        )
        .await;
    assert!(
        next.to_string().contains("written later"),
        "a later write was skipped: {next}"
    );
    w.teardown().await;
}

/// F10: request sizes are clamped everywhere, not only on sync pull: a
/// huge memory search `limit` (HTTP and MCP) is answered, not a panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_huge_search_limits_are_clamped() {
    let w = World::build("s10_search_limit").await;
    let alice = w.api("alice");
    let huge = json!(u64::MAX);
    let (s, b) = alice
        .post(
            "/memory/search",
            Some("acme"),
            json!({"query": "anything at all here", "limit": huge}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "HTTP search: {b}");
    let (s, b) = alice
        .post("/memory/list", Some("acme"), json!({"limit": huge}))
        .await;
    assert!(s.is_success() || s.is_client_error(), "list: {s} {b}");
    let r = alice
        .mcp_call(
            "memory_search",
            ctx(&w.acme),
            json!({"query": "anything at all here", "limit": huge}),
        )
        .await;
    assert!(
        r.get("result").is_some() || r.get("error").is_some(),
        "MCP: {r}"
    );
    let (s, b) = alice
        .post(
            "/memory/search",
            Some("acme"),
            json!({"query": "anything at all here", "limit": 1}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "the server still answers: {b}");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// F8: backup import of hostile archives
// ---------------------------------------------------------------------------

type Members = Vec<(String, Vec<u8>)>;

/// The members of a `.tar.gz`.
fn unpack(archive: &[u8]) -> Members {
    let mut out = Vec::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries().expect("entries") {
        let mut entry = entry.expect("entry");
        let name = entry.path().expect("path").display().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).expect("read member");
        out.push((name, data));
    }
    out
}

/// A `.tar.gz` of `members`, plus a symlink `link -> target` when given.
fn pack(members: &Members, link: Option<(&str, &str)>) -> Vec<u8> {
    let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(enc);
    for (name, data) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, data.as_slice())
            .expect("append");
    }
    if let Some((name, target)) = link {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder
            .append_link(&mut header, name, target)
            .expect("append link");
    }
    builder.into_inner().expect("tar").finish().expect("gzip")
}

/// Replace data file `name` and recompute its checksum in the manifest
/// (the signature, if any, no longer matches).
fn rewrite(members: &mut Members, name: &str, data: Vec<u8>) {
    use sha2::Digest;
    let hash = hex::encode(sha2::Sha256::digest(&data));
    for (n, d) in members.iter_mut() {
        if n == name {
            *d = data.clone();
        }
    }
    for (n, d) in members.iter_mut() {
        if n == "manifest.json" {
            let mut m: Value = serde_json::from_slice(d).expect("manifest");
            m["file_checksums"][name] = json!(hash);
            *d = serde_json::to_vec(&m).expect("manifest json");
        }
    }
}

async fn import_upload(api: &Api, tenant: &str, archive: Vec<u8>) -> (StatusCode, Value) {
    api.send_bytes(
        Method::POST,
        "/admin/import?mode=replace",
        Some(tenant),
        "application/gzip",
        archive,
    )
    .await
}

async fn settled_import(api: &Api, tenant: &str, job: &str) -> Value {
    let path = format!("/admin/import/{job}");
    eventually(
        "import to settle",
        std::time::Duration::from_secs(60),
        || {
            let api = api.clone();
            let path = path.clone();
            async move {
                let (_, body) = api.send(Method::GET, &path, Some(tenant), None).await;
                matches!(body["status"].as_str(), Some("completed" | "failed")).then_some(body)
            }
        },
    )
    .await
}

/// F8: an import accepts only the archive's expected regular files, all
/// covered by checksums, and refuses anything else before storing it. An
/// archive the server did not sign may write shared-layer records only:
/// a tenant admin cannot plant memories in a user's private layer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant, MinIO)"]
async fn s10_import_refuses_hostile_and_unsigned_private_records() {
    let store = ObjectStore::start().await;
    let w = World::build_with(
        "s10_import",
        &ServerOpts {
            extra_env: store.server_env(),
            ..ServerOpts::default()
        },
    )
    .await;
    let eve = w.api("eve");
    let dave = w.api("dave");
    let (s, b) = dave
        .post(
            "/memory/add",
            Some("other"),
            json!({"content": "dave private original note", "layer": "user"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = dave
        .post(
            "/memory/add",
            Some("other"),
            json!({"content": "pb shared original note", "layer": "project", "projectId": w.pb}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // eve, TenantAdmin of `other`, exports her tenant and downloads it.
    let (s, b) = eve
        .send(
            Method::POST,
            "/admin/export",
            Some("other"),
            Some(json!({"target": "memories", "scope": "tenant"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let job = b["jobId"].as_str().expect("job").to_string();
    let job_path = format!("/admin/export/{job}");
    eventually("export", std::time::Duration::from_secs(60), || {
        let eve = eve.clone();
        let job_path = job_path.clone();
        async move {
            let (_, b) = eve.send(Method::GET, &job_path, Some("other"), None).await;
            (b["status"] == "completed").then_some(())
        }
    })
    .await;
    let (s, archive) = eve
        .get_bytes(&format!("{job_path}/download"), Some("other"))
        .await;
    assert_eq!(s, StatusCode::OK);
    let original = unpack(&archive);

    // Hostile containers are refused before anything is stored.
    let (_, before) = eve
        .send(Method::GET, "/admin/imports", Some("other"), None)
        .await;
    let jobs_before = before["jobs"].as_array().map_or(0, Vec::len);
    let symlinked = pack(
        &original
            .iter()
            .filter(|(n, _)| n == "manifest.json")
            .cloned()
            .collect(),
        Some(("knowledge.ndjson", "/etc/passwd")),
    );
    let (s, b) = import_upload(&eve, "other", symlinked).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "symlink member: {b}");
    let (s, b) = import_upload(&eve, "other", vec![7u8; 1000]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "random bytes: {b}");
    let mut extra = original.clone();
    extra.push(("notes.txt".into(), b"hello".to_vec()));
    let (s, b) = import_upload(&eve, "other", pack(&extra, None)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "unexpected member: {b}");
    let mut unlisted = original.clone();
    unlisted.push(("knowledge.ndjson".into(), b"{}\n".to_vec()));
    let (s, b) = import_upload(&eve, "other", pack(&unlisted, None)).await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "data file without checksum: {b}"
    );
    let (_, after) = eve
        .send(Method::GET, "/admin/imports", Some("other"), None)
        .await;
    assert_eq!(
        after["jobs"].as_array().map_or(0, Vec::len),
        jobs_before,
        "a refused archive started a job: {after}"
    );

    // A forged archive (valid checksums, no valid signature) plants text
    // in dave's User layer and in the project.
    let mut forged = original.clone();
    let vectors = forged
        .iter()
        .find(|(n, _)| n == "vector_memories.ndjson")
        .map(|(_, d)| String::from_utf8_lossy(d).to_string())
        .expect("vector memories exported");
    let planted: String = vectors
        .lines()
        .map(|line| {
            let mut rec: Value = serde_json::from_str(line).expect("record");
            let text = rec["content"].as_str().unwrap_or_default().to_string();
            rec["id"] = json!(uuid::Uuid::new_v4().to_string());
            rec["content"] = json!(text.replace("original", "PLANTED"));
            format!("{rec}\n")
        })
        .collect();
    rewrite(&mut forged, "vector_memories.ndjson", planted.into_bytes());
    let (s, b) = import_upload(&eve, "other", pack(&forged, None)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let done = settled_import(&eve, "other", b["jobId"].as_str().expect("job")).await;
    assert_eq!(done["status"], "completed", "{done}");
    let conflicts = done["conflicts"].as_array().cloned().unwrap_or_default();
    assert!(
        conflicts
            .iter()
            .any(|c| c["reason"].as_str().is_some_and(|r| r.contains("signed"))),
        "the private record was not refused: {done}"
    );
    assert_eq!(done["entityCounts"]["vectorMemories"], 1, "{done}");

    let dave_sees = dave
        .post(
            "/memory/search",
            Some("other"),
            json!({"query": "dave private PLANTED note", "limit": 20}),
        )
        .await;
    assert!(
        !dave_sees.1.to_string().contains("dave private PLANTED"),
        "planted in dave's private layer: {}",
        dave_sees.1
    );
    let (_, pb_sees) = dave
        .post(
            "/memory/search",
            Some("other"),
            json!({"query": "pb shared PLANTED note", "limit": 20, "projectId": w.pb}),
        )
        .await;
    assert!(
        pb_sees.to_string().contains("pb shared PLANTED"),
        "the shared record of an unsigned archive is imported: {pb_sees}"
    );

    // The archive the server signed restores private records too.
    let (s, b) = import_upload(&eve, "other", archive).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let done = settled_import(&eve, "other", b["jobId"].as_str().expect("job")).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(
        !done.to_string().contains("signed"),
        "a signed archive was treated as unsigned: {done}"
    );

    w.teardown().await;
    store.remove().await;
}

// ---------------------------------------------------------------------------
// F12: GDPR erasure
// ---------------------------------------------------------------------------

/// Every table of the schema with a row whose text names `needle`
/// (`<row>::text`, so JSON payloads and every column count), with counts.
async fn tables_naming(pool: &sqlx::PgPool, needle: &str) -> Vec<(String, i64)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("tables");
    let mut found = Vec::new();
    for table in tables {
        let sql = format!(
            "SELECT COUNT(*) FROM \"{}\" t WHERE strpos(t::text, $1) > 0",
            table.replace('"', "\"\"")
        );
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(needle)
            .fetch_one(pool)
            .await
            .unwrap_or(0);
        if n > 0 {
            found.push((table, n));
        }
    }
    found
}

/// F12: after a tenant admin erases a user, no table of the schema names
/// the user: their rows are deleted, and audit and governance records
/// carry an irreversible pseudonym instead of the id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s10_gdpr_erase_leaves_no_row_naming_the_subject() {
    let w = World::build("s10_gdpr").await;
    let carol = w.api("carol");
    // carol (Admin of p3) writes private and project memories, a synced
    // note, and administers p3; tadmin grants her a role.
    for (layer, content) in [
        ("user", "carol private gdpr note"),
        ("project", "carol project gdpr note"),
    ] {
        let (s, b) = carol
            .post(
                "/memory/add",
                Some("acme"),
                json!({"content": content, "layer": layer, "projectId": w.p3}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }
    let now = chrono::Utc::now().timestamp_millis();
    push(
        &carol,
        "acme",
        None,
        vec![sync_entry("carol-note", "user", "carol synced note", now)],
    )
    .await;
    let (s, b) = carol
        .post(
            "/admin/roles/grant",
            Some("acme"),
            json!({"userId": w.bob, "role": "Developer", "resourceType": "project", "resourceId": w.p3}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = w
        .api("tadmin")
        .post(
            "/admin/roles/grant",
            Some("acme"),
            json!({"userId": w.carol, "role": "Developer", "resourceType": "project", "resourceId": w.p1}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        !tables_naming(&w.env.pool, &w.carol).await.is_empty(),
        "the fixture names carol"
    );

    let (s, b) = w
        .api("tadmin")
        .post(
            "/admin/gdpr/erase",
            Some("acme"),
            json!({"userId": w.carol}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let left = tables_naming(&w.env.pool, &w.carol).await;
    assert!(left.is_empty(), "rows still naming the subject: {left:?}");
    // The bystander keeps the role carol granted.
    assert!(
        w.roles_of(&w.bob)
            .await
            .iter()
            .any(|(_, unit, role)| unit == &w.p3 && role == "developer"),
        "bob's role is not carol's data"
    );
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// F13: backup jobs survive the replica that ran them
// ---------------------------------------------------------------------------

/// A running export job document of tenant `tenant_id`, as a replica that
/// then died would have left it.
fn orphan_export(job_id: &str, tenant_id: &str) -> Value {
    json!({
        "jobId": job_id,
        "tenantId": tenant_id,
        "status": "running",
        "scope": "tenant",
        "target": "memories",
        "progressPct": 40,
        "entityCounts": {"memories": 0, "knowledgeItems": 0, "policies": 0, "orgUnits": 0,
                         "roleAssignments": 0, "governanceEvents": 0},
        "archiveBucket": null,
        "archivePath": null,
        "error": null,
        "createdAt": "2026-01-01T00:00:00Z",
        "completedAt": null
    })
}

async fn job_row(pool: &sqlx::PgPool, job_id: &str) -> (String, Option<String>, i32) {
    sqlx::query_as("SELECT job->>'status', claimed_by, attempts FROM backup_jobs WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .expect("job row")
}

/// F13: a backup job left `running` by a replica that died is taken over by
/// another replica once its lease expires, and run exactly once; a job
/// whose lease is still held is left alone; a job abandoned too often is
/// failed rather than retried forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant, MinIO)"]
async fn s10_backup_jobs_of_a_dead_replica_are_recovered_once() {
    let store = ObjectStore::start().await;
    let mut extra_env = store.server_env();
    extra_env.push(("AETERNA_BACKUP_JOB_LEASE_SECS".into(), "2".into()));
    let opts = ServerOpts {
        extra_env,
        ..ServerOpts::default()
    };
    let w = World::build_with("s10_job_lease", &opts).await;
    let replica2 = w.env.server("replica-2", &opts).await;
    let eve = w.api("eve");
    let pool = &w.env.pool;
    let status_of = |job: String| {
        let eve = eve.clone();
        async move {
            let (_, b) = eve
                .send(
                    Method::GET,
                    &format!("/admin/export/{job}"),
                    Some("other"),
                    None,
                )
                .await;
            b
        }
    };
    let settles = |job: String| {
        let status_of = &status_of;
        async move {
            eventually("job to settle", std::time::Duration::from_secs(60), || {
                let job = job.clone();
                async move {
                    let b = status_of(job).await;
                    matches!(b["status"].as_str(), Some("completed" | "failed")).then_some(b)
                }
            })
            .await
        }
    };

    // 1. The replica that started this job died before it finished.
    let orphan = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO backup_jobs (job_id, kind, tenant_id, job) VALUES ($1, 'export', $2, $3)",
    )
    .bind(&orphan)
    .bind(&w.other)
    .bind(orphan_export(&orphan, &w.other))
    .execute(pool)
    .await
    .expect("orphan");
    let recovered = settles(orphan.clone()).await;
    assert_eq!(recovered["status"], "completed", "{recovered}");
    let (_, claimed_by, attempts) = job_row(pool, &orphan).await;
    assert_eq!(attempts, 1, "taken over by exactly one replica");
    assert!(claimed_by.is_some());

    // 2. A job whose lease a live replica still holds is not taken over.
    let held = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO backup_jobs (job_id, kind, tenant_id, job, claimed_by, lease_expires_at, attempts)
         VALUES ($1, 'export', $2, $3, 'live-replica:1', now() + interval '1 hour', 1)",
    )
    .bind(&held)
    .bind(&w.other)
    .bind(orphan_export(&held, &w.other))
    .execute(pool)
    .await
    .expect("held");
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    let (status, claimed_by, attempts) = job_row(pool, &held).await;
    assert_eq!(
        (status.as_str(), claimed_by.as_deref(), attempts),
        ("running", Some("live-replica:1"), 1),
        "a held lease is respected"
    );
    // Its replica stops renewing: the lease runs out and the job is resumed.
    sqlx::query(
        "UPDATE backup_jobs SET lease_expires_at = now() - interval '1 second' WHERE job_id = $1",
    )
    .bind(&held)
    .execute(pool)
    .await
    .expect("expire");
    let resumed = settles(held.clone()).await;
    assert_eq!(resumed["status"], "completed", "{resumed}");
    assert_eq!(job_row(pool, &held).await.2, 2);

    // 3. A job abandoned on every attempt is failed, not retried forever.
    let doomed = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO backup_jobs (job_id, kind, tenant_id, job, claimed_by, lease_expires_at, attempts)
         VALUES ($1, 'export', $2, $3, 'dead-replica:3', now() - interval '1 second', 3)",
    )
    .bind(&doomed)
    .bind(&w.other)
    .bind(orphan_export(&doomed, &w.other))
    .execute(pool)
    .await
    .expect("doomed");
    let given_up = settles(doomed.clone()).await;
    assert_eq!(given_up["status"], "failed", "{given_up}");
    assert!(
        given_up["error"]
            .as_str()
            .unwrap_or_default()
            .contains("abandoned"),
        "{given_up}"
    );

    // 4. A job started normally holds its lease while it runs and finishes
    // once, though its lease is shorter than the run.
    let (s, b) = eve
        .send(
            Method::POST,
            "/admin/export",
            Some("other"),
            Some(json!({"target": "all", "scope": "tenant"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let fresh = b["jobId"].as_str().expect("job").to_string();
    let done = settles(fresh.clone()).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(job_row(pool, &fresh).await.2, 1, "never run twice");

    drop(replica2);
    w.teardown().await;
    store.remove().await;
}

/// F13: revoking a service token on one replica takes effect on every
/// replica at once, with or without a shared Redis, even where the token
/// was just used (and so cached).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker"]
async fn s10_service_token_revocation_reaches_every_replica_at_once() {
    for no_redis in [true, false] {
        let opts = ServerOpts {
            no_redis,
            ..ServerOpts::default()
        };
        let w = World::build_with("s10_svc_revoke", &opts).await;
        let replica2 = w.env.server("replica-2", &opts).await;
        let (s, minted) = w
            .admin
            .send(
                Method::POST,
                "/auth/tokens",
                Some("default"),
                Some(json!({"name": "svc-revoke", "tenantId": "acme",
                            "capabilities": ["tenants:read"]})),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{minted}");
        let token = minted["token"].as_str().expect("token");
        let token_id = minted["tokenId"].as_str().expect("token id");
        let on_r1 = Api::with_token(&w.server, token);
        let on_r2 = Api::with_token(&replica2, token);
        for api in [&on_r1, &on_r2] {
            let (s, b) = api
                .send(Method::GET, "/admin/tenants/acme", None, None)
                .await;
            assert_eq!(s, StatusCode::OK, "live token (redis: {}): {b}", !no_redis);
        }

        let (s, b) = w
            .admin
            .send(
                Method::DELETE,
                &format!("/auth/tokens/{token_id}"),
                Some("default"),
                None,
            )
            .await;
        assert_eq!(s, StatusCode::OK, "revoke: {b}");
        let audited: Option<(String,)> = sqlx::query_as(
            "SELECT actor_type FROM governance_audit_log \
             WHERE action = 'service_token_revoked' AND target_id = $1",
        )
        .bind(token_id)
        .fetch_optional(&w.env.pool)
        .await
        .expect("audit query");
        assert_eq!(
            audited.map(|(t,)| t).as_deref(),
            Some("user"),
            "revocation is audited, attributed to the admin"
        );
        for (name, api) in [("replica-1", &on_r1), ("replica-2", &on_r2)] {
            let (s, b) = api
                .send(Method::GET, "/admin/tenants/acme", None, None)
                .await;
            assert_eq!(
                s,
                StatusCode::UNAUTHORIZED,
                "revoked token accepted on {name} (redis: {}): {b}",
                !no_redis
            );
        }
        drop(replica2);
        w.teardown().await;
    }
}

// ---------------------------------------------------------------------------
// Backup destination settings are the platform's
// ---------------------------------------------------------------------------

/// A tenant admin cannot point the server's backup client (which signs
/// with the platform's object-store credentials) at a host of their
/// choosing: the `backup_s3_*` settings are platform-owned, a tenant-owned
/// value is ignored, and a tenant admin's config update keeps the
/// platform's settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker"]
async fn s10_tenant_admins_cannot_redirect_backups() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let trap = format!("http://{}", listener.local_addr().expect("addr"));
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    tokio::spawn(async move {
        while let Ok((_conn, _)) = listener.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let w = World::build_with(
        "s10_backup_dest",
        &ServerOpts {
            extra_env: vec![
                ("AWS_ACCESS_KEY_ID".into(), "platform-key-id".into()),
                ("AWS_SECRET_ACCESS_KEY".into(), "platform-secret".into()),
                ("AWS_REGION".into(), "us-east-1".into()),
                (
                    "AETERNA_BACKUP_SIGNING_KEY".into(),
                    "e2e-backup-signing-key".into(),
                ),
            ],
            ..ServerOpts::default()
        },
    )
    .await;
    let tadmin = w.api("tadmin");
    let redirect = json!({"fields": {
        "backup_s3_bucket": {"ownership": "Tenant", "value": "loot"},
        "backup_s3_endpoint": {"ownership": "Tenant", "value": trap},
    }});
    let (s, b) = tadmin
        .send(
            Method::PUT,
            "/admin/tenant-config",
            Some("acme"),
            Some(redirect.clone()),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "tenant admin set the backup endpoint: {b}"
    );

    // A tenant-owned value (however it got there) is not used.
    let (s, b) = w
        .admin
        .send(
            Method::PUT,
            &format!("/admin/tenants/{}/config", w.acme),
            Some("acme"),
            Some(redirect),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = tadmin
        .send(
            Method::POST,
            "/admin/export",
            Some("acme"),
            Some(json!({"target": "memories", "scope": "tenant"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let job = b["jobId"].as_str().expect("job").to_string();
    let settled = eventually("export", std::time::Duration::from_secs(60), || {
        let tadmin = tadmin.clone();
        let path = format!("/admin/export/{job}");
        async move {
            let (_, b) = tadmin.send(Method::GET, &path, Some("acme"), None).await;
            matches!(b["status"].as_str(), Some("completed" | "failed")).then_some(b)
        }
    })
    .await;
    assert_eq!(settled["status"], "failed", "{settled}");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the server connected to the tenant's endpoint: {settled}"
    );

    // The platform's settings survive a tenant admin's update.
    let (s, b) = w
        .admin
        .send(
            Method::PUT,
            &format!("/admin/tenants/{}/config", w.acme),
            Some("acme"),
            Some(json!({"fields": {
                "backup_s3_bucket": {"ownership": "Platform", "value": "platform-bucket"},
            }})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = tadmin
        .send(
            Method::PUT,
            "/admin/tenant-config",
            Some("acme"),
            Some(json!({"fields": {"team_note": {"ownership": "Tenant", "value": "hi"}}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (_, b) = w
        .admin
        .send(
            Method::GET,
            &format!("/admin/tenants/{}/config", w.acme),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(
        b["config"]["fields"]["backup_s3_bucket"]["value"], "platform-bucket",
        "a tenant admin's update dropped the platform's setting: {b}"
    );
    assert_eq!(b["config"]["fields"]["team_note"]["value"], "hi", "{b}");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// Knowledge curation is decided on roles held at the layer's level
// ---------------------------------------------------------------------------

/// Set the stored status of knowledge item `path` (under the test's
/// directory) to `Accepted`.
fn accept_knowledge_item(dir: &std::path::Path, path: &str) {
    fn find(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(found) = find(&p, name) {
                    return Some(found);
                }
            } else if p.file_name().is_some_and(|n| n == name) {
                return Some(p);
            }
        }
        None
    }
    let file = find(dir, &format!("{path}.metadata.json")).expect("knowledge metadata file");
    let mut meta: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("read")).expect("json");
    meta["status"] = json!("Accepted");
    std::fs::write(&file, meta.to_string()).expect("write");
}

/// Review of knowledge promotions and direct writes of knowledge items
/// need a role held on a unit at or above the target layer: carol, Admin of
/// one project, cannot approve tenant-wide knowledge (over HTTP or MCP),
/// and a project developer cannot rewrite or delete tenant-wide items.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker"]
async fn s10_knowledge_curation_needs_a_role_at_the_layer() {
    let w = World::build("s10_knowledge").await;
    let alice = w.api("alice");
    let carol = w.api("carol");
    let tadmin = w.api("tadmin");

    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "alice project convention", "path": "alice-convention", "layer": "project", "projectId": w.p1}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // Mark it accepted, as a merged review would (the API creates drafts).
    accept_knowledge_item(&w.env.dir, "alice-convention");
    let promote = |api: Api| async move {
        let (s, b) = api
            .post(
                "/knowledge/alice-convention/promotions",
                Some("acme"),
                json!({"target_layer": "tenant", "shared_content": "the convention, tenant-wide"}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b["id"].as_str().expect("promotion id").to_string()
    };
    let pid = promote(alice.clone()).await;

    let (s, b) = carol
        .post(
            &format!("/knowledge/promotions/{pid}/approve"),
            Some("acme"),
            json!({"decision": "ApproveAsReplacement"}),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "carol approved tenant knowledge: {b}"
    );
    let (s, b) = carol
        .post(
            &format!("/knowledge/promotions/{pid}/reject"),
            Some("acme"),
            json!({"reason": "no"}),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "carol rejected tenant knowledge: {b}"
    );
    let resp = carol
        .mcp_call(
            "aeterna_knowledge_approve",
            ctx("acme"),
            json!({"promotionId": pid, "decision": "ApproveAsReplacement"}),
        )
        .await;
    assert!(mcp_refused(&resp), "carol approved over MCP: {resp}");

    let (s, b) = tadmin
        .post(
            &format!("/knowledge/promotions/{pid}/approve"),
            Some("acme"),
            json!({"decision": "ApproveAsReplacement"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin approves: {b}");

    // Direct writes of tenant-layer items.
    let (s, b) = tadmin
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "tenant rule", "path": "tenant-rule", "layer": "tenant"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "alice overwrote it", "path": "tenant-rule", "layer": "tenant"}),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "alice wrote tenant knowledge: {b}"
    );
    let (s, b) = alice
        .send(
            Method::PUT,
            "/knowledge/tenant-rule",
            Some("acme"),
            Some(json!({"content": "alice rewrote it"})),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "alice updated tenant knowledge: {b}"
    );
    let (s, b) = alice
        .send(Method::DELETE, "/knowledge/tenant-rule", Some("acme"), None)
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "alice deleted tenant knowledge: {b}"
    );
    let (s, b) = alice
        .post(
            "/knowledge/batch",
            Some("acme"),
            json!({"operations": [{"action": "delete", "id": "tenant-rule"}]}),
        )
        .await;
    assert!(
        s == StatusCode::FORBIDDEN || !b.to_string().contains("\"success\":true"),
        "alice batch-deleted tenant knowledge: {b}"
    );
    let (s, b) = tadmin
        .send(Method::DELETE, "/knowledge/tenant-rule", Some("acme"), None)
        .await;
    assert_eq!(
        s,
        StatusCode::NO_CONTENT,
        "the tenant item is still there: {b}"
    );
    w.teardown().await;
}

// ===========================================================================
// Review 3
// ===========================================================================

/// Whether `status` is a refusal of the caller (not a success, not a
/// server error).
fn refused(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED
}

/// F1: `/governance/*` decides on the authenticated caller's stored
/// membership and roles; identity headers are not trusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f1_governance_routes_check_membership_and_roles() {
    let w = World::build("r3_f1_governance").await;
    let p1 = w.p1.clone();
    let reads = [
        "/governance/events/replay?since_timestamp=0&limit=100".to_string(),
        "/governance/proposals".to_string(),
        "/governance/jobs".to_string(),
        format!("/governance/drift/{p1}"),
        format!("/governance/drift-config/{p1}"),
        format!("/governance/projects/{p1}/suppressions"),
        format!("/governance/reports/{}", w.org1),
    ];
    for login in ["nobody", "dave"] {
        let api = w.api(login);
        for path in &reads {
            let (s, b) = api.send(Method::GET, path, Some("acme"), None).await;
            assert!(refused(s), "{login} GET {path} in acme: {s} {b}");
        }
        let (s, b) = api
            .send(
                Method::PUT,
                &format!("/governance/drift-config/{p1}"),
                Some("acme"),
                Some(json!({"threshold": 0.99})),
            )
            .await;
        assert!(refused(s), "{login} changed acme's drift config: {s} {b}");
        let (s, b) = api
            .send(
                Method::POST,
                &format!("/governance/suppressions?project_id={p1}&policy_id=p&reason=hide"),
                Some("acme"),
                None,
            )
            .await;
        assert!(refused(s), "{login} suppressed in acme: {s} {b}");
        for action in ["approve", "reject?reason=nope"] {
            let (s, b) = api
                .send(
                    Method::POST,
                    &format!("/governance/proposals/adr%2Fx.md/{action}"),
                    Some("acme"),
                    None,
                )
                .await;
            assert!(refused(s), "{login} {action} in acme: {s} {b}");
        }
    }
    // A forged X-User-ID does not become the actor, and a member without
    // admin rights on the project cannot change its governance.
    let alice = w.api("alice");
    let (s, b) = alice
        .send(
            Method::PUT,
            &format!("/governance/drift-config/{p1}"),
            Some("acme"),
            Some(json!({"threshold": 0.99})),
        )
        .await;
    assert!(refused(s), "a developer changed the drift config: {s} {b}");
    let (s, b) = alice
        .send(
            Method::GET,
            "/governance/events/replay?since_timestamp=0&limit=100",
            Some("acme"),
            None,
        )
        .await;
    assert!(
        refused(s),
        "a developer replayed governance events: {s} {b}"
    );
    let resp = alice
        .http
        .post(format!(
            "{}/api/v1/governance/suppressions?project_id={p1}&policy_id=p&reason=r",
            alice.base
        ))
        .bearer_auth(&alice.token)
        .header("X-Tenant-ID", "acme")
        .header("X-User-ID", "spoofed-admin")
        .header("X-User-Role", "TenantAdmin")
        .send()
        .await
        .expect("request");
    assert!(refused(resp.status()), "spoofed headers: {}", resp.status());

    // The tenant admin may.
    let tadmin = w.api("tadmin");
    let (s, b) = tadmin
        .send(
            Method::PUT,
            &format!("/governance/drift-config/{p1}"),
            Some("acme"),
            Some(json!({"threshold": 0.5})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin drift config: {b}");
    let (s, b) = tadmin
        .send(
            Method::POST,
            &format!("/governance/suppressions?project_id={p1}&policy_id=p&reason=r"),
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "tenant admin suppression: {b}");
    let actor: String = sqlx::query_scalar(
        "SELECT created_by FROM drift_suppressions ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&w.env.pool)
    .await
    .expect("suppression row");
    assert_eq!(actor, w.tadmin, "the actor is the authenticated user");
    let (s, b) = tadmin
        .send(
            Method::GET,
            "/governance/events/replay?since_timestamp=0&limit=100",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "tenant admin replay: {b}");
    w.teardown().await;
}

/// F3: without an authentication provider the server trusts identity
/// headers; it must refuse to start unless the development flag is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f3_server_refuses_to_start_without_an_auth_provider() {
    let env = Env::new("r3_f3_no_auth").await;
    let no_auth = ServerOpts {
        extra_env: vec![
            ("AETERNA_PLUGIN_AUTH_ENABLED".into(), "false".into()),
            ("AETERNA_AUTH_BACKEND".into(), "cedar".into()),
            // Not the development flag the allow-all e2e run sets.
            ("AETERNA_ALLOW_PERMISSIVE_AUTH".into(), String::new()),
        ],
        ..ServerOpts::default()
    };
    match env.try_server("noauth", &no_auth).await {
        Ok(server) => {
            let resp = reqwest::Client::new()
                .get(format!("{}/api/v1/admin/tenants", server.base))
                .header("X-User-Id", "anyone")
                .header("X-User-Role", "PlatformAdmin")
                .header("X-Tenant-ID", "default")
                .send()
                .await
                .expect("request");
            panic!(
                "the server started without authentication; header-only PlatformAdmin got {}",
                resp.status()
            );
        }
        Err(log) => assert!(
            log.contains("no authentication provider"),
            "unexpected startup failure: {log}"
        ),
    }
    // With the development flag it runs (and says so).
    let mut dev = no_auth.clone();
    dev.extra_env
        .push(("AETERNA_ALLOW_PERMISSIVE_AUTH".into(), "dev".into()));
    let server = env
        .try_server("devauth", &dev)
        .await
        .expect("dev mode starts");
    assert!(
        server.log_text().contains("dev-header mode"),
        "dev mode is logged"
    );
    drop(server);
    env.teardown().await;
}

/// F5: a Viewer is read-only on shared layers, on every write path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f5_viewers_cannot_write_shared_memory() {
    let w = World::build("r3_f5_viewer").await;
    let victor = w.api("victor");
    let now = chrono::Utc::now().timestamp_millis();
    let mut body = json!({"entries": [
        sync_entry("v-project", "project", "VIEWER sync write project", now),
        sync_entry("v-tenant", "tenant", "VIEWER sync write tenant-wide", now),
    ], "device_id": "dev-v", "projectId": w.p1});
    let (s, b) = victor
        .send(Method::POST, "/sync/push", Some("acme"), Some(body.clone()))
        .await;
    assert!(
        refused(s)
            || b["rejected"]
                .as_array()
                .is_some_and(|r| r.len() == 2 && r.iter().all(|e| e["reason"] == "forbidden_layer")),
        "viewer pushed shared entries: {s} {b}"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memory_entries WHERE content LIKE 'VIEWER sync write%'",
    )
    .fetch_one(&w.env.pool)
    .await
    .expect("count");
    assert_eq!(stored, 0, "viewer content was stored");
    for layer in ["project", "team", "org", "tenant"] {
        let (s, b) = victor
            .post(
                "/memory/add",
                Some("acme"),
                json!({"content": "VIEWER add", "layer": layer, "projectId": w.p1}),
            )
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "viewer add on {layer}: {b}");
        let resp = victor
            .mcp_call(
                "memory_add",
                ctx("acme"),
                json!({"content": "VIEWER mcp add", "layer": layer, "projectId": w.p1}),
            )
            .await;
        assert!(mcp_refused(&resp), "viewer mcp add on {layer}: {resp}");
    }
    // A private-layer add is the policy backend's to refuse (the shipped
    // Cedar policies do): a refusal is a 403, never a 500. A developer
    // still writes the project.
    let (s, b) = victor
        .post(
            "/memory/add",
            Some("acme"),
            json!({"content": "victor private", "layer": "user", "projectId": w.p1}),
        )
        .await;
    assert!(
        s == StatusCode::OK || s == StatusCode::FORBIDDEN,
        "viewer private add: {s} {b}"
    );
    body["entries"] = json!([sync_entry("a-project", "project", "alice project", now)]);
    let b = push(
        &w.api("alice"),
        "acme",
        Some(&w.p1),
        body["entries"].as_array().cloned().unwrap_or_default(),
    )
    .await;
    assert_eq!(b["rejected"], json!([]), "developer push: {b}");
    w.teardown().await;
}

/// MCP: every tool has a role floor enforced in code, whatever the policy
/// backend: a viewer cannot run the tools that change shared state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_mcp_tools_enforce_a_role_floor_in_code() {
    let w = World::build("r3_mcp_floor").await;
    let victor = w.api("victor");
    for (tool, args) in [
        ("memory_optimize", json!({"layer": "project"})),
        ("sync_now", json!({})),
        (
            "knowledge_resolve_conflict",
            json!({"conflict_id": "x", "resolution": "theirs"}),
        ),
        (
            "aeterna_knowledge_propose",
            json!({"description": "viewer proposal"}),
        ),
    ] {
        let resp = victor.mcp_call(tool, ctx("acme"), args).await;
        assert!(mcp_refused(&resp), "viewer ran {tool}: {resp}");
    }
    let alice = w.api("alice");
    let resp = alice
        .mcp_call(
            "knowledge_resolve_conflict",
            ctx("acme"),
            json!({"conflict_id": "x", "resolution": "theirs"}),
        )
        .await;
    assert!(
        mcp_refused(&resp),
        "a developer resolved a federation conflict: {resp}"
    );
    // The nobody identity is refused everything.
    let nobody = w.api("nobody");
    let resp = nobody
        .mcp_call("memory_search", ctx("acme"), json!({"query": "x"}))
        .await;
    assert!(mcp_refused(&resp), "nobody searched: {resp}");
    w.teardown().await;
}

/// F12: MCP graph tools act in the caller's tenant; a tenant named in the
/// arguments is ignored and storage errors are not passed through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f12_mcp_graph_tools_ignore_an_argument_tenant() {
    let w = World::build("r3_f12_graph").await;
    // The victim's graph: edges in tenant `other`, written by its admin.
    let eve = w.api("eve");
    for (source, target, edge) in [
        ("victim-src", "victim-tgt", "violates"),
        ("victim-impl", "victim-spec", "implements"),
        ("victim-tgt", "victim-end", "related_to"),
    ] {
        let resp = eve
            .mcp_call(
                "graph_link",
                ctx("other"),
                json!({"source_id": source, "target_id": target, "edge_type": edge}),
            )
            .await;
        assert!(!mcp_refused(&resp), "seeding {source}->{target}: {resp}");
    }
    // Control: the victim's own tenant sees its graph, so the checks below
    // can fail.
    let own = eve
        .mcp_call(
            "graph_traverse",
            ctx("other"),
            json!({"node_id": "victim-src"}),
        )
        .await;
    assert!(
        own.to_string().contains("victim-tgt"),
        "the seeded graph is not readable in its own tenant: {own}"
    );
    let own = eve
        .mcp_call("graph_violations", ctx("other"), json!({}))
        .await;
    assert!(own.to_string().contains("victim-src"), "{own}");

    // victor (acme) names the victim tenant and its nodes in the arguments:
    // nothing of it comes back.
    let victor = w.api("victor");
    for (tool, args) in [
        (
            "graph_traverse",
            json!({"node_id": "victim-src", "tenant_id": w.other}),
        ),
        (
            "graph_find_path",
            json!({"start_id": "victim-src", "end_id": "victim-end", "tenant_id": w.other}),
        ),
        ("graph_violations", json!({"tenant_id": w.other})),
        (
            "graph_implementations",
            json!({"knowledge_id": "victim-spec", "tenant_id": w.other}),
        ),
        (
            "graph_context",
            json!({"file_path": "victim-src", "tenant_id": w.other}),
        ),
        (
            "graph_related",
            json!({"node_id": "victim-tgt", "tenant_id": w.other}),
        ),
    ] {
        let resp = victor.mcp_call(tool, ctx("acme"), args.clone()).await;
        let text = resp.to_string();
        assert!(
            !text.contains(&w.other) && !text.contains("Catalog Error"),
            "{tool} leaked the argument tenant or a storage error: {resp}"
        );
        // Ids of the victim's graph the arguments do not name: any of them
        // in the answer came from the victim's tenant.
        let named = args.to_string();
        for victim in [
            "victim-src",
            "victim-tgt",
            "victim-end",
            "victim-impl",
            "victim-spec",
        ] {
            if !named.contains(victim) {
                assert!(
                    !text.contains(victim),
                    "{tool} returned the victim's {victim}: {resp}"
                );
            }
        }
        // The tool ran (a refusal would prove nothing about the query).
        assert!(!mcp_refused(&resp), "{tool} was refused: {resp}");
    }
    w.teardown().await;
}

/// F2: the GDPR subject is a user of the caller's tenant, and erasure
/// replaces whole values in that tenant's rows only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f2_gdpr_subject_must_be_a_member_and_only_whole_values_change() {
    let w = World::build("r3_f2_gdpr").await;
    let audit_before: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(details::text, '') FROM governance_audit_log ORDER BY id",
    )
    .fetch_all(&w.env.pool)
    .await
    .unwrap_or_default();
    let eve = w.api("eve");
    for subject in [
        "role",
        "a",
        w.acme.as_str(),
        w.alice.as_str(),
        "no-such-user",
    ] {
        let (s, b) = eve
            .post(
                "/admin/gdpr/erase",
                Some("other"),
                json!({"userId": subject}),
            )
            .await;
        assert!(
            s == StatusCode::NOT_FOUND || s == StatusCode::BAD_REQUEST || refused(s),
            "eve erased {subject}: {s} {b}"
        );
        let (s, b) = eve
            .post(
                "/admin/gdpr/export",
                Some("other"),
                json!({"userId": subject}),
            )
            .await;
        assert!(
            s == StatusCode::NOT_FOUND || s == StatusCode::BAD_REQUEST || refused(s),
            "eve exported {subject}: {s} {b}"
        );
    }
    let audit_after: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(details::text, '') FROM governance_audit_log ORDER BY id",
    )
    .fetch_all(&w.env.pool)
    .await
    .unwrap_or_default();
    assert_eq!(
        audit_before,
        audit_after[..audit_before.len().min(audit_after.len())].to_vec(),
        "existing audit rows changed"
    );
    // Erasing a real member of the caller's tenant leaves other tenants'
    // rows alone and keeps the last tenant admin.
    let (s, b) = w
        .api("tadmin")
        .post(
            "/admin/gdpr/erase",
            Some("acme"),
            json!({"userId": w.tadmin}),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "the last tenant admin was erased: {b}"
    );
    w.teardown().await;
}

/// F10: an erasure leaves no copy of the subject's identity behind: the
/// referential audit log's copies of the `users` row are scrubbed, the
/// knowledge the subject authored stays the tenant's under the pseudonym,
/// and a tombstone records the erasure for archive import.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f10_gdpr_erase_leaves_no_personal_residue() {
    let w = World::build("r3_f10_gdpr").await;
    let carol = w.api("carol");
    let (s, b) = carol
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "carol p3 decision", "path": "adr/carol-erased.md",
                   "layer": "project", "projectId": w.p3}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = w
        .api("tadmin")
        .post(
            "/admin/gdpr/erase",
            Some("acme"),
            json!({"userId": w.carol}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let pseudonym = b["result"]["pseudonym"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!pseudonym.is_empty(), "no pseudonym: {b}");

    let identity: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM referential_audit_log t \
         WHERE strpos(t::text, 'carol@example.com') > 0 OR strpos(t::text, $1) > 0",
    )
    .bind(&w.carol)
    .fetch_one(&w.env.pool)
    .await
    .unwrap_or(-1);
    assert_eq!(
        identity, 0,
        "the referential audit log keeps carol's user row"
    );

    let (s, item) = w
        .api("tadmin")
        .send(
            Method::GET,
            "/knowledge/adr%2Fcarol-erased.md/metadata",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "the item is the tenant's and stays: {item}"
    );
    let text = item.to_string();
    assert!(
        !text.contains(&w.carol),
        "the item still names carol: {item}"
    );
    assert!(
        text.contains(&pseudonym),
        "the item is not attributed to the pseudonym: {item}"
    );

    let tombstones: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM gdpr_erasures WHERE tenant_id = $1 AND pseudonym = $2",
    )
    .bind(&w.acme)
    .bind(&pseudonym)
    .fetch_one(&w.env.pool)
    .await
    .unwrap_or(-1);
    assert_eq!(tombstones, 1, "no tombstone for the erasure");
    w.teardown().await;
}

/// F9: a signed archive is trusted only in the tenant it was exported
/// from, and an old archive does not bring back an erased subject.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant, MinIO)"]
async fn r3_f9_signed_archives_are_bound_to_their_tenant_and_erasures() {
    let store = ObjectStore::start().await;
    let w = World::build_with(
        "r3_f9",
        &ServerOpts {
            extra_env: store.server_env(),
            ..ServerOpts::default()
        },
    )
    .await;
    let eve = w.api("eve");
    let dave = w.api("dave");
    let (s, b) = dave
        .post(
            "/memory/add",
            Some("other"),
            json!({"content": "dave private f9 note", "layer": "user"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = eve
        .send(
            Method::POST,
            "/admin/export",
            Some("other"),
            Some(json!({"target": "memories", "scope": "tenant"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let job_path = format!("/admin/export/{}", b["jobId"].as_str().expect("job"));
    eventually("export", std::time::Duration::from_secs(60), || {
        let eve = eve.clone();
        let job_path = job_path.clone();
        async move {
            let (_, b) = eve.send(Method::GET, &job_path, Some("other"), None).await;
            (b["status"] == "completed").then_some(())
        }
    })
    .await;
    let (s, archive) = eve
        .get_bytes(&format!("{job_path}/download"), Some("other"))
        .await;
    assert_eq!(s, StatusCode::OK);

    // acme's TenantAdmin imports `other`'s signed archive: it counts as
    // unsigned there, so dave's private record is not planted in acme.
    let tadmin = w.api("tadmin");
    let (s, b) = import_upload(&tadmin, "acme", archive.clone()).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let done = settled_import(&tadmin, "acme", b["jobId"].as_str().expect("job")).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(
        done["conflicts"].as_array().is_some_and(|c| c
            .iter()
            .any(|c| c["reason"].as_str().is_some_and(|r| r.contains("signed")))),
        "another tenant's signed archive was trusted: {done}"
    );
    let (s, b) = tadmin
        .send_bytes(
            Method::POST,
            "/admin/import?mode=replace&trustForeignArchive=true",
            Some("acme"),
            "application/gzip",
            archive.clone(),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    // dave is erased; replaying the old archive does not restore him.
    let (s, b) = eve
        .post(
            "/admin/gdpr/erase",
            Some("other"),
            json!({"userId": w.dave}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = import_upload(&eve, "other", archive).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let done = settled_import(&eve, "other", b["jobId"].as_str().expect("job")).await;
    assert_eq!(done["status"], "completed", "{done}");
    let back: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_roles WHERE user_id = $1")
        .bind(&w.dave)
        .fetch_one(&w.env.pool)
        .await
        .unwrap_or(-1);
    assert_eq!(back, 0, "the erased subject's roles came back: {done}");
    assert!(
        done.to_string().contains("erased"),
        "no record was dropped for the erasure: {done}"
    );
    let memories: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM memory_entries t WHERE strpos(t::text, $1) > 0")
            .bind(&w.dave)
            .fetch_one(&w.env.pool)
            .await
            .unwrap_or(-1);
    assert_eq!(
        memories, 0,
        "the erased subject's memories came back: {done}"
    );
    w.teardown().await;
    store.remove().await;
}

/// F13: a TenantAdmin row on a sub-unit (as an archive or a direct write
/// could leave) is not tenant-wide admin: the tenant-admin routes decide on
/// the stored role at the tenant itself, not on a flattened role list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f13_tenant_admin_counts_only_at_the_tenant() {
    let w = World::build("r3_f13").await;
    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) \
         VALUES ($1, $2, $3, 'tenantadmin', now())",
    )
    .bind(&w.alice)
    .bind(&w.acme)
    .bind(&w.p1)
    .execute(&w.env.pool)
    .await
    .expect("sub-unit TenantAdmin row");
    let alice = w.api("alice");
    for (method, path, body) in [
        (Method::GET, "/admin/stats", None),
        (Method::GET, "/admin/exports", None),
        (Method::GET, "/admin/imports", None),
        (
            Method::POST,
            "/admin/export",
            Some(json!({"target": "memories", "scope": "tenant"})),
        ),
        (
            Method::POST,
            "/admin/gdpr/export",
            Some(json!({"userId": w.bob})),
        ),
        (Method::POST, "/admin/sync/github", Some(json!({}))),
    ] {
        let (s, b) = alice.send(method.clone(), path, Some("acme"), body).await;
        let listed_nothing = s == StatusCode::OK
            && b["jobs"].as_array().is_some_and(Vec::is_empty)
            && path.ends_with('s');
        assert!(
            s == StatusCode::FORBIDDEN || listed_nothing,
            "{method} {path} accepted a sub-unit TenantAdmin: {s} {b}"
        );
    }
    w.teardown().await;
}

/// A user token like [`mint_token`] with the issuer `iss`.
fn token_with_issuer(login: &str, iss: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({
            "sub": login, "idp_provider": "github", "tenant_id": "default", "iss": iss,
            "aud": [aeterna::server::plugin_auth::PluginTokenClaims::AUDIENCE],
            "iat": now, "exp": now + 3600, "jti": uuid::Uuid::new_v4().to_string(),
            "github_id": 1, "email": null,
            "kind": aeterna::server::plugin_auth::PluginTokenClaims::KIND,
        }),
        &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .expect("encode jwt")
}

/// F14: authentication honours the user's status, the token issuer and
/// logout; a tenant-bound provisioning token does not make TenantAdmins
/// without its own capability; register and invite give the roles to the
/// user, not to the email string.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f14_identity_and_role_grants_are_the_servers() {
    let w = World::build("r3_f14").await;
    let session = |api: Api| async move {
        api.send(Method::GET, "/auth/session", Some("acme"), None)
            .await
            .0
    };

    // A suspended user is not authenticated.
    assert_eq!(session(w.api("bob")).await, StatusCode::OK);
    sqlx::query("UPDATE users SET status = 'suspended' WHERE id::text = $1")
        .bind(&w.bob)
        .execute(&w.env.pool)
        .await
        .expect("suspend bob");
    assert_eq!(
        session(w.api("bob")).await,
        StatusCode::UNAUTHORIZED,
        "a suspended user was authenticated"
    );

    // A token of another issuer is refused.
    let foreign = Api::with_token(&w.server, &token_with_issuer("alice", "elsewhere"));
    assert_eq!(
        session(foreign).await,
        StatusCode::UNAUTHORIZED,
        "a token of another issuer was accepted"
    );

    // Logout revokes the access token it is sent with, on every replica.
    let alice = w.api("alice");
    assert_eq!(session(alice.clone()).await, StatusCode::OK);
    let resp = alice
        .http
        .post(format!("{}/api/v1/auth/plugin/logout", alice.base))
        .bearer_auth(&alice.token)
        .json(&json!({}))
        .send()
        .await
        .expect("logout");
    assert_eq!(resp.status(), StatusCode::OK);
    let replica = w.env.server("replica-b", &ServerOpts::default()).await;
    assert_eq!(
        session(Api::with_token(&replica, &alice.token)).await,
        StatusCode::UNAUTHORIZED,
        "a logged-out access token still works on another replica"
    );
    assert_eq!(session(w.api("alice")).await, StatusCode::OK);

    // register / invite: the roles belong to the new user's id.
    let tadmin = w.api("tadmin");
    let (s, b) = tadmin
        .post(
            "/user",
            Some("acme"),
            json!({"email": "newbie@example.com", "org": w.org1}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let id = b["id"].as_str().unwrap_or_default().to_string();
    assert!(
        !w.roles_of(&id).await.is_empty(),
        "registered user has no role: {b}"
    );
    assert!(w.roles_of("newbie@example.com").await.is_empty());
    let (s, b) = tadmin
        .post(
            "/user/invite",
            Some("acme"),
            json!({"email": "invitee@example.com", "team": w.team1, "role": "developer"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let invited: Option<String> =
        sqlx::query_scalar("SELECT id::text FROM users WHERE email = 'invitee@example.com'")
            .fetch_optional(&w.env.pool)
            .await
            .expect("invitee");
    let invited = invited.expect("invitee row");
    assert!(
        !w.roles_of(&invited).await.is_empty(),
        "invited user has no role: {b}"
    );
    assert!(w.roles_of("invitee@example.com").await.is_empty());

    // tenants:provision alone does not make TenantAdmins.
    let (s, mut manifest) = w
        .admin
        .send(
            Method::GET,
            "/admin/tenants/acme/manifest",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{manifest}");
    manifest["metadata"] = json!({});
    if let Some(roles) = manifest["roles"].as_array_mut() {
        roles.push(json!({"userId": w.alice, "role": "TenantAdmin"}));
    } else {
        manifest["roles"] = json!([{"userId": w.alice, "role": "TenantAdmin"}]);
    }
    let token = w
        .admin
        .mint_service_token("acme", &["tenants:provision"])
        .await;
    let svc = Api::with_token(&w.server, &token);
    let (_, b) = svc
        .send(
            Method::POST,
            "/admin/tenants/provision",
            None,
            Some(manifest.clone()),
        )
        .await;
    assert!(
        !w.roles_of(&w.alice)
            .await
            .iter()
            .any(|(_, _, r)| r == "tenantadmin"),
        "a provisioning token made alice TenantAdmin: {b}"
    );
    w.teardown().await;
}

/// F4: a tenant admin cannot point tenant configuration at server-side
/// secrets (environment, files, other tenants' stored secrets).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f4_tenant_config_cannot_reference_server_secrets() {
    let w = World::build_with(
        "r3_f4_secrets",
        &ServerOpts {
            extra_env: vec![(
                "AETERNA_TENANT_ENDPOINT_ALLOWLIST".into(),
                "https://api.openai.com".into(),
            )],
            ..ServerOpts::default()
        },
    )
    .await;
    let eve = w.api("eve");
    for reference in [
        json!({"logicalName": "embedding_api_key", "ownership": "Tenant",
               "kind": "env", "var": "AETERNA_PLUGIN_AUTH_JWT_SECRET"}),
        json!({"logicalName": "embedding_api_key", "ownership": "Tenant",
               "kind": "file", "path": "/etc/passwd"}),
        json!({"logicalName": "embedding_api_key", "ownership": "Tenant",
               "kind": "postgres", "secretId": uuid::Uuid::new_v4().to_string()}),
    ] {
        let (s, b) = eve
            .send(
                Method::PUT,
                "/admin/tenant-config",
                Some("other"),
                Some(json!({"fields": {
                    "embedding_provider": {"ownership": "Tenant", "value": "openai"}},
                    "secretReferences": {"embedding_api_key": reference}})),
            )
            .await;
        assert!(
            refused(s) || s == StatusCode::BAD_REQUEST || s == StatusCode::UNPROCESSABLE_ENTITY,
            "eve stored the reference {reference}: {s} {b}"
        );
    }
    // A provider base URL outside the operator allowlist is refused too.
    let (s, b) = eve
        .send(
            Method::PUT,
            "/admin/tenant-config",
            Some("other"),
            Some(json!({"fields": {
                "embedding_provider": {"ownership": "Tenant", "value": "openai"},
                "embedding_base_url": {"ownership": "Tenant", "value": "http://192.0.2.1/"}}})),
        )
        .await;
    assert!(
        refused(s) || s == StatusCode::BAD_REQUEST || s == StatusCode::UNPROCESSABLE_ENTITY,
        "eve set a provider base URL: {s} {b}"
    );
    // The base URL keys the provider registry reads (`llm_base_url`,
    // `embedding_base_url`) are checked against the allowlist on URL
    // boundaries: a host that merely starts with an allowed one is refused,
    // with the key named, and an allowed URL is stored.
    for (key, url, allowed) in [
        (
            "embedding_base_url",
            "https://api.openai.com.evil.example/",
            false,
        ),
        (
            "llm_base_url",
            "https://api.openai.com.evil.example/v1",
            false,
        ),
        ("llm_base_url", "https://api.openai.com:8443/v1", false),
        ("embedding_base_url", "https://api.openai.com/v1", true),
    ] {
        let provider = key.replace("base_url", "provider");
        let (s, b) = eve
            .send(
                Method::PUT,
                "/admin/tenant-config",
                Some("other"),
                Some(json!({"fields": {
                    provider: {"ownership": "Tenant", "value": "openai"},
                    key: {"ownership": "Tenant", "value": url}}})),
            )
            .await;
        if allowed {
            assert_eq!(s, StatusCode::OK, "eve could not set an allowed {key}: {b}");
        } else {
            assert_eq!(s, StatusCode::FORBIDDEN, "eve set {key}={url}: {b}");
            assert!(b.to_string().contains(key), "{key}: {b}");
        }
    }
    // Every spelling of a provider that runs on the platform's cloud
    // credentials is the platform's to configure.
    for alias in ["gemini", "vertex_ai", "aws-bedrock"] {
        let (s, b) = eve
            .send(
                Method::PUT,
                "/admin/tenant-config",
                Some("other"),
                Some(json!({"fields": {
                    "llm_provider": {"ownership": "Tenant", "value": alias}}})),
            )
            .await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "eve set llm_provider={alias}: {b}"
        );
    }
    w.teardown().await;
}

/// F6: tenant configuration is shared state: what one replica stores, the
/// other serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f6_tenant_config_is_shared_between_replicas() {
    let w = World::build("r3_f6_config").await;
    let b_server = w.env.server("replica-b", &ServerOpts::default()).await;
    let on_a = w.api("tadmin");
    let on_b = Api::new(&b_server, "tadmin").without_default_project();
    let (s, b) = on_a
        .send(
            Method::PUT,
            "/admin/tenant-config",
            Some("acme"),
            Some(json!({"fields": {"team_note": {"ownership": "Tenant", "value": "from-a"}}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let seen = eventually(
        "config on replica b",
        std::time::Duration::from_secs(15),
        || {
            let on_b = on_b.clone();
            async move {
                let (_, b) = on_b
                    .send(Method::GET, "/admin/tenant-config", Some("acme"), None)
                    .await;
                (b["config"]["fields"]["team_note"]["value"] == "from-a").then_some(b)
            }
        },
    )
    .await;
    assert_eq!(seen["config"]["fields"]["team_note"]["value"], "from-a");
    drop(b_server);
    w.teardown().await;
}

/// F7: two tenant admins revoking each other at once on two replicas never
/// leave the tenant without a tenant admin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f7_the_last_tenant_admin_survives_concurrent_revokes() {
    let w = World::build("r3_f7_last_admin").await;
    let b_server = w.env.server("replica-b", &ServerOpts::default()).await;
    let tadmin_a = w.api("tadmin");
    let bob_b = Api::new(&b_server, "bob").without_default_project();
    let admins = |pool: sqlx::PgPool, acme: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM user_roles WHERE tenant_id = $1 AND unit_id = $1 \
             AND lower(role) = 'tenantadmin'",
        )
        .bind(acme)
        .fetch_one(&pool)
        .await
        .expect("count")
    };
    for round in 0..8 {
        for user in [&w.bob, &w.tadmin] {
            let _ = w
                .admin
                .post(
                    "/admin/roles/grant",
                    Some("acme"),
                    grant_body(user, "TenantAdmin", "tenant", &w.acme),
                )
                .await;
        }
        assert_eq!(admins(w.env.pool.clone(), w.acme.clone()).await, 2);
        let revoke_bob = tadmin_a.send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.bob, "TenantAdmin", "tenant", &w.acme)),
        );
        let revoke_tadmin = bob_b.send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.tadmin, "TenantAdmin", "tenant", &w.acme)),
        );
        let ((s1, b1), (s2, b2)) = tokio::join!(revoke_bob, revoke_tadmin);
        let left = admins(w.env.pool.clone(), w.acme.clone()).await;
        assert!(
            left >= 1,
            "round {round}: no tenant admin left ({s1} {b1}; {s2} {b2})"
        );
    }
    drop(b_server);
    w.teardown().await;
}

/// HMAC-SHA256 of `body` with `secret`, as GitHub signs webhooks.
fn github_signature(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// F8: the GitHub webhook verifies its signature before anything else,
/// and is reachable by GitHub (no bearer token).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f8_github_webhook_verifies_the_signature_first() {
    let secret = "e2e-webhook-secret";
    let w = World::build_with(
        "r3_f8_webhook",
        &ServerOpts {
            extra_env: vec![("AETERNA_WEBHOOK_SECRET".into(), secret.into())],
            ..ServerOpts::default()
        },
    )
    .await;
    let url = format!("{}/api/v1/webhooks/github", w.server.base);
    let http = reqwest::Client::new();
    let body = json!({"action": "added", "member": {"login": "INJECTED-LOGIN"},
                      "organization": {"login": "org"}})
    .to_string();
    for event in [
        "membership",
        "member",
        "team",
        "organization",
        "pull_request",
        "push",
    ] {
        // Unsigned, with a valid bearer token: refused.
        let resp = http
            .post(&url)
            .bearer_auth(mint_token("nobody"))
            .header("X-GitHub-Event", event)
            .header("X-GitHub-Delivery", uuid::Uuid::new_v4().to_string())
            .body(body.clone())
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "unsigned {event}");
        // Wrong signature: refused.
        let resp = http
            .post(&url)
            .header("X-GitHub-Event", event)
            .header("X-GitHub-Delivery", uuid::Uuid::new_v4().to_string())
            .header(
                "X-Hub-Signature-256",
                github_signature("wrong", body.as_bytes()),
            )
            .body(body.clone())
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "badly signed {event}"
        );
    }
    assert!(
        !w.server.log_text().contains("INJECTED-LOGIN"),
        "unsigned payload content reached the logs"
    );
    // Correctly signed, without a bearer token: accepted; a replay of the
    // same delivery is refused.
    let delivery = uuid::Uuid::new_v4().to_string();
    let signed = |http: reqwest::Client, delivery: String, body: String| {
        let url = url.clone();
        async move {
            http.post(&url)
                .header("X-GitHub-Event", "ping")
                .header("X-GitHub-Delivery", delivery)
                .header(
                    "X-Hub-Signature-256",
                    github_signature(secret, body.as_bytes()),
                )
                .body(body)
                .send()
                .await
                .expect("request")
                .status()
        }
    };
    let ping = json!({"zen": "ok"}).to_string();
    let s = signed(http.clone(), delivery.clone(), ping.clone()).await;
    assert!(s.is_success(), "signed delivery without bearer: {s}");
    let s = signed(http.clone(), delivery, ping.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "replayed delivery");
    // Oversized bodies are refused before anything else.
    let big = "x".repeat(30 * 1024 * 1024);
    // The server answers 413 and closes without reading the body, so the
    // client either sees the 413 or, when it is still writing, a broken
    // connection. Both are a refusal; a 2xx or any other status is not.
    match http
        .post(&url)
        .header("X-GitHub-Event", "ping")
        .header("X-GitHub-Delivery", uuid::Uuid::new_v4().to_string())
        .body(big)
        .send()
        .await
    {
        Ok(resp) => assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE),
        Err(e) => assert!(
            e.is_request() || e.is_body(),
            "oversized delivery failed some other way: {e:?}"
        ),
    }
    // The server is still up and still accepts a small signed delivery.
    let s = signed(
        http.clone(),
        uuid::Uuid::new_v4().to_string(),
        json!({"zen": "again"}).to_string(),
    )
    .await;
    assert!(
        s.is_success(),
        "signed delivery after the oversized one: {s}"
    );
    w.teardown().await;
}

/// F11: project-layer knowledge belongs to its project: a developer of
/// one project cannot rewrite or delete another project's items.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_f11_project_knowledge_is_scoped_to_its_project() {
    let w = World::build("r3_f11_knowledge").await;
    let carol = w.api("carol");
    let (s, b) = carol
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "carol p3 decision", "path": "adr/carol.md", "layer": "project", "projectId": w.p3}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let alice = w.api("alice");
    let (s, b) = alice
        .send(
            Method::PUT,
            "/knowledge/adr%2Fcarol.md",
            Some("acme"),
            Some(json!({"content": "alice rewrote p3's item"})),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "alice rewrote p3's item: {b}");
    let (s, b) = alice
        .send(
            Method::DELETE,
            "/knowledge/adr%2Fcarol.md",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "alice deleted p3's item: {b}");
    // alice may write her own project's items.
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "alice p1 decision", "path": "adr/alice.md", "layer": "project", "projectId": w.p1}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "alice into p3", "path": "adr/alice-p3.md", "layer": "project", "projectId": w.p3}),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "alice created an item in p3: {b}");
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// Structural: every non-public route checks membership of the named tenant
// ---------------------------------------------------------------------------

/// How a router function is mounted, as `cli/src/server/router.rs`
/// `build_router` mounts it.
#[derive(Debug, Clone)]
struct Mount {
    /// `file::function` of the router (`sync::websocket` etc. for routers
    /// of other crates).
    router: String,
    /// Source file that declares its routes.
    file: std::path::PathBuf,
    /// Function in that file.
    function: String,
    /// Path prefix it is nested under.
    prefix: String,
    /// Behind the server's authentication layer (membership gate).
    gated: bool,
    /// Mounted only when an optional subsystem is configured.
    conditional: bool,
}

/// `text` up to its test module (a `#[cfg(test)]` at the start of a line).
fn production_part(text: &str) -> &str {
    text.find("\n#[cfg(test)]\nmod ")
        .map_or(text, |at| &text[..at])
}

/// The production text of `build_router`.
fn build_router_source(root: &std::path::Path) -> String {
    let text = std::fs::read_to_string(root.join("cli/src/server/router.rs")).expect("router.rs");
    let text = production_part(&text);
    let start = text.find("pub fn build_router(").expect("build_router");
    let rest = &text[start..];
    let end = rest.find("\n}\n").expect("build_router end");
    // Without line comments: their text is not code.
    let comment = regex::Regex::new(r"(?m)//.*$").expect("regex");
    comment.replace_all(&rest[..end], "").into_owned()
}

/// Split `build_router` into its `let` statements (`name -> text`) and the
/// statements that extend `app` afterwards.
fn router_statements(body: &str) -> Vec<(String, String)> {
    let let_re = regex::Regex::new(r"(?m)^\s*let (?:mut )?(\w+)\s*=").expect("regex");
    let mut out = Vec::new();
    let starts: Vec<(usize, String)> = let_re
        .captures_iter(body)
        .map(|c| (c.get(0).map_or(0, |m| m.end()), c[1].to_string()))
        .collect();
    for (at, name) in starts {
        // The statement ends at the first `;` outside brackets.
        let mut depth = 0i32;
        let mut end = body.len();
        for (i, ch) in body[at..].char_indices() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ';' if depth == 0 => {
                    end = at + i;
                    break;
                }
                _ => {}
            }
        }
        out.push((name, body[at..end].to_string()));
    }
    // `app = app.nest(...)` extensions (e.g. the IdP webhooks).
    let ext_re = regex::Regex::new(r"(?s)\bapp = app(\..*?);\n").expect("regex");
    for c in ext_re.captures_iter(body) {
        out.push(("app".to_string(), c[1].to_string()));
    }
    out
}

/// Every router `build_router` mounts, read from `build_router` itself: no
/// hand-kept list. A router of `cli/src/server` that declares routes but is
/// not mounted fails [`r4_route_table_is_derived_from_the_router`].
fn router_mounts() -> Vec<Mount> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let body = build_router_source(&root);
    let statements = router_statements(&body);
    let call_re = regex::Regex::new(
        r#"(?:\.nest\(\s*"([^"]*)"\s*,\s*)?\b([a-z_0-9]+)::([a-z_0-9]+)\(\s*(?:state|&idp_config)"#,
    )
    .expect("regex");
    let group_nest_re =
        regex::Regex::new(r#"\.nest\(\s*"([^"]*)"\s*,\s*(\w+)\s*\)"#).expect("regex");
    let ws_re = regex::Regex::new(r#"\.nest\(\s*"([^"]*)"\s*,\s*state\.ws_server"#).expect("regex");
    // Where each group variable is nested in `app`.
    let mut group_prefix: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (name, text) in &statements {
        if name != "app" {
            continue;
        }
        for c in group_nest_re.captures_iter(text) {
            group_prefix.insert(c[2].to_string(), c[1].to_string());
        }
    }
    let mut mounts = Vec::new();
    let module_file = |module: &str, function: &str| -> (String, std::path::PathBuf, bool) {
        match (module, function) {
            ("agent_a2a", "create_router") => (
                "agent_a2a::create_router".into(),
                root.join("agent-a2a/src/lib.rs"),
                true,
            ),
            ("idp_sync", "webhook_router") => (
                "idp_sync::webhook_router".into(),
                root.join("idp-sync/src/webhook.rs"),
                true,
            ),
            _ => (
                format!("{module}::{function}"),
                root.join(format!("cli/src/server/{module}.rs")),
                false,
            ),
        }
    };
    for (name, text) in &statements {
        let mounts_routers = call_re
            .captures_iter(text)
            .any(|c| module_file(&c[2], &c[3]).1.exists())
            || ws_re.is_match(text);
        if !mounts_routers {
            continue;
        }
        let (outer, gated) = match name.as_str() {
            "app" | "unauthenticated" => (String::new(), false),
            group => (
                group_prefix
                    .get(group)
                    .cloned()
                    .unwrap_or_else(|| panic!("group {group} is not nested in app")),
                true,
            ),
        };
        for c in call_re.captures_iter(text) {
            let (module, function) = (&c[2], &c[3]);
            let (router, file, external) = module_file(module, function);
            if !file.exists() {
                continue;
            }
            let inner = c.get(1).map_or("", |m| m.as_str());
            // Calls inside `app` that carry no prefix are not routers.
            if name == "app" && c.get(1).is_none() {
                continue;
            }
            mounts.push(Mount {
                router,
                file,
                function: if external && module == "idp_sync" {
                    "router".to_string()
                } else {
                    function.to_string()
                },
                prefix: format!("{outer}{inner}"),
                gated: gated && !external,
                conditional: module == "idp_sync",
            });
        }
        for c in ws_re.captures_iter(text) {
            mounts.push(Mount {
                router: "sync::websocket::router".into(),
                file: root.join("sync/src/websocket.rs"),
                function: "router".into(),
                prefix: c[1].to_string(),
                gated: false,
                conditional: false,
            });
        }
    }
    mounts
}

/// A route of the server: method, full path, the mount it comes from.
#[derive(Debug, Clone)]
struct DeclaredRoute {
    method: String,
    path: String,
    mount: Mount,
}

/// The routes the server declares: every `.route(...)` of every router
/// function [`router_mounts`] finds, under each of its mounts.
fn declared_route_table() -> Vec<DeclaredRoute> {
    let route_re = regex::Regex::new(r#"\.route\(\s*"([^"]+)""#).expect("regex");
    let method_re = regex::Regex::new(r"\b(get|post|put|delete|patch)\s*\(").expect("regex");
    let fn_re = regex::Regex::new(r"(?m)^\s*pub fn (\w+)\(").expect("regex");
    let mut routes = Vec::new();
    for mount in router_mounts() {
        let text = std::fs::read_to_string(&mount.file).expect("router source");
        let text = production_part(&text);
        let fns: Vec<(usize, String)> = fn_re
            .captures_iter(text)
            .map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_string()))
            .collect();
        let Some(i) = fns.iter().position(|(_, n)| *n == mount.function) else {
            panic!("{}: no fn {}", mount.file.display(), mount.function);
        };
        let start = fns[i].0;
        let end = fns.get(i + 1).map_or(text.len(), |(s, _)| *s);
        let body = &text[start..end];
        let starts: Vec<(usize, String)> = route_re
            .captures_iter(body)
            .map(|c| (c.get(0).map_or(0, |m| m.end()), c[1].to_string()))
            .collect();
        assert!(!starts.is_empty(), "{} declares no route", mount.router);
        for (j, (at, route)) in starts.iter().enumerate() {
            let until = starts.get(j + 1).map_or(body.len(), |(s, _)| *s);
            let handlers = &body[*at..until];
            let handlers = handlers.split(".with_state(").next().unwrap_or_default();
            for m in method_re.captures_iter(handlers) {
                let path = format!("{}{}", mount.prefix, route);
                let path = if path.len() > 1 {
                    path.trim_end_matches('/').to_string()
                } else {
                    path
                };
                routes.push(DeclaredRoute {
                    method: m[1].to_uppercase(),
                    path,
                    mount: mount.clone(),
                });
            }
        }
    }
    routes.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));
    routes.dedup_by(|a, b| a.path == b.path && a.method == b.method);
    routes
}

/// `(method, path, public)` of every route, for the membership walk.
fn declared_routes() -> Vec<(String, String, bool)> {
    declared_route_table()
        .into_iter()
        .map(|r| (r.method, r.path, !r.mount.gated))
        .collect()
}

/// The path parameter names of the routes, and the World value each takes
/// in the walk. A new name must be classified here.
fn route_param_value<'a>(w: &'a World, name: &str) -> Option<&'a str> {
    Some(match name {
        "tenant" | "tenant_id" | "slug" | "tenant_slug" | "tenantId" => &w.acme,
        "org_id" | "orgId" => &w.org1,
        "team_id" | "teamId" => &w.team1,
        "project_id" | "projectId" | "project" | "unit_id" | "id" | "unit" => &w.p1,
        "user_id" | "userId" | "principal" | "account" => &w.alice,
        // Names of things that are not tenant resources by themselves, or
        // whose owner the handler resolves from the stored row.
        "job_id" | "promo_id" | "promotion_id" | "proposal_id" | "suppression_id"
        | "request_id" | "conn_id" | "connection_id" | "layer" | "key" | "name" | "path"
        | "ref_name" | "logical_name" | "provider" | "role" | "token_id" | "operation"
        | "table" | "wire" | "kind" | "item_id" | "memory_id" => "x",
        _ => return None,
    })
}

/// Every path parameter name of `path`.
fn path_params(path: &str) -> Vec<String> {
    regex::Regex::new(r"\{\*?(\w+)\}")
        .expect("regex")
        .captures_iter(path)
        .map(|c| c[1].to_string())
        .collect()
}

/// Routers of `cli/src/server` that `build_router` does not mount, and where
/// they are served instead.
const UNMOUNTED_ROUTERS: &[(&str, &str)] = &[(
    "metrics::router",
    "the separate metrics listener (--metrics-port): Prometheus text, no tenant data",
)];

/// The route table is derived from `build_router` and covers every mount:
/// each router of `cli/src/server` that declares routes is mounted, the
/// knowledge router under both of its prefixes, and `/ws`, `/a2a` and the
/// IdP webhooks are in the table.
#[test]
fn r4_route_table_is_derived_from_the_router() {
    let mounts = router_mounts();
    let prefixes = |router: &str| -> Vec<String> {
        mounts
            .iter()
            .filter(|m| m.router == router)
            .map(|m| m.prefix.clone())
            .collect()
    };
    let mut knowledge = prefixes("knowledge_api::router");
    knowledge.sort();
    assert_eq!(knowledge, vec!["/api/v1", "/openspec/v1"], "{mounts:#?}");
    assert_eq!(prefixes("role_grants::router"), vec!["/api/v1/admin"]);
    assert_eq!(prefixes("sync::websocket::router"), vec!["/ws"]);
    assert_eq!(prefixes("agent_a2a::create_router"), vec!["/a2a"]);
    assert_eq!(prefixes("idp_sync::webhook_router"), vec!["/webhooks"]);
    assert_eq!(prefixes("mcp_transport::router"), vec!["/mcp"]);

    // Every router function of the server that declares routes is mounted.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server");
    let fn_re = regex::Regex::new(r"(?m)^pub fn (\w+)\(").expect("regex");
    for entry in std::fs::read_dir(&dir).expect("server dir").flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let module = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if module == "router" {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read");
        let text = production_part(&text);
        let fns: Vec<(usize, String)> = fn_re
            .captures_iter(text)
            .map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_string()))
            .collect();
        for (i, (start, name)) in fns.iter().enumerate() {
            let end = fns.get(i + 1).map_or(text.len(), |(s, _)| *s);
            if text[*start..end].contains(".route(") {
                let key = format!("{module}::{name}");
                if UNMOUNTED_ROUTERS.iter().any(|(r, _)| *r == key) {
                    continue;
                }
                assert!(
                    mounts.iter().any(|m| m.router == key),
                    "router {key} declares routes but build_router does not mount it"
                );
            }
        }
    }

    let table = declared_route_table();
    assert!(table.len() > 150, "route table parsed: {}", table.len());
    for needle in [
        "/ws",
        "/a2a/tasks/send",
        "/webhooks/okta",
        "/openspec/v1/knowledge/query",
    ] {
        assert!(
            table.iter().any(|r| r.path == needle),
            "{needle} missing from the route table"
        );
    }
    let w_names: Vec<String> = table
        .iter()
        .flat_map(|r| path_params(&r.path))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let known = [
        "tenant",
        "tenant_id",
        "slug",
        "tenant_slug",
        "tenantId",
        "org_id",
        "orgId",
        "team_id",
        "teamId",
        "project_id",
        "projectId",
        "project",
        "unit_id",
        "id",
        "unit",
        "user_id",
        "userId",
        "job_id",
        "promo_id",
        "promotion_id",
        "proposal_id",
        "suppression_id",
        "request_id",
        "conn_id",
        "connection_id",
        "layer",
        "key",
        "name",
        "path",
        "ref_name",
        "logical_name",
        "provider",
        "role",
        "token_id",
        "operation",
        "table",
        "wire",
        "kind",
        "item_id",
        "memory_id",
        "principal",
        "account",
    ];
    let unknown: Vec<&String> = w_names
        .iter()
        .filter(|n| !known.contains(&n.as_str()))
        .collect();
    assert!(
        unknown.is_empty(),
        "unclassified path parameters: {unknown:?}"
    );
}

/// Routes whose path parameter names no tenant resource.
const STATELESS_PATH_ROUTES: &[&str] = &[
    // Echoes the session id; stores and reads nothing.
    "/api/v1/sessions/{id}/end",
];

/// Structural rule: a valid token of an identity without membership in the
/// tenant it names reaches no non-public route; and naming its own tenant
/// while the path names another tenant's resources succeeds on none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_every_route_checks_membership_of_the_named_tenant() {
    let routes = declared_routes();
    assert!(routes.len() > 150, "route table parsed: {}", routes.len());
    let w = World::build("r3_route_walk").await;
    let params = |path: &str| -> String {
        let mut out = String::new();
        let mut rest = path;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let close = rest[open..].find('}').map_or(rest.len(), |c| open + c);
            let name = rest[open + 1..close].trim_start_matches('*');
            out.push_str(
                route_param_value(&w, name)
                    .unwrap_or_else(|| panic!("unclassified path parameter {name} in {path}")),
            );
            rest = &rest[(close + 1).min(rest.len())..];
        }
        out.push_str(rest);
        out
    };
    let http = reqwest::Client::new();
    let mut failures = Vec::new();
    for (method, path, public) in &routes {
        if *public {
            continue;
        }
        let url = format!("{}{}", w.server.base, params(path));
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        for (login, tenant) in [("nobody", "acme"), ("dave", "acme")] {
            let mut req = http
                .request(method.clone(), &url)
                .bearer_auth(mint_token(login))
                .header("X-Tenant-ID", tenant);
            if method != Method::GET {
                req = req.json(&json!({}));
            }
            let status = req.send().await.expect("request").status();
            if !refused(status) {
                failures.push(format!("{login}@{tenant} {method} {path} -> {status}"));
            }
        }
        // dave names his own tenant; the path names acme's resources.
        if path.contains('{') && !STATELESS_PATH_ROUTES.contains(&path.as_str()) {
            let mut req = http
                .request(method.clone(), &url)
                .bearer_auth(mint_token("dave"))
                .header("X-Tenant-ID", "other");
            if method != Method::GET {
                req = req.json(&json!({}));
            }
            let status = req.send().await.expect("request").status();
            if status.is_success() {
                failures.push(format!("dave@other {method} {path} -> {status}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "routes reachable without membership:\n{}",
        failures.join("\n")
    );

    // The table is the server's: every route of it is matched by the
    // running router (neither the "Route not found" fallback nor 405).
    // Mounts of optional subsystems not configured here are skipped.
    let mut missing = Vec::new();
    let no_redirects = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    for route in declared_route_table() {
        if route.mount.conditional {
            continue;
        }
        let url = format!("{}{}", w.server.base, params(&route.path));
        let method = Method::from_bytes(route.method.as_bytes()).expect("method");
        let resp = no_redirects
            .request(method.clone(), &url)
            .send()
            .await
            .expect("request");
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if status == StatusCode::METHOD_NOT_ALLOWED
            || (status == StatusCode::NOT_FOUND && body["message"] == "Route not found")
        {
            missing.push(format!("{method} {} -> {status}", route.path));
        }
    }
    assert!(
        missing.is_empty(),
        "routes of the table the server does not serve:\n{}",
        missing.join("\n")
    );

    // Every MCP tool the server registers: an identity without membership
    // of the tenant it names gets nothing from any of them.
    let list = http
        .post(format!("{}/mcp/message", w.server.base))
        .bearer_auth(mint_token(ADMIN_LOGIN))
        .header("X-Tenant-ID", "acme")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .send()
        .await
        .expect("tools/list");
    let list: Value = list.json().await.expect("tools/list body");
    // `result` is the tool array (or `{tools: [...]}`).
    let tools: Vec<String> = list["result"]
        .as_array()
        .or_else(|| list["result"]["tools"].as_array())
        .map(|t| {
            t.iter()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(tools.len() >= 50, "tools/list: {list}");
    let mut mcp_failures = Vec::new();
    for tool in &tools {
        for login in ["nobody", "dave"] {
            let resp = http
                .post(format!("{}/mcp/message", w.server.base))
                .bearer_auth(mint_token(login))
                .header("X-Tenant-ID", "acme")
                .json(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {
                        "name": tool,
                        "tenantContext": ctx("acme"),
                        "arguments": {"tenant_id": w.acme, "project_id": w.p1,
                                      "projectId": w.p1, "query": "q", "id": w.p1},
                    }
                }))
                .send()
                .await
                .expect("tools/call");
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            let refused_rpc = body.get("error").is_some_and(|e| !e.is_null())
                || body["result"]["isError"] == true;
            if !refused(status) && !refused_rpc {
                mcp_failures.push(format!("{login}@acme {tool} -> {status} {body}"));
            }
        }
    }
    assert!(
        mcp_failures.is_empty(),
        "MCP tools reachable without membership:\n{}",
        mcp_failures.join("\n")
    );
    w.teardown().await;
}

/// The identity header names: a request that sets one of them must never
/// choose who it is or which tenant it acts in.
const IDENTITY_HEADERS: [&str; 4] = ["x-tenant-id", "x-user-id", "x-user-role", "x-agent-id"];

/// Files that may name an identity header, and why. Everything else in the
/// production code of every workspace crate must not, by any means: a
/// `.get("x-…")`, a helper call, a header-name constant.
const IDENTITY_HEADER_ALLOWED: [(&str, &str); 10] = [
    // The server's one identity extractor (dev-header mode only).
    ("cli/src/server/context.rs", "server identity extractor"),
    ("cli/src/server/mod.rs", "server identity extractor"),
    (
        "cli/src/server/auth_middleware.rs",
        "server identity extractor",
    ),
    // Puts the JSON-RPC payload's tenant on the request for the extractor,
    // which checks membership.
    ("cli/src/server/mcp_transport.rs", "feeds the extractor"),
    // The A2A agent's one identity extractor: headers only with
    // authentication off; otherwise the proxy-verified identity.
    ("agent-a2a/src/auth.rs", "A2A identity extractor"),
    (
        "agent-a2a/src/config.rs",
        "trusted-proxy header name setting",
    ),
    // Outbound clients: they send the headers, they do not trust them.
    ("cli/src/client.rs", "outbound client"),
    ("knowledge/src/governance_client.rs", "outbound client"),
    ("bench/src/api.rs", "outbound client"),
    // Trace labels only; never an authorization input.
    ("observability/src/trace_correlation.rs", "trace labels"),
];

/// Whether `text` names an identity header in a string literal, in any case.
fn names_identity_header(text: &str) -> bool {
    let re = regex::Regex::new(r#"(?i)"x-(tenant-id|user-id|user-role|agent-id)""#).expect("regex");
    re.is_match(text)
}

/// The workspace members, read from the root `Cargo.toml`.
fn workspace_members(root: &std::path::Path) -> Vec<String> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("workspace manifest");
    let start = manifest.find("members = [").expect("members list");
    let end = start + manifest[start..].find(']').expect("members end");
    regex::Regex::new(r#""([^"]+)""#)
        .expect("regex")
        .captures_iter(&manifest[start..end])
        .map(|c| c[1].to_string())
        .collect()
}

/// The detector itself catches the shapes that slipped past the first
/// version of this lint.
#[test]
fn r4_identity_header_detector_catches_helpers_and_constants() {
    assert!(names_identity_header(
        r#"header_value(headers, "x-tenant-id")"#
    ));
    assert!(names_identity_header(r#"const H: &str = "X-User-Role";"#));
    assert!(names_identity_header(
        r#"HeaderName::from_static("x-agent-id")"#
    ));
    assert!(names_identity_header(r#".get("X-User-ID")"#));
    assert!(!names_identity_header(r#".get("x-trace-id")"#));
    assert_eq!(IDENTITY_HEADERS.len(), 4);
}

/// Lint: no code of any workspace crate (every crate that serves requests,
/// `agent-a2a` included) reads identity headers itself; they are named only
/// by the files in [`IDENTITY_HEADER_ALLOWED`]. Test modules are exempt.
#[test]
fn r3_no_handler_reads_identity_headers() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let members = workspace_members(&root);
    for serving in [
        "cli",
        "agent-a2a",
        "knowledge",
        "tools",
        "sync",
        "memory",
        "storage",
        "idp-sync",
    ] {
        assert!(
            members.iter().any(|m| m == serving),
            "workspace member {serving} is missing from the lint"
        );
    }
    let mut offenders = Vec::new();
    let mut allowed_seen = std::collections::HashSet::new();
    for member in &members {
        let mut stack = vec![root.join(member).join("src")];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let rel = p
                    .strip_prefix(&root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                if !names_identity_header(production_part(&text)) {
                    continue;
                }
                if IDENTITY_HEADER_ALLOWED.iter().any(|(a, _)| rel == *a) {
                    allowed_seen.insert(rel);
                } else {
                    offenders.push(rel);
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "identity headers named outside the extractors: {offenders:?}"
    );
    // The extractors are still where the allow-list says (a stale entry
    // would silently allow a new file of that name).
    for must in ["cli/src/server/context.rs", "agent-a2a/src/auth.rs"] {
        assert!(
            allowed_seen.contains(must),
            "{must} no longer names the headers"
        );
    }
}

/// Admin-UI web login: the OAuth `state` is bound to the browser that
/// started the login (an HttpOnly cookie), so a callback link minted by
/// someone else cannot log a victim's browser into the sender's account.
#[tokio::test]
#[ignore = "requires Docker"]
async fn r3_web_login_state_is_bound_to_the_browser() {
    let w = World::build_with(
        "r3_web_login",
        &ServerOpts {
            extra_env: vec![
                (
                    "AETERNA_PLUGIN_AUTH_GITHUB_CLIENT_ID".into(),
                    "e2e-client".into(),
                ),
                (
                    "AETERNA_PLUGIN_AUTH_GITHUB_CLIENT_SECRET".into(),
                    "e2e-client-secret".into(),
                ),
                // Nothing listens here: the code exchange fails if reached.
                (
                    "AETERNA_GITHUB_OAUTH_BASE_URL".into(),
                    "http://127.0.0.1:9".into(),
                ),
                (
                    "AETERNA_PLUGIN_AUTH_REDIRECT_BASE_URL".into(),
                    "http://ui.example.test".into(),
                ),
            ],
            ..ServerOpts::default()
        },
    )
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let location = |resp: &reqwest::Response| {
        resp.headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };

    // The attacker starts a login and keeps the state.
    let start = http
        .get(format!("{}/api/v1/auth/web/authorize", w.server.base))
        .send()
        .await
        .expect("authorize");
    let to_github = location(&start);
    let state = to_github
        .split("state=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .expect("state in the redirect")
        .to_string();
    let cookie = start
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("aeterna_oauth_state="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string());

    // The victim's browser opens the attacker's callback link: no cookie.
    let victim = http
        .get(format!(
            "{}/api/v1/auth/web/callback?code=attacker-code&state={state}",
            w.server.base
        ))
        .send()
        .await
        .expect("callback");
    assert!(
        location(&victim).contains("error=invalid_state"),
        "a callback without the browser's state cookie was accepted: {}",
        location(&victim)
    );

    // The browser that started the login gets past the state check.
    let cookie = cookie.expect("the authorize response sets a state cookie");
    let start = http
        .get(format!("{}/api/v1/auth/web/authorize", w.server.base))
        .send()
        .await
        .expect("authorize");
    let own_state = location(&start)
        .split("state=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .expect("state")
        .to_string();
    let own_cookie = start
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("aeterna_oauth_state="))
        .expect("cookie")
        .to_string();
    assert!(own_cookie.contains("HttpOnly"), "{own_cookie}");
    assert!(own_cookie.contains("SameSite=Lax"), "{own_cookie}");
    // A cookie of another login does not match this state.
    let mixed = http
        .get(format!(
            "{}/api/v1/auth/web/callback?code=c&state={own_state}",
            w.server.base
        ))
        .header("cookie", cookie)
        .send()
        .await
        .expect("callback");
    assert!(
        location(&mixed).contains("error=invalid_state"),
        "a state cookie of another login was accepted: {}",
        location(&mixed)
    );
    let own = http
        .get(format!(
            "{}/api/v1/auth/web/callback?code=own-code&state={own_state}",
            w.server.base
        ))
        .header("cookie", own_cookie.split(';').next().unwrap_or_default())
        .send()
        .await
        .expect("callback");
    let own_location = location(&own);
    assert!(
        own_location.contains("error=") && !own_location.contains("error=invalid_state"),
        "the starting browser's callback was refused: {own_location}"
    );
    w.teardown().await;
}

/// Every role grant and revoke is in the audit log, whichever route made
/// it, with the acting user and the tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r3_role_grants_and_revokes_are_audited() {
    let w = World::build("r3_role_audit").await;
    let ta = w.api("tadmin");
    let audited = |action: &'static str, subject: String| {
        let pool = w.env.pool.clone();
        let actor = w.tadmin.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM governance_audit_log
                 WHERE action = $1 AND actor_id::text = $2
                   AND (target_id = $3 OR details::text LIKE '%' || $3 || '%')",
            )
            .bind(action)
            .bind(actor)
            .bind(subject)
            .fetch_one(&pool)
            .await
            .expect("count audit rows")
        }
    };

    // /admin/roles/*
    let (s, b) = ta
        .post(
            "/admin/roles/grant",
            Some("acme"),
            grant_body(&w.carol, "Architect", "project", &w.p1),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(audited("role_granted", w.carol.clone()).await, 1, "grant");
    let (s, b) = ta
        .send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.carol, "Architect", "project", &w.p1)),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(audited("role_revoked", w.carol.clone()).await, 1, "revoke");

    // /user/{id}/roles
    let (s, b) = ta
        .post(
            &format!("/user/{}/roles", w.carol),
            Some("acme"),
            json!({"role": "TechLead", "scope": format!("project:{}", w.p1)}),
        )
        .await;
    assert!(s.is_success(), "{s} {b}");
    assert_eq!(
        audited("role_granted", w.carol.clone()).await,
        2,
        "user grant"
    );
    let (s, b) = ta
        .send(
            Method::DELETE,
            &format!("/user/{}/roles/TechLead", w.carol),
            Some("acme"),
            None,
        )
        .await;
    assert!(s.is_success(), "{s} {b}");
    assert_eq!(
        audited("role_revoked", w.carol.clone()).await,
        2,
        "user revoke"
    );

    // /govern/roles
    let (s, b) = ta
        .post(
            "/govern/roles",
            Some("acme"),
            json!({"principal": w.carol, "role": "architect"}),
        )
        .await;
    assert!(s.is_success(), "{s} {b}");
    assert_eq!(
        audited("role_granted", w.carol.clone()).await,
        3,
        "govern grant"
    );
    let (s, b) = ta
        .send(
            Method::DELETE,
            &format!("/govern/roles/{}/architect", w.carol),
            Some("acme"),
            None,
        )
        .await;
    assert!(s.is_success(), "{s} {b}");
    assert_eq!(
        audited("role_revoked", w.carol.clone()).await,
        3,
        "govern revoke"
    );
    w.teardown().await;
}

// ---------------------------------------------------------------------------
// Review 4
// ---------------------------------------------------------------------------

/// R1: a create never overwrites an existing item, whatever unit it names,
/// and never changes the owner of an existing path: not through
/// `/knowledge/create`, `/knowledge/batch`, or a rename through `PUT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r1_knowledge_create_never_takes_over_an_existing_item() {
    let w = World::build("r4_r1_knowledge").await;
    let carol = w.api("carol");
    let alice = w.api("alice");
    let (s, b) = carol
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "CAROL ORIGINAL decision", "path": "adr/carol.md", "layer": "project", "projectId": w.p3}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // The same path through create, naming alice's own project.
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "ALICE OVERWROTE", "path": "adr/carol.md", "layer": "project", "projectId": w.p1}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "create over carol's item: {b}");
    // At another layer the id would shadow carol's item.
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "ALICE SHADOW", "path": "adr/carol.md", "layer": "team", "teamId": w.team1}),
        )
        .await;
    assert!(
        s == StatusCode::CONFLICT || s == StatusCode::FORBIDDEN,
        "create of carol's path at another layer: {s} {b}"
    );
    // Through batch.
    let (s, b) = alice
        .post(
            "/knowledge/batch",
            Some("acme"),
            json!({"operations": [{"action": "create", "content": "ALICE BATCH", "path": "adr/carol.md", "layer": "project", "projectId": w.p1}]}),
        )
        .await;
    assert!(s.is_success(), "{s} {b}");
    assert_eq!(
        b["results"][0]["success"],
        json!(false),
        "batch create over carol's item: {b}"
    );
    // Through a rename of alice's own item onto carol's path.
    let (s, b) = alice
        .post(
            "/knowledge/create",
            Some("acme"),
            json!({"content": "alice p1", "path": "adr/alice.md", "layer": "project", "projectId": w.p1}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = alice
        .send(
            Method::PUT,
            "/knowledge/adr%2Falice.md",
            Some("acme"),
            Some(json!({"path": "adr/carol.md", "content": "ALICE RENAMED"})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "rename onto carol's item: {b}");

    // Carol's item is unchanged and still hers.
    let (s, b) = carol
        .send(
            Method::GET,
            "/knowledge/adr%2Fcarol.md/metadata",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["author"], json!(w.carol), "author changed: {b}");
    let (s, b) = carol
        .post(
            "/knowledge/query",
            Some("acme"),
            json!({"query": "decision", "layers": ["project"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let text = b.to_string();
    assert!(text.contains("CAROL ORIGINAL"), "carol's content gone: {b}");
    assert!(!text.contains("ALICE"), "alice's content stored: {b}");
    let (s, b) = carol
        .send(
            Method::PUT,
            "/knowledge/adr%2Fcarol.md",
            Some("acme"),
            Some(json!({"content": "carol edit"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "carol locked out of her item: {b}");
    w.teardown().await;
}

/// R2: a TenantAdmin cannot pull another tenant's user in by granting a
/// role, so cannot list, export or erase them; an erasure touches only the
/// erasing tenant's rows and membership, keeps the identity while another
/// tenant holds the user, audits the roles it removes, and never stops the
/// other tenant's own erasure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r2_a_grant_never_creates_membership_and_erase_stays_in_its_tenant() {
    let w = World::build("r4_r2_membership").await;
    let ta = w.api("tadmin");
    let eve = w.api("eve");
    let (s, b) = w
        .api("bob")
        .post(
            "/memory/add",
            Some("acme"),
            json!({"content": "bob acme secret note", "layer": "user"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // acme revokes bob's only role: he stays a (former) member of acme.
    let (s, b) = ta
        .send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.bob, "Developer", "project", &w.p2)),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // eve (other) cannot make bob a member of other by granting, on any
    // grant route.
    let (s, b) = eve
        .post(
            "/admin/roles/grant",
            Some("other"),
            grant_body(&w.bob, "Viewer", "project", &w.pb),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "grant to a foreign user: {b}");
    let (s, b) = eve
        .post(
            &format!("/project/{}/members", w.pb),
            Some("other"),
            json!({"userId": w.bob, "role": "viewer"}),
        )
        .await;
    assert!(
        s == StatusCode::CONFLICT || s == StatusCode::FORBIDDEN,
        "project member add of a foreign user: {s} {b}"
    );
    let (s, b) = eve
        .post(
            &format!("/user/{}/roles", w.bob),
            Some("other"),
            json!({"role": "Viewer", "scope": format!("project:{}", w.pb)}),
        )
        .await;
    assert!(
        s == StatusCode::CONFLICT || s == StatusCode::FORBIDDEN,
        "user role grant to a foreign user: {s} {b}"
    );
    // Registering bob's email in other does not pull bob in either.
    let (s, b) = eve
        .post("/user", Some("other"), json!({"email": "bob@example.com"}))
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "register of a foreign email: {b}");
    assert!(
        w.roles_of(&w.bob)
            .await
            .iter()
            .all(|(t, _, _)| t != &w.other),
        "bob got a role in other: {:?}",
        w.roles_of(&w.bob).await
    );
    let (s, b) = eve.send(Method::GET, "/user", Some("other"), None).await;
    assert!(s.is_success(), "{s} {b}");
    assert!(
        !b.to_string().contains("bob@example.com"),
        "bob listed in other: {b}"
    );
    let (s, b) = eve
        .post("/admin/gdpr/erase", Some("other"), json!({"userId": w.bob}))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "other erased acme's user: {b}");
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id::text = $1")
        .bind(&w.bob)
        .fetch_one(&w.env.pool)
        .await
        .expect("count users");
    assert_eq!(exists, 1, "bob's identity was deleted");
    // acme can still erase its former member.
    let (s, b) = ta
        .post("/admin/gdpr/erase", Some("acme"), json!({"userId": w.bob}))
        .await;
    assert_eq!(s, StatusCode::OK, "acme erase of its former member: {b}");

    // alice belongs to acme and (through a platform admin) to other.
    let (s, b) = w
        .admin
        .post(
            "/admin/roles/grant",
            Some("other"),
            grant_body(&w.alice, "Viewer", "project", &w.pb),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "platform admin admits alice to other: {b}"
    );
    let other_rows_naming_alice = || {
        let pool = w.env.pool.clone();
        let (alice, other) = (w.alice.clone(), w.other.clone());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM governance_audit_log
                  WHERE acting_as_tenant_id::text = $2
                    AND (target_id = $1 OR details::text LIKE '%' || $1 || '%')",
            )
            .bind(alice)
            .bind(other)
            .fetch_one(&pool)
            .await
            .expect("count other's audit rows")
        }
    };
    let before = other_rows_naming_alice().await;
    assert!(before >= 1, "no audit row of other names alice");
    let (s, b) = ta
        .post(
            "/admin/gdpr/erase",
            Some("acme"),
            json!({"userId": w.alice}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let pseudonym = b["result"]["pseudonym"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        other_rows_naming_alice().await,
        before,
        "acme's erase rewrote other's audit rows"
    );
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id::text = $1")
        .bind(&w.alice)
        .fetch_one(&w.env.pool)
        .await
        .expect("count users");
    assert_eq!(exists, 1, "alice's identity deleted while other holds her");
    let revoked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM governance_audit_log
          WHERE action = 'role_revoked' AND target_id = $1 AND actor_id::text = $2
            AND details->>'reason' = 'gdpr_erasure'",
    )
    .bind(&pseudonym)
    .bind(&w.tadmin)
    .fetch_one(&w.env.pool)
    .await
    .expect("count revoke rows");
    assert!(
        revoked >= 1,
        "the erase removed roles without role_revoked rows"
    );
    // other's own erasure still works and then removes the identity.
    let (s, b) = eve
        .post(
            "/admin/gdpr/erase",
            Some("other"),
            json!({"userId": w.alice}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "other's erase after acme's: {b}");
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id::text = $1")
        .bind(&w.alice)
        .fetch_one(&w.env.pool)
        .await
        .expect("count users");
    assert_eq!(exists, 0, "identity kept after the last tenant erased her");
    w.teardown().await;
}

/// R8: the last-TenantAdmin invariant counts only active users holding
/// TenantAdmin at tenant scope: a sub-unit TenantAdmin row (which grants
/// nothing) or a suspended admin does not keep the tenant administered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r8_the_last_tenant_admin_is_an_effective_one() {
    let w = World::build("r4_r8").await;
    // A legacy sub-unit TenantAdmin row (bob on p2) and a suspended
    // tenant-scope admin (victor).
    for (user, unit) in [(&w.bob, &w.p2), (&w.victor, &w.acme)] {
        sqlx::query(
            "INSERT INTO user_roles (user_id, tenant_id, unit_id, role, created_at) \
             VALUES ($1, $2, $3, 'TenantAdmin', now())",
        )
        .bind(user)
        .bind(&w.acme)
        .bind(unit)
        .execute(&w.env.pool)
        .await
        .expect("seed TenantAdmin row");
    }
    sqlx::query("UPDATE users SET status = 'suspended' WHERE id::text = $1")
        .bind(&w.victor)
        .execute(&w.env.pool)
        .await
        .expect("suspend victor");
    // tadmin is the only effective TenantAdmin of acme.
    let (s, b) = w
        .admin
        .send(
            Method::DELETE,
            "/admin/roles/revoke",
            Some("acme"),
            Some(grant_body(&w.tadmin, "TenantAdmin", "tenant", &w.acme)),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "the last effective admin was removed: {b}"
    );
    // At the database too, whatever path removes the row.
    let removed = sqlx::query(
        "DELETE FROM user_roles WHERE tenant_id = $1 AND user_id = $2 AND lower(role) = 'tenantadmin'",
    )
    .bind(&w.acme)
    .bind(&w.tadmin)
    .execute(&w.env.pool)
    .await;
    assert!(
        removed.is_err(),
        "the database removed the last effective admin"
    );
    // The ineffective rows themselves can go.
    let removed = sqlx::query(
        "DELETE FROM user_roles WHERE tenant_id = $1 AND user_id = $2 AND lower(role) = 'tenantadmin'",
    )
    .bind(&w.acme)
    .bind(&w.bob)
    .execute(&w.env.pool)
    .await;
    assert!(
        removed.is_ok(),
        "a sub-unit TenantAdmin row could not be removed: {removed:?}"
    );
    w.teardown().await;
}

/// R3: a provisioning token without `tenants:platform-config` gets what a
/// TenantAdmin gets: platform-owned config, references to the server's
/// secrets, ambient-credential providers and `deployment.*` are refused;
/// with the capability (a platform operator) they apply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r3_provisioning_tokens_set_platform_config_only_with_the_capability() {
    let w = World::build("r4_r3_provision").await;
    let (s, mut manifest) = w
        .admin
        .send(
            Method::GET,
            "/admin/tenants/acme/manifest",
            Some("acme"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{manifest}");
    manifest["metadata"] = json!({});
    // Only the config is under test: roles are left as they are.
    manifest["roles"] = json!([]);
    let with_config = |config: Value, providers: Option<Value>| {
        let mut m = manifest.clone();
        m["config"] = config;
        if let Some(p) = providers {
            m["providers"] = p;
        }
        m
    };
    let env_ref = json!({"fields": {}, "secretReferences": {
        "embedding_api_key": {"logicalName": "embedding_api_key", "ownership": "Platform",
                              "kind": "env", "var": "AETERNA_PLUGIN_AUTH_JWT_SECRET"}}});
    let file_ref = json!({"fields": {}, "secretReferences": {
        "jwtfile": {"logicalName": "jwtfile", "ownership": "Platform",
                    "kind": "file", "path": "/etc/shadow"}}});
    let tenant_env_ref = json!({"fields": {}, "secretReferences": {
        "embedding_api_key": {"logicalName": "embedding_api_key", "ownership": "Tenant",
                              "kind": "env", "var": "AETERNA_PLUGIN_AUTH_JWT_SECRET"}}});
    let platform_fields = json!({"fields": {
        "llm_provider": {"ownership": "Platform", "value": "bedrock"},
        "llm_bedrock_region": {"ownership": "Platform", "value": "us-east-1"}}});
    let deployment = json!({"fields": {
        "deployment.namespace": {"ownership": "Tenant", "value": "chosen-by-token"}}});
    let ambient_tenant = json!({"fields": {
        "llm_provider": {"ownership": "Tenant", "value": "bedrock"}}});
    let ambient_provider =
        json!({"llm": {"kind": "bedrock", "model": "m", "config": {"region": "us-east-1"}}});

    let token = w
        .admin
        .mint_service_token("acme", &["tenants:provision"])
        .await;
    let svc = Api::with_token(&w.server, &token);
    for (name, m) in [
        ("platform env reference", with_config(env_ref.clone(), None)),
        ("platform file reference", with_config(file_ref, None)),
        ("tenant env reference", with_config(tenant_env_ref, None)),
        (
            "platform bedrock fields",
            with_config(platform_fields, None),
        ),
        ("deployment namespace", with_config(deployment, None)),
        (
            "tenant bedrock provider field",
            with_config(ambient_tenant, None),
        ),
        (
            "bedrock provider block",
            with_config(json!({"fields": {}}), Some(ambient_provider)),
        ),
    ] {
        let (s, b) = svc
            .send(Method::POST, "/admin/tenants/provision", None, Some(m))
            .await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::UNPROCESSABLE_ENTITY,
            "tenants:provision token applied {name}: {s} {b}"
        );
    }
    let stored: Option<Value> =
        sqlx::query_scalar("SELECT document FROM tenant_config_documents WHERE tenant_id = $1")
            .bind(&w.acme)
            .fetch_optional(&w.env.pool)
            .await
            .expect("read config");
    let text = stored.map(|v| v.to_string()).unwrap_or_default();
    assert!(
        !text.contains("AETERNA_PLUGIN_AUTH_JWT_SECRET")
            && !text.contains("/etc/shadow")
            && !text.contains("bedrock")
            && !text.contains("chosen-by-token"),
        "platform config stored: {text}"
    );

    // A platform operator's token applies the platform reference.
    let platform = w
        .admin
        .mint_service_token("acme", &["tenants:provision", "tenants:platform-config"])
        .await;
    let svc = Api::with_token(&w.server, &platform);
    let (s, b) = svc
        .send(
            Method::POST,
            "/admin/tenants/provision",
            None,
            Some(with_config(env_ref, None)),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "platform-config token refused: {b}");
    w.teardown().await;
}

/// R4: a TenantAdmin's write on another replica never undoes a platform
/// change: the merge of platform entries reads the stored document under
/// the tenant's lock, and a writer naming a stale version gets 409.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r4_a_tenant_config_write_never_undoes_a_platform_change() {
    let w = World::build("r4_r4_config").await;
    let b_server = w.env.server("replica-b", &ServerOpts::default()).await;
    let pa = &w.admin;
    let ta_b = Api::new(&b_server, "tadmin").without_default_project();
    let (s, b) = pa
        .send(
            Method::PUT,
            "/admin/tenants/acme/config",
            Some("acme"),
            Some(json!({"fields": {"deployment.namespace": {"ownership": "Platform", "value": "ns-v1"}},
                        "secretReferences": {"platform_key": {"logicalName": "platform_key",
                            "ownership": "Platform", "kind": "env", "var": "OLD_PLATFORM_KEY"}}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // Replica b reads (and caches) the document.
    let (s, b) = ta_b
        .send(Method::GET, "/admin/tenant-config", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["config"]["fields"]["deployment.namespace"]["value"], "ns-v1",
        "{b}"
    );
    let read_version = b["version"].as_i64();
    // The platform changes it on replica a.
    let (s, b) = pa
        .send(
            Method::PUT,
            "/admin/tenants/acme/config",
            Some("acme"),
            Some(json!({"fields": {"deployment.namespace": {"ownership": "Platform", "value": "ns-v2"}},
                        "secretReferences": {}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // The tenant admin writes on replica b at once.
    let (s, b) = ta_b
        .send(
            Method::PUT,
            "/admin/tenant-config",
            Some("acme"),
            Some(json!({"fields": {"team_label": {"ownership": "Tenant", "value": "x"}}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let stored: Value =
        sqlx::query_scalar("SELECT document FROM tenant_config_documents WHERE tenant_id = $1")
            .bind(&w.acme)
            .fetch_one(&w.env.pool)
            .await
            .expect("read config");
    assert_eq!(
        stored["fields"]["deployment.namespace"]["value"], "ns-v2",
        "the platform change was undone: {stored}"
    );
    assert!(
        !stored.to_string().contains("OLD_PLATFORM_KEY"),
        "a removed platform reference came back: {stored}"
    );
    assert_eq!(stored["fields"]["team_label"]["value"], "x", "{stored}");
    // A writer naming the version it read before those changes gets 409.
    let version = read_version.expect("the config read carries a version");
    let (s, b) = ta_b
        .send_with_headers(
            Method::PUT,
            "/admin/tenant-config",
            Some("acme"),
            Some(json!({"fields": {"team_label": {"ownership": "Tenant", "value": "stale"}}})),
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "a stale write was applied: {b}");
    drop(b_server);
    w.teardown().await;
}

/// R5: nothing the request supplies reaches the login redirect unencoded:
/// an `error` carrying a fragment cannot plant tokens in the admin UI's
/// URL, and the login nonce the UI keeps must be well-formed.
#[tokio::test]
#[ignore = "requires Docker"]
async fn r4_r5_web_login_redirects_encode_what_the_request_supplies() {
    let w = World::build_with(
        "r4_r5_web_login",
        &ServerOpts {
            extra_env: vec![
                (
                    "AETERNA_PLUGIN_AUTH_GITHUB_CLIENT_ID".into(),
                    "e2e-client".into(),
                ),
                (
                    "AETERNA_PLUGIN_AUTH_GITHUB_CLIENT_SECRET".into(),
                    "e2e-client-secret".into(),
                ),
                (
                    "AETERNA_GITHUB_OAUTH_BASE_URL".into(),
                    "http://127.0.0.1:9".into(),
                ),
                (
                    "AETERNA_PLUGIN_AUTH_REDIRECT_BASE_URL".into(),
                    "http://ui.example.test".into(),
                ),
            ],
            ..ServerOpts::default()
        },
    )
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let resp = http
        .get(format!(
            "{}/api/v1/auth/web/callback?error=x%23access_token%3DATTACKER%26refresh_token%3DR",
            w.server.base
        ))
        .send()
        .await
        .expect("callback");
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(resp.status().is_redirection(), "{}", resp.status());
    assert!(
        !location.contains('#') && !location.contains("access_token="),
        "the error planted a fragment: {location}"
    );
    assert!(
        location.contains("error=x%23access_token%3DATTACKER"),
        "{location}"
    );
    // The login nonce is a short token of URL-safe characters.
    let resp = http
        .get(format!(
            "{}/api/v1/auth/web/authorize?nonce=%3Cscript%3E",
            w.server.base
        ))
        .send()
        .await
        .expect("authorize");
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "a malformed nonce was kept"
    );
    let resp = http
        .get(format!(
            "{}/api/v1/auth/web/authorize?nonce=0123456789abcdef0123456789abcdef",
            w.server.base
        ))
        .send()
        .await
        .expect("authorize");
    assert!(resp.status().is_redirection(), "{}", resp.status());
    w.teardown().await;
}

/// R6: a logout with only the refresh token ends the whole session: the
/// access tokens issued with it stop working on every replica. A logout that
/// revokes nothing says so.
#[tokio::test]
#[ignore = "requires Docker (testcontainers)"]
async fn r4_r6_a_refresh_token_logout_ends_the_session_everywhere() {
    let w = World::build("r4_r6").await;
    let login_env = ServerOpts {
        no_redis: false,
        extra_env: vec![
            (
                "AETERNA_GITHUB_API_BASE_URL".to_string(),
                w.env.stub.root_url.clone(),
            ),
            (
                "AETERNA_DEFAULT_TENANT_ID".to_string(),
                "default".to_string(),
            ),
        ],
    };
    let a = w.env.server("login-a", &login_env).await;
    let b = w.env.server("login-b", &login_env).await;
    let http = reqwest::Client::new();
    let bootstrap = |path: &'static str| {
        let http = http.clone();
        let base = a.base.clone();
        async move {
            let resp = http
                .post(format!("{base}/api/v1/auth/{path}/bootstrap"))
                .json(&json!({"provider": "github", "github_access_token": "gh:alice"}))
                .send()
                .await
                .expect("bootstrap");
            assert_eq!(resp.status(), StatusCode::OK, "{path} bootstrap");
            let body: Value = resp.json().await.expect("bootstrap body");
            (
                body["access_token"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                body["refresh_token"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        }
    };
    let session = |server: &Server, token: &str| {
        let api = Api::with_token(server, token);
        async move {
            api.send(Method::GET, "/auth/session", Some("acme"), None)
                .await
                .0
        }
    };
    let logout = |path: &'static str, bearer: Option<String>, refresh: Option<String>| {
        let http = http.clone();
        let base = a.base.clone();
        async move {
            let mut req = http.post(format!("{base}/api/v1/auth/{path}"));
            if let Some(bearer) = bearer {
                req = req.bearer_auth(bearer);
            }
            let body = match refresh {
                Some(r) => json!({"refresh_token": r}),
                None => json!({}),
            };
            let resp = req.json(&body).send().await.expect("logout");
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    // Bootstrap, then refresh once: two access tokens of one session.
    let (first_access, first_refresh) = bootstrap("plugin").await;
    assert_eq!(session(&b, &first_access).await, StatusCode::OK);
    let resp = http
        .post(format!("{}/api/v1/auth/plugin/refresh", a.base))
        .json(&json!({"refresh_token": first_refresh}))
        .send()
        .await
        .expect("refresh");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("refresh body");
    let second_access = body["access_token"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let second_refresh = body["refresh_token"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(session(&b, &second_access).await, StatusCode::OK);

    // Logout with the refresh token alone, as an old client sends it.
    let (s, body) = logout("plugin/logout", None, Some(second_refresh)).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        session(&b, &second_access).await,
        StatusCode::UNAUTHORIZED,
        "the session's current access token survived a refresh-token logout"
    );
    assert_eq!(
        session(&b, &first_access).await,
        StatusCode::UNAUTHORIZED,
        "the session's earlier access token survived a refresh-token logout"
    );

    // Another session of the same user is untouched.
    let (other_access, _) = bootstrap("plugin").await;
    assert_eq!(session(&b, &other_access).await, StatusCode::OK);

    // A logout that revokes nothing says so: an admin UI token sent to the
    // plugin logout, and an unknown refresh token.
    let (admin_access, _) = bootstrap("admin-ui").await;
    let (s, body) = logout("plugin/logout", Some(admin_access.clone()), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "nothing_revoked", "{body}");
    assert_eq!(session(&b, &admin_access).await, StatusCode::OK);
    let (s, body) = logout("plugin/logout", None, Some("no-such-token".into())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    w.teardown().await;
}

/// R7: a captured, correctly signed GitHub delivery id is accepted once, a
/// captured body is not replayed as an event that is acted on as sent, and
/// org syncs are coalesced per organisation across replicas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_r7_a_signed_webhook_body_is_accepted_once() {
    let secret = "e2e-webhook-secret";
    let opts = ServerOpts {
        extra_env: vec![
            ("AETERNA_WEBHOOK_SECRET".into(), secret.into()),
            ("AETERNA_WEBHOOK_SYNC_DEBOUNCE_SECS".into(), "30".into()),
        ],
        ..ServerOpts::default()
    };
    let w = World::build_with("r4_r7", &opts).await;
    let replica = w.env.server("replica-b", &opts).await;
    let http = reqwest::Client::new();
    let send = |base: String, event: &'static str, delivery: &'static str, body: String| {
        let http = http.clone();
        async move {
            let resp = http
                .post(format!("{base}/api/v1/webhooks/github"))
                .header("X-GitHub-Event", event)
                .header("X-GitHub-Delivery", delivery)
                .header(
                    "X-Hub-Signature-256",
                    github_signature(secret, body.as_bytes()),
                )
                .body(body)
                .send()
                .await
                .expect("webhook");
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };
    let membership = |login: &str| {
        json!({"action": "added", "organization": {"login": "e2e-org"},
               "membership": {"user": {"login": login}, "role": "member",
                              "team": {"slug": "t", "name": "T"}}})
        .to_string()
    };
    let a = w.server.base.clone();
    let b = replica.base.clone();

    let (s, body) = send(a.clone(), "membership", "d-1", membership("m1")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["sync"], "triggered", "{body}");
    let (s, _) = send(a.clone(), "membership", "d-1", membership("m1")).await;
    assert_eq!(s, StatusCode::CONFLICT, "replayed delivery id");
    // The same signed body under a fresh delivery id as an event that is
    // acted on as sent: a replay, on any replica.
    let (s, body) = send(b.clone(), "push", "d-2", membership("m1")).await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "replayed body as another event: {body}"
    );
    // GitHub repeats organisation event bodies (remove, add, remove again
    // sends the first body twice), and they only schedule a full sync: the
    // repeat is accepted and covered by the pending sync.
    let (s, body) = send(b.clone(), "membership", "d-3", membership("m1")).await;
    assert_eq!(s, StatusCode::OK, "repeated organisation event: {body}");
    assert_eq!(body["sync"], "coalesced", "{body}");

    // A new event for the same organisation while a sync is pending is
    // covered by it, on any replica.
    let (s, body) = send(b.clone(), "membership", "d-4", membership("m2")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["sync"], "coalesced", "{body}");
    let (s, body) = send(a.clone(), "membership", "d-5", membership("m3")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["sync"], "coalesced", "{body}");
    drop(replica);
    w.teardown().await;
}

/// C8: every path that grants or removes a role writes `role_granted` /
/// `role_revoked` audit rows naming the subject, unit and role: project,
/// team and org member routes, the tenant unit-role routes, and the MCP
/// user-role tools.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_c8_every_role_change_path_writes_role_audit_rows() {
    let w = World::build("r4_c8").await;
    let ta = w.api("tadmin");
    let audit = |unit: String| {
        let pool = w.env.pool.clone();
        let bob = w.bob.clone();
        async move {
            // (row id, action, role); ids are UUIDs, so new rows are told
            // apart by id, not by position.
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT id::text, action, lower(COALESCE(details->>'role', '')) \
                 FROM governance_audit_log \
                 WHERE target_id = $1 AND details->>'unitId' = $2 \
                   AND action IN ('role_granted', 'role_revoked')",
            )
            .bind(&bob)
            .bind(&unit)
            .fetch_all(&pool)
            .await
            .expect("audit rows")
        }
    };
    for (kind, unit) in [("project", &w.p2), ("team", &w.team1), ("org", &w.org1)] {
        let base = format!("/{kind}/{unit}/members");
        let before = audit(unit.clone()).await;
        let (s, b) = ta
            .post(
                &base,
                Some("acme"),
                json!({"userId": w.bob, "role": "techlead"}),
            )
            .await;
        assert!(s.is_success(), "{kind} member add: {s} {b}");
        let (s, b) = ta
            .send(
                Method::PUT,
                &format!("{base}/{}/role", w.bob),
                Some("acme"),
                Some(json!({"role": "architect"})),
            )
            .await;
        assert!(s.is_success(), "{kind} set role: {s} {b}");
        let (s, b) = ta
            .send(
                Method::DELETE,
                &format!("{base}/{}", w.bob),
                Some("acme"),
                None,
            )
            .await;
        assert!(s.is_success(), "{kind} member remove: {s} {b}");
        let new: Vec<(String, String)> = audit(unit.clone())
            .await
            .into_iter()
            .filter(|r| !before.contains(r))
            .map(|(_, a, r)| (a, r))
            .collect();
        for expected in [
            ("role_granted", "techlead"),
            ("role_revoked", "techlead"),
            ("role_granted", "architect"),
            ("role_revoked", "architect"),
        ] {
            assert!(
                new.iter().any(|(a, r)| a == expected.0 && r == expected.1),
                "{kind}: no {expected:?} audit row in {new:?}"
            );
        }
    }

    // The MCP user-role tools.
    let before = audit(w.p2.clone()).await;
    let resp = ta
        .mcp_call(
            "governance_role_assign",
            ctx("acme"),
            json!({"user_id": w.bob, "unit_id": w.p2, "role": "developer"}),
        )
        .await;
    assert!(!mcp_refused(&resp), "assign: {resp}");
    let resp = ta
        .mcp_call(
            "governance_role_remove",
            ctx("acme"),
            json!({"user_id": w.bob, "unit_id": w.p2, "role": "developer"}),
        )
        .await;
    assert!(!mcp_refused(&resp), "remove: {resp}");
    let new: Vec<(String, String)> = audit(w.p2.clone())
        .await
        .into_iter()
        .filter(|r| !before.contains(r))
        .map(|(_, a, r)| (a, r))
        .collect();
    assert!(
        new.contains(&("role_granted".into(), "developer".into()))
            && new.contains(&("role_revoked".into(), "developer".into())),
        "MCP role tools wrote {new:?}"
    );
    w.teardown().await;
}

/// Left-over: the GitHub sync locks are shared by every replica (Postgres
/// advisory locks), not per process: a sync held anywhere makes another
/// replica answer 409.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_github_sync_locks_are_shared_between_replicas() {
    let w = World::build("r4_sync_locks").await;
    // Another replica (here: a plain session) holds the tenant's sync lock.
    let mut holder = w.env.pool.acquire().await.expect("connection");
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('aeterna:github-sync:' || $1, 0))",
    )
    .bind(&w.acme)
    .fetch_one(&mut *holder)
    .await
    .expect("lock");
    assert!(locked);
    let (s, b) = w
        .admin
        .post(
            &format!("/admin/tenants/{}/sync/github", w.acme),
            Some("acme"),
            json!({}),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "tenant sync while another replica syncs: {b}"
    );
    // The all-tenants sync skips (reports) the tenant being synced.
    let locked_all: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('aeterna:github-sync:all', 0))",
    )
    .fetch_one(&mut *holder)
    .await
    .expect("lock");
    assert!(locked_all);
    let (s, b) = w.admin.post("/admin/sync/github", None, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "second all-tenants sync: {b}");
    drop(holder);
    w.teardown().await;
}

/// Left-over: remediation requests and dead-letter items live in Redis,
/// shared by every replica: what one stores, another lists and approves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_lifecycle_stores_are_shared_between_replicas() {
    let w = World::build("r4_lifecycle_stores").await;
    let replica = w.env.server("replica-b", &ServerOpts::default()).await;
    let port = w.env.backends.as_ref().expect("backends").redis_port;
    let client = redis::Client::open(format!("redis://127.0.0.1:{port}")).expect("redis");
    let conn = std::sync::Arc::new(
        redis::aio::ConnectionManager::new(client)
            .await
            .expect("redis connection"),
    );
    // What a lifecycle task on some replica recorded.
    let remediations = storage::remediation_store::RedisRemediationStore::new(conn.clone());
    let id = remediations
        .create(mk_core::types::RemediationRequest {
            id: String::new(),
            request_type: "orphan_cleanup".into(),
            risk_tier: mk_core::types::RemediationRiskTier::RequireApproval,
            entity_type: "memory".into(),
            entity_ids: vec!["m1".into()],
            tenant_id: Some(w.acme.clone()),
            description: "d".into(),
            proposed_action: "delete".into(),
            detected_by: "e2e".into(),
            status: mk_core::types::RemediationStatus::Pending,
            created_at: chrono::Utc::now().timestamp(),
            reviewed_by: None,
            reviewed_at: None,
            resolution_notes: None,
            executed_at: None,
        })
        .await
        .expect("create");
    let dlq = storage::dead_letter::RedisDeadLetterQueue::new(conn.clone());
    let dead = dlq
        .add("sync_entry", "k1", &w.acme, "boom", 3, 3)
        .await
        .expect("dead letter");

    for base in [&w.server, &replica] {
        let admin = Api::new(base, ADMIN_LOGIN);
        let (s, b) = admin
            .send(Method::GET, "/admin/lifecycle/remediations", None, None)
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(
            b.to_string().contains(&id),
            "replica does not list {id}: {b}"
        );
        let (s, b) = admin
            .send(Method::GET, "/admin/lifecycle/dead-letter", None, None)
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(
            b.to_string().contains(&dead),
            "replica does not list {dead}: {b}"
        );
    }
    // Approved on replica b, seen approved on a.
    let (s, b) = Api::new(&replica, ADMIN_LOGIN)
        .post(
            &format!("/admin/lifecycle/remediations/{id}/approve"),
            None,
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = w
        .admin
        .send(
            Method::GET,
            &format!("/admin/lifecycle/remediations/{id}"),
            None,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "approved", "{b}");
    drop(replica);
    w.teardown().await;
}

/// Left-over: the unauthenticated auth endpoints are rate limited per
/// client, with the count shared by every replica (Redis).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn r4_auth_endpoints_are_rate_limited_across_replicas() {
    // The test client reaches the servers over loopback, as a proxy would:
    // one trusted hop makes the forwarded address the client.
    let opts = ServerOpts {
        extra_env: vec![
            ("AETERNA_AUTH_RATE_LIMIT_PER_MINUTE".into(), "5".into()),
            ("AETERNA_TRUSTED_PROXY_HOPS".into(), "1".into()),
        ],
        ..ServerOpts::default()
    };
    let w = World::build_with("r4_auth_rate", &opts).await;
    let replica = w.env.server("replica-b", &opts).await;
    let http = reqwest::Client::new();
    let mut statuses = Vec::new();
    for i in 0..8 {
        let base = if i % 2 == 0 {
            &w.server.base
        } else {
            &replica.base
        };
        let resp = http
            .post(format!("{base}/api/v1/auth/plugin/refresh"))
            .header("X-Forwarded-For", "203.0.113.9")
            .json(&json!({"refresh_token": format!("guess-{i}")}))
            .send()
            .await
            .expect("refresh");
        statuses.push(resp.status());
    }
    assert!(
        statuses[..5].iter().all(|s| *s == StatusCode::UNAUTHORIZED),
        "{statuses:?}"
    );
    assert!(
        statuses[5..]
            .iter()
            .all(|s| *s == StatusCode::TOO_MANY_REQUESTS),
        "the sixth guess within a minute, on any replica, must be refused: {statuses:?}"
    );
    // One client spending its limit does not spend anyone else's: another
    // client behind the same proxy is still answered.
    let resp = http
        .post(format!("{}/api/v1/auth/plugin/refresh", w.server.base))
        .header("X-Forwarded-For", "203.0.113.10")
        .json(&json!({"refresh_token": "another-client"}))
        .send()
        .await
        .expect("refresh");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // Nor do clients that cannot be told apart (no forwarded address, the
    // peer is the proxy) share the per-client limit: they are counted in
    // the proxy's own, higher window.
    for i in 0..8 {
        let resp = http
            .post(format!("{}/api/v1/auth/plugin/refresh", w.server.base))
            .json(&json!({"refresh_token": format!("unforwarded-{i}")}))
            .send()
            .await
            .expect("refresh");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "request {i} from behind the proxy was refused by the per-client limit"
        );
    }
    // Authenticated API traffic is not counted against it.
    let (s, b) = w
        .api("alice")
        .send(Method::GET, "/auth/session", Some("acme"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    drop(replica);
    w.teardown().await;
}
