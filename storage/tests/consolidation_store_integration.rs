//! Integration tests for the Postgres consolidation stores
//! (`PgConsolidationLedger`, `PgCompactionStore`, `PgConsolidationCursor`) and
//! the tenant purge of their tables. Requires Docker, hence `#[ignore]`:
//! `cargo test -p storage --test consolidation_store_integration -- --ignored`.

use std::sync::Arc;
use std::time::Duration;

use mk_core::types::{MemoryLayer, TenantContext, TenantId, UserId};
use sqlx::postgres::PgPoolOptions;
use storage::cascade::CascadeDeleter;
use storage::consolidation_store::{
    BeginOutcome, CompactionStore, ConsolidationCursor, ConsolidationLedger, JobKind, LedgerError,
    LedgerStatus, PgCompactionStore, PgConsolidationCursor, PgConsolidationLedger,
};
use storage::postgres::PostgresBackend;
use storage::trajectory_store::{PgTrajectoryStore, TrajectoryRecord, TrajectoryStore};

const LEASE: Duration = Duration::from_mins(10);

fn ctx(tenant: &str) -> TenantContext {
    TenantContext::new(
        TenantId::new(tenant.to_string()).expect("tenant id"),
        UserId::new("system:consolidation".to_string()).expect("user id"),
    )
}

async fn backend() -> (Arc<PostgresBackend>, sqlx::PgPool) {
    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(fx.url())
        .await
        .expect("pool");
    (Arc::new(PostgresBackend::from_pool(pool.clone())), pool)
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn three_concurrent_try_begin_calls_start_exactly_one() {
    let (backend, _) = backend().await;
    let ledger = Arc::new(PgConsolidationLedger::new(backend));
    let tenant = testing::unique_id("led-conc");

    let mut handles = Vec::new();
    for w in 0..3 {
        let ledger = Arc::clone(&ledger);
        let tenant = tenant.clone();
        handles.push(tokio::spawn(async move {
            ledger
                .try_begin(
                    &ctx(&tenant),
                    JobKind::HindsightReplay,
                    "episode-1",
                    &format!("pod-{w}"),
                    LEASE,
                    3,
                    None,
                )
                .await
                .expect("try_begin")
        }));
    }
    let mut outcomes = Vec::new();
    for h in handles {
        outcomes.push(h.await.expect("join"));
    }
    let started = outcomes
        .iter()
        .filter(|o| matches!(o, BeginOutcome::Started { attempt: 1 }))
        .count();
    let leased = outcomes
        .iter()
        .filter(|o| matches!(o, BeginOutcome::LeasedElsewhere))
        .count();
    assert_eq!(started, 1, "exactly one Started: {outcomes:?}");
    assert_eq!(leased, 2, "the others see a live lease: {outcomes:?}");
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn ledger_state_machine_matches_the_in_memory_semantics() {
    let (backend, _) = backend().await;
    let ledger = PgConsolidationLedger::new(backend);
    let tenant = testing::unique_id("led-sm");
    let c = ctx(&tenant);
    let k = JobKind::RewardProposal;

    // fresh -> Started{1}; keeps the branch name in result_ref
    assert_eq!(
        ledger
            .try_begin(&c, k, "m1", "a", LEASE, 2, Some("governance/propose-m1"))
            .await
            .expect("begin"),
        BeginOutcome::Started { attempt: 1 }
    );
    // live lease -> LeasedElsewhere
    assert_eq!(
        ledger
            .try_begin(&c, k, "m1", "b", LEASE, 2, None)
            .await
            .expect("begin"),
        BeginOutcome::LeasedElsewhere
    );
    // finish by a stranger is rejected, by the owner works
    assert!(matches!(
        ledger
            .finish(
                &c,
                k,
                "m1",
                "b",
                LedgerStatus::Failed,
                None,
                None,
                Some("x")
            )
            .await,
        Err(LedgerError::LeaseLost { .. })
    ));
    ledger
        .finish(
            &c,
            k,
            "m1",
            "a",
            LedgerStatus::Failed,
            None,
            None,
            Some("git down"),
        )
        .await
        .expect("finish failed");
    // failed below max -> Started{2}, stored result_ref kept
    assert_eq!(
        ledger
            .try_begin(&c, k, "m1", "b", LEASE, 2, Some("governance/other"))
            .await
            .expect("begin"),
        BeginOutcome::Started { attempt: 2 }
    );
    let row = ledger.get(&c, k, "m1").await.expect("get").expect("row");
    assert_eq!(row.result_ref.as_deref(), Some("governance/propose-m1"));
    assert_eq!(row.attempts, 2);
    ledger
        .finish(
            &c,
            k,
            "m1",
            "b",
            LedgerStatus::Failed,
            None,
            None,
            Some("git down"),
        )
        .await
        .expect("finish failed");
    // failed at max -> dead
    assert_eq!(
        ledger
            .try_begin(&c, k, "m1", "c", LEASE, 2, None)
            .await
            .expect("begin"),
        BeginOutcome::AlreadyHandled(LedgerStatus::Dead)
    );

    // terminal rows are not redone; override sets rejected on a proposed row
    ledger
        .try_begin(&c, k, "m2", "a", LEASE, 3, None)
        .await
        .expect("begin");
    ledger
        .finish(
            &c,
            k,
            "m2",
            "a",
            LedgerStatus::Proposed,
            None,
            Some(17),
            None,
        )
        .await
        .expect("finish proposed");
    assert_eq!(
        ledger
            .try_begin(&c, k, "m2", "b", LEASE, 3, None)
            .await
            .expect("begin"),
        BeginOutcome::AlreadyHandled(LedgerStatus::Proposed)
    );
    assert!(
        ledger
            .override_status(&c, k, "m2", LedgerStatus::Rejected)
            .await
            .expect("override")
    );
    let row = ledger.get(&c, k, "m2").await.expect("get").expect("row");
    assert_eq!(
        (row.status, row.pr_number),
        (LedgerStatus::Rejected, Some(17))
    );

    // abandon deletes only a running row of the owner
    ledger
        .try_begin(&c, k, "m3", "a", LEASE, 3, None)
        .await
        .expect("begin");
    ledger.abandon(&c, k, "m3", "b").await.expect("abandon");
    assert!(ledger.get(&c, k, "m3").await.expect("get").is_some());
    ledger.abandon(&c, k, "m3", "a").await.expect("abandon");
    assert!(ledger.get(&c, k, "m3").await.expect("get").is_none());

    // another tenant does not see the rows
    assert!(
        ledger
            .get(&ctx(&testing::unique_id("led-other")), k, "m1")
            .await
            .expect("get")
            .is_none()
    );
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn expired_lease_is_taken_over_and_the_old_owner_loses_it() {
    let (backend, _) = backend().await;
    let ledger = PgConsolidationLedger::new(backend);
    let c = ctx(&testing::unique_id("led-exp"));
    let k = JobKind::Compaction;
    ledger
        .try_begin(&c, k, "cluster", "a", Duration::from_millis(200), 3, None)
        .await
        .expect("begin");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        ledger
            .try_begin(&c, k, "cluster", "b", LEASE, 3, None)
            .await
            .expect("begin"),
        BeginOutcome::Started { attempt: 2 }
    );
    assert!(matches!(
        ledger
            .finish(&c, k, "cluster", "a", LedgerStatus::Done, None, None, None)
            .await,
        Err(LedgerError::LeaseLost { .. })
    ));
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn unique_source_constraint_rejects_a_second_summary_for_the_same_source() {
    let (backend, pool) = backend().await;
    let store = PgCompactionStore::new(backend);
    let tenant = testing::unique_id("cmp-uniq");
    let c = ctx(&tenant);
    let members = |ids: &[&str]| -> Vec<(String, MemoryLayer)> {
        ids.iter()
            .map(|i| ((*i).to_string(), MemoryLayer::Session))
            .collect()
    };

    store
        .add_members(&c, "cmp_a", &members(&["m1", "m2"]))
        .await
        .expect("first summary");
    // Same summary again: idempotent.
    store
        .add_members(&c, "cmp_a", &members(&["m1", "m2", "m3"]))
        .await
        .expect("idempotent");
    assert_eq!(store.members(&c, "cmp_a").await.expect("members").len(), 3);
    assert_eq!(
        store
            .summary_of(&c, "m2")
            .await
            .expect("summary_of")
            .as_deref(),
        Some("cmp_a")
    );

    // A second summary for m2: rejected, and nothing of it is recorded.
    let err = store
        .add_members(&c, "cmp_b", &members(&["m9", "m2"]))
        .await
        .expect_err("m2 already belongs to cmp_a");
    assert!(matches!(err, LedgerError::SourceAlreadyCompacted(ref id) if id == "m2"));
    assert!(
        store
            .members(&c, "cmp_b")
            .await
            .expect("members")
            .is_empty()
    );

    // The database constraint itself (bypassing the pre-check).
    let raw = sqlx::query(
        "INSERT INTO memory_compaction_members \
         (tenant_id, summary_id, source_id, source_layer, position, created_at) \
         VALUES ($1, 'cmp_b', 'm1', 'Session', 0, 1)",
    )
    .bind(&tenant)
    .execute(&pool)
    .await;
    match raw {
        Err(sqlx::Error::Database(e)) => assert_eq!(e.code().as_deref(), Some("23505")),
        other => panic!("expected a unique violation, got {other:?}"),
    }

    // remove_summary frees the sources.
    let removed = store.remove_summary(&c, "cmp_a").await.expect("remove");
    assert_eq!(removed.len(), 3);
    assert!(store.summary_of(&c, "m1").await.expect("ok").is_none());
    store
        .add_members(&c, "cmp_b", &members(&["m1"]))
        .await
        .expect("m1 is free again");
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn cursor_persists_and_rotates() {
    let (_, pool) = backend().await;
    let cursor = PgConsolidationCursor::new(pool);
    let all: Vec<String> = ["tc", "ta", "tb"].iter().map(ToString::to_string).collect();
    // The cursor table is shared per job kind, so start from a known state.
    cursor
        .advance(JobKind::Compaction, "")
        .await
        .expect("reset");
    assert_eq!(
        cursor
            .tenants_from_cursor(JobKind::Compaction, &all)
            .await
            .expect("from cursor"),
        vec!["ta", "tb", "tc"]
    );
    cursor
        .advance(JobKind::Compaction, "ta")
        .await
        .expect("advance");
    assert_eq!(
        cursor
            .tenants_from_cursor(JobKind::Compaction, &all)
            .await
            .expect("from cursor"),
        vec!["tb", "tc", "ta"]
    );
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn tenant_purge_deletes_consolidation_rows_of_that_tenant_only() {
    let (backend, pool) = backend().await;
    let ledger = PgConsolidationLedger::new(Arc::clone(&backend));
    let compaction = PgCompactionStore::new(Arc::clone(&backend));
    let trajectories = PgTrajectoryStore::new(Arc::clone(&backend));
    let doomed = testing::unique_id("purge-a");
    let kept = testing::unique_id("purge-b");

    for tenant in [&doomed, &kept] {
        let c = ctx(tenant);
        ledger
            .try_begin(&c, JobKind::HindsightReplay, "ep", "o", LEASE, 3, None)
            .await
            .expect("ledger");
        compaction
            .add_members(&c, "cmp_x", &[("m1".to_string(), MemoryLayer::Session)])
            .await
            .expect("members");
        trajectories
            .record(
                &c,
                TrajectoryRecord {
                    tenant_id: tenant.clone(),
                    user_id: "u".to_string(),
                    agent_id: None,
                    episode_id: "ep".to_string(),
                    memory_id: "m1".to_string(),
                    layer: MemoryLayer::Session,
                    operation: mk_core::types::MemoryOperation::Add,
                    reward: None,
                    query_text: None,
                    reasoning: None,
                    created_at: 1,
                },
            )
            .await
            .expect("trajectory");
    }

    let deleter = CascadeDeleter::new(&backend, None);
    let report = deleter
        .cascade_tenant_purge(
            &doomed,
            None,
            None::<
                fn(
                    String,
                )
                    -> std::future::Ready<Result<(), Box<dyn std::error::Error + Send + Sync>>>,
            >,
        )
        .await;
    assert!(
        report.errors.is_empty(),
        "purge errors: {:?}",
        report.errors
    );
    assert_eq!(report.consolidation_rows_deleted, 3);

    for (sql, label) in [
        (
            "SELECT count(*) FROM memory_trajectory_events WHERE tenant_id = $1",
            "memory_trajectory_events",
        ),
        (
            "SELECT count(*) FROM memory_compaction_members WHERE tenant_id = $1",
            "memory_compaction_members",
        ),
        (
            "SELECT count(*) FROM consolidation_ledger WHERE tenant_id = $1",
            "consolidation_ledger",
        ),
    ] {
        for (tenant, expected) in [(&doomed, 0_i64), (&kept, 1_i64)] {
            let n: i64 = sqlx::query_scalar(sql)
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .expect("count");
            assert_eq!(n, expected, "{label} for {tenant}");
        }
    }
}
