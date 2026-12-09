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
/// Every id names the acting principal (`ctx.user_id`; a service token's
/// principal is its `agent:<id>` user), so the events of two principals
/// never share an episode: one principal can neither add events to another's
/// episode nor make it look replayed. Rules, first match wins:
/// 1. a session: `ctx.scope.session_id`, else `entry_metadata["session_id"]`
///    (a non-empty string) `s`: `"session:" + user + ":" + s`.
/// 2. `ctx.agent_id` is `Some(a)` (non-empty):
///    `"agent:" + user + ":" + a + ":" + bucket`.
/// 3. Otherwise: `"user:" + user + ":" + bucket`.
///
/// `bucket = floor(ts / window)`; a `window` below 1 is treated as 1. The
/// user, agent and session are escaped (`%` as `%25`, `:` as `%3A`) so the
/// parts cannot run into each other. The function is pure: the same inputs
/// always give the same id.
///
/// ```
/// use std::collections::HashMap;
/// use memory::trajectory::episode_id_for;
/// use mk_core::types::TenantContext;
///
/// let ctx = TenantContext::default();
/// let meta = HashMap::from([("session_id".to_string(), serde_json::json!("s1"))]);
/// assert_eq!(
///     episode_id_for(&ctx, &meta, 7_200, 3_600),
///     format!("session:{}:s1", ctx.user_id.as_str())
/// );
/// ```
#[must_use]
pub fn episode_id_for<S: std::hash::BuildHasher>(
    ctx: &TenantContext,
    entry_metadata: &HashMap<String, serde_json::Value, S>,
    ts: i64,
    window: i64,
) -> String {
    let user = escape_part(ctx.user_id.as_str());
    let session = ctx
        .scope
        .session_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry_metadata
                .get(SESSION_ID_KEY)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
        });
    if let Some(session) = session {
        return format!("session:{user}:{}", escape_part(session));
    }
    let bucket = ts.div_euclid(window.max(1));
    match ctx.agent_id.as_deref().filter(|a| !a.is_empty()) {
        Some(agent) => format!("agent:{user}:{}:{bucket}", escape_part(agent)),
        None => format!("user:{user}:{bucket}"),
    }
}

/// One part of an episode id, with `%` and `:` escaped.
fn escape_part(s: &str) -> String {
    s.replace('%', "%25").replace(':', "%3A")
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
        assert_eq!(id, "session:u1:s1");
    }

    /// Review F2: two principals never share an episode, whatever session
    /// or agent they name.
    #[test]
    fn every_episode_names_its_principal() {
        let none = HashMap::new();
        for (meta, agent) in [
            (session_meta("s1"), None),
            (none.clone(), Some("a1")),
            (none.clone(), None),
        ] {
            assert_ne!(
                episode_id_for(&ctx("u1", agent), &meta, 0, 3_600),
                episode_id_for(&ctx("u2", agent), &meta, 0, 3_600)
            );
        }
        // The request's session wins over the rated memory's.
        let mut c = ctx("u1", None);
        c.scope.session_id = Some("mine".to_string());
        assert_eq!(
            episode_id_for(&c, &session_meta("theirs"), 0, 3_600),
            "session:u1:mine"
        );
        // Separators in a part cannot forge another principal's id.
        assert_ne!(
            episode_id_for(&ctx("a:b", None), &session_meta("c"), 0, 1),
            episode_id_for(&ctx("a", None), &session_meta("b:c"), 0, 1)
        );
    }

    #[test]
    fn agent_bucket_then_user_bucket() {
        let none = HashMap::new();
        assert_eq!(
            episode_id_for(&ctx("u1", Some("a1")), &none, 7_199, 3_600),
            "agent:u1:a1:1"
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
                (Some(s), _) => format!("session:{user}:{s}"),
                (None, Some(ag)) => format!("agent:{user}:{ag}:{bucket}"),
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
