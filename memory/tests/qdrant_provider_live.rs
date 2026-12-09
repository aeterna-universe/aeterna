//! Live round trip of `QdrantProvider` against a real Qdrant server
//! (testcontainers). Covers the behaviours unit tests can only check on the
//! request side: non-UUID memory ids, in-place `patch` (set, remove,
//! conditional), `compacted_into` hidden from default search,
//! `importance_score` persisted, and layer- and tenant-filtered `list`.
//!
//! `cargo test -p aeterna-memory --test qdrant_provider_live -- --ignored`

use std::collections::{HashMap, HashSet};

use memory::providers::qdrant::QdrantProvider;
use mk_core::traits::MemoryProviderAdapter;
use mk_core::types::{
    MemoryEntry, MemoryLayer, MemoryPatch, MemoryScope, TenantContext, TenantId, UserId,
};
use qdrant_client::{Qdrant, config::QdrantConfig};
use serde_json::{Value, json};

const DIM: usize = 8;

async fn provider() -> QdrantProvider {
    let fx = testing::qdrant()
        .await
        .expect("requires Docker (Qdrant fixture)");
    let client = Qdrant::new(QdrantConfig::from_url(fx.grpc_url())).expect("qdrant client");
    let p = QdrantProvider::new(client, testing::unique_id("live_provider"), DIM);
    p.ensure_collection().await.expect("collection");
    p
}

/// A user of project `p1` (team `t1`, org `o1`) in `tenant`: the Project,
/// Team and Org layers are visible only with those identifiers.
fn ctx(tenant: &str) -> TenantContext {
    let mut c = TenantContext::new(
        TenantId::new(tenant.to_string()).expect("tenant id"),
        UserId::new("live-user".to_string()).expect("user id"),
    );
    c.scope = MemoryScope {
        project_id: Some("p1".to_string()),
        team_id: Some("t1".to_string()),
        org_id: Some("o1".to_string()),
        ..MemoryScope::default()
    };
    c
}

fn as_user(tenant: &str, user: &str, project: &str) -> TenantContext {
    let mut c = ctx(tenant);
    c.user_id = UserId::new(user.to_string()).expect("user id");
    c.scope.project_id = Some(project.to_string());
    c
}

fn vector(seed: f32) -> Vec<f32> {
    (0..DIM).map(|i| seed + i as f32 * 0.01).collect()
}

fn entry(id: &str, layer: MemoryLayer, importance: Option<f32>) -> MemoryEntry {
    MemoryEntry {
        id: id.to_string(),
        content: format!("content of {id}"),
        embedding: Some(vector(0.5)),
        layer,
        importance_score: importance,
        created_at: 1_000,
        updated_at: 1_000,
        ..Default::default()
    }
}

fn ids(entries: &[MemoryEntry]) -> HashSet<String> {
    entries.iter().map(|e| e.id.clone()).collect()
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn non_uuid_ids_round_trip_through_add_get_and_delete() {
    let p = provider().await;
    let c = ctx("live-ids");
    let uuid = uuid::Uuid::new_v4().to_string();
    for id in ["cmp_0123abcd", "corrective:deadbeef", uuid.as_str()] {
        let returned = p
            .add(c.clone(), entry(id, MemoryLayer::Project, None))
            .await
            .unwrap_or_else(|e| panic!("add {id}: {e}"));
        assert_eq!(returned, id);
        let got = p.get(c.clone(), id).await.expect("get").expect("present");
        assert_eq!(got.id, id, "reads return the logical id");
        assert_eq!(got.content, format!("content of {id}"));
    }

    // Another tenant cannot read the point.
    assert!(
        p.get(ctx("live-ids-other"), "cmp_0123abcd")
            .await
            .expect("get")
            .is_none()
    );

    p.delete(c.clone(), "cmp_0123abcd").await.expect("delete");
    assert!(
        p.get(c.clone(), "cmp_0123abcd")
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        p.get(c, "corrective:deadbeef")
            .await
            .expect("get")
            .is_some(),
        "deleting one derived id must not touch another"
    );
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn importance_score_is_persisted_and_patched() {
    let p = provider().await;
    let c = ctx("live-importance");
    p.add(c.clone(), entry("imp-1", MemoryLayer::Team, Some(0.75)))
        .await
        .expect("add");
    let got = p
        .get(c.clone(), "imp-1")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(got.importance_score, Some(0.75));

    p.patch(c.clone(), "imp-1", MemoryPatch::default().importance(0.25))
        .await
        .expect("patch");
    let got = p
        .get(c.clone(), "imp-1")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(got.importance_score, Some(0.25));
    assert_eq!(got.content, "content of imp-1", "patch leaves other fields");

    p.add(c.clone(), entry("imp-none", MemoryLayer::Team, None))
        .await
        .expect("add");
    let got = p.get(c, "imp-none").await.expect("get").expect("present");
    assert_eq!(got.importance_score, None);
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn compacted_entries_are_hidden_from_default_search_and_patch_is_conditional() {
    let p = provider().await;
    let c = ctx("live-compaction");
    for id in ["src-a", "src-b"] {
        p.add(c.clone(), entry(id, MemoryLayer::Project, Some(0.1)))
            .await
            .expect("add");
    }

    // Compact src-a only if it is not compacted yet.
    p.patch(
        c.clone(),
        "src-a",
        MemoryPatch::default()
            .set("compacted_into", json!("cmp_one"))
            .only_if("compacted_into", None),
    )
    .await
    .expect("patch");

    let default_hits = p
        .search(c.clone(), vector(0.5), 10, HashMap::new())
        .await
        .expect("search");
    assert_eq!(ids(&default_hits), HashSet::from(["src-b".to_string()]));

    let all_hits = p
        .search(
            c.clone(),
            vector(0.5),
            10,
            HashMap::from([("include_compacted".to_string(), Value::Bool(true))]),
        )
        .await
        .expect("search");
    assert_eq!(
        ids(&all_hits),
        HashSet::from(["src-a".to_string(), "src-b".to_string()])
    );
    let a = p
        .get(c.clone(), "src-a")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(a.metadata.get("compacted_into"), Some(&json!("cmp_one")));
    assert_eq!(
        a.metadata.get("tenant_id"),
        Some(&json!("live-compaction")),
        "set_payload must not drop the serialized metadata"
    );

    // The condition no longer holds: a second compaction is a no-op.
    p.patch(
        c.clone(),
        "src-a",
        MemoryPatch::default()
            .set("compacted_into", json!("cmp_two"))
            .only_if("compacted_into", None),
    )
    .await
    .expect("patch");
    let a = p
        .get(c.clone(), "src-a")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(a.metadata.get("compacted_into"), Some(&json!("cmp_one")));

    // Un-compact only if it still points at cmp_one.
    p.patch(
        c.clone(),
        "src-a",
        MemoryPatch::default()
            .remove("compacted_into")
            .only_if("compacted_into", Some(json!("cmp_one"))),
    )
    .await
    .expect("patch");
    let a = p
        .get(c.clone(), "src-a")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(a.metadata.get("compacted_into"), None);
    let default_hits = p
        .search(c.clone(), vector(0.5), 10, HashMap::new())
        .await
        .expect("search");
    assert_eq!(
        ids(&default_hits),
        HashSet::from(["src-a".to_string(), "src-b".to_string()])
    );

    // A patch from another tenant touches nothing.
    p.patch(
        ctx("live-compaction-other"),
        "src-b",
        MemoryPatch::default().set("compacted_into", json!("cmp_x")),
    )
    .await
    .expect("patch");
    let b = p.get(c, "src-b").await.expect("get").expect("present");
    assert_eq!(b.metadata.get("compacted_into"), None);
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn list_filters_by_tenant_and_layer_and_pages() {
    let p = provider().await;
    let c = ctx("live-list");
    for i in 0..5 {
        p.add(
            c.clone(),
            entry(&format!("proj-{i}"), MemoryLayer::Project, None),
        )
        .await
        .expect("add");
    }
    p.add(c.clone(), entry("team-0", MemoryLayer::Team, None))
        .await
        .expect("add");
    p.add(
        ctx("live-list-other"),
        entry("other-0", MemoryLayer::Project, None),
    )
    .await
    .expect("add");

    let mut seen = HashSet::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let (page, next) = p
            .list(c.clone(), MemoryLayer::Project, 2, cursor)
            .await
            .expect("list");
        assert!(page.len() <= 2);
        for e in &page {
            assert_eq!(e.layer, MemoryLayer::Project);
            assert!(seen.insert(e.id.clone()), "{} listed twice", e.id);
        }
        pages += 1;
        assert!(pages < 10, "pagination does not terminate");
        match next {
            Some(n) if !n.is_empty() => cursor = Some(n),
            _ => break,
        }
    }
    let expected: HashSet<String> = (0..5).map(|i| format!("proj-{i}")).collect();
    assert_eq!(seen, expected);

    let (team, _) = p.list(c, MemoryLayer::Team, 10, None).await.expect("list");
    assert_eq!(ids(&team), HashSet::from(["team-0".to_string()]));
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn a_rejected_write_is_reported_not_silently_dropped() {
    let p = provider().await;
    let c = ctx("live-reject");
    let mut bad = entry("bad-dim", MemoryLayer::Project, None);
    bad.embedding = Some(vec![0.1; DIM + 3]);
    assert!(
        p.add(c.clone(), bad).await.is_err(),
        "a vector of the wrong dimension must fail the add"
    );
    assert!(p.get(c, "bad-dim").await.expect("get").is_none());
}

/// Owner isolation inside one tenant (`memory::scope`): user-b sees none of
/// user-a's User-layer memories and project py none of project px's, on
/// search, get, list, patch, update and delete; the Team layer they share
/// stays visible to both. Entries without owner fields (written before
/// stamping) are invisible outside the Tenant layer.
#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn owners_are_isolated_on_every_path() {
    let p = provider().await;
    let a = as_user("live-owner", "user-a", "px");
    let b = as_user("live-owner", "user-b", "py");
    p.add(a.clone(), entry("ua", MemoryLayer::User, None))
        .await
        .expect("add");
    p.add(a.clone(), entry("pa", MemoryLayer::Project, None))
        .await
        .expect("add");
    p.add(a.clone(), entry("ta", MemoryLayer::Team, None))
        .await
        .expect("add");

    let hits = ids(&p
        .search(b.clone(), vector(0.5), 10, HashMap::new())
        .await
        .expect("search"));
    assert_eq!(hits, HashSet::from(["ta".to_string()]), "user-b's search");
    let own = ids(&p
        .search(a.clone(), vector(0.5), 10, HashMap::new())
        .await
        .expect("search"));
    assert_eq!(
        own,
        HashSet::from(["ua".to_string(), "pa".to_string(), "ta".to_string()])
    );
    for id in ["ua", "pa"] {
        assert!(p.get(b.clone(), id).await.expect("get").is_none(), "{id}");
    }
    for layer in [MemoryLayer::User, MemoryLayer::Project] {
        let (page, _) = p.list(b.clone(), layer, 10, None).await.expect("list");
        assert!(page.is_empty(), "{layer}: {:?}", ids(&page));
    }
    p.patch(
        b.clone(),
        "ua",
        MemoryPatch::default().set("compacted_into", json!("cmp_x")),
    )
    .await
    .expect("patch");
    let mut forged = entry("ua", MemoryLayer::User, None);
    forged.content = "overwritten".to_string();
    assert!(p.update(b.clone(), forged).await.is_err(), "update");
    p.delete(b.clone(), "ua").await.expect("delete");
    let ua = p.get(a.clone(), "ua").await.expect("get").expect("kept");
    assert_eq!(ua.content, "content of ua");
    assert_eq!(ua.metadata.get("compacted_into"), None);

    // An update by the owner keeps the owner fields.
    let mut changed = entry("ua", MemoryLayer::User, None);
    changed.content = "changed".to_string();
    p.update(a.clone(), changed).await.expect("update");
    let ua = p.get(a.clone(), "ua").await.expect("get").expect("kept");
    assert_eq!(ua.content, "changed");
    assert!(p.get(b.clone(), "ua").await.expect("get").is_none());

    // A context reading every owner sees all three and cannot write.
    let mut system = ctx("live-owner");
    system.scope = MemoryScope::all_owners();
    let all = ids(&p
        .search(system.clone(), vector(0.5), 10, HashMap::new())
        .await
        .expect("search"));
    assert_eq!(all.len(), 3, "{all:?}");
    assert!(
        p.add(system, entry("sys", MemoryLayer::Tenant, None))
            .await
            .is_err()
    );
}

/// Regression (e2e_product scenario 1): the first search after startup
/// failed with "Collection ... already exists" because the linker worker
/// created the same lazily-created collection concurrently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker (Qdrant)"]
async fn concurrent_first_use_of_a_collection_does_not_fail() {
    let fx = testing::qdrant()
        .await
        .expect("requires Docker (Qdrant fixture)");
    let name = testing::unique_id("race_provider");
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let client = Qdrant::new(QdrantConfig::from_url(fx.grpc_url())).expect("qdrant client");
        let p = QdrantProvider::new(client, name.clone(), DIM);
        tasks.push(tokio::spawn(async move { p.ensure_collection().await }));
    }
    for t in tasks {
        t.await
            .expect("join")
            .unwrap_or_else(|e| panic!("concurrent ensure_collection failed: {e}"));
    }
}

/// Review F9: collections are shared by every tenant and the point id is
/// the memory id. An `add` whose id names a point of another tenant or
/// owner must not replace it; the owner's own re-add still does.
#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn add_does_not_overwrite_another_owners_point() {
    let p = provider().await;
    let owner = as_user("live-f9-a", "alice", "p1");
    let mut original = entry("shared-id", MemoryLayer::User, None);
    original.content = "alice's memory".to_string();
    p.add(owner.clone(), original).await.expect("add");

    for (who, intruder) in [
        ("another tenant", as_user("live-f9-b", "alice", "p1")),
        ("another user", as_user("live-f9-a", "mallory", "p1")),
    ] {
        let mut forged = entry("shared-id", MemoryLayer::User, None);
        forged.content = "overwritten".to_string();
        assert!(
            p.add(intruder, forged).await.is_err(),
            "{who} replaced the point"
        );
    }
    // Another layer's collection is separate, so only same-layer clashes
    // matter; a different owner key in a shared layer is refused too.
    let mut px = entry("project-id", MemoryLayer::Project, None);
    px.content = "p1 memory".to_string();
    p.add(owner.clone(), px).await.expect("add project memory");
    let mut forged = entry("project-id", MemoryLayer::Project, None);
    forged.content = "overwritten".to_string();
    assert!(
        p.add(as_user("live-f9-a", "bob", "p2"), forged)
            .await
            .is_err(),
        "another project replaced the point"
    );

    let kept = p
        .get(owner.clone(), "shared-id")
        .await
        .expect("get")
        .expect("still there");
    assert_eq!(kept.content, "alice's memory");
    let kept = p
        .get(owner.clone(), "project-id")
        .await
        .expect("get")
        .expect("still there");
    assert_eq!(kept.content, "p1 memory");

    let mut again = entry("shared-id", MemoryLayer::User, None);
    again.content = "alice's update".to_string();
    p.add(owner.clone(), again).await.expect("owner re-add");
    let kept = p
        .get(owner, "shared-id")
        .await
        .expect("get")
        .expect("still there");
    assert_eq!(kept.content, "alice's update");
}

#[tokio::test]
#[ignore = "requires Docker (Qdrant)"]
async fn restore_keeps_owner_stamps_and_never_takes_another_tenants_id() {
    use mk_core::types::{RestoreMode, RestoreOutcome};
    let p = provider().await;
    let owner = as_user("live-restore", "alice", "px");
    let id = p
        .add(
            owner.clone(),
            entry("restored-1", MemoryLayer::Project, None),
        )
        .await
        .expect("add");
    let mut all = ctx("live-restore");
    all.scope = MemoryScope::all_owners();
    let (archived, _) = p
        .list(all, MemoryLayer::Project, 10, None)
        .await
        .expect("list");
    let archived = archived.into_iter().find(|e| e.id == id).expect("listed");
    p.delete(owner.clone(), &id).await.expect("delete");

    let tenant = TenantId::new("live-restore".to_string()).expect("tenant");
    // Dry run writes nothing.
    let dry = p
        .restore(&tenant, archived.clone(), RestoreMode::Merge, true)
        .await
        .expect("dry run");
    assert_eq!(dry, RestoreOutcome::Written { replaced: false });
    assert!(p.get(owner.clone(), &id).await.expect("get").is_none());

    let done = p
        .restore(&tenant, archived.clone(), RestoreMode::Merge, false)
        .await
        .expect("restore");
    assert_eq!(done, RestoreOutcome::Written { replaced: false });
    let back = p
        .get(owner.clone(), &id)
        .await
        .expect("get")
        .expect("restored");
    assert_eq!(back.content, archived.content);
    assert!(
        p.get(as_user("live-restore", "bob", "py"), &id)
            .await
            .expect("get as bob")
            .is_none(),
        "owner stamps survive the restore: another project cannot see it"
    );

    // Same tenant: skip keeps, merge keeps an equally recent copy, replace
    // overwrites.
    let mut changed = archived.clone();
    changed.content = "changed".to_string();
    assert_eq!(
        p.restore(&tenant, changed.clone(), RestoreMode::SkipExisting, false)
            .await
            .expect("skip"),
        RestoreOutcome::KeptExisting
    );
    assert_eq!(
        p.restore(&tenant, changed.clone(), RestoreMode::Merge, false)
            .await
            .expect("merge"),
        RestoreOutcome::KeptExisting
    );
    assert_eq!(
        p.restore(&tenant, changed.clone(), RestoreMode::Replace, false)
            .await
            .expect("replace"),
        RestoreOutcome::Written { replaced: true }
    );
    let back = p.get(owner.clone(), &id).await.expect("get").expect("kept");
    assert_eq!(back.content, "changed");

    // Another tenant restoring the same archive cannot take the id.
    let other = TenantId::new("live-restore-other".to_string()).expect("tenant");
    assert_eq!(
        p.restore(&other, archived.clone(), RestoreMode::Replace, false)
            .await
            .expect("foreign"),
        RestoreOutcome::ForeignTenant
    );
    let back = p.get(owner, &id).await.expect("get").expect("still there");
    assert_eq!(back.content, "changed");
}
