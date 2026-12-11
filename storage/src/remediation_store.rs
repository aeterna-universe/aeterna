//! Remediation requests created by the lifecycle manager.
//!
//! The server uses [`shared`]: Redis-backed ([`RedisRemediationStore`]) once
//! [`install_shared_redis`] ran at startup, so every replica sees and
//! reviews the same requests; the in-memory [`RemediationStore`] only for a
//! single instance without Redis, and in tests.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::Utc;
use mk_core::types::{RemediationRequest, RemediationStatus};
use tokio::sync::RwLock;
use uuid::Uuid;

/// The store of a single instance without Redis (see [`shared`]).
static LOCAL_STORE: LazyLock<RemediationStore> = LazyLock::new(RemediationStore::new);

/// Redis connection of the shared store, set once at startup.
static SHARED_REDIS: std::sync::OnceLock<std::sync::Arc<redis::aio::ConnectionManager>> =
    std::sync::OnceLock::new();

/// Keep remediation requests in Redis from now on (call once at startup,
/// before the lifecycle tasks run). Later calls are ignored.
pub fn install_shared_redis(conn: std::sync::Arc<redis::aio::ConnectionManager>) {
    let _ = SHARED_REDIS.set(conn);
}

/// The remediation store of this process: Redis (shared by every replica)
/// once [`install_shared_redis`] ran, otherwise the in-memory store of a
/// single instance.
#[must_use]
pub fn shared() -> SharedRemediationStore {
    match SHARED_REDIS.get() {
        Some(conn) => SharedRemediationStore::Redis(RedisRemediationStore::new(conn.clone())),
        None => SharedRemediationStore::Local(&LOCAL_STORE),
    }
}

/// See [`shared`].
pub enum SharedRemediationStore {
    /// Shared by every replica.
    Redis(RedisRemediationStore),
    /// One process only (no Redis).
    Local(&'static RemediationStore),
}

impl SharedRemediationStore {
    /// See [`RemediationStore::create`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn create(&self, req: RemediationRequest) -> anyhow::Result<String> {
        match self {
            Self::Redis(s) => s.create(req).await,
            Self::Local(s) => Ok(s.create(req).await),
        }
    }

    /// See [`RemediationStore::get`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn get(&self, id: &str) -> anyhow::Result<Option<RemediationRequest>> {
        match self {
            Self::Redis(s) => s.get(id).await,
            Self::Local(s) => Ok(s.get(id).await),
        }
    }

    /// See [`RemediationStore::list_pending`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn list_pending(&self) -> anyhow::Result<Vec<RemediationRequest>> {
        match self {
            Self::Redis(s) => s.list_pending().await,
            Self::Local(s) => Ok(s.list_pending().await),
        }
    }

    /// See [`RemediationStore::list_all`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn list_all(&self) -> anyhow::Result<Vec<RemediationRequest>> {
        match self {
            Self::Redis(s) => s.list_all().await,
            Self::Local(s) => Ok(s.list_all().await),
        }
    }

    /// See [`RemediationStore::approve`].
    ///
    /// # Errors
    /// Not found, not pending, or Redis failed.
    pub async fn approve(
        &self,
        id: &str,
        reviewer: &str,
        notes: Option<String>,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        match self {
            Self::Redis(s) => s.approve(id, reviewer, notes).await,
            Self::Local(s) => s.approve(id, reviewer, notes).await,
        }
    }

    /// See [`RemediationStore::reject`].
    ///
    /// # Errors
    /// Not found, not pending, or Redis failed.
    pub async fn reject(
        &self,
        id: &str,
        reviewer: &str,
        reason: &str,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        match self {
            Self::Redis(s) => s.reject(id, reviewer, reason).await,
            Self::Local(s) => s.reject(id, reviewer, reason).await,
        }
    }

    /// See [`RemediationStore::mark_executed`].
    ///
    /// # Errors
    /// Not found, not approved, or Redis failed.
    pub async fn mark_executed(&self, id: &str) -> Result<(), RemediationStoreError> {
        match self {
            Self::Redis(s) => s.mark_executed(id).await,
            Self::Local(s) => s.mark_executed(id).await,
        }
    }

    /// See [`RemediationStore::mark_failed`].
    ///
    /// # Errors
    /// Not found, not approved, or Redis failed.
    pub async fn mark_failed(&self, id: &str, error: &str) -> Result<(), RemediationStoreError> {
        match self {
            Self::Redis(s) => s.mark_failed(id, error).await,
            Self::Local(s) => s.mark_failed(id, error).await,
        }
    }

    /// See [`RemediationStore::expire_stale`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn expire_stale(&self, max_age_secs: i64) -> anyhow::Result<usize> {
        match self {
            Self::Redis(s) => s.expire_stale(max_age_secs).await,
            Self::Local(s) => Ok(s.expire_stale(max_age_secs).await),
        }
    }

    /// See [`RemediationStore::cleanup_old`].
    ///
    /// # Errors
    /// Redis failed.
    pub async fn cleanup_old(&self, max_age_secs: i64) -> anyhow::Result<usize> {
        match self {
            Self::Redis(s) => s.cleanup_old(max_age_secs).await,
            Self::Local(s) => Ok(s.cleanup_old(max_age_secs).await),
        }
    }
}

/// Errors from the remediation store.
#[derive(Debug, thiserror::Error)]
pub enum RemediationStoreError {
    /// The requested remediation ID was not found.
    #[error("remediation request not found: {0}")]
    NotFound(String),
    /// The request is not in the expected status for the operation.
    #[error("invalid status transition: {0}")]
    InvalidStatus(String),
    /// The store itself failed (Redis unreachable, a stored request that
    /// cannot be read). Says nothing about the request.
    #[error("remediation store unavailable: {0}")]
    Backend(String),
}

/// In-memory remediation request store: one process only (tests, and a
/// single instance without Redis; see [`shared`]).
pub struct RemediationStore {
    requests: RwLock<HashMap<String, RemediationRequest>>,
}

impl RemediationStore {
    /// Create a new empty store.
    pub fn new() -> Self {
        Self {
            requests: RwLock::new(HashMap::new()),
        }
    }

    /// Insert a new remediation request. If the `id` field is empty, a UUID is
    /// generated. Returns the final ID.
    pub async fn create(&self, mut req: RemediationRequest) -> String {
        if req.id.is_empty() {
            req.id = Uuid::new_v4().to_string();
        }
        let id = req.id.clone();
        self.requests.write().await.insert(id.clone(), req);
        id
    }

    /// Retrieve a single request by ID.
    pub async fn get(&self, id: &str) -> Option<RemediationRequest> {
        self.requests.read().await.get(id).cloned()
    }

    /// List all requests with `Pending` status.
    pub async fn list_pending(&self) -> Vec<RemediationRequest> {
        self.requests
            .read()
            .await
            .values()
            .filter(|r| r.status == RemediationStatus::Pending)
            .cloned()
            .collect()
    }

    /// List every request regardless of status.
    pub async fn list_all(&self) -> Vec<RemediationRequest> {
        self.requests.read().await.values().cloned().collect()
    }

    /// Approve a pending request. Returns the updated request.
    pub async fn approve(
        &self,
        id: &str,
        reviewer: &str,
        notes: Option<String>,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        let mut map = self.requests.write().await;
        let req = map
            .get_mut(id)
            .ok_or_else(|| RemediationStoreError::NotFound(id.to_string()))?;
        if req.status != RemediationStatus::Pending {
            return Err(RemediationStoreError::InvalidStatus(format!(
                "cannot approve request in {:?} status",
                req.status
            )));
        }
        req.status = RemediationStatus::Approved;
        req.reviewed_by = Some(reviewer.to_string());
        req.reviewed_at = Some(Utc::now().timestamp());
        req.resolution_notes = notes;
        Ok(req.clone())
    }

    /// Reject a pending request with a reason.
    pub async fn reject(
        &self,
        id: &str,
        reviewer: &str,
        reason: &str,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        let mut map = self.requests.write().await;
        let req = map
            .get_mut(id)
            .ok_or_else(|| RemediationStoreError::NotFound(id.to_string()))?;
        if req.status != RemediationStatus::Pending {
            return Err(RemediationStoreError::InvalidStatus(format!(
                "cannot reject request in {:?} status",
                req.status
            )));
        }
        req.status = RemediationStatus::Rejected;
        req.reviewed_by = Some(reviewer.to_string());
        req.reviewed_at = Some(Utc::now().timestamp());
        req.resolution_notes = Some(reason.to_string());
        Ok(req.clone())
    }

    /// Mark an approved request as executed.
    pub async fn mark_executed(&self, id: &str) -> Result<(), RemediationStoreError> {
        let mut map = self.requests.write().await;
        let req = map
            .get_mut(id)
            .ok_or_else(|| RemediationStoreError::NotFound(id.to_string()))?;
        if req.status != RemediationStatus::Approved {
            return Err(RemediationStoreError::InvalidStatus(format!(
                "cannot execute request in {:?} status",
                req.status
            )));
        }
        req.status = RemediationStatus::Executed;
        req.executed_at = Some(Utc::now().timestamp());
        Ok(())
    }

    /// Mark an approved request as failed with an error message.
    pub async fn mark_failed(&self, id: &str, error: &str) -> Result<(), RemediationStoreError> {
        let mut map = self.requests.write().await;
        let req = map
            .get_mut(id)
            .ok_or_else(|| RemediationStoreError::NotFound(id.to_string()))?;
        if req.status != RemediationStatus::Approved {
            return Err(RemediationStoreError::InvalidStatus(format!(
                "cannot fail request in {:?} status",
                req.status
            )));
        }
        req.status = RemediationStatus::Failed;
        req.resolution_notes = Some(error.to_string());
        Ok(())
    }

    /// Expire requests that have been pending longer than `max_age_secs`.
    /// Returns the number of requests expired.
    pub async fn expire_stale(&self, max_age_secs: i64) -> usize {
        let now = Utc::now().timestamp();
        let mut map = self.requests.write().await;
        let mut count = 0;
        for req in map.values_mut() {
            if req.status == RemediationStatus::Pending && (now - req.created_at) > max_age_secs {
                req.status = RemediationStatus::Expired;
                count += 1;
            }
        }
        count
    }

    /// Remove old completed/rejected/expired/failed requests older than
    /// `max_age_secs`. Returns the number of records removed.
    pub async fn cleanup_old(&self, max_age_secs: i64) -> usize {
        let now = Utc::now().timestamp();
        let mut map = self.requests.write().await;
        let before = map.len();
        map.retain(|_, req| {
            let terminal = matches!(
                req.status,
                RemediationStatus::Executed
                    | RemediationStatus::Rejected
                    | RemediationStatus::Expired
                    | RemediationStatus::Failed
            );
            if terminal {
                (now - req.created_at) <= max_age_secs
            } else {
                true
            }
        });
        before - map.len()
    }
}

impl Default for RemediationStore {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Redis-backed remediation store for multi-instance deployments
// ---------------------------------------------------------------------------

/// Redis-backed remediation store for HA / multi-instance deployments.
///
/// Uses [`crate::redis_store::RedisStore`] with prefix `aeterna:remediations`.
pub struct RedisRemediationStore {
    store: crate::redis_store::RedisStore,
}

impl RedisRemediationStore {
    /// Create a new Redis-backed remediation store.
    pub fn new(conn: std::sync::Arc<redis::aio::ConnectionManager>) -> Self {
        Self {
            store: crate::redis_store::RedisStore::new(conn, "aeterna:remediations"),
        }
    }

    /// Insert a new remediation request. If the `id` field is empty, a UUID is
    /// generated. Returns the final ID.
    pub async fn create(&self, mut req: RemediationRequest) -> anyhow::Result<String> {
        if req.id.is_empty() {
            req.id = Uuid::new_v4().to_string();
        }
        let id = req.id.clone();
        self.store.set(&id, &req, None).await?;
        Ok(id)
    }

    /// Retrieve a single request by ID.
    pub async fn get(&self, id: &str) -> anyhow::Result<Option<RemediationRequest>> {
        self.store.get(id).await
    }

    /// List all requests with `Pending` status.
    pub async fn list_pending(&self) -> anyhow::Result<Vec<RemediationRequest>> {
        let all: Vec<RemediationRequest> = self.store.list_all().await?;
        Ok(all
            .into_iter()
            .filter(|r| r.status == RemediationStatus::Pending)
            .collect())
    }

    /// List every request regardless of status.
    pub async fn list_all(&self) -> anyhow::Result<Vec<RemediationRequest>> {
        self.store.list_all().await
    }

    /// One status transition, atomic across replicas
    /// ([`crate::redis_store::RedisStore::transition`]): `change` is applied
    /// only to a request whose status is one of `from`, and of two replicas
    /// racing for the same request exactly one succeeds.
    async fn transition(
        &self,
        id: &str,
        from: &[RemediationStatus],
        verb: &str,
        change: impl Fn(&mut RemediationRequest),
    ) -> Result<RemediationRequest, RemediationStoreError> {
        use crate::redis_store::Transition;
        let outcome = self
            .store
            .transition::<RemediationRequest, _>(id, |req| {
                if from.contains(&req.status) {
                    change(req);
                    true
                } else {
                    false
                }
            })
            .await
            .map_err(|e| RemediationStoreError::Backend(e.to_string()))?;
        match outcome {
            Transition::Applied(req) => Ok(req),
            Transition::Missing => Err(RemediationStoreError::NotFound(id.to_string())),
            Transition::Refused(req) => Err(RemediationStoreError::InvalidStatus(format!(
                "cannot {verb} request in {:?} status",
                req.status
            ))),
        }
    }

    /// Approve a pending request. Returns the updated request. Of several
    /// concurrent reviews of one request, on any replicas, one succeeds.
    pub async fn approve(
        &self,
        id: &str,
        reviewer: &str,
        notes: Option<String>,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        self.transition(id, &[RemediationStatus::Pending], "approve", |req| {
            req.status = RemediationStatus::Approved;
            req.reviewed_by = Some(reviewer.to_string());
            req.reviewed_at = Some(Utc::now().timestamp());
            req.resolution_notes.clone_from(&notes);
        })
        .await
    }

    /// Reject a pending request with a reason.
    pub async fn reject(
        &self,
        id: &str,
        reviewer: &str,
        reason: &str,
    ) -> Result<RemediationRequest, RemediationStoreError> {
        self.transition(id, &[RemediationStatus::Pending], "reject", |req| {
            req.status = RemediationStatus::Rejected;
            req.reviewed_by = Some(reviewer.to_string());
            req.reviewed_at = Some(Utc::now().timestamp());
            req.resolution_notes = Some(reason.to_string());
        })
        .await
    }

    /// Mark an approved request as executed. Of several replicas executing
    /// one request, one succeeds.
    pub async fn mark_executed(&self, id: &str) -> Result<(), RemediationStoreError> {
        self.transition(id, &[RemediationStatus::Approved], "execute", |req| {
            req.status = RemediationStatus::Executed;
            req.executed_at = Some(Utc::now().timestamp());
        })
        .await
        .map(|_| ())
    }

    /// Mark an approved request as failed with an error message.
    pub async fn mark_failed(&self, id: &str, error: &str) -> Result<(), RemediationStoreError> {
        self.transition(id, &[RemediationStatus::Approved], "fail", |req| {
            req.status = RemediationStatus::Failed;
            req.resolution_notes = Some(error.to_string());
        })
        .await
        .map(|_| ())
    }

    /// Expire requests that have been pending longer than `max_age_secs`.
    /// Returns the number of requests expired. A request reviewed while
    /// this runs keeps its review.
    pub async fn expire_stale(&self, max_age_secs: i64) -> anyhow::Result<usize> {
        let now = Utc::now().timestamp();
        let all: Vec<RemediationRequest> = self.store.list_all().await?;
        let mut count = 0;
        for req in all {
            if req.status != RemediationStatus::Pending || (now - req.created_at) <= max_age_secs {
                continue;
            }
            match self
                .transition(&req.id, &[RemediationStatus::Pending], "expire", |req| {
                    req.status = RemediationStatus::Expired;
                })
                .await
            {
                Ok(_) => count += 1,
                // Reviewed or removed since the listing: not stale any more.
                Err(
                    RemediationStoreError::InvalidStatus(_) | RemediationStoreError::NotFound(_),
                ) => {}
                Err(err) => return Err(anyhow::anyhow!(err)),
            }
        }
        Ok(count)
    }

    /// Remove old completed/rejected/expired/failed requests older than
    /// `max_age_secs`. Returns the number of records removed.
    pub async fn cleanup_old(&self, max_age_secs: i64) -> anyhow::Result<usize> {
        let now = Utc::now().timestamp();
        let all: Vec<RemediationRequest> = self.store.list_all().await?;
        let mut count = 0;
        for req in all {
            let terminal = matches!(
                req.status,
                RemediationStatus::Executed
                    | RemediationStatus::Rejected
                    | RemediationStatus::Expired
                    | RemediationStatus::Failed
            );
            if terminal && (now - req.created_at) > max_age_secs {
                self.store.delete(&req.id).await?;
                count += 1;
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::RemediationRiskTier;

    fn make_request(id: &str, status: RemediationStatus, created_at: i64) -> RemediationRequest {
        RemediationRequest {
            id: id.to_string(),
            request_type: "test".to_string(),
            risk_tier: RemediationRiskTier::RequireApproval,
            entity_type: "memory".to_string(),
            entity_ids: vec!["e1".to_string()],
            tenant_id: Some("tenant-1".to_string()),
            description: "Test remediation".to_string(),
            proposed_action: "delete".to_string(),
            detected_by: "lifecycle_manager".to_string(),
            status,
            created_at,
            reviewed_by: None,
            reviewed_at: None,
            resolution_notes: None,
            executed_at: None,
        }
    }

    #[tokio::test]
    async fn create_and_get() {
        let store = RemediationStore::new();
        let req = make_request("", RemediationStatus::Pending, Utc::now().timestamp());
        let id = store.create(req).await;
        assert!(!id.is_empty());

        let fetched = store.get(&id).await.expect("should exist");
        assert_eq!(fetched.id, id);
        assert_eq!(fetched.status, RemediationStatus::Pending);
    }

    #[tokio::test]
    async fn create_with_explicit_id() {
        let store = RemediationStore::new();
        let req = make_request("my-id", RemediationStatus::Pending, Utc::now().timestamp());
        let id = store.create(req).await;
        assert_eq!(id, "my-id");
    }

    #[tokio::test]
    async fn list_pending_filters_correctly() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("a", RemediationStatus::Pending, now))
            .await;
        store
            .create(make_request("b", RemediationStatus::Executed, now))
            .await;
        store
            .create(make_request("c", RemediationStatus::Pending, now))
            .await;

        let pending = store.list_pending().await;
        assert_eq!(pending.len(), 2);
    }

    #[tokio::test]
    async fn approve_and_execute() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("r1", RemediationStatus::Pending, now))
            .await;

        let approved = store
            .approve("r1", "admin", Some("lgtm".to_string()))
            .await
            .unwrap();
        assert_eq!(approved.status, RemediationStatus::Approved);
        assert_eq!(approved.reviewed_by.as_deref(), Some("admin"));

        store.mark_executed("r1").await.unwrap();
        let executed = store.get("r1").await.unwrap();
        assert_eq!(executed.status, RemediationStatus::Executed);
        assert!(executed.executed_at.is_some());
    }

    #[tokio::test]
    async fn reject_request() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("r2", RemediationStatus::Pending, now))
            .await;

        let rejected = store.reject("r2", "admin", "too risky").await.unwrap();
        assert_eq!(rejected.status, RemediationStatus::Rejected);
        assert_eq!(rejected.resolution_notes.as_deref(), Some("too risky"));
    }

    #[tokio::test]
    async fn cannot_approve_non_pending() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("r3", RemediationStatus::Executed, now))
            .await;

        let err = store.approve("r3", "admin", None).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn mark_failed() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("r4", RemediationStatus::Approved, now))
            .await;

        store.mark_failed("r4", "connection timeout").await.unwrap();
        let req = store.get("r4").await.unwrap();
        assert_eq!(req.status, RemediationStatus::Failed);
    }

    #[tokio::test]
    async fn mark_failed_needs_an_approved_request() {
        let store = RemediationStore::new();
        let now = Utc::now().timestamp();
        store
            .create(make_request("r5", RemediationStatus::Executed, now))
            .await;
        assert!(matches!(
            store.mark_failed("r5", "late").await,
            Err(RemediationStoreError::InvalidStatus(_))
        ));
        assert_eq!(
            store.get("r5").await.unwrap().status,
            RemediationStatus::Executed
        );
    }

    async fn redis_store() -> Option<RedisRemediationStore> {
        let fx = testing::redis().await?;
        let client = redis::Client::open(fx.url()).ok()?;
        let conn = redis::aio::ConnectionManager::new(client).await.ok()?;
        Some(RedisRemediationStore::new(std::sync::Arc::new(conn)))
    }

    /// The multi-replica rule: of an approve and a reject of one request
    /// racing on two replicas, exactly one succeeds and the stored request
    /// carries that review. (A read followed by a write let both succeed.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn of_two_racing_reviews_exactly_one_succeeds() {
        let (Some(replica_a), Some(replica_b)) = (redis_store().await, redis_store().await) else {
            eprintln!("skipping: requires Docker (Redis)");
            return;
        };
        let (replica_a, replica_b) = (
            std::sync::Arc::new(replica_a),
            std::sync::Arc::new(replica_b),
        );
        for round in 0..40 {
            let id = format!("race-{}-{round}", Uuid::new_v4());
            replica_a
                .create(make_request(
                    &id,
                    RemediationStatus::Pending,
                    Utc::now().timestamp(),
                ))
                .await
                .unwrap();
            let approve = {
                let (store, id) = (replica_a.clone(), id.clone());
                tokio::spawn(async move { store.approve(&id, "alice", None).await })
            };
            let reject = {
                let (store, id) = (replica_b.clone(), id.clone());
                tokio::spawn(async move { store.reject(&id, "bob", "no").await })
            };
            let (approved, rejected) = (approve.await.unwrap(), reject.await.unwrap());
            assert!(
                approved.is_ok() != rejected.is_ok(),
                "round {round}: approve {approved:?}, reject {rejected:?}"
            );
            let stored = replica_a.get(&id).await.unwrap().unwrap();
            if approved.is_ok() {
                assert_eq!(stored.status, RemediationStatus::Approved);
                assert_eq!(stored.reviewed_by.as_deref(), Some("alice"));
                assert!(matches!(
                    rejected,
                    Err(RemediationStoreError::InvalidStatus(_))
                ));
            } else {
                assert_eq!(stored.status, RemediationStatus::Rejected);
                assert_eq!(stored.reviewed_by.as_deref(), Some("bob"));
            }
            replica_a.store.delete(&id).await.unwrap();
        }
    }

    #[tokio::test]
    async fn redis_transitions_follow_the_status_rules() {
        let Some(store) = redis_store().await else {
            eprintln!("skipping: requires Docker (Redis)");
            return;
        };
        let id = format!("rules-{}", Uuid::new_v4());
        assert!(matches!(
            store.approve(&id, "alice", None).await,
            Err(RemediationStoreError::NotFound(_))
        ));
        // An old pending request that is approved is not expired afterwards.
        store
            .create(make_request(&id, RemediationStatus::Pending, 0))
            .await
            .unwrap();
        store
            .approve(&id, "alice", Some("ok".into()))
            .await
            .unwrap();
        store.expire_stale(10).await.unwrap();
        let stored = store.get(&id).await.unwrap().unwrap();
        assert_eq!(stored.status, RemediationStatus::Approved);
        assert_eq!(stored.reviewed_by.as_deref(), Some("alice"));
        // Executed once; a failure report after that changes nothing.
        store.mark_executed(&id).await.unwrap();
        assert!(matches!(
            store.mark_executed(&id).await,
            Err(RemediationStoreError::InvalidStatus(_))
        ));
        assert!(matches!(
            store.mark_failed(&id, "late").await,
            Err(RemediationStoreError::InvalidStatus(_))
        ));
        assert_eq!(
            store.get(&id).await.unwrap().unwrap().status,
            RemediationStatus::Executed
        );
        store.store.delete(&id).await.unwrap();

        // A stale pending request expires.
        let stale = format!("stale-{}", Uuid::new_v4());
        store
            .create(make_request(&stale, RemediationStatus::Pending, 0))
            .await
            .unwrap();
        assert!(store.expire_stale(10).await.unwrap() >= 1);
        assert_eq!(
            store.get(&stale).await.unwrap().unwrap().status,
            RemediationStatus::Expired
        );
        store.store.delete(&stale).await.unwrap();
    }

    #[tokio::test]
    async fn expire_stale_requests() {
        let store = RemediationStore::new();
        let old = Utc::now().timestamp() - 1000;
        let recent = Utc::now().timestamp();

        store
            .create(make_request("old", RemediationStatus::Pending, old))
            .await;
        store
            .create(make_request("new", RemediationStatus::Pending, recent))
            .await;

        let expired = store.expire_stale(500).await;
        assert_eq!(expired, 1);

        let old_req = store.get("old").await.unwrap();
        assert_eq!(old_req.status, RemediationStatus::Expired);

        let new_req = store.get("new").await.unwrap();
        assert_eq!(new_req.status, RemediationStatus::Pending);
    }

    #[tokio::test]
    async fn cleanup_old_removes_terminal_records() {
        let store = RemediationStore::new();
        let old = Utc::now().timestamp() - 1000;
        let recent = Utc::now().timestamp();

        store
            .create(make_request("done-old", RemediationStatus::Executed, old))
            .await;
        store
            .create(make_request(
                "done-new",
                RemediationStatus::Executed,
                recent,
            ))
            .await;
        store
            .create(make_request("pending", RemediationStatus::Pending, old))
            .await;

        let cleaned = store.cleanup_old(500).await;
        assert_eq!(cleaned, 1);

        // Old executed should be gone
        assert!(store.get("done-old").await.is_none());
        // New executed still present
        assert!(store.get("done-new").await.is_some());
        // Pending kept regardless of age
        assert!(store.get("pending").await.is_some());
    }

    #[tokio::test]
    async fn not_found_error_for_missing_id() {
        let store = RemediationStore::new();
        let err = store.approve("nonexistent", "admin", None).await;
        assert!(matches!(err, Err(RemediationStoreError::NotFound(_))));
    }
}
