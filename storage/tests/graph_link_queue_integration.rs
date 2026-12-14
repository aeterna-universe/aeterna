//! Integration tests for `PgGraphLinkQueue` against a real PostgreSQL
//! instance (testcontainers). Requires Docker, hence `#[ignore]`:
//! `cargo test -p storage --test graph_link_queue_integration -- --ignored`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mk_core::types::MemoryLayer;
use sqlx::postgres::PgPoolOptions;
use storage::graph_link_queue::{
    GraphLinkQueue, JobStatus, LlmJobBudget, PgGraphLinkQueue, QueueError,
};

/// `claim` is global across tenants by design, and every test shares one
/// database: a test whose claimer leases another test's jobs (and then
/// ignores them because they belong to a different tenant) would starve
/// that test for the lease duration. Tests in this binary therefore run
/// one at a time; the guard is held for the whole test body.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn fixture() -> (
    tokio::sync::MutexGuard<'static, ()>,
    sqlx::PgPool,
    Arc<PgGraphLinkQueue>,
) {
    let guard = SERIAL.lock().await;
    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let pool = PgPoolOptions::new()
        .max_connections(30)
        .connect(fx.url())
        .await
        .expect("pool");
    let q = Arc::new(PgGraphLinkQueue::new(pool.clone()));
    (guard, pool, q)
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn three_concurrent_claimers_process_each_job_exactly_once() {
    let (_serial, pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-tenant");
    for i in 0..100 {
        assert!(
            q.enqueue(
                &tenant,
                &format!("mem-{i}"),
                MemoryLayer::Project,
                &std::collections::BTreeMap::new()
            )
            .await
            .unwrap()
        );
    }
    // Enqueue is idempotent.
    assert!(
        !q.enqueue(
            &tenant,
            "mem-0",
            MemoryLayer::Project,
            &std::collections::BTreeMap::new()
        )
        .await
        .unwrap()
    );

    let mut handles = Vec::new();
    for w in 0..3 {
        let q = Arc::clone(&q);
        let tenant = tenant.clone();
        handles.push(tokio::spawn(async move {
            let owner = format!("worker-{w}");
            let mut mine = Vec::new();
            loop {
                // Per-tenant cap is high so only SKIP LOCKED limits claims.
                let jobs = q
                    .claim(&owner, Duration::from_mins(1), 5, 1_000, 5)
                    .await
                    .unwrap();
                if jobs.is_empty() {
                    break;
                }
                for j in jobs.into_iter().filter(|j| j.tenant_id == tenant) {
                    q.complete(j.id, &owner, JobStatus::Done).await.unwrap();
                    mine.push(j.memory_id);
                }
            }
            mine
        }));
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for h in handles {
        for m in h.await.unwrap() {
            *seen.entry(m).or_default() += 1;
        }
    }
    assert_eq!(seen.len(), 100);
    assert!(seen.values().all(|&n| n == 1), "a job was processed twice");

    let done: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM graph_link_jobs WHERE tenant_id = $1 AND status = 'done'",
    )
    .bind(&tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(done, 100);
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn expired_lease_is_reclaimed_and_stale_owner_cannot_overwrite() {
    let (_serial, pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-lease");
    q.enqueue(
        &tenant,
        "mem-a",
        MemoryLayer::User,
        &std::collections::BTreeMap::new(),
    )
    .await
    .unwrap();

    let first = q
        .claim("owner-1", Duration::from_mins(1), 1000, 1000, 5)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.tenant_id == tenant)
        .expect("claimed");
    // Force the lease to expire.
    sqlx::query(
        "UPDATE graph_link_jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(first.id)
    .execute(&pool)
    .await
    .unwrap();

    let second = q
        .claim("owner-2", Duration::from_mins(1), 1000, 1000, 5)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == first.id)
        .expect("reclaimed by owner-2");
    assert_eq!(second.lease_owner.as_deref(), Some("owner-2"));

    // Stale owner: complete is a no-op, fail reports lease loss.
    q.complete(first.id, "owner-1", JobStatus::Done)
        .await
        .unwrap();
    assert!(matches!(
        q.fail(first.id, "owner-1", "late", 5).await,
        Err(QueueError::LeaseLost { .. })
    ));
    let status: String = sqlx::query_scalar("SELECT status FROM graph_link_jobs WHERE id = $1")
        .bind(first.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "leased");

    q.complete(first.id, "owner-2", JobStatus::Done)
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM graph_link_jobs WHERE id = $1")
        .bind(first.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "done");
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn fail_backs_off_then_dies_and_defer_keeps_attempts() {
    let (_serial, pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-fail");
    q.enqueue(
        &tenant,
        "mem-f",
        MemoryLayer::Team,
        &std::collections::BTreeMap::new(),
    )
    .await
    .unwrap();
    let claim = || async {
        q.claim("w", Duration::from_mins(1), 1000, 1000, 5)
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.tenant_id == tenant)
    };
    let job = claim().await.expect("claimed");
    assert_eq!(
        q.fail(job.id, "w", "boom", 2).await.unwrap(),
        JobStatus::Pending
    );
    assert!(claim().await.is_none(), "backoff must delay re-claim");

    sqlx::query("UPDATE graph_link_jobs SET not_before = now() WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();
    let job = claim().await.expect("claimed again");
    assert_eq!(job.attempts, 1);
    assert_eq!(
        q.fail(job.id, "w", "boom", 2).await.unwrap(),
        JobStatus::Dead
    );

    // defer: no attempt counted.
    let t2 = testing::unique_id("lq-defer");
    q.enqueue(
        &t2,
        "mem-d",
        MemoryLayer::Team,
        &std::collections::BTreeMap::new(),
    )
    .await
    .unwrap();
    let j = q
        .claim("w", Duration::from_mins(1), 1000, 1000, 5)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.tenant_id == t2)
        .unwrap();
    q.defer(j.id, "w", chrono::Utc::now() + chrono::Duration::hours(1))
        .await
        .unwrap();
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM graph_link_jobs WHERE id = $1")
            .bind(j.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts), ("pending", 0));
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn budget_allows_exactly_n_under_ten_concurrent_callers() {
    let (_serial, _pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-budget");
    const LIMIT: u32 = 25;
    let mut handles = Vec::new();
    for _ in 0..10 {
        let q = Arc::clone(&q);
        let tenant = tenant.clone();
        handles.push(tokio::spawn(async move {
            let mut granted = 0u32;
            for _ in 0..10 {
                if q.try_consume(&tenant, "graph_linker", LIMIT).await.unwrap() {
                    granted += 1;
                }
            }
            granted
        }));
    }
    let mut total = 0;
    for h in handles {
        total += h.await.unwrap();
    }
    assert_eq!(
        total, LIMIT,
        "exactly LIMIT consumes may succeed per window"
    );
    assert!(!q.try_consume(&tenant, "graph_linker", LIMIT).await.unwrap());
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn concurrent_claimers_never_exceed_the_per_tenant_cap() {
    let (_serial, pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-cap");
    for i in 0..30 {
        q.enqueue(
            &tenant,
            &format!("mem-{i}"),
            MemoryLayer::User,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
    }
    // Ten claimers race with a cap of 3 for this tenant and never complete.
    let mut handles = Vec::new();
    for w in 0..10 {
        let q = Arc::clone(&q);
        handles.push(tokio::spawn(async move {
            q.claim(&format!("w-{w}"), Duration::from_mins(5), 10, 3, 5)
                .await
                .unwrap()
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let leased: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM graph_link_jobs WHERE tenant_id = $1 AND status = 'leased'",
    )
    .bind(&tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(leased, 3);
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn crashed_leases_count_attempts_until_dead() {
    let (_serial, pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-poison");
    q.enqueue(
        &tenant,
        "poison",
        MemoryLayer::User,
        &std::collections::BTreeMap::new(),
    )
    .await
    .unwrap();
    let mut leases = 0;
    for _ in 0..10 {
        let got: Vec<_> = q
            .claim("w", Duration::from_mins(1), 1000, 1000, 3)
            .await
            .unwrap()
            .into_iter()
            .filter(|j| j.tenant_id == tenant)
            .collect();
        if got.is_empty() {
            break;
        }
        leases += 1;
        sqlx::query(
            "UPDATE graph_link_jobs SET lease_expires_at = now() - interval '1 second' \
             WHERE tenant_id = $1",
        )
        .bind(&tenant)
        .execute(&pool)
        .await
        .unwrap();
    }
    // A sweep claim marks it dead.
    q.claim("w", Duration::from_mins(1), 1000, 1000, 3)
        .await
        .unwrap();
    assert_eq!(leases, 3);
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM graph_link_jobs WHERE tenant_id = $1")
            .bind(&tenant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts), ("dead", 3));
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers Postgres)"]
async fn zero_budget_never_grants_and_windows_are_collected() {
    let (_serial, _pool, q) = fixture().await;
    let tenant = testing::unique_id("lq-zero");
    assert!(!q.try_consume(&tenant, "graph_linker", 0).await.unwrap());
    assert!(q.try_consume(&tenant, "graph_linker", 1).await.unwrap());
    // Nothing is older than an hour yet; everything is older than zero.
    assert_eq!(q.gc_windows(Duration::from_hours(1)).await.unwrap(), 0);
    assert!(q.gc_windows(Duration::ZERO).await.unwrap() >= 1);
}
