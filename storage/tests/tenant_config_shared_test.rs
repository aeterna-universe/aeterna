//! Tenant configuration documents are shared state (F6): two providers on
//! one database (two replicas) see each other's changes within the cache
//! time, and a document survives a new provider (a restart).

use std::collections::BTreeMap;
use std::sync::Arc;

use mk_core::traits::TenantConfigProvider;
use mk_core::types::{TenantConfigDocument, TenantConfigField, TenantConfigOwnership, TenantId};
use storage::secret_backend::InMemorySecretBackend;
use storage::tenant_config_provider::{CACHE_TTL, KubernetesTenantConfigProvider};
use testing::postgres;

fn replica(pool: &sqlx::PgPool) -> KubernetesTenantConfigProvider {
    KubernetesTenantConfigProvider::new("default".into(), Arc::new(InMemorySecretBackend::new()))
        .with_postgres(pool.clone())
}

fn doc(tenant: &TenantId, value: &str) -> TenantConfigDocument {
    let mut fields = BTreeMap::new();
    fields.insert(
        "team_note".to_string(),
        TenantConfigField {
            ownership: TenantConfigOwnership::Tenant,
            value: serde_json::json!(value),
        },
    );
    TenantConfigDocument {
        tenant_id: tenant.clone(),
        fields,
        secret_references: BTreeMap::new(),
    }
}

#[tokio::test]
async fn a_document_written_on_one_replica_is_served_by_another() {
    let Some(fixture) = postgres().await else {
        eprintln!("skipping: requires Docker (Postgres)");
        return;
    };
    let pool = sqlx::PgPool::connect(fixture.url())
        .await
        .expect("connect to the Postgres fixture");
    storage::migrations::apply_all(&pool)
        .await
        .expect("migrations");
    let tenant = TenantId::new(uuid::Uuid::new_v4().to_string()).expect("tenant");
    let a = replica(&pool);
    let b = replica(&pool);

    assert!(b.get_config(&tenant).await.expect("b reads").is_none());
    a.upsert_config(doc(&tenant, "from-a"))
        .await
        .expect("a writes");
    tokio::time::sleep(CACHE_TTL + std::time::Duration::from_millis(200)).await;
    let seen = b
        .get_config(&tenant)
        .await
        .expect("b reads")
        .expect("b sees it");
    assert_eq!(seen.fields["team_note"].value, serde_json::json!("from-a"));

    b.upsert_config(doc(&tenant, "from-b"))
        .await
        .expect("b writes");
    tokio::time::sleep(CACHE_TTL + std::time::Duration::from_millis(200)).await;
    let seen = a
        .get_config(&tenant)
        .await
        .expect("a reads")
        .expect("a sees it");
    assert_eq!(seen.fields["team_note"].value, serde_json::json!("from-b"));

    let restarted = replica(&pool);
    assert!(
        restarted
            .list_configs()
            .await
            .expect("list")
            .iter()
            .any(|d| d.tenant_id == tenant),
        "the document survives a restart"
    );
}
