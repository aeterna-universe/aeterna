//! A user's memories across every layer, for data-subject requests
//! (GDPR export and erasure).
//!
//! Erasure also deletes the copies promoted from the user's memories
//! (linked by `original_memory_id`), which are derived from the user alone.
//!
//! The memories a user wrote carry their id as the stamped `user_id`
//! ([`crate::scope`]). Both functions list each layer with a context that
//! reads every owner's memories of the tenant and keep the user's own.
//! Erasure deletes each memory through its owner's context
//! ([`crate::scope::owner_context`]) with
//! [`MemoryManager::delete_from_layer`], so the graph node and compaction
//! state derived from it go with it.

use mk_core::types::{MemoryEntry, MemoryLayer, MemoryScope, TenantContext, TenantId, UserId};

use crate::manager::MemoryManager;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Layers searched for a user's memories (those without a provider are
/// skipped).
const LAYERS: [MemoryLayer; 7] = [
    MemoryLayer::Agent,
    MemoryLayer::Session,
    MemoryLayer::User,
    MemoryLayer::Project,
    MemoryLayer::Team,
    MemoryLayer::Org,
    MemoryLayer::Tenant,
];

const PAGE: usize = 256;

/// A system context of `tenant` (it owns no memory).
fn system_ctx(tenant: &TenantId) -> Result<TenantContext, BoxError> {
    let user =
        UserId::new("system:data-subject-request".to_string()).ok_or("invalid system user id")?;
    Ok(TenantContext::new(tenant.clone(), user))
}

fn written_by(entry: &MemoryEntry, user_id: &str) -> bool {
    entry
        .metadata
        .get(mk_core::visibility::USER_KEY)
        .and_then(serde_json::Value::as_str)
        == Some(user_id)
}

/// Every memory of `tenant`, in every layer with a provider, with its
/// owner stamps.
async fn memories_of_tenant(
    manager: &MemoryManager,
    tenant: &TenantId,
) -> Result<Vec<MemoryEntry>, BoxError> {
    let mut reader = system_ctx(tenant)?;
    reader.scope = MemoryScope::all_owners();
    let mut found = Vec::new();
    for layer in LAYERS {
        if !manager.has_provider(layer).await {
            continue;
        }
        let mut cursor = None;
        loop {
            let (entries, next) = manager
                .list_page_from_layer(reader.clone(), layer, PAGE, cursor)
                .await?;
            found.extend(entries);
            match next {
                Some(c) if !c.is_empty() => cursor = Some(c),
                _ => break,
            }
        }
    }
    for entry in &mut found {
        entry.metadata.remove("score");
    }
    Ok(found)
}

/// Every memory of `tenant` written by `user_id`, in every layer with a
/// provider, with its owner stamps.
///
/// # Errors
/// A provider failure.
pub async fn memories_of_user(
    manager: &MemoryManager,
    tenant: &TenantId,
    user_id: &str,
) -> Result<Vec<MemoryEntry>, BoxError> {
    Ok(memories_of_tenant(manager, tenant)
        .await?
        .into_iter()
        .filter(|e| written_by(e, user_id))
        .collect())
}

/// The memories `user_id` wrote and every copy derived from one of them
/// alone: a promoted copy names its source in `original_memory_id`, and is
/// stamped with the promoting context, so it is found through the link,
/// transitively.
fn written_by_or_derived(all: Vec<MemoryEntry>, user_id: &str) -> Vec<MemoryEntry> {
    let mut ids: std::collections::HashSet<String> = all
        .iter()
        .filter(|e| written_by(e, user_id))
        .map(|e| e.id.clone())
        .collect();
    loop {
        let before = ids.len();
        for entry in &all {
            let derived = entry
                .metadata
                .get("original_memory_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|source| ids.contains(source));
            if derived {
                ids.insert(entry.id.clone());
            }
        }
        if ids.len() == before {
            break;
        }
    }
    all.into_iter().filter(|e| ids.contains(&e.id)).collect()
}

/// Delete every memory of `tenant` written by `user_id`, and every copy
/// promoted from one of them (with its graph node and compaction state).
/// Returns the ids deleted.
///
/// # Errors
/// A provider, graph or compaction failure; memories deleted before the
/// failure stay deleted, and a retry deletes the rest.
pub async fn erase_memories_of_user(
    manager: &MemoryManager,
    tenant: &TenantId,
    user_id: &str,
) -> Result<Vec<String>, BoxError> {
    let base = system_ctx(tenant)?;
    let mut erased = Vec::new();
    let all = memories_of_tenant(manager, tenant).await?;
    for entry in written_by_or_derived(all, user_id) {
        let ctx = crate::scope::owner_context(&base, &entry);
        if manager
            .delete_from_layer(ctx, entry.layer, &entry.id)
            .await?
        {
            erased.push(entry.id);
        }
    }
    Ok(erased)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::MockProvider;
    use std::sync::Arc;

    fn ctx(tenant: &str, user: &str, project: &str) -> TenantContext {
        let mut c = TenantContext::new(
            TenantId::new(tenant.to_string()).expect("tenant"),
            UserId::new(user.to_string()).expect("user"),
        );
        c.scope.project_id = Some(project.to_string());
        c
    }

    fn entry(id: &str, layer: MemoryLayer) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            content: format!("content of {id}"),
            embedding: Some(vec![0.1, 0.2]),
            layer,
            ..Default::default()
        }
    }

    async fn manager() -> MemoryManager {
        let m = MemoryManager::new();
        m.register_provider(MemoryLayer::User, Arc::new(MockProvider::new()))
            .await;
        m.register_provider(MemoryLayer::Project, Arc::new(MockProvider::new()))
            .await;
        m
    }

    #[tokio::test]
    async fn a_users_memories_are_found_and_erased_in_every_layer() {
        let m = manager().await;
        let alice = ctx("t1", "alice", "px");
        let bob = ctx("t1", "bob", "px");
        let other_tenant = ctx("t2", "alice", "px");
        m.add_to_layer(
            alice.clone(),
            MemoryLayer::User,
            entry("a-user", MemoryLayer::User),
        )
        .await
        .expect("add");
        m.add_to_layer(
            alice.clone(),
            MemoryLayer::Project,
            entry("a-project", MemoryLayer::Project),
        )
        .await
        .expect("add");
        m.add_to_layer(
            bob.clone(),
            MemoryLayer::Project,
            entry("b-project", MemoryLayer::Project),
        )
        .await
        .expect("add");
        m.add_to_layer(
            other_tenant.clone(),
            MemoryLayer::User,
            entry("a-elsewhere", MemoryLayer::User),
        )
        .await
        .expect("add");

        let t1 = TenantId::new("t1".to_string()).expect("tenant");
        let mut found: Vec<String> = memories_of_user(&m, &t1, "alice")
            .await
            .expect("export")
            .into_iter()
            .map(|e| e.id)
            .collect();
        found.sort();
        assert_eq!(found, vec!["a-project", "a-user"]);

        let mut erased = erase_memories_of_user(&m, &t1, "alice")
            .await
            .expect("erase");
        erased.sort();
        assert_eq!(erased, vec!["a-project", "a-user"]);
        assert!(
            memories_of_user(&m, &t1, "alice")
                .await
                .expect("after")
                .is_empty()
        );
        // Bob's memory and alice's memory of another tenant stay.
        assert!(
            m.get_from_layer(bob, MemoryLayer::Project, "b-project")
                .await
                .expect("get")
                .is_some()
        );
        assert!(
            m.get_from_layer(other_tenant, MemoryLayer::User, "a-elsewhere")
                .await
                .expect("get")
                .is_some()
        );
    }

    /// A copy promoted from the subject's memory (stamped with the
    /// promoting context, linked by `original_memory_id`) is derived from the
    /// subject alone and goes with it, also a copy of the copy; a memory of
    /// another user stays.
    #[tokio::test]
    async fn copies_promoted_from_a_users_memory_are_erased() {
        let m = manager().await;
        m.register_provider(MemoryLayer::Team, Arc::new(MockProvider::new()))
            .await;
        let alice = ctx("t1", "alice", "px");
        let mut promoter = ctx("t1", "system:promotion", "px");
        promoter.scope.team_id = Some("tx".to_string());
        m.add_to_layer(
            alice.clone(),
            MemoryLayer::Project,
            entry("a-project", MemoryLayer::Project),
        )
        .await
        .expect("add");
        let mut copy = entry("a-copy", MemoryLayer::Project);
        copy.metadata
            .insert("original_memory_id".into(), serde_json::json!("a-project"));
        m.add_to_layer(promoter.clone(), MemoryLayer::Project, copy)
            .await
            .expect("add copy");
        let mut copy_of_copy = entry("a-copy-2", MemoryLayer::Team);
        copy_of_copy
            .metadata
            .insert("original_memory_id".into(), serde_json::json!("a-copy"));
        m.add_to_layer(promoter.clone(), MemoryLayer::Team, copy_of_copy)
            .await
            .expect("add copy of copy");
        let mut unrelated = entry("other", MemoryLayer::Team);
        unrelated
            .metadata
            .insert("original_memory_id".into(), serde_json::json!("b-project"));
        m.add_to_layer(promoter.clone(), MemoryLayer::Team, unrelated)
            .await
            .expect("add unrelated");

        let t1 = TenantId::new("t1".to_string()).expect("tenant");
        let mut erased = erase_memories_of_user(&m, &t1, "alice")
            .await
            .expect("erase");
        erased.sort();
        assert_eq!(erased, vec!["a-copy", "a-copy-2", "a-project"]);
        assert!(
            m.get_from_layer(promoter, MemoryLayer::Team, "other")
                .await
                .expect("get")
                .is_some()
        );
    }
}
