//! Integration tests for `PgTrajectoryStore` against a real PostgreSQL
//! instance (testcontainers). Requires Docker, hence `#[ignore]`:
//! `cargo test -p storage --test trajectory_store_integration -- --ignored`.

use std::sync::Arc;
use std::time::Duration;

use mk_core::types::{
    MemoryLayer, MemoryOperation, RewardSignal, RewardType, TenantContext, TenantId, UserId,
};
use sqlx::postgres::PgPoolOptions;
use storage::postgres::PostgresBackend;
use storage::trajectory_store::{
    InMemoryTrajectoryStore, PgTrajectoryStore, TrajectoryRecord, TrajectoryStore,
};

fn ctx(tenant: &str) -> TenantContext {
    TenantContext::new(
        TenantId::new(tenant.to_string()).expect("tenant id"),
        UserId::new("u1".to_string()).expect("user id"),
    )
}

/// A backend whose pool connects as `aeterna_app` (NOBYPASSRLS), so row level
/// security is really enforced. The fixture itself is a superuser, which
/// bypasses RLS.
async fn app_backend(url: &str) -> Arc<PostgresBackend> {
    let su = PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await
        .expect("superuser pool");
    sqlx::query("ALTER ROLE aeterna_app WITH PASSWORD 'apppw'")
        .execute(&su)
        .await
        .expect("set aeterna_app password");
    let parsed = url::Url::parse(url).expect("fixture url");
    let app_url = format!(
        "postgres://aeterna_app:apppw@{}:{}{}",
        parsed.host_str().unwrap_or("localhost"),
        parsed.port().unwrap_or(5432),
        parsed.path()
    );
    let app_pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&app_url)
        .await
        .expect("aeterna_app pool");
    Arc::new(PostgresBackend::from_pool(app_pool))
}

/// Reward fields that the table persists, so a round trip is exact.
fn reward(score: f32, kind: RewardType, at: i64, reasoning: Option<&str>) -> RewardSignal {
    RewardSignal {
        reward_type: kind,
        score,
        reasoning: reasoning.map(ToString::to_string),
        agent_id: None,
        timestamp: at,
    }
}

fn rec(
    tenant: &str,
    episode: &str,
    memory: &str,
    layer: MemoryLayer,
    at: i64,
    reward_signal: Option<RewardSignal>,
) -> TrajectoryRecord {
    TrajectoryRecord {
        tenant_id: tenant.to_string(),
        user_id: "u1".to_string(),
        agent_id: None,
        episode_id: episode.to_string(),
        memory_id: memory.to_string(),
        layer,
        operation: if reward_signal.is_some() {
            MemoryOperation::Update
        } else {
            MemoryOperation::Retrieve
        },
        reasoning: reward_signal.as_ref().and_then(|r| r.reasoning.clone()),
        reward: reward_signal,
        query_text: Some(format!("query for {memory}")),
        created_at: at,
    }
}

fn fixture(tenant: &str) -> Vec<TrajectoryRecord> {
    let e = |n: &str| format!("{tenant}-{n}");
    vec![
        rec(tenant, &e("fail"), "m1", MemoryLayer::Session, 100, None),
        rec(
            tenant,
            &e("fail"),
            "m1",
            MemoryLayer::Session,
            110,
            Some(reward(
                -1.0,
                RewardType::Irrelevant,
                110,
                Some("wrong answer"),
            )),
        ),
        rec(
            tenant,
            &e("fail"),
            "m2",
            MemoryLayer::Session,
            120,
            Some(reward(-0.5, RewardType::Outdated, 120, None)),
        ),
        rec(
            tenant,
            &e("fail"),
            "m3",
            MemoryLayer::Session,
            130,
            Some(reward(
                0.75,
                RewardType::Helpful,
                130,
                Some("this fixed it"),
            )),
        ),
        rec(
            tenant,
            &e("ok"),
            "m4",
            MemoryLayer::Agent,
            200,
            Some(reward(1.0, RewardType::Helpful, 200, None)),
        ),
        rec(tenant, &e("org"), "m5", MemoryLayer::Org, 210, None),
        rec(tenant, &e("live"), "m6", MemoryLayer::Session, 5_000, None),
        rec(tenant, &e("old"), "m7", MemoryLayer::Session, 10, None),
    ]
}

/// A failed agent episode followed by project-layer activity in the same
/// episode (G1): still selected, layer Agent, project rewards not counted.
fn mixed_layer_fixture(tenant: &str) -> Vec<TrajectoryRecord> {
    let e = |n: &str| format!("{tenant}-{n}");
    vec![
        rec(
            tenant,
            &e("mixed"),
            "m8",
            MemoryLayer::Agent,
            300,
            Some(reward(-0.8, RewardType::Inaccurate, 300, None)),
        ),
        rec(
            tenant,
            &e("mixed"),
            "m9",
            MemoryLayer::Project,
            310,
            Some(reward(1.0, RewardType::Helpful, 310, None)),
        ),
        rec(tenant, &e("mixed"), "m9", MemoryLayer::Project, 320, None),
    ]
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn tenant_b_cannot_read_tenant_a_events_rls() {
    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let backend = app_backend(fx.url()).await;
    let store = PgTrajectoryStore::new(Arc::clone(&backend));
    let a = testing::unique_id("traj-a");
    let b = testing::unique_id("traj-b");
    for r in fixture(&a) {
        store.record(&ctx(&a), r).await.expect("record as A");
    }

    // Tenant A sees its events.
    assert_eq!(store.operation_count(&ctx(&a)).await.expect("count"), 8);
    assert_eq!(
        store
            .for_memory(&ctx(&a), "m1", 10)
            .await
            .expect("for_memory")
            .len(),
        2
    );

    // Tenant B sees none of them, through every read path.
    assert_eq!(store.operation_count(&ctx(&b)).await.expect("count"), 0);
    assert!(
        store
            .for_memory(&ctx(&b), "m1", 10)
            .await
            .expect("ok")
            .is_empty()
    );
    assert!(
        store
            .episode(&ctx(&b), &format!("{a}-fail"))
            .await
            .expect("ok")
            .is_empty()
    );
    assert!(
        store
            .closed_episodes(&ctx(&b), &[MemoryLayer::Session], 0, i64::MAX, 100)
            .await
            .expect("ok")
            .is_empty()
    );
    assert_eq!(
        store
            .reward_stats(&ctx(&b), "m1", 0)
            .await
            .expect("ok")
            .negative,
        0
    );

    // The policy, not only the WHERE clause, protects the rows: a raw query
    // without any tenant context matches nothing on the NOBYPASSRLS pool...
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM memory_trajectory_events")
        .fetch_one(backend.pool())
        .await
        .expect("raw count");
    assert_eq!(visible, 0, "no app.tenant_id set => RLS hides every row");

    // ...and a write for another tenant is rejected by WITH CHECK.
    let mut tx = backend.pool().begin().await.expect("tx");
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(&b)
        .execute(&mut *tx)
        .await
        .expect("set guc");
    let cross = sqlx::query(
        "INSERT INTO memory_trajectory_events \
         (tenant_id, user_id, episode_id, memory_id, memory_layer, operation, created_at) \
         VALUES ($1, 'u', 'e', 'm', 'Session', 'add', 1)",
    )
    .bind(&a)
    .execute(&mut *tx)
    .await;
    assert!(
        cross.is_err(),
        "inserting a row of tenant A under tenant B must fail"
    );
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn episode_aggregation_matches_the_in_memory_store() {
    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let backend = Arc::new(PostgresBackend::new(fx.url()).await.expect("backend"));
    let pg = PgTrajectoryStore::new(backend);
    let mem = InMemoryTrajectoryStore::new();
    let tenant = testing::unique_id("traj-agg");
    let c = ctx(&tenant);
    for r in fixture(&tenant)
        .into_iter()
        .chain(mixed_layer_fixture(&tenant))
    {
        pg.record(&c, r.clone()).await.expect("pg record");
        mem.record(&c, r).await.expect("mem record");
    }

    assert_eq!(
        pg.operation_count(&c).await.expect("pg"),
        mem.operation_count(&c).await.expect("mem")
    );

    let layers = [MemoryLayer::Session, MemoryLayer::Agent];
    for (since, before) in [
        (0, 1_000),
        (100, 1_000),
        (0, 125),
        (150, 6_000),
        (0, i64::MAX),
    ] {
        let p = pg
            .closed_episodes(&c, &layers, since, before, 50)
            .await
            .expect("pg closed");
        let m = mem
            .closed_episodes(&c, &layers, since, before, 50)
            .await
            .expect("mem closed");
        assert_eq!(p.len(), m.len(), "window ({since}, {before})");
        for (a, b) in p.iter().zip(m.iter()) {
            assert_eq!(a.episode_id, b.episode_id);
            assert_eq!(a.layer, b.layer);
            assert_eq!(a.events, b.events);
            assert_eq!(a.negative_rewards, b.negative_rewards);
            assert_eq!(a.last_event_at, b.last_event_at);
            assert!((a.reward_sum - b.reward_sum).abs() < 1e-5);
        }
    }
    let all = pg
        .closed_episodes(&c, &layers, 0, 1_000, 50)
        .await
        .expect("pg closed");
    let mixed = all
        .iter()
        .find(|e| e.episode_id == format!("{tenant}-mixed"))
        .expect("the mixed agent/project episode is selected");
    assert_eq!(mixed.layer, MemoryLayer::Agent);
    assert_eq!((mixed.events, mixed.negative_rewards), (3, 1));
    assert!((mixed.reward_sum - -0.8).abs() < 1e-5, "{mixed:?}");
    assert_eq!(mixed.last_event_at, 320);

    let limited = pg
        .closed_episodes(&c, &layers, 0, 1_000, 1)
        .await
        .expect("limit");
    assert_eq!(limited.len(), 1);

    let fail = format!("{tenant}-fail");
    assert_eq!(
        pg.episode(&c, &fail).await.expect("pg episode"),
        mem.episode(&c, &fail).await.expect("mem episode")
    );
    assert_eq!(
        pg.for_memory(&c, "m1", 1).await.expect("pg"),
        mem.for_memory(&c, "m1", 1).await.expect("mem")
    );
    for memory in ["m1", "m2", "m3", "m4", "nope"] {
        let p = pg.reward_stats(&c, memory, 0).await.expect("pg stats");
        let m = mem.reward_stats(&c, memory, 0).await.expect("mem stats");
        assert_eq!(
            (p.positive, p.negative),
            (m.positive, m.negative),
            "{memory}"
        );
        assert!((p.mean - m.mean).abs() < 1e-5, "{memory}");
    }
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn purge_older_than_deletes_old_events_under_rls() {
    use storage::trajectory_store::TrajectoryRetention;

    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let backend = app_backend(fx.url()).await;
    let store = PgTrajectoryStore::new(Arc::clone(&backend));
    let a = testing::unique_id("traj-purge-a");
    let b = testing::unique_id("traj-purge-b");
    for (tenant, at) in [(&a, 100), (&a, 200), (&a, 300), (&b, 100)] {
        store
            .record(
                &ctx(tenant),
                rec(tenant, "e", "m", MemoryLayer::Project, at, None),
            )
            .await
            .expect("record");
    }
    assert_eq!(
        store.purge_older_than(&ctx(&a), 300).await.expect("purge"),
        2
    );
    assert_eq!(store.operation_count(&ctx(&a)).await.expect("count"), 1);
    assert_eq!(
        store.operation_count(&ctx(&b)).await.expect("count"),
        1,
        "the other tenant keeps its events"
    );
}
