use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sqlx::{Pool, Postgres, Row};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GraphEventLogError {
    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("Tenant ID is required")]
    MissingTenant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEvent {
    pub id: i64,
    pub tenant_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The per-tenant, totally ordered graph event log (design D8). Seqs are
/// allocated per tenant, start at 1 and have no gaps.
#[async_trait]
pub trait GraphEventStore: Send + Sync {
    /// Append one event and return its seq.
    async fn append(
        &self,
        tenant_id: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64, GraphEventLogError>;

    /// Append several events of one tenant atomically (all or none) with
    /// contiguous seqs, returned in input order.
    async fn append_batch(
        &self,
        tenant_id: &str,
        events: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<i64>, GraphEventLogError>;

    /// Up to `batch_size` events of the tenant with `seq > from_seq`, by seq.
    async fn tail(
        &self,
        tenant_id: &str,
        from_seq: i64,
        batch_size: i64,
    ) -> Result<Vec<GraphEvent>, GraphEventLogError>;

    /// Highest seq of the tenant (0 when empty).
    async fn head_seq(&self, tenant_id: &str) -> Result<i64, GraphEventLogError>;
}

/// Postgres-backed event log (table `graph_events`), shared by all replicas.
pub struct GraphEventLog {
    pool: Pool<Postgres>,
}

impl GraphEventLog {
    pub fn new(pool: Pool<Postgres>) -> Self {
        Self { pool }
    }

    fn advisory_lock_key(tenant_id: &str) -> i64 {
        let mut hasher = DefaultHasher::new();
        "graph_event_seq:".hash(&mut hasher);
        tenant_id.hash(&mut hasher);
        hasher.finish() as i64
    }

    /// Append a new event for the given tenant. Allocates a per-tenant
    /// monotonic seq via advisory lock within a single transaction.
    /// Returns the assigned seq.
    pub async fn append(
        &self,
        tenant_id: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64, GraphEventLogError> {
        let seqs = self
            .append_batch(tenant_id, vec![(kind.to_string(), payload)])
            .await?;
        seqs.first()
            .copied()
            .ok_or(GraphEventLogError::MissingTenant)
    }

    /// Append several events in one transaction with contiguous seqs.
    pub async fn append_batch(
        &self,
        tenant_id: &str,
        events: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<i64>, GraphEventLogError> {
        if tenant_id.is_empty() {
            return Err(GraphEventLogError::MissingTenant);
        }
        if events.is_empty() {
            return Ok(Vec::new());
        }

        let lock_key = Self::advisory_lock_key(tenant_id);

        let mut tx = self.pool.begin().await?;

        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *tx)
            .await?;

        let mut next_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM graph_events WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&mut *tx)
        .await?;

        let mut seqs = Vec::with_capacity(events.len());
        for (kind, payload) in events {
            sqlx::query(
                "INSERT INTO graph_events (tenant_id, seq, kind, payload) VALUES ($1, $2, $3, $4)",
            )
            .bind(tenant_id)
            .bind(next_seq)
            .bind(kind)
            .bind(&payload)
            .execute(&mut *tx)
            .await?;
            seqs.push(next_seq);
            next_seq += 1;
        }

        tx.commit().await?;

        Ok(seqs)
    }

    /// Tail events for a tenant starting after `from_seq`, returning up
    /// to `batch_size` events ordered by seq.
    pub async fn tail(
        &self,
        tenant_id: &str,
        from_seq: i64,
        batch_size: i64,
    ) -> Result<Vec<GraphEvent>, GraphEventLogError> {
        if tenant_id.is_empty() {
            return Err(GraphEventLogError::MissingTenant);
        }

        // `graph_events` has RLS on `app.tenant_id`: read inside a
        // transaction that sets it, as `append_batch` does, so the query
        // also returns rows under the NOBYPASSRLS application role.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_id)
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            r#"
            SELECT id, tenant_id, seq, kind, payload, created_at
            FROM graph_events
            WHERE tenant_id = $1 AND seq > $2
            ORDER BY seq ASC
            LIMIT $3
            "#,
        )
        .bind(tenant_id)
        .bind(from_seq)
        .bind(batch_size)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;

        let events = rows
            .into_iter()
            .map(|row| GraphEvent {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                seq: row.get("seq"),
                kind: row.get("kind"),
                payload: row.get("payload"),
                created_at: row.get("created_at"),
            })
            .collect();

        Ok(events)
    }

    /// Get the current head seq for a tenant (max seq value; 0 when the
    /// tenant has no events). Runs tenant-scoped like [`Self::tail`].
    pub async fn head_seq(&self, tenant_id: &str) -> Result<i64, GraphEventLogError> {
        if tenant_id.is_empty() {
            return Err(GraphEventLogError::MissingTenant);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_id)
            .execute(&mut *tx)
            .await?;
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM graph_events WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;

        Ok(seq.unwrap_or(0))
    }
}

#[async_trait]
impl GraphEventStore for GraphEventLog {
    async fn append(
        &self,
        tenant_id: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64, GraphEventLogError> {
        GraphEventLog::append(self, tenant_id, kind, payload).await
    }

    async fn append_batch(
        &self,
        tenant_id: &str,
        events: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<i64>, GraphEventLogError> {
        GraphEventLog::append_batch(self, tenant_id, events).await
    }

    async fn tail(
        &self,
        tenant_id: &str,
        from_seq: i64,
        batch_size: i64,
    ) -> Result<Vec<GraphEvent>, GraphEventLogError> {
        GraphEventLog::tail(self, tenant_id, from_seq, batch_size).await
    }

    async fn head_seq(&self, tenant_id: &str) -> Result<i64, GraphEventLogError> {
        GraphEventLog::head_seq(self, tenant_id).await
    }
}

/// In-process event log with the same contract as [`GraphEventLog`]. For
/// tests and single-process development only: it is not shared between
/// replicas. Tests model several pods by sharing one instance between
/// several stores.
#[derive(Default)]
pub struct InMemoryGraphEventLog {
    events: Mutex<HashMap<String, Vec<GraphEvent>>>,
}

impl InMemoryGraphEventLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// All events of a tenant, by seq (inspection in tests).
    #[must_use]
    pub fn events(&self, tenant_id: &str) -> Vec<GraphEvent> {
        self.events
            .lock()
            .get(tenant_id)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl GraphEventStore for InMemoryGraphEventLog {
    async fn append(
        &self,
        tenant_id: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64, GraphEventLogError> {
        let seqs = self
            .append_batch(tenant_id, vec![(kind.to_string(), payload)])
            .await?;
        seqs.first()
            .copied()
            .ok_or(GraphEventLogError::MissingTenant)
    }

    async fn append_batch(
        &self,
        tenant_id: &str,
        events: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<i64>, GraphEventLogError> {
        if tenant_id.is_empty() {
            return Err(GraphEventLogError::MissingTenant);
        }
        let mut all = self.events.lock();
        let log = all.entry(tenant_id.to_string()).or_default();
        let mut seqs = Vec::with_capacity(events.len());
        for (kind, payload) in events {
            let seq = log.last().map_or(1, |e| e.seq + 1);
            log.push(GraphEvent {
                id: seq,
                tenant_id: tenant_id.to_string(),
                seq,
                kind,
                payload,
                created_at: chrono::Utc::now(),
            });
            seqs.push(seq);
        }
        Ok(seqs)
    }

    async fn tail(
        &self,
        tenant_id: &str,
        from_seq: i64,
        batch_size: i64,
    ) -> Result<Vec<GraphEvent>, GraphEventLogError> {
        if tenant_id.is_empty() {
            return Err(GraphEventLogError::MissingTenant);
        }
        let limit = usize::try_from(batch_size.max(0)).unwrap_or(usize::MAX);
        Ok(self
            .events
            .lock()
            .get(tenant_id)
            .map(|log| {
                log.iter()
                    .filter(|e| e.seq > from_seq)
                    .take(limit)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn head_seq(&self, tenant_id: &str) -> Result<i64, GraphEventLogError> {
        Ok(self
            .events
            .lock()
            .get(tenant_id)
            .and_then(|log| log.last().map(|e| e.seq))
            .unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_advisory_lock_key_deterministic() {
        let k1 = GraphEventLog::advisory_lock_key("tenant-a");
        let k2 = GraphEventLog::advisory_lock_key("tenant-a");
        let k3 = GraphEventLog::advisory_lock_key("tenant-b");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
    }

    #[tokio::test]
    async fn in_memory_log_allocates_contiguous_per_tenant_seqs() {
        let log = InMemoryGraphEventLog::new();
        assert_eq!(
            GraphEventStore::append(&log, "a", "k", serde_json::json!({}))
                .await
                .unwrap(),
            1
        );
        let seqs = GraphEventStore::append_batch(
            &log,
            "a",
            vec![
                ("k".to_string(), serde_json::json!({})),
                ("k".to_string(), serde_json::json!({})),
            ],
        )
        .await
        .unwrap();
        assert_eq!(seqs, vec![2, 3]);
        assert_eq!(
            GraphEventStore::append(&log, "b", "k", serde_json::json!({}))
                .await
                .unwrap(),
            1
        );
        let tail = GraphEventStore::tail(&log, "a", 1, 10).await.unwrap();
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(GraphEventStore::head_seq(&log, "a").await.unwrap(), 3);
        assert!(
            GraphEventStore::append(&log, "", "k", serde_json::json!({}))
                .await
                .is_err()
        );
    }
}
