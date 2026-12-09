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
/// * identity, set by the provider from the request context: `tenant_id`,
///   `user_id`, `agent_id`;
/// * patchable fields ([`PATCHABLE_METADATA_KEYS`]): `compacted_into`,
///   `reward`, `reward_reasoning`;
/// * compaction summaries (`pruning.rs`) and zoom-in: `kind`,
///   `compaction_version`, `source_layer`, `compressed_from`,
///   `compression_ratio`, `source_rewards`, `expanded_from`;
/// * hindsight corrective memories (`consolidation/replay.rs`):
///   `source_episode`, `hindsight_note_id`, `failed_memory_ids`;
/// * promotion (`promotion/mod.rs`): `original_memory_id`, `promoted_at`,
///   `promotion_score`, `access_count`, `last_accessed_at`;
/// * search annotations: `score` (similarity), `graph` (graph re-ranking).
pub const RESERVED_METADATA_KEYS: [&str; 23] = [
    "tenant_id",
    "user_id",
    "agent_id",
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

/// In-process provider for tests. Search mirrors the production filter
/// semantics: compacted entries are hidden unless `include_compacted` is
/// `true`; every other filter key must equal the entry's metadata value.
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

#[async_trait]
impl MemoryProviderAdapter for MockProvider {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn add(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<String, Self::Error> {
        let mut entries = self.entries.write().await;
        let id = entry.id.clone();
        let mut entry = entry;
        entry
            .metadata
            .insert("tenant_id".to_string(), serde_json::json!(ctx.tenant_id));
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
                // Ensure tenant isolation in mock search
                if entry.metadata.get("tenant_id") != Some(&serde_json::json!(ctx.tenant_id)) {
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
        if let Some(entry) = entries.get(id)
            && entry.metadata.get("tenant_id") == Some(&serde_json::json!(ctx.tenant_id))
        {
            return Ok(Some(entry.clone()));
        }
        Ok(None)
    }

    async fn update(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<(), Self::Error> {
        let mut entries = self.entries.write().await;
        if let Some(existing) = entries.get(&entry.id)
            && existing.metadata.get("tenant_id") == Some(&serde_json::json!(ctx.tenant_id))
        {
            let mut entry = entry;
            entry
                .metadata
                .insert("tenant_id".to_string(), serde_json::json!(ctx.tenant_id));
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
        if let Some(existing) = entries.get(id)
            && existing.metadata.get("tenant_id") == Some(&serde_json::json!(ctx.tenant_id))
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
            .filter(|e| {
                e.layer == layer
                    && e.metadata.get("tenant_id") == Some(&serde_json::json!(ctx.tenant_id))
            })
            .collect::<Vec<_>>()
            .into_iter()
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
            && entry.metadata.get("tenant_id") == Some(&serde_json::json!(ctx.tenant_id))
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

    fn test_ctx() -> TenantContext {
        use std::str::FromStr;
        TenantContext {
            tenant_id: mk_core::types::TenantId::from_str("test-tenant").unwrap(),
            user_id: mk_core::types::UserId::from_str("test-user").unwrap(),
            agent_id: None,
            roles: vec![],
            target_tenant_id: None,
        }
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
