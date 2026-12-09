//! With an OPAL fetcher configured, cached entities outlive a fetcher outage
//! only up to the configured staleness; then every check fails (closed).

use std::time::Duration;

use adapters::auth::cedar::CedarAuthorizer;
use mk_core::traits::AuthorizationService;
use mk_core::types::{Role, TenantContext, TenantId, UserId};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const POLICY: &str = r#"
    permit(principal in Aeterna::Role::"Admin", action == Aeterna::Action::"View", resource == Unit::"data");
"#;

fn admin() -> TenantContext {
    let mut ctx = TenantContext::new(
        TenantId::new("t1".into()).unwrap(),
        UserId::new("u1".into()).unwrap(),
    );
    ctx.roles = vec![Role::Admin.into()];
    ctx
}

#[tokio::test]
async fn an_unreachable_fetcher_fails_closed_once_the_cache_is_too_old() {
    let opal = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"entities": []})))
        .up_to_n_times(1)
        .mount(&opal)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/all"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&opal)
        .await;

    let authz = CedarAuthorizer::new(POLICY, "{}")
        .unwrap()
        .with_opal_fetcher(opal.uri())
        .with_cache_ttl(Duration::from_millis(50))
        .with_max_staleness(Duration::from_millis(400));
    let ctx = admin();

    assert!(
        authz
            .check_permission(&ctx, "View", "Unit::\"data\"")
            .await
            .unwrap()
    );
    // Past the TTL the fetcher fails; the cache is still young enough.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        authz
            .check_permission(&ctx, "View", "Unit::\"data\"")
            .await
            .unwrap()
    );
    // Past the staleness bound: no decision.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        authz
            .check_permission(&ctx, "View", "Unit::\"data\"")
            .await
            .is_err()
    );
}
