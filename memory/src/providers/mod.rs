pub mod qdrant;

use async_trait::async_trait;
use mk_core::traits::MemoryProviderAdapter;
use mk_core::types::{MemoryEntry, MemoryLayer, MemoryPatch};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Metadata key naming the compaction summary a memory was hidden behind.
pub const COMPACTED_INTO_KEY: &str = "compacted_into";
/// Search filter key; `true` returns compacted (hidden) memories too.
pub const INCLUDE_COMPACTED_FILTER: &str = "include_compacted";

/// Metadata key of the last reward score (`record_reward`).
pub const REWARD_KEY: &str = "reward";
/// Metadata key of the last reward reasoning (`record_reward`).
pub const REWARD_REASONING_KEY: &str = "reward_reasoning";

/// Metadata key of the time (Unix seconds) the server stored a memory. A
/// memory's `created_at` is when the event happened, which a client may
/// backdate; age-based processing (compaction's minimum age) counts from
/// this key instead.
pub const INGESTED_AT_KEY: &str = "ingested_at";

/// Metadata keys that [`MemoryProviderAdapter::patch`] may change. A
/// provider that stores metadata as one blob (Qdrant) keeps these keys as
/// separate, authoritative fields so they can be updated in place.
pub const PATCHABLE_METADATA_KEYS: [&str; 3] =
    [COMPACTED_INTO_KEY, REWARD_KEY, REWARD_REASONING_KEY];

/// Metadata keys the system writes or interprets itself. A caller may not
/// set them when adding a memory (`MemoryManager::add_with_metadata`, `POST
/// /api/v1/memory/add`): they would let a client forge another tenant or
/// user, hide memories behind a fake summary, forge summaries, corrective
/// notes or promotions, or fake rewards and search annotations.
///
/// * identity and owning scope, set by the provider from the request
///   context (`crate::scope::stamp`): `tenant_id`, `user_id`, `agent_id`,
///   `project_id`, `team_id`, `org_id` (`session_id` stays caller metadata;
///   a session in the context replaces it);
/// * patchable fields ([`PATCHABLE_METADATA_KEYS`]): `compacted_into`,
///   `reward`, `reward_reasoning`;
/// * compaction summaries (`pruning.rs`) and zoom-in: `kind`,
///   `compaction_version`, `source_layer`, `compressed_from`,
///   `compression_ratio`, `source_rewards`, `expanded_from`;
/// * hindsight corrective memories (`consolidation/replay.rs`):
///   `source_episode`, `hindsight_note_id`, `failed_memory_ids`;
/// * promotion (`promotion/mod.rs`): `original_memory_id`, `promoted_at`,
///   `promotion_score`, `access_count`, `last_accessed_at`;
/// * search annotations: `score` (similarity), `graph` (graph re-ranking);
/// * ingestion time: `ingested_at` ([`INGESTED_AT_KEY`]).
pub const RESERVED_METADATA_KEYS: [&str; 27] = [
    "tenant_id",
    "user_id",
    "agent_id",
    "project_id",
    "team_id",
    "org_id",
    COMPACTED_INTO_KEY,
    REWARD_KEY,
    REWARD_REASONING_KEY,
    "kind",
    "compaction_version",
    "source_layer",
    "compressed_from",
    "compression_ratio",
    "source_rewards",
    "expanded_from",
    "source_episode",
    "hindsight_note_id",
    "failed_memory_ids",
    "original_memory_id",
    "promoted_at",
    "promotion_score",
    "access_count",
    "last_accessed_at",
    "score",
    "graph",
    INGESTED_AT_KEY,
];

/// The keys among `keys` that are in [`RESERVED_METADATA_KEYS`], sorted and
/// deduplicated.
#[must_use]
pub fn reserved_metadata_keys<'a, I>(keys: I) -> Vec<&'a str>
where
    I: IntoIterator<Item = &'a String>,
{
    let mut out: Vec<&str> = keys
        .into_iter()
        .map(String::as_str)
        .filter(|k| RESERVED_METADATA_KEYS.contains(k))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// `true` when `filters["include_compacted"]` is the boolean `true`.
#[must_use]
pub fn include_compacted<S: std::hash::BuildHasher>(
    filters: &HashMap<String, serde_json::Value, S>,
) -> bool {
    filters.get(INCLUDE_COMPACTED_FILTER) == Some(&serde_json::Value::Bool(true))
}

/// `true` when `entry` carries a non-empty `compacted_into`.
#[must_use]
pub fn is_compacted(entry: &MemoryEntry) -> bool {
    entry
        .metadata
        .get(COMPACTED_INTO_KEY)
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

/// In-process provider for tests. It applies the production visibility
/// rules on every path: the tenant and the owner rule of [`crate::scope`]
/// (search, get, list, update, patch, delete), and in search compacted
/// entries are hidden unless `include_compacted` is `true`; every other
/// filter key must equal the entry's metadata value.
pub struct MockProvider {
    entries: Arc<RwLock<HashMap<String, MemoryEntry>>>,
}

impl MockProvider {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// Error of a write with a context that cannot own a memory.
fn no_owner_error() -> Box<dyn std::error::Error + Send + Sync> {
    "a context reading every owner's memories cannot write".into()
}

#[async_trait]
impl MemoryProviderAdapter for MockProvider {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn add(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<String, Self::Error> {
        if ctx.scope.all_owners {
            return Err(no_owner_error());
        }
        let mut entries = self.entries.write().await;
        let id = entry.id.clone();
        let mut entry = entry;
        crate::scope::stamp(&mut entry, &ctx);
        entries.insert(id.clone(), entry);
        Ok(id)
    }

    async fn search(
        &self,
        ctx: mk_core::types::TenantContext,
        _query_vector: Vec<f32>,
        limit: usize,
        filters: HashMap<String, serde_json::Value>,
    ) -> Result<Vec<MemoryEntry>, Self::Error> {
        let entries = self.entries.read().await;
        let with_compacted = include_compacted(&filters);
        let results: Vec<MemoryEntry> = entries
            .values()
            .filter(|entry| {
                if !crate::scope::is_visible(entry, &ctx) {
                    return false;
                }
                if !with_compacted && is_compacted(entry) {
                    return false;
                }
                for (key, val) in &filters {
                    if key == INCLUDE_COMPACTED_FILTER {
                        continue;
                    }
                    if entry.metadata.get(key) != Some(val) {
                        return false;
                    }
                }
                true
            })
            .take(limit)
            .cloned()
            .collect();
        Ok(results)
    }

    async fn get(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
    ) -> Result<Option<MemoryEntry>, Self::Error> {
        let entries = self.entries.read().await;
        Ok(entries
            .get(id)
            .filter(|e| crate::scope::is_visible(e, &ctx))
            .cloned())
    }

    /// Replaces a memory visible to `ctx`, keeping its owner.
    async fn update(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<(), Self::Error> {
        let mut entries = self.entries.write().await;
        if let Some(existing) = entries.get(&entry.id)
            && crate::scope::is_visible(existing, &ctx)
        {
            let mut entry = entry;
            crate::scope::copy_owner(existing, &mut entry);
            entries.insert(entry.id.clone(), entry);
            return Ok(());
        }
        Err("Entry not found or access denied".into())
    }

    async fn delete(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
    ) -> Result<(), Self::Error> {
        let mut entries = self.entries.write().await;
        if entries
            .get(id)
            .is_some_and(|e| crate::scope::is_visible(e, &ctx))
        {
            entries.remove(id);
        }
        Ok(())
    }

    async fn list(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<(Vec<MemoryEntry>, Option<String>), Self::Error> {
        let entries = self.entries.read().await;
        let mut results: Vec<MemoryEntry> = entries
            .values()
            .filter(|e| e.layer == layer && crate::scope::is_visible(e, &ctx))
            .cloned()
            .collect();

        results.sort_by(|a, b| a.id.cmp(&b.id));

        let start_index = if let Some(c) = cursor {
            results
                .iter()
                .position(|e| e.id == c)
                .map(|p| p + 1)
                .unwrap_or(0)
        } else {
            0
        };

        let page = results
            .iter()
            .skip(start_index)
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        let next_cursor = if page.len() == limit && results.len() > start_index + limit {
            page.last().map(|e| e.id.clone())
        } else {
            None
        };

        Ok((page, next_cursor))
    }

    /// Atomic under the store lock, like Qdrant's per-point payload update.
    async fn patch(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
        patch: MemoryPatch,
    ) -> Result<(), Self::Error> {
        let mut entries = self.entries.write().await;
        if let Some(entry) = entries.get_mut(id)
            && crate::scope::is_visible(entry, &ctx)
            && patch.matches(entry)
        {
            patch.apply_to(entry);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{MemoryLayer, TenantContext};

    /// A user of project `p1` (the default layer of `MemoryEntry` is
    /// Project, which is visible only with a project).
    fn test_ctx() -> TenantContext {
        use std::str::FromStr;
        TenantContext {
            tenant_id: mk_core::types::TenantId::from_str("test-tenant").unwrap(),
            user_id: mk_core::types::UserId::from_str("test-user").unwrap(),
            agent_id: None,
            roles: vec![],
            target_tenant_id: None,
            scope: mk_core::types::MemoryScope {
                project_id: Some("p1".to_string()),
                ..Default::default()
            },
        }
    }

    fn user_ctx(user: &str) -> TenantContext {
        let mut c = test_ctx();
        c.user_id = mk_core::types::UserId::new(user.to_string()).unwrap();
        c
    }

    fn user_entry(id: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            content: "private".to_string(),
            layer: MemoryLayer::User,
            ..MemoryEntry::default()
        }
    }

    /// Every read and write path of the mock honours the owner rule
    /// (`crate::scope`): another user of the same tenant cannot search,
    /// get, list, update, patch or delete a User-layer memory.
    #[tokio::test]
    async fn mock_provider_hides_another_users_memories_on_every_path() {
        let provider = MockProvider::new();
        let a = user_ctx("user-a");
        let b = user_ctx("user-b");
        provider.add(a.clone(), user_entry("ua")).await.unwrap();

        let found = provider
            .search(b.clone(), vec![], 10, HashMap::new())
            .await
            .unwrap();
        assert!(found.is_empty(), "search: {found:?}");
        assert!(provider.get(b.clone(), "ua").await.unwrap().is_none());
        let (listed, _) = provider
            .list(b.clone(), MemoryLayer::User, 10, None)
            .await
            .unwrap();
        assert!(listed.is_empty(), "list: {listed:?}");
        let mut forged = user_entry("ua");
        forged.content = "overwritten".to_string();
        assert!(provider.update(b.clone(), forged).await.is_err());
        provider
            .patch(
                b.clone(),
                "ua",
                MemoryPatch {
                    importance_score: Some(0.0),
                    ..MemoryPatch::default()
                },
            )
            .await
            .unwrap();
        provider.delete(b.clone(), "ua").await.unwrap();

        let kept = provider.get(a.clone(), "ua").await.unwrap().expect("kept");
        assert_eq!(kept.content, "private");
        assert_eq!(kept.importance_score, None);
        assert_eq!(
            provider
                .search(a.clone(), vec![], 10, HashMap::new())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// An update keeps the owner of the memory it replaces, also when a
    /// system job with an all-owners context does it.
    #[tokio::test]
    async fn mock_provider_update_keeps_the_owner() {
        let provider = MockProvider::new();
        let a = user_ctx("user-a");
        provider.add(a.clone(), user_entry("ua")).await.unwrap();
        let mut system = user_ctx("system");
        system.scope = mk_core::types::MemoryScope::all_owners();
        let mut changed = user_entry("ua");
        changed.content = "changed".to_string();
        provider.update(system.clone(), changed).await.unwrap();
        let got = provider.get(a, "ua").await.unwrap().expect("owner sees it");
        assert_eq!(got.content, "changed");
        assert!(provider.add(system, user_entry("x")).await.is_err());
    }

    #[tokio::test]
    async fn test_mock_provider_basic_ops() {
        let provider = MockProvider::new();
        let ctx = test_ctx();
        let entry = MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score: None,
            id: "test1".to_string(),
            content: "hello world".to_string(),
            embedding: None,
            layer: MemoryLayer::Agent,
            metadata: HashMap::new(),
            created_at: 0,
            updated_at: 0,
        };

        provider.add(ctx.clone(), entry.clone()).await.unwrap();

        let retrieved = provider.get(ctx.clone(), "test1").await.unwrap().unwrap();
        assert_eq!(retrieved.content, "hello world");

        let mut updated = entry.clone();
        updated.content = "updated".to_string();
        provider.update(ctx.clone(), updated).await.unwrap();
        assert_eq!(
            provider
                .get(ctx.clone(), "test1")
                .await
                .unwrap()
                .unwrap()
                .content,
            "updated"
        );

        let (list, _) = provider
            .list(ctx.clone(), MemoryLayer::Agent, 10, None)
            .await
            .unwrap();
        assert_eq!(list.len(), 1);

        provider.delete(ctx.clone(), "test1").await.unwrap();
        assert!(provider.get(ctx.clone(), "test1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_mock_provider_update_nonexistent() {
        let provider = MockProvider::new();
        let ctx = test_ctx();
        let entry = MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score: None,
            id: "ghost".to_string(),
            content: "ghost".to_string(),
            embedding: None,
            layer: MemoryLayer::Agent,
            metadata: HashMap::new(),
            created_at: 0,
            updated_at: 0,
        };
        assert!(provider.update(ctx, entry).await.is_err());
    }

    #[tokio::test]
    async fn test_mock_provider_hides_compacted_unless_included() {
        let provider = MockProvider::new();
        let ctx = test_ctx();
        let mut hidden = MemoryEntry {
            id: "hidden".to_string(),
            ..MemoryEntry::default()
        };
        hidden
            .metadata
            .insert(COMPACTED_INTO_KEY.to_string(), serde_json::json!("cmp_x"));
        let visible = MemoryEntry {
            id: "visible".to_string(),
            ..MemoryEntry::default()
        };
        provider.add(ctx.clone(), hidden).await.unwrap();
        provider.add(ctx.clone(), visible).await.unwrap();

        let default = provider
            .search(ctx.clone(), vec![], 10, HashMap::new())
            .await
            .unwrap();
        assert_eq!(default.len(), 1);
        assert_eq!(default[0].id, "visible");

        let all = provider
            .search(
                ctx.clone(),
                vec![],
                10,
                HashMap::from([(
                    INCLUDE_COMPACTED_FILTER.to_string(),
                    serde_json::json!(true),
                )]),
            )
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert!(provider.get(ctx, "hidden").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_mock_provider_search() {
        let provider = MockProvider::new();
        let ctx = test_ctx();
        let entry1 = MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score: None,
            id: "1".to_string(),
            content: "one".to_string(),
            embedding: None,
            layer: MemoryLayer::Agent,
            metadata: {
                let mut m = HashMap::new();
                m.insert("type".to_string(), serde_json::json!("a"));
                m
            },
            created_at: 0,
            updated_at: 0,
        };
        let entry2 = MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score: None,
            id: "2".to_string(),
            content: "two".to_string(),
            embedding: None,
            layer: MemoryLayer::Agent,
            metadata: {
                let mut m = HashMap::new();
                m.insert("type".to_string(), serde_json::json!("b"));
                m
            },
            created_at: 0,
            updated_at: 0,
        };

        provider.add(ctx.clone(), entry1).await.unwrap();
        provider.add(ctx.clone(), entry2).await.unwrap();

        let mut filters = HashMap::new();
        filters.insert("type".to_string(), serde_json::json!("a"));

        let results = provider.search(ctx, vec![], 10, filters).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "1");
    }

    #[tokio::test]
    async fn test_mock_provider_list_pagination() {
        let provider = MockProvider::new();
        let ctx = test_ctx();
        for i in 0..5 {
            let entry = MemoryEntry {
                summaries: std::collections::HashMap::new(),
                context_vector: None,
                importance_score: None,
                id: format!("{}", i),
                content: format!("content {}", i),
                embedding: None,
                layer: MemoryLayer::Agent,
                metadata: HashMap::new(),
                created_at: 0,
                updated_at: 0,
            };
            provider.add(ctx.clone(), entry).await.unwrap();
        }

        let (page1, cursor) = provider
            .list(ctx.clone(), MemoryLayer::Agent, 2, None)
            .await
            .unwrap();
        assert_eq!(page1.len(), 2);
        assert!(cursor.is_some());

        let (page2, cursor2) = provider
            .list(ctx.clone(), MemoryLayer::Agent, 2, cursor)
            .await
            .unwrap();
        assert_eq!(page2.len(), 2);
        assert!(cursor2.is_some());

        let (page3, cursor3) = provider
            .list(ctx.clone(), MemoryLayer::Agent, 2, cursor2)
            .await
            .unwrap();
        assert_eq!(page3.len(), 1);
        assert!(cursor3.is_none());
    }
}
