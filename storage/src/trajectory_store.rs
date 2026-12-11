//! Durable memory trajectory events (design D2 of `add-sleep-consolidation`).
//!
//! A *trajectory* is the append-only log of what happened to a memory:
//! it was added, retrieved, rewarded and so on. Consolidation jobs read it to
//! find failed episodes (hindsight replay) and rewarded memories (proposal
//! drafting). Before this module the log lived in a process-local `HashMap`
//! inside `MemoryManager`, which is invisible to the other replicas and lost
//! on restart.
//!
//! * [`TrajectoryStore`]: the storage trait.
//! * [`PgTrajectoryStore`]: Postgres implementation. Every call runs inside
//!   [`PostgresBackend::with_tenant_context`], so the RLS policy on
//!   `memory_trajectory_events` and the explicit `tenant_id = $1` predicate
//!   both apply. Safe for any number of replicas.
//! * [`InMemoryTrajectoryStore`]: single-process implementation for tests and
//!   local development. It must never back a multi-replica deployment.
//!
//! # Semantics shared by both implementations
//!
//! * An *episode* is the set of events with the same `episode_id` inside one
//!   tenant. Its `last_event_at` is the newest `created_at` of any of its
//!   events, whatever the layer.
//! * [`TrajectoryStore::closed_episodes`] selects an episode when **any** of
//!   its events is in `layers`. The [`EpisodeSummary`] then reports the layer
//!   of the most recent event *in those layers*, and its `negative_rewards`
//!   and `reward_sum` count only rewards on events in those layers; `events`
//!   and `last_event_at` cover the whole episode. (Before, the filter applied
//!   to the layer of the episode's most recent event, so any later write in
//!   another layer, e.g. a project memory in the same "user x hour" window,
//!   hid a failed agent or session episode from hindsight replay.)
//! * `closed_episodes` selects episodes with `since <= last_event_at <
//!   closed_before`, oldest first (ties by `episode_id`).
//! * `for_memory` returns the most recent `limit` events, oldest first.
//! * `reward_stats` counts a reward as positive when `score > 0` and negative
//!   when `score < 0`; `mean` is taken over every rewarded event in the window
//!   (zero when there is none).
//! * `query_text` is truncated to [`MAX_QUERY_TEXT_CHARS`] and `reasoning` to
//!   [`MAX_REASONING_CHARS`] on write.
//! * A record whose `tenant_id` differs from the context's tenant is rejected,
//!   so a bug in a caller cannot write across tenants.
//! * Rewards are persisted as `(reward_type, reward_score)`. When a record is
//!   read back from Postgres the reward's `reasoning` is the record's
//!   `reasoning`, its `agent_id` the record's `agent_id` and its `timestamp`
//!   the record's `created_at`.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use mk_core::types::{MemoryLayer, MemoryOperation, RewardSignal, RewardType, TenantContext};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sqlx::{Row, postgres::PgRow};
use thiserror::Error;

use crate::postgres::{PostgresBackend, PostgresError};

/// Maximum stored length (in chars) of `query_text`.
pub const MAX_QUERY_TEXT_CHARS: usize = 2_000;
/// Maximum stored length (in chars) of `reasoning`.
pub const MAX_REASONING_CHARS: usize = 4_000;

/// Errors returned by a [`TrajectoryStore`].
#[derive(Debug, Error)]
pub enum TrajectoryError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("postgres error: {0}")]
    Postgres(#[from] PostgresError),
    #[error("invalid trajectory record: {0}")]
    InvalidRecord(String),
    #[error("unknown memory layer in stored event: {0}")]
    UnknownLayer(String),
    #[error("unknown memory operation in stored event: {0}")]
    UnknownOperation(String),
    #[error("unknown reward type in stored event: {0}")]
    UnknownRewardType(String),
}

/// One durable trajectory event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryRecord {
    pub tenant_id: String,
    pub user_id: String,
    pub agent_id: Option<String>,
    pub episode_id: String,
    pub memory_id: String,
    pub layer: MemoryLayer,
    pub operation: MemoryOperation,
    pub reward: Option<RewardSignal>,
    /// Truncated to [`MAX_QUERY_TEXT_CHARS`] on write.
    pub query_text: Option<String>,
    pub reasoning: Option<String>,
    /// Epoch seconds.
    pub created_at: i64,
}

/// Aggregate of one episode, as returned by
/// [`TrajectoryStore::closed_episodes`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeSummary {
    pub episode_id: String,
    /// Layer of the episode's most recent event among the selected layers.
    pub layer: MemoryLayer,
    /// Number of events of the episode, in any layer.
    pub events: u32,
    /// Number of events in the selected layers whose reward score is below
    /// zero.
    pub negative_rewards: u32,
    /// Sum of the reward scores of the events in the selected layers.
    pub reward_sum: f32,
    pub last_event_at: i64,
}

/// Selection of [`TrajectoryStore::failed_closed_episodes`].
#[derive(Debug, Clone, PartialEq)]
pub struct FailedEpisodeQuery {
    /// An episode is selected when at least one of its events is in these
    /// layers; only rewards on those events count (see [`EpisodeSummary`]).
    pub layers: Vec<MemoryLayer>,
    /// Inclusive lower bound of `last_event_at` (epoch seconds).
    pub since: i64,
    /// Exclusive upper bound of `last_event_at` (epoch seconds).
    pub closed_before: i64,
    /// An episode failed when it has at least this many negative rewards ...
    pub min_negative: u32,
    /// ... or its reward sum is at most this.
    pub max_reward_sum: f32,
    /// Keyset cursor: only episodes ordered after `(last_event_at,
    /// episode_id)`.
    pub after: Option<(i64, String)>,
    /// Hint: leave out episodes whose `hindsight_replay` ledger row is final
    /// (`done`, `skipped`, `dead`). The Postgres store honours it; the
    /// in-memory store cannot see the ledger and ignores it, so callers
    /// must still tolerate finished episodes.
    pub skip_finished_replays: bool,
    pub limit: usize,
}

impl FailedEpisodeQuery {
    fn is_failed(&self, e: &EpisodeSummary) -> bool {
        e.negative_rewards >= self.min_negative || e.reward_sum <= self.max_reward_sum
    }

    fn is_after(&self, e: &EpisodeSummary) -> bool {
        self.after
            .as_ref()
            .is_none_or(|(at, id)| (e.last_event_at, e.episode_id.as_str()) > (*at, id.as_str()))
    }
}

/// Reward counts of one memory inside a time window.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct RewardStats {
    pub positive: u32,
    pub negative: u32,
    pub mean: f32,
}

#[async_trait]
pub trait TrajectoryStore: Send + Sync {
    /// Append one event under `ctx`'s tenant.
    async fn record(
        &self,
        ctx: &TenantContext,
        rec: TrajectoryRecord,
    ) -> Result<(), TrajectoryError>;

    /// The most recent `limit` events of `memory_id`, oldest first.
    async fn for_memory(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        limit: usize,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError>;

    /// Number of events recorded for the tenant.
    async fn operation_count(&self, ctx: &TenantContext) -> Result<u64, TrajectoryError>;

    /// Episodes with at least one event in `layers` whose most recent event
    /// (in any layer) was written at or after `since` and strictly before
    /// `closed_before` (epoch seconds), oldest first, at most `limit`.
    async fn closed_episodes(
        &self,
        ctx: &TenantContext,
        layers: &[MemoryLayer],
        since: i64,
        closed_before: i64,
        limit: usize,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError>;

    /// Closed episodes (as [`Self::closed_episodes`]) that failed and are
    /// after the query cursor, oldest first, at most `limit`. The failure
    /// filter and the cursor apply *before* the limit, so old healthy
    /// episodes never hide newer failed ones.
    ///
    /// The default reads every closed episode and filters in process;
    /// stores override it.
    async fn failed_closed_episodes(
        &self,
        ctx: &TenantContext,
        query: &FailedEpisodeQuery,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError> {
        let mut out: Vec<EpisodeSummary> = self
            .closed_episodes(
                ctx,
                &query.layers,
                query.since,
                query.closed_before,
                usize::MAX,
            )
            .await?
            .into_iter()
            .filter(|e| query.is_failed(e) && query.is_after(e))
            .collect();
        out.truncate(query.limit);
        Ok(out)
    }

    /// Every event of an episode, oldest first.
    async fn episode(
        &self,
        ctx: &TenantContext,
        episode_id: &str,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError>;

    /// Reward counts of `memory_id` for events written at or after `since`.
    async fn reward_stats(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        since: i64,
    ) -> Result<RewardStats, TrajectoryError>;
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Validate the record against the context and apply the write-side limits.
fn normalize(
    ctx: &TenantContext,
    mut rec: TrajectoryRecord,
) -> Result<TrajectoryRecord, TrajectoryError> {
    if rec.tenant_id != ctx.tenant_id.as_str() {
        return Err(TrajectoryError::InvalidRecord(
            "record tenant_id differs from the context tenant".to_string(),
        ));
    }
    if rec.episode_id.is_empty() || rec.memory_id.is_empty() {
        return Err(TrajectoryError::InvalidRecord(
            "episode_id and memory_id must not be empty".to_string(),
        ));
    }
    if let Some(r) = &rec.reward {
        if !(-1.0..=1.0).contains(&r.score) {
            return Err(TrajectoryError::InvalidRecord(format!(
                "reward score {} outside [-1, 1]",
                r.score
            )));
        }
    }
    rec.query_text = rec
        .query_text
        .map(|q| truncate_chars(&q, MAX_QUERY_TEXT_CHARS));
    rec.reasoning = rec
        .reasoning
        .map(|r| truncate_chars(&r, MAX_REASONING_CHARS));
    Ok(rec)
}

fn operation_str(op: &MemoryOperation) -> &'static str {
    match op {
        MemoryOperation::Add => "add",
        MemoryOperation::Update => "update",
        MemoryOperation::Delete => "delete",
        MemoryOperation::Retrieve => "retrieve",
        MemoryOperation::Prune => "prune",
        MemoryOperation::Compress => "compress",
        MemoryOperation::Noop => "noop",
    }
}

fn parse_operation(s: &str) -> Result<MemoryOperation, TrajectoryError> {
    Ok(match s {
        "add" => MemoryOperation::Add,
        "update" => MemoryOperation::Update,
        "delete" => MemoryOperation::Delete,
        "retrieve" => MemoryOperation::Retrieve,
        "prune" => MemoryOperation::Prune,
        "compress" => MemoryOperation::Compress,
        "noop" => MemoryOperation::Noop,
        other => return Err(TrajectoryError::UnknownOperation(other.to_string())),
    })
}

fn clamp_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn count_u32(v: i64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

// ---------------------------------------------------------------------------
// In-memory implementation
// ---------------------------------------------------------------------------

/// Single-process store for tests and local development. Not shared across
/// replicas.
#[derive(Default)]
pub struct InMemoryTrajectoryStore {
    by_tenant: Mutex<HashMap<String, Vec<TrajectoryRecord>>>,
}

impl InMemoryTrajectoryStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl TrajectoryStore for InMemoryTrajectoryStore {
    async fn record(
        &self,
        ctx: &TenantContext,
        rec: TrajectoryRecord,
    ) -> Result<(), TrajectoryError> {
        let rec = normalize(ctx, rec)?;
        self.by_tenant
            .lock()
            .entry(ctx.tenant_id.to_string())
            .or_default()
            .push(rec);
        Ok(())
    }

    async fn for_memory(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        limit: usize,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError> {
        let guard = self.by_tenant.lock();
        let mut hits: Vec<(usize, &TrajectoryRecord)> = guard
            .get(ctx.tenant_id.as_str())
            .map(|v| {
                v.iter()
                    .enumerate()
                    .filter(|(_, r)| r.memory_id == memory_id)
                    .collect()
            })
            .unwrap_or_default();
        hits.sort_by_key(|(i, r)| (r.created_at, *i));
        let skip = hits.len().saturating_sub(limit);
        Ok(hits
            .into_iter()
            .skip(skip)
            .map(|(_, r)| r.clone())
            .collect())
    }

    async fn operation_count(&self, ctx: &TenantContext) -> Result<u64, TrajectoryError> {
        Ok(self
            .by_tenant
            .lock()
            .get(ctx.tenant_id.as_str())
            .map_or(0, |v| v.len() as u64))
    }

    async fn closed_episodes(
        &self,
        ctx: &TenantContext,
        layers: &[MemoryLayer],
        since: i64,
        closed_before: i64,
        limit: usize,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError> {
        let guard = self.by_tenant.lock();
        let Some(records) = guard.get(ctx.tenant_id.as_str()) else {
            return Ok(Vec::new());
        };
        // episode_id -> (events, negatives, sum, last_at,
        //                latest event in `layers`: (at, idx, layer))
        type Agg = (u32, u32, f32, i64, Option<(i64, usize, MemoryLayer)>);
        let mut agg: BTreeMap<&str, Agg> = BTreeMap::new();
        for (idx, r) in records.iter().enumerate() {
            let e = agg
                .entry(r.episode_id.as_str())
                .or_insert((0, 0, 0.0, i64::MIN, None));
            e.0 += 1;
            e.3 = e.3.max(r.created_at);
            if !layers.contains(&r.layer) {
                continue;
            }
            let score = r.reward.as_ref().map(|w| w.score);
            if score.is_some_and(|s| s < 0.0) {
                e.1 += 1;
            }
            e.2 += score.unwrap_or(0.0);
            if e.4.is_none_or(|(at, i, _)| (r.created_at, idx) >= (at, i)) {
                e.4 = Some((r.created_at, idx, r.layer));
            }
        }
        let mut out: Vec<EpisodeSummary> = agg
            .into_iter()
            .filter_map(|(id, v)| {
                let (_, _, layer) = v.4?;
                (v.3 >= since && v.3 < closed_before).then_some((id, v, layer))
            })
            .map(|(id, v, layer)| EpisodeSummary {
                episode_id: id.to_string(),
                layer,
                events: v.0,
                negative_rewards: v.1,
                reward_sum: v.2,
                last_event_at: v.3,
            })
            .collect();
        out.sort_by(|a, b| (a.last_event_at, &a.episode_id).cmp(&(b.last_event_at, &b.episode_id)));
        out.truncate(limit);
        Ok(out)
    }

    async fn failed_closed_episodes(
        &self,
        ctx: &TenantContext,
        query: &FailedEpisodeQuery,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError> {
        let mut out: Vec<EpisodeSummary> = self
            .closed_episodes(
                ctx,
                &query.layers,
                query.since,
                query.closed_before,
                usize::MAX,
            )
            .await?
            .into_iter()
            .filter(|e| query.is_failed(e) && query.is_after(e))
            .collect();
        out.truncate(query.limit);
        Ok(out)
    }

    async fn episode(
        &self,
        ctx: &TenantContext,
        episode_id: &str,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError> {
        let guard = self.by_tenant.lock();
        let mut hits: Vec<(usize, &TrajectoryRecord)> = guard
            .get(ctx.tenant_id.as_str())
            .map(|v| {
                v.iter()
                    .enumerate()
                    .filter(|(_, r)| r.episode_id == episode_id)
                    .collect()
            })
            .unwrap_or_default();
        hits.sort_by_key(|(i, r)| (r.created_at, *i));
        Ok(hits.into_iter().map(|(_, r)| r.clone()).collect())
    }

    async fn reward_stats(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        since: i64,
    ) -> Result<RewardStats, TrajectoryError> {
        let guard = self.by_tenant.lock();
        let mut stats = RewardStats::default();
        let mut sum = 0.0_f64;
        let mut n = 0_u32;
        for r in guard.get(ctx.tenant_id.as_str()).into_iter().flatten() {
            if r.memory_id != memory_id || r.created_at < since {
                continue;
            }
            let Some(w) = &r.reward else { continue };
            n += 1;
            sum += f64::from(w.score);
            if w.score > 0.0 {
                stats.positive += 1;
            } else if w.score < 0.0 {
                stats.negative += 1;
            }
        }
        if n > 0 {
            stats.mean = (sum / f64::from(n)) as f32;
        }
        Ok(stats)
    }
}

// ---------------------------------------------------------------------------
// Postgres implementation
// ---------------------------------------------------------------------------

/// Postgres-backed store. Every call is tenant-scoped through
/// [`PostgresBackend::with_tenant_context`].
pub struct PgTrajectoryStore {
    backend: std::sync::Arc<PostgresBackend>,
}

const INSERT_SQL: &str = r"
INSERT INTO memory_trajectory_events
    (tenant_id, user_id, agent_id, episode_id, memory_id, memory_layer, operation,
     reward_type, reward_score, query_text, reasoning, created_at)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)";

/// The most recent `$3` events of a memory, oldest first.
const FOR_MEMORY_SQL: &str = r"
SELECT tenant_id, user_id, agent_id, episode_id, memory_id, memory_layer, operation,
       reward_type, reward_score, query_text, reasoning, created_at
FROM (
    SELECT id, tenant_id, user_id, agent_id, episode_id, memory_id, memory_layer, operation,
           reward_type, reward_score, query_text, reasoning, created_at
    FROM memory_trajectory_events
    WHERE tenant_id = $1 AND memory_id = $2
    ORDER BY created_at DESC, id DESC
    LIMIT $3
) recent
ORDER BY created_at, id";

const EPISODE_SQL: &str = r"
SELECT tenant_id, user_id, agent_id, episode_id, memory_id, memory_layer, operation,
       reward_type, reward_score, query_text, reasoning, created_at
FROM memory_trajectory_events
WHERE tenant_id = $1 AND episode_id = $2
ORDER BY created_at, id";

/// Episode aggregation. An episode qualifies when one of its events is in
/// `$4`; `layer` is the layer of its most recent event in `$4`, and the
/// reward aggregates count only events in `$4`.
const CLOSED_EPISODES_SQL: &str = r"
SELECT episode_id, layer, events, negative, reward_sum, last_event_at FROM (
    SELECT episode_id,
           count(*)::bigint                                          AS events,
           (count(*) FILTER (WHERE reward_score < 0
                               AND memory_layer = ANY($4)))::bigint  AS negative,
           COALESCE(sum(reward_score) FILTER (WHERE memory_layer = ANY($4)), 0)::float8
                                                                     AS reward_sum,
           max(created_at)                                           AS last_event_at,
           (array_agg(memory_layer ORDER BY created_at DESC, id DESC)
                FILTER (WHERE memory_layer = ANY($4)))[1]            AS layer
    FROM memory_trajectory_events
    WHERE tenant_id = $1
    GROUP BY episode_id
) ep
WHERE last_event_at >= $2 AND last_event_at < $3 AND layer IS NOT NULL
ORDER BY last_event_at, episode_id
LIMIT $5";

/// [`CLOSED_EPISODES_SQL`] with the failure filter, the keyset cursor and
/// the finished-replay exclusion applied before the LIMIT.
const FAILED_EPISODES_SQL: &str = r"
SELECT episode_id, layer, events, negative, reward_sum, last_event_at FROM (
    SELECT episode_id,
           count(*)::bigint                                          AS events,
           (count(*) FILTER (WHERE reward_score < 0
                               AND memory_layer = ANY($4)))::bigint  AS negative,
           COALESCE(sum(reward_score) FILTER (WHERE memory_layer = ANY($4)), 0)::float8
                                                                     AS reward_sum,
           max(created_at)                                           AS last_event_at,
           (array_agg(memory_layer ORDER BY created_at DESC, id DESC)
                FILTER (WHERE memory_layer = ANY($4)))[1]            AS layer
    FROM memory_trajectory_events
    WHERE tenant_id = $1
    GROUP BY episode_id
) ep
WHERE last_event_at >= $2 AND last_event_at < $3 AND layer IS NOT NULL
  AND (negative >= $5 OR reward_sum <= $6)
  AND (last_event_at, episode_id) > ($7, $8)
  AND (NOT $9 OR NOT EXISTS (
        SELECT 1 FROM consolidation_ledger l
        WHERE l.tenant_id = $1 AND l.job_kind = 'hindsight_replay'
          AND l.subject_key = ep.episode_id
          AND l.status IN ('done', 'skipped', 'dead')))
ORDER BY last_event_at, episode_id
LIMIT $10";

const REWARD_STATS_SQL: &str = r"
SELECT (count(*) FILTER (WHERE reward_score > 0))::bigint AS positive,
       (count(*) FILTER (WHERE reward_score < 0))::bigint AS negative,
       COALESCE(avg(reward_score), 0)::float8             AS mean
FROM memory_trajectory_events
WHERE tenant_id = $1 AND memory_id = $2 AND created_at >= $3 AND reward_score IS NOT NULL";

impl PgTrajectoryStore {
    #[must_use]
    pub fn new(backend: std::sync::Arc<PostgresBackend>) -> Self {
        Self { backend }
    }

    fn row_to_summary(row: &PgRow) -> Result<EpisodeSummary, TrajectoryError> {
        let layer: String = row.try_get("layer")?;
        Ok(EpisodeSummary {
            episode_id: row.try_get("episode_id")?,
            layer: layer
                .parse::<MemoryLayer>()
                .map_err(|_| TrajectoryError::UnknownLayer(layer.clone()))?,
            events: count_u32(row.try_get("events")?),
            negative_rewards: count_u32(row.try_get("negative")?),
            reward_sum: row.try_get::<f64, _>("reward_sum")? as f32,
            last_event_at: row.try_get("last_event_at")?,
        })
    }

    fn row_to_record(row: &PgRow) -> Result<TrajectoryRecord, TrajectoryError> {
        let layer: String = row.try_get("memory_layer")?;
        let operation: String = row.try_get("operation")?;
        let reward_type: Option<String> = row.try_get("reward_type")?;
        let reward_score: Option<f32> = row.try_get("reward_score")?;
        let reasoning: Option<String> = row.try_get("reasoning")?;
        let agent_id: Option<String> = row.try_get("agent_id")?;
        let created_at: i64 = row.try_get("created_at")?;
        let reward = match (reward_type, reward_score) {
            (Some(t), Some(score)) => Some(RewardSignal {
                reward_type: t
                    .parse::<RewardType>()
                    .map_err(|_| TrajectoryError::UnknownRewardType(t.clone()))?,
                score,
                reasoning: reasoning.clone(),
                agent_id: agent_id.clone(),
                timestamp: created_at,
            }),
            _ => None,
        };
        Ok(TrajectoryRecord {
            tenant_id: row.try_get("tenant_id")?,
            user_id: row.try_get("user_id")?,
            agent_id,
            episode_id: row.try_get("episode_id")?,
            memory_id: row.try_get("memory_id")?,
            layer: layer
                .parse::<MemoryLayer>()
                .map_err(|_| TrajectoryError::UnknownLayer(layer.clone()))?,
            operation: parse_operation(&operation)?,
            reward,
            query_text: row.try_get("query_text")?,
            reasoning,
            created_at,
        })
    }
}

#[async_trait]
impl TrajectoryStore for PgTrajectoryStore {
    async fn record(
        &self,
        ctx: &TenantContext,
        rec: TrajectoryRecord,
    ) -> Result<(), TrajectoryError> {
        let rec = normalize(ctx, rec)?;
        self.backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    sqlx::query(INSERT_SQL)
                        .bind(&rec.tenant_id)
                        .bind(&rec.user_id)
                        .bind(&rec.agent_id)
                        .bind(&rec.episode_id)
                        .bind(&rec.memory_id)
                        .bind(rec.layer.to_string())
                        .bind(operation_str(&rec.operation))
                        .bind(rec.reward.as_ref().map(|r| r.reward_type.to_string()))
                        .bind(rec.reward.as_ref().map(|r| r.score))
                        .bind(&rec.query_text)
                        .bind(&rec.reasoning)
                        .bind(rec.created_at)
                        .execute(&mut **tx)
                        .await?;
                    Ok(())
                })
            })
            .await?;
        Ok(())
    }

    async fn for_memory(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        limit: usize,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let memory_id = memory_id.to_string();
        let limit = clamp_limit(limit);
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(FOR_MEMORY_SQL)
                        .bind(&tenant)
                        .bind(&memory_id)
                        .bind(limit)
                        .fetch_all(&mut **tx)
                        .await?;
                    Ok(rows)
                })
            })
            .await?;
        rows.iter().map(Self::row_to_record).collect()
    }

    async fn operation_count(&self, ctx: &TenantContext) -> Result<u64, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let n: i64 = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let row = sqlx::query(
                        "SELECT count(*)::bigint AS n FROM memory_trajectory_events \
                         WHERE tenant_id = $1",
                    )
                    .bind(&tenant)
                    .fetch_one(&mut **tx)
                    .await?;
                    Ok(row.try_get::<i64, _>("n")?)
                })
            })
            .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn closed_episodes(
        &self,
        ctx: &TenantContext,
        layers: &[MemoryLayer],
        since: i64,
        closed_before: i64,
        limit: usize,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let layer_names: Vec<String> = layers.iter().map(ToString::to_string).collect();
        let limit = clamp_limit(limit);
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(CLOSED_EPISODES_SQL)
                        .bind(&tenant)
                        .bind(since)
                        .bind(closed_before)
                        .bind(&layer_names)
                        .bind(limit)
                        .fetch_all(&mut **tx)
                        .await?;
                    Ok(rows)
                })
            })
            .await?;
        rows.iter().map(Self::row_to_summary).collect()
    }

    async fn failed_closed_episodes(
        &self,
        ctx: &TenantContext,
        query: &FailedEpisodeQuery,
    ) -> Result<Vec<EpisodeSummary>, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let layer_names: Vec<String> = query.layers.iter().map(ToString::to_string).collect();
        let (after_at, after_id) = query.after.clone().unwrap_or((i64::MIN, String::new()));
        let query = query.clone();
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(FAILED_EPISODES_SQL)
                        .bind(&tenant)
                        .bind(query.since)
                        .bind(query.closed_before)
                        .bind(&layer_names)
                        .bind(i64::from(query.min_negative))
                        .bind(f64::from(query.max_reward_sum))
                        .bind(after_at)
                        .bind(&after_id)
                        .bind(query.skip_finished_replays)
                        .bind(clamp_limit(query.limit))
                        .fetch_all(&mut **tx)
                        .await?;
                    Ok(rows)
                })
            })
            .await?;
        rows.iter().map(Self::row_to_summary).collect()
    }

    async fn episode(
        &self,
        ctx: &TenantContext,
        episode_id: &str,
    ) -> Result<Vec<TrajectoryRecord>, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let episode_id = episode_id.to_string();
        let rows = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let rows = sqlx::query(EPISODE_SQL)
                        .bind(&tenant)
                        .bind(&episode_id)
                        .fetch_all(&mut **tx)
                        .await?;
                    Ok(rows)
                })
            })
            .await?;
        rows.iter().map(Self::row_to_record).collect()
    }

    async fn reward_stats(
        &self,
        ctx: &TenantContext,
        memory_id: &str,
        since: i64,
    ) -> Result<RewardStats, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let memory_id = memory_id.to_string();
        let row = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let row = sqlx::query(REWARD_STATS_SQL)
                        .bind(&tenant)
                        .bind(&memory_id)
                        .bind(since)
                        .fetch_one(&mut **tx)
                        .await?;
                    Ok(row)
                })
            })
            .await?;
        Ok(RewardStats {
            positive: count_u32(row.try_get("positive")?),
            negative: count_u32(row.try_get("negative")?),
            mean: row.try_get::<f64, _>("mean")? as f32,
        })
    }
}

/// Retention of trajectory events: delete what is older than a cutoff.
///
/// Separate from [`TrajectoryStore`] because only the daily retention purge
/// needs it.
#[async_trait]
pub trait TrajectoryRetention: Send + Sync {
    /// Delete the tenant's events with `created_at < cutoff_epoch_secs`
    /// (epoch seconds) and return how many were deleted.
    async fn purge_older_than(
        &self,
        ctx: &TenantContext,
        cutoff_epoch_secs: i64,
    ) -> Result<u64, TrajectoryError>;
}

#[async_trait]
impl TrajectoryRetention for InMemoryTrajectoryStore {
    async fn purge_older_than(
        &self,
        ctx: &TenantContext,
        cutoff_epoch_secs: i64,
    ) -> Result<u64, TrajectoryError> {
        let mut guard = self.by_tenant.lock();
        let Some(events) = guard.get_mut(ctx.tenant_id.as_str()) else {
            return Ok(0);
        };
        let before = events.len();
        events.retain(|r| r.created_at >= cutoff_epoch_secs);
        Ok((before - events.len()) as u64)
    }
}

const PURGE_SQL: &str =
    "DELETE FROM memory_trajectory_events WHERE tenant_id = $1 AND created_at < $2";

#[async_trait]
impl TrajectoryRetention for PgTrajectoryStore {
    async fn purge_older_than(
        &self,
        ctx: &TenantContext,
        cutoff_epoch_secs: i64,
    ) -> Result<u64, TrajectoryError> {
        let tenant = ctx.tenant_id.to_string();
        let deleted = self
            .backend
            .with_tenant_context(ctx, |tx| {
                Box::pin(async move {
                    let result = sqlx::query(PURGE_SQL)
                        .bind(&tenant)
                        .bind(cutoff_epoch_secs)
                        .execute(&mut **tx)
                        .await?;
                    Ok(result.rows_affected())
                })
            })
            .await?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};

    fn ctx(tenant: &str) -> TenantContext {
        TenantContext::new(
            TenantId::new(tenant.to_string()).unwrap(),
            UserId::new("u1".to_string()).unwrap(),
        )
    }

    fn reward(score: f32) -> Option<RewardSignal> {
        Some(RewardSignal {
            reward_type: if score >= 0.0 {
                RewardType::Helpful
            } else {
                RewardType::Irrelevant
            },
            score,
            reasoning: None,
            agent_id: None,
            timestamp: 0,
        })
    }

    fn rec(
        tenant: &str,
        episode: &str,
        memory: &str,
        layer: MemoryLayer,
        at: i64,
        score: Option<f32>,
    ) -> TrajectoryRecord {
        TrajectoryRecord {
            tenant_id: tenant.to_string(),
            user_id: "u1".to_string(),
            agent_id: None,
            episode_id: episode.to_string(),
            memory_id: memory.to_string(),
            layer,
            operation: if score.is_some() {
                MemoryOperation::Update
            } else {
                MemoryOperation::Retrieve
            },
            reward: score.and_then(reward),
            query_text: None,
            reasoning: None,
            created_at: at,
        }
    }

    async fn put(store: &InMemoryTrajectoryStore, r: TrajectoryRecord) {
        let c = ctx(&r.tenant_id.clone());
        store.record(&c, r).await.unwrap();
    }

    /// Review M2: the failure filter and the cursor apply before the limit.
    #[tokio::test]
    async fn failed_closed_episodes_filters_before_the_limit_and_pages() {
        let s = InMemoryTrajectoryStore::new();
        for i in 0..5 {
            put(
                &s,
                rec(
                    "t1",
                    &format!("ok{i}"),
                    "m",
                    MemoryLayer::Session,
                    10 + i,
                    Some(0.5),
                ),
            )
            .await;
        }
        put(
            &s,
            rec("t1", "two-neg", "m", MemoryLayer::Session, 100, Some(-0.1)),
        )
        .await;
        put(
            &s,
            rec("t1", "two-neg", "m", MemoryLayer::Session, 101, Some(-0.1)),
        )
        .await;
        put(
            &s,
            rec("t1", "low-sum", "m", MemoryLayer::Session, 200, Some(-0.9)),
        )
        .await;
        put(
            &s,
            rec("t1", "one-neg", "m", MemoryLayer::Session, 300, Some(-0.2)),
        )
        .await;
        let mut q = FailedEpisodeQuery {
            layers: vec![MemoryLayer::Session],
            since: 0,
            closed_before: 1_000,
            min_negative: 2,
            max_reward_sum: -0.5,
            after: None,
            skip_finished_replays: true,
            limit: 1,
        };
        let ids = |v: Vec<EpisodeSummary>| v.into_iter().map(|e| e.episode_id).collect::<Vec<_>>();
        assert_eq!(
            ids(s.failed_closed_episodes(&ctx("t1"), &q).await.unwrap()),
            vec!["two-neg"]
        );
        q.after = Some((101, "two-neg".to_string()));
        assert_eq!(
            ids(s.failed_closed_episodes(&ctx("t1"), &q).await.unwrap()),
            vec!["low-sum"]
        );
        q.after = Some((200, "low-sum".to_string()));
        assert!(
            s.failed_closed_episodes(&ctx("t1"), &q)
                .await
                .unwrap()
                .is_empty()
        );
        // Tenant isolation.
        q.after = None;
        assert!(
            s.failed_closed_episodes(&ctx("t2"), &q)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn closed_episodes_respects_since_and_closed_before() {
        let s = InMemoryTrajectoryStore::new();
        put(
            &s,
            rec("t1", "old", "m1", MemoryLayer::Session, 50, Some(-1.0)),
        )
        .await;
        put(
            &s,
            rec("t1", "mid", "m2", MemoryLayer::Session, 150, Some(-1.0)),
        )
        .await;
        put(
            &s,
            rec("t1", "live", "m3", MemoryLayer::Session, 950, Some(-1.0)),
        )
        .await;
        let got = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Session], 100, 900, 10)
            .await
            .unwrap();
        let ids: Vec<_> = got.iter().map(|e| e.episode_id.as_str()).collect();
        assert_eq!(ids, vec!["mid"], "old is before since, live is not closed");
        // Boundaries: since is inclusive, closed_before is exclusive.
        let got = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Session], 150, 950, 10)
            .await
            .unwrap();
        let ids: Vec<_> = got.iter().map(|e| e.episode_id.as_str()).collect();
        assert_eq!(ids, vec!["mid"]);
    }

    #[tokio::test]
    async fn closed_episodes_uses_last_event_of_the_whole_episode() {
        let s = InMemoryTrajectoryStore::new();
        // First event is old, last event is recent: the episode is still live.
        put(
            &s,
            rec("t1", "e", "m1", MemoryLayer::Session, 10, Some(-1.0)),
        )
        .await;
        put(&s, rec("t1", "e", "m2", MemoryLayer::Session, 990, None)).await;
        let got = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Session], 0, 900, 10)
            .await
            .unwrap();
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn closed_episodes_filters_by_layer_of_latest_event() {
        let s = InMemoryTrajectoryStore::new();
        put(&s, rec("t1", "a", "m1", MemoryLayer::Session, 100, None)).await;
        put(&s, rec("t1", "b", "m2", MemoryLayer::Agent, 100, None)).await;
        put(&s, rec("t1", "c", "m3", MemoryLayer::Org, 100, None)).await;
        // Episode d moves from Org to Session: it counts as Session.
        put(&s, rec("t1", "d", "m4", MemoryLayer::Org, 90, None)).await;
        put(&s, rec("t1", "d", "m5", MemoryLayer::Session, 100, None)).await;
        let got = s
            .closed_episodes(
                &ctx("t1"),
                &[MemoryLayer::Session, MemoryLayer::Agent],
                0,
                1_000,
                10,
            )
            .await
            .unwrap();
        let ids: Vec<_> = got.iter().map(|e| e.episode_id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "d"]);
        assert_eq!(got[2].layer, MemoryLayer::Session);
        assert_eq!(got[2].events, 2);
    }

    /// G1: without a session id an episode is "user x hour"; a failed agent
    /// episode followed by project-layer activity in the same window must
    /// still be selected, and the project-layer rewards must not count.
    #[tokio::test]
    async fn later_events_in_other_layers_do_not_hide_an_episode() {
        let s = InMemoryTrajectoryStore::new();
        put(
            &s,
            rec("t1", "e", "m1", MemoryLayer::Agent, 100, Some(-0.8)),
        )
        .await;
        put(
            &s,
            rec("t1", "e", "m2", MemoryLayer::Agent, 110, Some(-0.8)),
        )
        .await;
        put(
            &s,
            rec("t1", "e", "m3", MemoryLayer::Project, 120, Some(1.0)),
        )
        .await;
        put(&s, rec("t1", "e", "m3", MemoryLayer::Project, 130, None)).await;
        let got = s
            .closed_episodes(
                &ctx("t1"),
                &[MemoryLayer::Session, MemoryLayer::Agent],
                0,
                1_000,
                10,
            )
            .await
            .unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].layer, MemoryLayer::Agent);
        assert_eq!(got[0].events, 4);
        assert_eq!(got[0].negative_rewards, 2);
        assert!((got[0].reward_sum - -1.6).abs() < 1e-5, "{got:?}");
        assert_eq!(got[0].last_event_at, 130);
        let q = FailedEpisodeQuery {
            layers: vec![MemoryLayer::Session, MemoryLayer::Agent],
            since: 0,
            closed_before: 1_000,
            min_negative: 2,
            max_reward_sum: -1.0,
            after: None,
            skip_finished_replays: false,
            limit: 10,
        };
        assert_eq!(
            s.failed_closed_episodes(&ctx("t1"), &q)
                .await
                .unwrap()
                .len(),
            1
        );
        // An episode with no event in the layers is not selected.
        let none = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Org], 0, 1_000, 10)
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn closed_episodes_aggregates_and_honours_limit() {
        let s = InMemoryTrajectoryStore::new();
        put(
            &s,
            rec("t1", "e1", "m1", MemoryLayer::Session, 10, Some(-0.5)),
        )
        .await;
        put(
            &s,
            rec("t1", "e1", "m2", MemoryLayer::Session, 20, Some(-1.0)),
        )
        .await;
        put(
            &s,
            rec("t1", "e1", "m3", MemoryLayer::Session, 30, Some(1.0)),
        )
        .await;
        put(&s, rec("t1", "e1", "m4", MemoryLayer::Session, 40, None)).await;
        put(&s, rec("t1", "e2", "m5", MemoryLayer::Session, 50, None)).await;
        let got = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Session], 0, 1_000, 10)
            .await
            .unwrap();
        assert_eq!(got.len(), 2);
        let e1 = &got[0];
        assert_eq!(e1.episode_id, "e1");
        assert_eq!(e1.events, 4);
        assert_eq!(e1.negative_rewards, 2);
        assert!((e1.reward_sum - (-0.5)).abs() < 1e-6);
        assert_eq!(e1.last_event_at, 40);
        let limited = s
            .closed_episodes(&ctx("t1"), &[MemoryLayer::Session], 0, 1_000, 1)
            .await
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].episode_id, "e1", "oldest episode first");
    }

    #[tokio::test]
    async fn reward_stats_counts_by_sign() {
        let s = InMemoryTrajectoryStore::new();
        for (at, score) in [(10, 1.0), (20, 0.5), (30, -1.0), (40, 0.0)] {
            put(
                &s,
                rec("t1", "e", "m1", MemoryLayer::Project, at, Some(score)),
            )
            .await;
        }
        put(&s, rec("t1", "e", "m1", MemoryLayer::Project, 50, None)).await;
        put(
            &s,
            rec("t1", "e", "other", MemoryLayer::Project, 60, Some(1.0)),
        )
        .await;
        let st = s.reward_stats(&ctx("t1"), "m1", 0).await.unwrap();
        assert_eq!((st.positive, st.negative), (2, 1));
        assert!(
            (st.mean - 0.125).abs() < 1e-6,
            "mean over 4 rewarded events"
        );
        // `since` excludes the first two events.
        let st = s.reward_stats(&ctx("t1"), "m1", 30).await.unwrap();
        assert_eq!((st.positive, st.negative), (0, 1));
        let st = s.reward_stats(&ctx("t1"), "unknown", 0).await.unwrap();
        assert_eq!(st, RewardStats::default());
    }

    #[tokio::test]
    async fn results_are_tenant_scoped() {
        let s = InMemoryTrajectoryStore::new();
        put(
            &s,
            rec("t1", "e", "m1", MemoryLayer::Session, 10, Some(-1.0)),
        )
        .await;
        put(
            &s,
            rec("t2", "e", "m1", MemoryLayer::Session, 10, Some(1.0)),
        )
        .await;
        let (a, b) = (ctx("t1"), ctx("t2"));
        assert_eq!(s.operation_count(&a).await.unwrap(), 1);
        assert_eq!(s.for_memory(&a, "m1", 10).await.unwrap().len(), 1);
        assert_eq!(s.episode(&a, "e").await.unwrap()[0].tenant_id, "t1");
        assert_eq!(s.reward_stats(&a, "m1", 0).await.unwrap().negative, 1);
        assert_eq!(s.reward_stats(&b, "m1", 0).await.unwrap().negative, 0);
        let eps = s
            .closed_episodes(&b, &[MemoryLayer::Session], 0, 100, 10)
            .await
            .unwrap();
        assert_eq!(eps.len(), 1);
        assert!(eps[0].reward_sum > 0.0, "tenant 2 sees only its own events");
        let none = s
            .closed_episodes(&ctx("t3"), &[MemoryLayer::Session], 0, 100, 10)
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn for_memory_returns_most_recent_limit_oldest_first() {
        let s = InMemoryTrajectoryStore::new();
        for at in [30, 10, 20, 40] {
            put(&s, rec("t1", "e", "m1", MemoryLayer::Session, at, None)).await;
        }
        let got = s.for_memory(&ctx("t1"), "m1", 3).await.unwrap();
        let times: Vec<_> = got.iter().map(|r| r.created_at).collect();
        assert_eq!(times, vec![20, 30, 40]);
    }

    #[tokio::test]
    async fn record_truncates_and_validates() {
        let s = InMemoryTrajectoryStore::new();
        let mut r = rec("t1", "e", "m1", MemoryLayer::Session, 10, None);
        r.query_text = Some("x".repeat(MAX_QUERY_TEXT_CHARS + 500));
        put(&s, r).await;
        let got = s.for_memory(&ctx("t1"), "m1", 1).await.unwrap();
        assert_eq!(
            got[0].query_text.as_ref().unwrap().chars().count(),
            MAX_QUERY_TEXT_CHARS
        );

        let wrong_tenant = rec("t2", "e", "m1", MemoryLayer::Session, 10, None);
        assert!(matches!(
            s.record(&ctx("t1"), wrong_tenant).await,
            Err(TrajectoryError::InvalidRecord(_))
        ));
        let mut bad_score = rec("t1", "e", "m1", MemoryLayer::Session, 10, None);
        bad_score.reward = reward(1.5);
        assert!(matches!(
            s.record(&ctx("t1"), bad_score).await,
            Err(TrajectoryError::InvalidRecord(_))
        ));
        assert_eq!(s.operation_count(&ctx("t1")).await.unwrap(), 1);
    }

    #[test]
    fn operation_text_round_trips() {
        for op in [
            MemoryOperation::Add,
            MemoryOperation::Update,
            MemoryOperation::Delete,
            MemoryOperation::Retrieve,
            MemoryOperation::Prune,
            MemoryOperation::Compress,
            MemoryOperation::Noop,
        ] {
            assert_eq!(parse_operation(operation_str(&op)).unwrap(), op);
        }
        assert!(parse_operation("bogus").is_err());
    }

    #[tokio::test]
    async fn purge_older_than_deletes_only_old_events_of_the_tenant() {
        let store = InMemoryTrajectoryStore::new();
        for (tenant, at) in [("t1", 100), ("t1", 200), ("t1", 300), ("t2", 100)] {
            store
                .record(
                    &ctx(tenant),
                    rec(tenant, "e", "m", MemoryLayer::Project, at, None),
                )
                .await
                .unwrap();
        }
        // Strictly older than the cutoff goes; the cutoff itself stays.
        assert_eq!(store.purge_older_than(&ctx("t1"), 300).await.unwrap(), 2);
        assert_eq!(store.operation_count(&ctx("t1")).await.unwrap(), 1);
        assert_eq!(
            store.operation_count(&ctx("t2")).await.unwrap(),
            1,
            "other tenants are untouched"
        );
        assert_eq!(store.purge_older_than(&ctx("t1"), 300).await.unwrap(), 0);
    }
}
