use storage::tenant_store::{TenantResolutionError, TenantStore};
use testing::{postgres, unique_id};

async fn setup_pool() -> Option<sqlx::PgPool> {
    let fixture = postgres().await?;
    let _pool = sqlx::PgPool::connect(fixture.url())
        .await
        .expect("connect to testcontainer");

    storage::postgres::PostgresBackend::new(fixture.url())
        .await
        .ok()?
        .initialize_schema()
        .await
        .ok()?;

    let pool = sqlx::PgPool::connect(fixture.url())
        .await
        .expect("reconnect");
    Some(pool)
}

/// A verified domain maps to one tenant only: the unique index on
/// `lower(domain)` (migration 031) refuses a second tenant's claim, so the
/// email-based resolution can never be ambiguous and keeps the first owner.
#[tokio::test]
async fn resolve_verified_tenant_fails_closed_when_domain_mapping_is_ambiguous() {
    let Some(pool) = setup_pool().await else {
        eprintln!("Skipping: Docker not available");
        return;
    };
    let store = TenantStore::new(pool);

    let slug_a = unique_id("tenant-ambig-a");
    let slug_b = unique_id("tenant-ambig-b");
    store.create_tenant(&slug_a, &slug_a).await.unwrap();
    store.create_tenant(&slug_b, &slug_b).await.unwrap();
    let domain = format!("{}.example.com", unique_id("shared"));

    store
        .add_verified_domain_mapping(&slug_a, &domain)
        .await
        .unwrap();
    store
        .add_verified_domain_mapping(&slug_b, &domain.to_uppercase())
        .await
        .expect_err("a second tenant must not claim a verified domain");

    let resolved = store
        .resolve_verified_tenant(None, Some(&format!("user@{domain}")))
        .await
        .expect("the domain still resolves to its first owner");
    assert_eq!(resolved.tenant.slug, slug_a);
}

#[tokio::test]
async fn resolve_verified_tenant_reports_missing_mapping_when_absent() {
    let Some(pool) = setup_pool().await else {
        eprintln!("Skipping: Docker not available");
        return;
    };
    let store = TenantStore::new(pool);

    let err = store
        .resolve_verified_tenant(None, Some("user@missing.example.com"))
        .await
        .expect_err("missing verified mappings must fail closed");

    match err {
        TenantResolutionError::MissingVerifiedMapping => {}
        other => panic!("expected MissingVerifiedMapping, got {other:?}"),
    }
}
