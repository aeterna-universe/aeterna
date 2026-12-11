//! Generic Redis-backed store for JSON-serializable items with optional TTL.
//!
//! Provides a reusable abstraction for storing, retrieving, listing, and
//! deleting items in Redis. Each store instance is scoped by a key prefix
//! (e.g. `"aeterna:export_jobs"`), and an auxiliary Redis SET tracks known
//! item IDs so the store can enumerate without `SCAN`.
//!
//! This replaces in-memory `LazyLock<RwLock<HashMap>>` patterns that break
//! under multi-instance (Kubernetes ReplicaSet) deployments.

use redis::AsyncCommands;
use serde::{Serialize, de::DeserializeOwned};
use std::sync::Arc;

/// Outcome of [`RedisStore::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition<T> {
    /// The change was written; the item as stored now.
    Applied(T),
    /// The change does not apply to the stored item (returned unchanged);
    /// nothing was written.
    Refused(T),
    /// There is no such item.
    Missing,
}

/// How often [`RedisStore::transition`] reads again after another writer
/// changed the item first.
pub const MAX_TRANSITION_ATTEMPTS: usize = 16;

/// `SET key next` only while the key still holds `expected`; `1` when
/// written. One script, so no other command runs between the comparison and
/// the write (a `WATCH` would not be safe on the shared, multiplexed
/// connection).
const COMPARE_AND_SET: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
    redis.call('SET', KEYS[1], ARGV[2], 'KEEPTTL')
    return 1
end
return 0
";

/// Generic Redis-backed store for JSON items with optional TTL.
///
/// Each item is stored under `{prefix}:{id}` and the set of known IDs is
/// maintained in `{prefix}:__index`.
///
/// # Thread Safety
///
/// `ConnectionManager` is `Clone + Send + Sync` and internally pools
/// connections, so this type is safe to share across tasks.
pub struct RedisStore {
    conn: Arc<redis::aio::ConnectionManager>,
    prefix: String,
}

impl RedisStore {
    /// Create a new store backed by the given connection manager.
    ///
    /// `prefix` is prepended to every key (e.g. `"aeterna:export_jobs"`).
    pub fn new(conn: Arc<redis::aio::ConnectionManager>, prefix: &str) -> Self {
        Self {
            conn,
            prefix: prefix.to_string(),
        }
    }

    fn key(&self, id: &str) -> String {
        format!("{}:{}", self.prefix, id)
    }

    fn list_key(&self) -> String {
        format!("{}:__index", self.prefix)
    }

    /// Store an item with optional TTL in seconds.
    pub async fn set<T: Serialize>(
        &self,
        id: &str,
        item: &T,
        ttl_secs: Option<u64>,
    ) -> anyhow::Result<()> {
        let json =
            serde_json::to_string(item).map_err(|e| anyhow::anyhow!("serialization: {e}"))?;
        let mut conn = (*self.conn).clone();
        if let Some(ttl) = ttl_secs {
            conn.set_ex::<_, _, ()>(self.key(id), &json, ttl).await?;
        } else {
            conn.set::<_, _, ()>(self.key(id), &json).await?;
        }
        // Add to index set for listing
        conn.sadd::<_, _, ()>(self.list_key(), id).await?;
        Ok(())
    }

    /// Get an item by ID.
    pub async fn get<T: DeserializeOwned>(&self, id: &str) -> anyhow::Result<Option<T>> {
        let mut conn = (*self.conn).clone();
        let result: Option<String> = conn.get(self.key(id)).await?;
        match result {
            Some(json) => Ok(Some(
                serde_json::from_str(&json).map_err(|e| anyhow::anyhow!("deserialization: {e}"))?,
            )),
            None => Ok(None),
        }
    }

    /// Delete an item.
    pub async fn delete(&self, id: &str) -> anyhow::Result<bool> {
        let mut conn = (*self.conn).clone();
        let deleted: i64 = conn.del(self.key(id)).await?;
        conn.srem::<_, _, ()>(self.list_key(), id).await?;
        Ok(deleted > 0)
    }

    /// List all items. Scans the index set and fetches each item.
    ///
    /// Stale index entries (where the underlying key has expired) are cleaned
    /// up automatically.
    pub async fn list_all<T: DeserializeOwned>(&self) -> anyhow::Result<Vec<T>> {
        let mut conn = (*self.conn).clone();
        let ids: Vec<String> = conn.smembers(self.list_key()).await?;
        let mut items = Vec::new();
        for id in ids {
            if let Some(item) = self.get::<T>(&id).await? {
                items.push(item);
            } else {
                // Stale index entry -- clean up
                conn.srem::<_, _, ()>(self.list_key(), &id).await?;
            }
        }
        Ok(items)
    }

    /// Atomically get and delete an item (single-use pattern).
    ///
    /// Uses Redis `GETDEL` command. Returns `None` if the item does not exist.
    pub async fn take<T: DeserializeOwned>(&self, id: &str) -> anyhow::Result<Option<T>> {
        let mut conn = (*self.conn).clone();
        let result: Option<String> = redis::cmd("GETDEL")
            .arg(self.key(id))
            .query_async(&mut conn)
            .await?;
        if result.is_some() {
            // Remove from index
            conn.srem::<_, _, ()>(self.list_key(), id).await?;
        }
        match result {
            Some(json) => Ok(Some(
                serde_json::from_str(&json).map_err(|e| anyhow::anyhow!("deserialization: {e}"))?,
            )),
            None => Ok(None),
        }
    }

    /// Update an item by reading it, applying `updater`, and writing it back.
    ///
    /// Returns `None` if the item does not exist.
    pub async fn update<T: Serialize + DeserializeOwned>(
        &self,
        id: &str,
        updater: impl FnOnce(&mut T),
        ttl_secs: Option<u64>,
    ) -> anyhow::Result<Option<T>> {
        if let Some(mut item) = self.get::<T>(id).await? {
            updater(&mut item);
            self.set(id, &item, ttl_secs).await?;
            Ok(Some(item))
        } else {
            Ok(None)
        }
    }

    /// Change an item atomically, on every replica: read it, let `decide`
    /// change it, and write it back only if nobody else wrote it in between
    /// (a compare-and-set in one Redis script), reading again otherwise.
    ///
    /// `decide` returns `true` after changing the item, or `false` to leave
    /// it as it is (the item is not in a state the change applies to): then
    /// nothing is written and [`Transition::Refused`] carries the stored
    /// item. It may run several times, on a fresh copy each time. An
    /// item's expiry is kept.
    ///
    /// Use this, never a `get` followed by a `set`, for a change that
    /// depends on what is stored: two replicas doing that both succeed.
    ///
    /// # Errors
    /// Redis failed, the item cannot be (de)serialised, or other writers
    /// kept changing it for [`MAX_TRANSITION_ATTEMPTS`] attempts.
    pub async fn transition<T, F>(&self, id: &str, mut decide: F) -> anyhow::Result<Transition<T>>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut(&mut T) -> bool,
    {
        let key = self.key(id);
        let mut conn = (*self.conn).clone();
        for _ in 0..MAX_TRANSITION_ATTEMPTS {
            let stored: Option<String> = conn.get(&key).await?;
            let Some(stored) = stored else {
                return Ok(Transition::Missing);
            };
            let mut item: T = serde_json::from_str(&stored)
                .map_err(|e| anyhow::anyhow!("deserialization: {e}"))?;
            if !decide(&mut item) {
                return Ok(Transition::Refused(item));
            }
            let next =
                serde_json::to_string(&item).map_err(|e| anyhow::anyhow!("serialization: {e}"))?;
            let swapped: i64 = redis::Script::new(COMPARE_AND_SET)
                .key(&key)
                .arg(&stored)
                .arg(&next)
                .invoke_async(&mut conn)
                .await?;
            if swapped == 1 {
                return Ok(Transition::Applied(item));
            }
        }
        Err(anyhow::anyhow!(
            "item {id} kept changing; gave up after {MAX_TRANSITION_ATTEMPTS} attempts"
        ))
    }

    /// Count items in the index (may include stale entries).
    pub async fn count(&self) -> anyhow::Result<u64> {
        let mut conn = (*self.conn).clone();
        let count: u64 = conn.scard(self.list_key()).await?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::{RedisStore, Transition};
    use std::sync::Arc;

    async fn store(prefix: &str) -> Option<RedisStore> {
        let fx = testing::redis().await?;
        let client = redis::Client::open(fx.url()).ok()?;
        let conn = redis::aio::ConnectionManager::new(client).await.ok()?;
        Some(RedisStore::new(
            Arc::new(conn),
            &format!("aeterna:test:{prefix}:{}", uuid::Uuid::new_v4()),
        ))
    }

    #[tokio::test]
    async fn transition_applies_refuses_and_reports_missing() {
        let Some(store) = store("transition").await else {
            eprintln!("skipping: requires Docker (Redis)");
            return;
        };
        store.set("a", &1_i64, None).await.unwrap();
        let applied = store
            .transition::<i64, _>("a", |n| {
                *n += 1;
                true
            })
            .await
            .unwrap();
        assert_eq!(applied, Transition::Applied(2));
        let refused = store.transition::<i64, _>("a", |_| false).await.unwrap();
        assert_eq!(refused, Transition::Refused(2));
        assert_eq!(store.get::<i64>("a").await.unwrap(), Some(2));
        let missing = store.transition::<i64, _>("none", |_| true).await.unwrap();
        assert_eq!(missing, Transition::Missing);
    }

    /// The reason `transition` exists: concurrent read-modify-write loses
    /// updates; concurrent transitions do not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transitions_lose_no_update() {
        let Some(store) = store("concurrent").await else {
            eprintln!("skipping: requires Docker (Redis)");
            return;
        };
        let store = Arc::new(store);
        store.set("n", &0_i64, None).await.unwrap();
        let tasks: Vec<_> = (0..12)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move {
                    for _ in 0..5 {
                        loop {
                            // Retry when sixteen attempts were not enough.
                            if store
                                .transition::<i64, _>("n", |n| {
                                    *n += 1;
                                    true
                                })
                                .await
                                .is_ok()
                            {
                                break;
                            }
                        }
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(store.get::<i64>("n").await.unwrap(), Some(60));
    }

    #[tokio::test]
    async fn transition_keeps_the_expiry() {
        let Some(store) = store("ttl").await else {
            eprintln!("skipping: requires Docker (Redis)");
            return;
        };
        store.set("t", &1_i64, Some(300)).await.unwrap();
        store
            .transition::<i64, _>("t", |n| {
                *n = 2;
                true
            })
            .await
            .unwrap();
        let mut conn = (*store.conn).clone();
        let ttl: i64 = redis::cmd("TTL")
            .arg(store.key("t"))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(ttl > 0, "the expiry was dropped: {ttl}");
    }

    // Unit tests for RedisStore require a running Redis instance.
    // These are integration tests that should be run with `--include-ignored`.

    #[test]
    fn key_formatting() {
        // Verify key generation without a live connection.
        // We cannot construct a ConnectionManager without Redis, so we test
        // the key logic indirectly by checking the format strings.
        let prefix = "aeterna:test";
        let id = "abc-123";
        let expected_key = format!("{prefix}:{id}");
        assert_eq!(expected_key, "aeterna:test:abc-123");
        let expected_index = format!("{prefix}:__index");
        assert_eq!(expected_index, "aeterna:test:__index");
    }
}
