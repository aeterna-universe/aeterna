//! A user's memories across every layer, for data-subject requests
//! (GDPR export and erasure).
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
            found.extend(entries.into_iter().filter(|e| written_by(e, user_id)));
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

/// Delete every memory of `tenant` written by `user_id` (with its graph
/// node and compaction state). Returns the ids deleted.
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
    for entry in memories_of_user(manager, tenant, user_id).await? {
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
}
