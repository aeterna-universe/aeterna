//! Durable memory trajectories (design D2 of `add-sleep-consolidation`).
//!
//! The storage trait and its implementations live in
//! [`storage::trajectory_store`] (memory depends on storage, not the other
//! way round) and are re-exported here. This module adds the episode id
//! rule, [`episode_id_for`], which is the single place that decides how
//! trajectory events are grouped into episodes.

use std::collections::HashMap;

use mk_core::types::TenantContext;

pub use storage::trajectory_store::{
    EpisodeSummary, FailedEpisodeQuery, InMemoryTrajectoryStore, MAX_QUERY_TEXT_CHARS,
    MAX_REASONING_CHARS, PgTrajectoryStore, RewardStats, TrajectoryError, TrajectoryRecord,
    TrajectoryStore,
};

/// Default length of the time bucket used by the agent and user rules.
pub const DEFAULT_EPISODE_WINDOW_SECS: i64 = 3_600;

/// Metadata key whose string value names the client session of a memory.
pub const SESSION_ID_KEY: &str = "session_id";

/// Episode id of an event at epoch second `ts`.
///
/// Rules, first match wins:
/// 1. `entry_metadata["session_id"]` is a non-empty string `s`:
///    `"session:" + s`.
/// 2. `ctx.agent_id` is `Some(a)` (non-empty): `"agent:" + a + ":" + bucket`.
/// 3. Otherwise: `"user:" + user_id + ":" + bucket`.
///
/// `bucket = floor(ts / window)`; a `window` below 1 is treated as 1. The
/// function is pure: the same inputs always give the same id.
///
/// ```
/// use std::collections::HashMap;
/// use memory::trajectory::episode_id_for;
/// use mk_core::types::TenantContext;
///
/// let ctx = TenantContext::default();
/// let meta = HashMap::from([("session_id".to_string(), serde_json::json!("s1"))]);
/// assert_eq!(episode_id_for(&ctx, &meta, 7_200, 3_600), "session:s1");
/// ```
#[must_use]
pub fn episode_id_for<S: std::hash::BuildHasher>(
    ctx: &TenantContext,
    entry_metadata: &HashMap<String, serde_json::Value, S>,
    ts: i64,
    window: i64,
) -> String {
    if let Some(session) = entry_metadata
        .get(SESSION_ID_KEY)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return format!("session:{session}");
    }
    let bucket = ts.div_euclid(window.max(1));
    match ctx.agent_id.as_deref().filter(|a| !a.is_empty()) {
        Some(agent) => format!("agent:{agent}:{bucket}"),
        None => format!("user:{}:{bucket}", ctx.user_id.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};
    use proptest::prelude::*;
    use std::str::FromStr;

    fn ctx(user: &str, agent: Option<&str>) -> TenantContext {
        let mut c = TenantContext::new(
            TenantId::from_str("t1").expect("tenant"),
            UserId::from_str(user).expect("user"),
        );
        c.agent_id = agent.map(ToString::to_string);
        c
    }

    fn session_meta(s: &str) -> HashMap<String, serde_json::Value> {
        HashMap::from([(SESSION_ID_KEY.to_string(), serde_json::json!(s))])
    }

    #[test]
    fn session_id_takes_precedence_over_agent() {
        let id = episode_id_for(&ctx("u1", Some("a1")), &session_meta("s1"), 10, 3_600);
        assert_eq!(id, "session:s1");
    }

    #[test]
    fn agent_bucket_then_user_bucket() {
        let none = HashMap::new();
        assert_eq!(
            episode_id_for(&ctx("u1", Some("a1")), &none, 7_199, 3_600),
            "agent:a1:1"
        );
        assert_eq!(
            episode_id_for(&ctx("u1", None), &none, 7_200, 3_600),
            "user:u1:2"
        );
    }

    #[test]
    fn non_string_or_empty_session_id_is_ignored() {
        let meta = HashMap::from([(SESSION_ID_KEY.to_string(), serde_json::json!(42))]);
        assert_eq!(
            episode_id_for(&ctx("u1", None), &meta, 0, 3_600),
            "user:u1:0"
        );
        assert_eq!(
            episode_id_for(&ctx("u1", Some("")), &session_meta(""), 0, 3_600),
            "user:u1:0"
        );
    }

    #[test]
    fn negative_timestamps_and_degenerate_window() {
        let none = HashMap::new();
        assert_eq!(
            episode_id_for(&ctx("u1", None), &none, -1, 3_600),
            "user:u1:-1"
        );
        assert_eq!(episode_id_for(&ctx("u1", None), &none, 5, 0), "user:u1:5");
    }

    proptest! {
        #[test]
        fn episode_id_is_deterministic_and_respects_precedence(
            user in "[a-z0-9]{1,12}",
            agent in proptest::option::of("[a-z0-9]{1,12}"),
            session in proptest::option::of("[a-z0-9]{1,12}"),
            ts in -1_000_000_000i64..4_000_000_000i64,
            window in 1i64..100_000,
        ) {
            let c = ctx(&user, agent.as_deref());
            let meta = session.as_deref().map(session_meta).unwrap_or_default();
            let a = episode_id_for(&c, &meta, ts, window);
            let b = episode_id_for(&c.clone(), &meta.clone(), ts, window);
            prop_assert_eq!(&a, &b);

            let bucket = ts.div_euclid(window);
            let expected = match (&session, &agent) {
                (Some(s), _) => format!("session:{s}"),
                (None, Some(ag)) => format!("agent:{ag}:{bucket}"),
                (None, None) => format!("user:{user}:{bucket}"),
            };
            prop_assert_eq!(&a, &expected);

            // Any timestamp in the same window maps to the same episode.
            let start = bucket * window;
            prop_assert_eq!(episode_id_for(&c, &meta, start, window), a.clone());
            prop_assert_eq!(episode_id_for(&c, &meta, start + window - 1, window), a);
        }
    }
}
