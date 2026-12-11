//! Pruning evaluation and compaction summaries.
//!
//! Both managers read memory history from the shared [`TrajectoryStore`]
//! (Postgres in production), never from process memory, so they give the
//! same answer on every replica.
//!
//! * [`PruningManager::evaluate`] decides whether a memory looks prunable.
//!   [`PruningManager::prune`] is deliberately a no-op: memories are never
//!   deleted on the request path. Old, low-value memories are instead
//!   summarised and hidden by the compaction job
//!   (`crate::consolidation::compaction`), which is reversible.
//! * [`CompressionManager::compress`] builds a compaction summary with a
//!   caller-supplied deterministic id. It has no side effects: the caller
//!   stores the summary, so a retry overwrites instead of duplicating.

use std::collections::HashMap;
use std::sync::Arc;

use mk_core::traits::LlmService;
use mk_core::types::{MemoryEntry, MemoryOperation, TenantContext};

use crate::trajectory::TrajectoryStore;

/// `metadata.kind` of a compaction summary.
pub const SUMMARY_KIND: &str = "summary";
/// `metadata.compaction_version` written by this code.
pub const COMPACTION_VERSION: u32 = 1;

/// Number of most recent trajectory events considered by
/// [`PruningManager::evaluate`].
const EVALUATION_WINDOW: usize = 20;

type DynLlm = dyn LlmService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync;

pub struct PruningManager {
    trajectory_store: Arc<dyn TrajectoryStore>,
}

impl PruningManager {
    #[must_use]
    pub fn new(trajectory_store: Arc<dyn TrajectoryStore>) -> Self {
        Self { trajectory_store }
    }

    /// `true` when `entry` looks prunable: importance below `threshold`,
    /// at least 3 negative rewards among its last 10 events, or 20 events
    /// without any retrieval or reward among the last 10. A store error is
    /// logged and treated as "no history" (never prune because of an
    /// unreadable history).
    pub async fn evaluate(&self, ctx: &TenantContext, entry: &MemoryEntry, threshold: f32) -> bool {
        let score = entry.importance_score.unwrap_or(0.5);
        if score < threshold {
            return true;
        }

        let history = match self
            .trajectory_store
            .for_memory(ctx, &entry.id, EVALUATION_WINDOW)
            .await
        {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(memory_id = %entry.id, error = %e, "trajectory read failed during pruning evaluation");
                return false;
            }
        };
        if history.is_empty() {
            return false;
        }
        let last_events = &history[history.len().saturating_sub(10)..];

        let negative_rewards = last_events
            .iter()
            .filter(|e| e.reward.as_ref().is_some_and(|r| r.score < 0.0))
            .count();
        if negative_rewards >= 3 {
            return true;
        }

        let has_recent_utility = last_events
            .iter()
            .any(|e| matches!(e.operation, MemoryOperation::Retrieve) || e.reward.is_some());

        !has_recent_utility && history.len() >= EVALUATION_WINDOW
    }

    /// No-op by design: deletion is never done here. See the module docs.
    pub async fn prune(
        &self,
        _ctx: &TenantContext,
        _layer: mk_core::types::MemoryLayer,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

pub struct CompressionManager {
    llm_service: Arc<DynLlm>,
    trajectory_store: Arc<dyn TrajectoryStore>,
}

impl CompressionManager {
    #[must_use]
    pub fn new(llm_service: Arc<DynLlm>, trajectory_store: Arc<dyn TrajectoryStore>) -> Self {
        Self {
            llm_service,
            trajectory_store,
        }
    }

    /// Summarise `memories` into one entry with id `summary_id`.
    ///
    /// The metadata carries `kind = "summary"`, `compaction_version`,
    /// `source_layer`, `compressed_from` (source ids in input order),
    /// `compression_ratio` and `source_rewards` (positive/negative reward
    /// counts of the sources, read from the trajectory store). The summary's
    /// importance is the mean importance of the sources (missing = 0.5). The
    /// embedding is left empty for the caller to fill.
    pub async fn compress(
        &self,
        ctx: &TenantContext,
        memories: &[MemoryEntry],
        summary_id: &str,
    ) -> Result<MemoryEntry, Box<dyn std::error::Error + Send + Sync>> {
        if memories.is_empty() {
            return Err("No memories to compress".into());
        }
        if summary_id.is_empty() {
            return Err("summary_id must not be empty".into());
        }

        // Memory content is written by users: it goes into one data block
        // (`mk_core::untrusted`), and the instructions say it is data.
        let mut listed = String::new();
        for (i, m) in memories.iter().enumerate() {
            listed.push_str(&format!("{}. {}\n", i + 1, m.content));
        }
        let prompt = format!(
            "Compress the following related memories into a single, high-density summary. \
             Preserve all key facts and entities.\n{}\n\n{}\n",
            mk_core::untrusted::DATA_RULE,
            mk_core::untrusted::block("memories", listed.trim_end())
        );
        let compressed_content = self.llm_service.generate(&prompt).await?;

        let mut positive = 0_u32;
        let mut negative = 0_u32;
        for m in memories {
            match self.trajectory_store.reward_stats(ctx, &m.id, 0).await {
                Ok(s) => {
                    positive += s.positive;
                    negative += s.negative;
                }
                Err(e) => {
                    tracing::warn!(memory_id = %m.id, error = %e, "reward stats unavailable for compaction source");
                }
            }
        }

        let source_ids: Vec<String> = memories.iter().map(|m| m.id.clone()).collect();
        let source_layer = memories[0].layer;
        let mut metadata = HashMap::new();
        metadata.insert("kind".to_string(), serde_json::json!(SUMMARY_KIND));
        metadata.insert(
            "compaction_version".to_string(),
            serde_json::json!(COMPACTION_VERSION),
        );
        metadata.insert(
            "source_layer".to_string(),
            serde_json::to_value(source_layer)?,
        );
        metadata.insert("compressed_from".to_string(), serde_json::json!(source_ids));
        metadata.insert(
            "compression_ratio".to_string(),
            serde_json::json!(memories.len()),
        );
        metadata.insert(
            "source_rewards".to_string(),
            serde_json::json!({ "positive": positive, "negative": negative }),
        );

        #[allow(clippy::cast_precision_loss)] // cluster sizes are tiny
        let avg_importance = memories
            .iter()
            .map(|m| m.importance_score.unwrap_or(0.5))
            .sum::<f32>()
            / memories.len() as f32;

        let now = chrono::Utc::now().timestamp();
        Ok(MemoryEntry {
            id: summary_id.to_string(),
            content: compressed_content,
            embedding: None,
            layer: source_layer,
            summaries: HashMap::new(),
            context_vector: None,
            importance_score: Some(avg_importance),
            metadata,
            created_at: now,
            updated_at: now,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockLlmService;
    use crate::trajectory::{InMemoryTrajectoryStore, TrajectoryRecord};
    use mk_core::types::{MemoryLayer, RewardSignal, RewardType};

    fn ctx() -> TenantContext {
        TenantContext::default()
    }

    fn create_test_entry(id: &str, importance: Option<f32>) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            content: format!("Content for {id}"),
            layer: MemoryLayer::User,
            importance_score: importance,
            ..MemoryEntry::default()
        }
    }

    fn reward(score: f32) -> RewardSignal {
        RewardSignal {
            reward_type: if score < 0.0 {
                RewardType::Irrelevant
            } else {
                RewardType::Helpful
            },
            score,
            reasoning: None,
            agent_id: None,
            timestamp: 0,
        }
    }

    async fn record(
        store: &InMemoryTrajectoryStore,
        entry_id: &str,
        operation: MemoryOperation,
        reward: Option<RewardSignal>,
        at: i64,
    ) {
        let c = ctx();
        store
            .record(
                &c,
                TrajectoryRecord {
                    tenant_id: c.tenant_id.to_string(),
                    user_id: c.user_id.to_string(),
                    agent_id: None,
                    episode_id: "user:u:0".to_string(),
                    memory_id: entry_id.to_string(),
                    layer: MemoryLayer::User,
                    operation,
                    reward,
                    query_text: None,
                    reasoning: None,
                    created_at: at,
                },
            )
            .await
            .expect("record");
    }

    fn pruning(store: &Arc<InMemoryTrajectoryStore>) -> PruningManager {
        PruningManager::new(store.clone())
    }

    #[tokio::test]
    async fn test_pruning_low_importance_score_triggers_prune() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        let entry = create_test_entry("low-score", Some(0.1));
        assert!(pruning(&store).evaluate(&ctx(), &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_pruning_high_importance_score_no_prune() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        let entry = create_test_entry("high-score", Some(0.9));
        assert!(!pruning(&store).evaluate(&ctx(), &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_pruning_three_negative_rewards_triggers_prune() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        for (i, s) in [-0.5, -0.3, -0.8].into_iter().enumerate() {
            record(
                &store,
                "negative-rewards",
                MemoryOperation::Retrieve,
                Some(reward(s)),
                i as i64,
            )
            .await;
        }
        let entry = create_test_entry("negative-rewards", Some(0.8));
        assert!(
            pruning(&store).evaluate(&ctx(), &entry, 0.3).await,
            "Three negative rewards should trigger pruning even with high importance"
        );
    }

    #[tokio::test]
    async fn test_pruning_no_utility_in_long_history_triggers_prune() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        for i in 0..25 {
            record(&store, "stale-memory", MemoryOperation::Add, None, i).await;
        }
        let entry = create_test_entry("stale-memory", Some(0.6));
        assert!(pruning(&store).evaluate(&ctx(), &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_pruning_recent_retrieval_prevents_prune() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        for i in 0..20 {
            record(&store, "recently-used", MemoryOperation::Add, None, i).await;
        }
        record(&store, "recently-used", MemoryOperation::Retrieve, None, 30).await;
        let entry = create_test_entry("recently-used", Some(0.6));
        assert!(!pruning(&store).evaluate(&ctx(), &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_pruning_history_is_tenant_scoped() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        for i in 0..3 {
            record(
                &store,
                "m",
                MemoryOperation::Retrieve,
                Some(reward(-0.9)),
                i,
            )
            .await;
        }
        let mut other = ctx();
        other.tenant_id = "other-tenant".parse().expect("tenant");
        let entry = create_test_entry("m", Some(0.8));
        assert!(!pruning(&store).evaluate(&other, &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_pruning_default_importance_score() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        let entry = create_test_entry("no-score", None);
        assert!(!pruning(&store).evaluate(&ctx(), &entry, 0.3).await);
    }

    #[tokio::test]
    async fn test_compression_empty_memories_error() {
        let manager = CompressionManager::new(
            Arc::new(MockLlmService::new()),
            Arc::new(InMemoryTrajectoryStore::new()),
        );
        let result = manager.compress(&ctx(), &[], "cmp_x").await;
        assert!(result.unwrap_err().to_string().contains("No memories"));
    }

    #[tokio::test]
    async fn test_compression_creates_summary_with_deterministic_id() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        record(
            &store,
            "m1",
            MemoryOperation::Retrieve,
            Some(reward(0.9)),
            1,
        )
        .await;
        record(
            &store,
            "m2",
            MemoryOperation::Retrieve,
            Some(reward(-0.2)),
            2,
        )
        .await;
        let manager = CompressionManager::new(Arc::new(MockLlmService::new()), store.clone());
        let memories = vec![
            create_test_entry("m1", Some(0.8)),
            create_test_entry("m2", Some(0.6)),
        ];

        let result = manager
            .compress(&ctx(), &memories, "cmp_abc")
            .await
            .expect("compress");

        assert_eq!(result.id, "cmp_abc");
        assert_eq!(result.layer, MemoryLayer::User);
        assert_eq!(result.metadata["kind"], "summary");
        assert_eq!(result.metadata["compaction_version"], 1);
        assert_eq!(result.metadata["source_layer"], serde_json::json!("User"));
        assert_eq!(
            result.metadata["compressed_from"],
            serde_json::json!(["m1", "m2"])
        );
        assert_eq!(result.metadata["compression_ratio"], 2);
        assert_eq!(
            result.metadata["source_rewards"],
            serde_json::json!({"positive": 1, "negative": 1})
        );
        let score = result.importance_score.expect("importance");
        assert!((score - 0.7).abs() < 0.001, "Expected ~0.7, got {score}");
        assert!(result.embedding.is_none());
    }

    #[tokio::test]
    async fn test_compression_has_no_trajectory_side_effects() {
        let store = Arc::new(InMemoryTrajectoryStore::new());
        record(
            &store,
            "m1",
            MemoryOperation::Retrieve,
            Some(reward(0.9)),
            1,
        )
        .await;
        let manager = CompressionManager::new(Arc::new(MockLlmService::new()), store.clone());
        let memories = vec![create_test_entry("m1", Some(0.8))];

        manager
            .compress(&ctx(), &memories, "cmp_1")
            .await
            .expect("compress");
        manager
            .compress(&ctx(), &memories, "cmp_1")
            .await
            .expect("compress again");

        assert_eq!(store.operation_count(&ctx()).await.expect("count"), 1);
    }
}
