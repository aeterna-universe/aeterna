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
        admin.add_project_member("acme", &p1, &alice).await;
        admin.add_project_member("acme", &p2, &bob).await;
        admin.add_project_member("other", &pb, &dave).await;
        for (tenant, user, role, rtype, rid) in [
            ("acme", &carol, "Admin", "project", &p3),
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
            json!({"content": "alice project convention", "path": "alice-convention", "layer": "project"}),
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
