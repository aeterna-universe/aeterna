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
