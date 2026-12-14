//! Postgres-backed consolidation adapters of the memory crate:
//! `PgHindsightNoteSink` and `PgProposalCandidateSource`. Requires Docker,
//! hence `#[ignore]`:
//! `cargo test -p memory --test consolidation_pg_integration -- --ignored`.

use std::sync::Arc;

use memory::consolidation::proposals::{PgProposalCandidateSource, ProposalCandidateSource};
use memory::consolidation::replay::{HindsightNoteSink, PgHindsightNoteSink};
use memory::consolidation::system_context;
use mk_core::types::{ErrorSignature, HindsightNote, MemoryLayer};
use sqlx::Row;
use sqlx::postgres::PgPoolOptions;
use storage::postgres::PostgresBackend;

async fn backend() -> Arc<PostgresBackend> {
    let fx = testing::postgres()
        .await
        .expect("Docker / Postgres fixture required");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(fx.url())
        .await
        .expect("pool");
    let backend = Arc::new(PostgresBackend::from_pool(pool));
    backend.initialize_schema().await.expect("schema");
    backend
}

fn signature(pattern: &str) -> ErrorSignature {
    ErrorSignature {
        error_type: "memory_episode_failure".to_string(),
        message_pattern: pattern.to_string(),
        stack_patterns: Vec::new(),
        context_patterns: vec!["Irrelevant".to_string()],
        embedding: None,
    }
}

fn note(id: &str, content: &str) -> HindsightNote {
    HindsightNote {
        id: id.to_string(),
        error_signature: signature("p"),
        resolutions: Vec::new(),
        content: content.to_string(),
        tags: vec!["replay".to_string()],
        created_at: 1,
        updated_at: 2,
    }
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn note_sink_upserts_by_deterministic_id() {
    let backend = backend().await;
    let tenant = testing::unique_id("replay-sink");
    let ctx = system_context(&tenant).expect("ctx");
    let sink = PgHindsightNoteSink::new(backend.clone());

    for content in ["first", "second"] {
        sink.upsert_signature(&ctx, "replay:abc", &signature(content))
            .await
            .expect("signature");
        sink.upsert_note(&ctx, "replay:abc", &note("replay-note:abc", content))
            .await
            .expect("note");
    }

    let rows = sqlx::query(
        "SELECT n.content, n.error_signature_id, s.message_pattern FROM hindsight_notes n \
         JOIN error_signatures s ON s.id = n.error_signature_id WHERE n.tenant_id = $1",
    )
    .bind(&tenant)
    .fetch_all(backend.pool())
    .await
    .expect("query");
    assert_eq!(rows.len(), 1, "a retry must not duplicate");
    assert_eq!(rows[0].get::<String, _>("content"), "second");
    assert_eq!(rows[0].get::<String, _>("error_signature_id"), "replay:abc");
    assert_eq!(rows[0].get::<String, _>("message_pattern"), "second");
}

#[tokio::test]
#[ignore = "requires Docker (Postgres)"]
async fn candidate_source_returns_important_team_and_org_memories() {
    let backend = backend().await;
    let tenant = testing::unique_id("proposal-src");
    let other = testing::unique_id("proposal-other");
    for (t, id, layer, importance, deleted) in [
        (&tenant, "team-hi", "team", 0.95_f32, false),
        (&tenant, "org-hi", "org", 0.9, false),
        (&tenant, "team-lo", "team", 0.5, false),
        (&tenant, "project-hi", "project", 0.99, false),
        (&tenant, "team-deleted", "team", 0.99, true),
        (&other, "other-hi", "team", 0.99, false),
    ] {
        sqlx::query(
            "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, properties, \
             importance_score, created_at, updated_at, deleted_at) \
             VALUES ($1, $2, $3, $4, '{}'::jsonb, $5, 0, 0, $6)",
        )
        .bind(format!("{t}-{id}"))
        .bind(t)
        .bind(format!("content {id}"))
        .bind(layer)
        .bind(importance)
        .bind(deleted.then_some(1_i64))
        .execute(backend.pool())
        .await
        .expect("insert");
    }

    let source = PgProposalCandidateSource::new(backend);
    let got = source
        .candidates(&system_context(&tenant).expect("ctx"), 0.85, 20)
        .await
        .expect("candidates");
    let ids: Vec<(String, MemoryLayer)> = got.into_iter().map(|c| (c.memory_id, c.layer)).collect();
    assert_eq!(
        ids,
        vec![
            (format!("{tenant}-team-hi"), MemoryLayer::Team),
            (format!("{tenant}-org-hi"), MemoryLayer::Org),
        ]
    );
}
