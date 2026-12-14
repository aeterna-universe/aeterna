//! `PostgresGdprStorage` against a real Postgres (testcontainers) with the
//! production schema: export, anonymisation and erasure of one user's
//! data, leaving other users and tenants alone.

use storage::gdpr::{AnonymizationStrategy, GdprOperations, PostgresGdprStorage};
use testing::{postgres, unique_id};

async fn storage() -> Option<(PostgresGdprStorage, sqlx::PgPool)> {
    let fixture = postgres().await?;
    // Only a missing Docker skips the test; a schema failure fails it.
    let pool = sqlx::PgPool::connect(fixture.url())
        .await
        .expect("connect to the Postgres fixture");
    let gdpr = PostgresGdprStorage::new(pool.clone());
    gdpr.initialize().await.expect("GDPR tables are created");
    // A second replica initialising at the same time must not fail.
    let again = PostgresGdprStorage::new(pool.clone());
    let (a, b) = tokio::join!(gdpr.initialize(), again.initialize());
    a.expect("concurrent initialise");
    b.expect("concurrent initialise");
    Some((gdpr, pool))
}

async fn seed(pool: &sqlx::PgPool, tenant: &str, user: &str, tag: &str) {
    sqlx::query(
        "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, properties, \
         created_at, updated_at, user_id, project_id) \
         VALUES ($1, $2, $3, 'user', '{\"k\":1}', 1, 1, $4, 'px')",
    )
    .bind(format!("mem-{tag}"))
    .bind(tenant)
    .bind(format!("memory of {user}"))
    .bind(user)
    .execute(pool)
    .await
    .expect("seed memory");
    sqlx::query(
        "INSERT INTO knowledge_items (id, tenant_id, type, title, content, properties, \
         created_at, updated_at) VALUES ($1, $2, 'adr', 't', $3, $4, 1, 1)",
    )
    .bind(format!("ki-{tag}"))
    .bind(tenant)
    .bind(format!("knowledge of {user}"))
    .bind(serde_json::json!({"created_by": user}))
    .execute(pool)
    .await
    .expect("seed knowledge");
    sqlx::query(
        "INSERT INTO memory_trajectory_events (tenant_id, user_id, episode_id, memory_id, \
         memory_layer, operation, query_text, created_at) \
         VALUES ($1, $2, 'ep', $3, 'user', 'add', 'what did I say', 1)",
    )
    .bind(tenant)
    .bind(user)
    .bind(format!("mem-{tag}"))
    .execute(pool)
    .await
    .expect("seed trajectory");
    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role) VALUES ($1, $2, $2, 'developer')",
    )
    .bind(user)
    .bind(tenant)
    .execute(pool)
    .await
    .expect("seed role");
}

#[tokio::test]
async fn export_anonymise_and_erase_one_users_data() {
    let Some((gdpr, pool)) = storage().await else {
        eprintln!("skipping: requires Docker (Postgres)");
        return;
    };
    let tenant = unique_id("gdpr-tenant");
    let other_tenant = unique_id("gdpr-other");
    let alice = unique_id("alice");
    let bob = unique_id("bob");
    let tag_a = unique_id("a");
    let tag_b = unique_id("b");
    let tag_c = unique_id("c");
    seed(&pool, &tenant, &alice, &tag_a).await;
    seed(&pool, &tenant, &bob, &tag_b).await;
    seed(&pool, &other_tenant, &alice, &tag_c).await;

    let export = gdpr
        .export_user_data(&tenant, &alice)
        .await
        .expect("export");
    assert_eq!(export.memories.len(), 1, "{:?}", export.memories);
    assert_eq!(export.memories[0]["id"], format!("mem-{tag_a}"));
    assert_eq!(export.memories[0]["user_id"], alice.as_str());
    assert_eq!(export.knowledge_items.len(), 1);
    assert_eq!(export.trajectory_events.len(), 1);
    assert_eq!(export.trajectory_events[0]["query_text"], "what did I say");
    assert_eq!(export.role_assignments.len(), 1);

    gdpr.anonymize_user_data(&tenant, &alice, AnonymizationStrategy::Redact)
        .await
        .expect("anonymise");
    let (content, anonymized, updated): (String, Option<bool>, i64) = sqlx::query_as(
        "SELECT content, (properties->>'anonymized')::boolean, updated_at \
         FROM memory_entries WHERE id = $1",
    )
    .bind(format!("mem-{tag_a}"))
    .fetch_one(&pool)
    .await
    .expect("memory");
    assert_eq!(content, "[REDACTED]");
    assert_eq!(anonymized, Some(true));
    assert!(updated > 1, "anonymisation moves updated_at forward");
    let knowledge: String = sqlx::query_scalar("SELECT content FROM knowledge_items WHERE id = $1")
        .bind(format!("ki-{tag_a}"))
        .fetch_one(&pool)
        .await
        .expect("knowledge");
    assert_eq!(knowledge, "[REDACTED]");
    let query: Option<String> =
        sqlx::query_scalar("SELECT query_text FROM memory_trajectory_events WHERE memory_id = $1")
            .bind(format!("mem-{tag_a}"))
            .fetch_one(&pool)
            .await
            .expect("trajectory");
    assert_eq!(query.as_deref(), Some("[REDACTED]"));

    let deleted = gdpr
        .delete_user_data(&tenant, &alice, None)
        .await
        .expect("erase");
    assert_eq!(deleted.deleted_memory_ids, vec![format!("mem-{tag_a}")]);
    assert_eq!(deleted.deleted_memory_count, 1);
    assert_eq!(deleted.reassigned_knowledge_count, 1);
    assert_eq!(deleted.deleted_trajectory_event_count, 1);

    let remaining = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM memory_entries WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("count")
        }
    };
    assert_eq!(remaining(format!("mem-{tag_a}")).await, 0);
    assert_eq!(
        remaining(format!("mem-{tag_b}")).await,
        1,
        "bob's data stays"
    );
    assert_eq!(
        remaining(format!("mem-{tag_c}")).await,
        1,
        "alice's data of another tenant stays"
    );
    let trajectories: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memory_trajectory_events WHERE tenant_id = $1 AND user_id = $2",
    )
    .bind(&tenant)
    .bind(&alice)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(trajectories, 0);

    let roles_in_other: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_roles WHERE tenant_id = $1 AND user_id = $2")
            .bind(&other_tenant)
            .bind(&alice)
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(roles_in_other, 1, "alice's role in another tenant stays");
}

/// Text derived from a user's episodes (hindsight notes and their error
/// signatures) goes with the user; audit records of the tenant keep their
/// trail under a pseudonym; another tenant's records are untouched.
#[tokio::test]
async fn erasure_removes_derived_text_and_pseudonymises_audit_records() {
    let Some((gdpr, pool)) = storage().await else {
        eprintln!("skipping: requires Docker (Postgres)");
        return;
    };
    let tenant = unique_id("gdpr-derived");
    let other_tenant = unique_id("gdpr-derived-other");
    let alice = unique_id("alice");
    let bob = unique_id("bob");
    for (owner, sig) in [(&alice, unique_id("sig-a")), (&bob, unique_id("sig-b"))] {
        sqlx::query(
            "INSERT INTO error_signatures (id, tenant_id, error_type, message_pattern, \
             first_seen_at, last_seen_at, created_at, updated_at, user_id) \
             VALUES ($1, $2, 'e', 'pattern', 1, 1, 1, 1, $3)",
        )
        .bind(&sig)
        .bind(&tenant)
        .bind(owner)
        .execute(&pool)
        .await
        .expect("seed signature");
        sqlx::query(
            "INSERT INTO hindsight_notes (id, tenant_id, error_signature_id, content, \
             created_at, updated_at, user_id) VALUES ($1, $2, $3, 'derived text', 1, 1, $4)",
        )
        .bind(format!("note-{sig}"))
        .bind(&tenant)
        .bind(&sig)
        .bind(owner)
        .execute(&pool)
        .await
        .expect("seed note");
    }
    for t in [&tenant, &other_tenant] {
        gdpr.log_data_access(t, &alice, "export", "user_data", Some(&alice), None, None)
            .await
            .expect("audit");
    }

    gdpr.delete_user_data(&tenant, &alice, None)
        .await
        .expect("erase");

    let notes: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM hindsight_notes WHERE tenant_id = $1")
            .bind(&tenant)
            .fetch_all(&pool)
            .await
            .expect("notes");
    assert_eq!(notes, vec![bob.clone()], "only bob's derived text stays");
    let signatures: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM error_signatures WHERE tenant_id = $1 AND user_id = $2",
    )
    .bind(&tenant)
    .bind(&alice)
    .fetch_one(&pool)
    .await
    .expect("signatures");
    assert_eq!(signatures, 0);
    let naming = |t: String| {
        let pool = pool.clone();
        let alice = alice.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM gdpr_audit_logs t \
                 WHERE tenant_id = $1 AND strpos(t::text, $2) > 0",
            )
            .bind(t)
            .bind(alice)
            .fetch_one(&pool)
            .await
            .expect("audit count")
        }
    };
    assert_eq!(
        naming(tenant.clone()).await,
        0,
        "the tenant's audit names alice"
    );
    let trail: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM gdpr_audit_logs WHERE tenant_id = $1")
            .bind(&tenant)
            .fetch_one(&pool)
            .await
            .expect("trail");
    assert_eq!(trail, 2, "the access and the erasure stay logged");
    assert_eq!(
        naming(other_tenant.clone()).await,
        1,
        "another tenant's audit is not changed"
    );
}

/// F2/F10: an erasure changes only whole values equal to the subject's id,
/// scrubs the copies of the deleted `users` row from the referential audit
/// log, reassigns authored knowledge to the pseudonym (a keyed HMAC, the
/// same on every erasure of the subject), and leaves a tombstone.
#[tokio::test]
async fn erasure_replaces_whole_values_and_leaves_a_tombstone() {
    let Some((gdpr, pool)) = storage().await else {
        eprintln!("skipping: requires Docker (Postgres)");
        return;
    };
    let tenant = unique_id("gdpr-whole");
    let alice = uuid::Uuid::new_v4().to_string();
    let email = format!("{}@example.test", unique_id("alice"));
    sqlx::query("INSERT INTO users (id, email, name) VALUES ($1::uuid, $2, 'Alice Subject')")
        .bind(&alice)
        .bind(&email)
        .execute(&pool)
        .await
        .expect("seed user");
    sqlx::query("UPDATE users SET name = 'Alice S.' WHERE id = $1::uuid")
        .bind(&alice)
        .execute(&pool)
        .await
        .expect("update user");
    seed(&pool, &tenant, &alice, &unique_id("w")).await;
    // Text that merely contains the id, or a key equal to it, is not the
    // subject's id and stays as it is.
    let containing = format!("prefix-{alice}");
    let details = serde_json::json!({
        "actor": alice, "note": containing, alice.clone(): "key", "list": [alice, "other"]
    });
    let audit_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO governance_audit_log (action, actor_type, target_id, details) \
         VALUES ('approved', 'user', $1, $2) RETURNING id",
    )
    .bind(&containing)
    .bind(&details)
    .fetch_one(&pool)
    .await
    .expect("seed audit");

    let expected = gdpr.pseudonym(&tenant, &alice).await.expect("pseudonym");
    assert_eq!(
        expected,
        gdpr.pseudonym(&tenant, &alice).await.expect("again"),
        "the pseudonym is stable"
    );
    assert_ne!(
        expected,
        gdpr.pseudonym(&unique_id("elsewhere"), &alice)
            .await
            .expect("other tenant"),
        "the pseudonym depends on the tenant"
    );

    let result = gdpr
        .delete_user_data(&tenant, &alice, None)
        .await
        .expect("erase");
    assert_eq!(result.pseudonym, expected);

    let (target, after): (String, serde_json::Value) =
        sqlx::query_as("SELECT target_id, details FROM governance_audit_log WHERE id = $1")
            .bind(audit_id)
            .fetch_one(&pool)
            .await
            .expect("audit row");
    assert_eq!(
        target, containing,
        "a value containing the id is not changed"
    );
    assert_eq!(
        after,
        serde_json::json!({
            "actor": expected, "note": containing, alice.clone(): "key",
            "list": [expected, "other"]
        })
    );

    let leaked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM referential_audit_log t \
         WHERE strpos(t::text, $1) > 0 OR strpos(t::text, 'Alice S') > 0 \
            OR strpos(t::text, $2) > 0",
    )
    .bind(&email)
    .bind(&alice)
    .fetch_one(&pool)
    .await
    .expect("referential");
    assert_eq!(leaked, 0, "the referential audit log keeps the user row");

    let author: Option<String> = sqlx::query_scalar(
        "SELECT properties->>'created_by' FROM knowledge_items WHERE tenant_id = $1",
    )
    .bind(&tenant)
    .fetch_one(&pool)
    .await
    .expect("knowledge stays");
    assert_eq!(author.as_deref(), Some(expected.as_str()));

    let tombstones: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM gdpr_erasures WHERE tenant_id = $1 AND pseudonym = $2",
    )
    .bind(&tenant)
    .bind(&expected)
    .fetch_one(&pool)
    .await
    .expect("tombstone");
    assert_eq!(tombstones, 1);
    assert!(
        gdpr.is_erased(&tenant, &alice).await.expect("is_erased"),
        "the subject is known to be erased"
    );
}

/// F7: erasing the last TenantAdmin of a tenant is refused and changes
/// nothing.
#[tokio::test]
async fn erasing_the_last_tenant_admin_is_refused() {
    let Some((gdpr, pool)) = storage().await else {
        eprintln!("skipping: requires Docker (Postgres)");
        return;
    };
    let tenant = unique_id("gdpr-admin");
    let admin = unique_id("admin");
    let tag = unique_id("adm");
    seed(&pool, &tenant, &admin, &tag).await;
    sqlx::query(
        "INSERT INTO user_roles (user_id, tenant_id, unit_id, role) VALUES ($1, $2, $2, 'tenantadmin')",
    )
    .bind(&admin)
    .bind(&tenant)
    .execute(&pool)
    .await
    .expect("seed admin");
    let err = gdpr
        .delete_user_data(&tenant, &admin, None)
        .await
        .expect_err("refused");
    assert!(
        matches!(err, storage::gdpr::GdprError::LastTenantAdmin),
        "{err:?}"
    );
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memory_entries WHERE id = $1")
        .bind(format!("mem-{tag}"))
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(left, 1, "nothing was erased");
}
