//! Build a hindsight note request from a failed memory episode (design D3
//! step 6 of `add-sleep-consolidation`).
//!
//! [`request_from_episode`] turns the trajectory records of one episode into a
//! [`HindsightNoteRequest`] for [`super::HindsightNoteGenerator`]. It is a pure
//! function: no I/O, and the output depends only on the *set* of records, not
//! on their order.
//!
//! Rules:
//! * An episode without a negative reward (`score < 0`) yields `None`.
//! * The error signature has type [`REPLAY_ERROR_TYPE`]. Its message pattern
//!   joins, in chronological order, the query text and reward reasoning of
//!   every negative-reward event (duplicates removed), cut to
//!   [`MAX_MESSAGE_PATTERN_CHARS`]. Its context patterns are the sorted
//!   distinct reward types of the negative rewards.
//! * Resolutions come only from memories that received a **positive** reward
//!   after the first negative reward, and only when the memory is present in
//!   `memories`. The description is the memory content cut to
//!   [`MAX_RESOLUTION_CHARS`]. At most [`MAX_RESOLUTIONS`] are kept, best mean
//!   reward first (ties by memory id).
//! * Tags are `replay`, the lower-case layer of the latest event, then the
//!   sorted distinct negative reward types.
//! * Identifiers derive from `(tenant_id, episode_id)` through
//!   [`replay_hash`], so a retry produces the same ids.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use mk_core::types::{ErrorSignature, MemoryEntry, MemoryOperation, Resolution};
use sha2::{Digest, Sha256};
use storage::trajectory_store::TrajectoryRecord;

use super::HindsightNoteRequest;
use crate::context_architect::ViewMode;

/// `ErrorSignature::error_type` of every replay signature.
pub const REPLAY_ERROR_TYPE: &str = "memory_episode_failure";
/// Upper bound of `ErrorSignature::message_pattern`, in characters.
pub const MAX_MESSAGE_PATTERN_CHARS: usize = 2_000;
/// Upper bound of a resolution description, in characters.
pub const MAX_RESOLUTION_CHARS: usize = 500;
/// Upper bound of resolutions in one request.
pub const MAX_RESOLUTIONS: usize = 10;
/// Length of [`replay_hash`], in hex characters.
pub const REPLAY_HASH_LEN: usize = 24;

/// First [`REPLAY_HASH_LEN`] hex characters of
/// `sha256(tenant_id 0x00 episode_id)`. The NUL separator keeps
/// `("a", "bc")` and `("ab", "c")` apart.
#[must_use]
pub fn replay_hash(tenant_id: &str, episode_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(tenant_id.as_bytes());
    h.update([0u8]);
    h.update(episode_id.as_bytes());
    let mut hex = hex::encode(h.finalize());
    hex.truncate(REPLAY_HASH_LEN);
    hex
}

/// Id of the `error_signatures` row of a replayed episode: `replay:<hash>`.
#[must_use]
pub fn replay_signature_id(tenant_id: &str, episode_id: &str) -> String {
    format!("replay:{}", replay_hash(tenant_id, episode_id))
}

/// Id of the hindsight note of a replayed episode: `replay-note:<hash>`.
#[must_use]
pub fn replay_note_id(tenant_id: &str, episode_id: &str) -> String {
    format!("replay-note:{}", replay_hash(tenant_id, episode_id))
}

/// Id of the corrective memory of a replayed episode: `corrective:<hash>`.
#[must_use]
pub fn corrective_memory_id(tenant_id: &str, episode_id: &str) -> String {
    format!("corrective:{}", replay_hash(tenant_id, episode_id))
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn operation_rank(op: &MemoryOperation) -> u8 {
    match op {
        MemoryOperation::Add => 0,
        MemoryOperation::Update => 1,
        MemoryOperation::Delete => 2,
        MemoryOperation::Retrieve => 3,
        MemoryOperation::Prune => 4,
        MemoryOperation::Compress => 5,
        MemoryOperation::Noop => 6,
    }
}

/// Total order over records, independent of input order.
fn sort_key(r: &TrajectoryRecord) -> impl Ord + '_ {
    (
        r.created_at,
        r.memory_id.as_str(),
        operation_rank(&r.operation),
        r.reward
            .as_ref()
            .map(|w| (w.reward_type.to_string(), w.score.to_bits())),
        r.query_text.as_deref(),
        r.reasoning.as_deref(),
        r.agent_id.as_deref(),
        r.user_id.as_str(),
    )
}

fn score(r: &TrajectoryRecord) -> Option<f32> {
    r.reward.as_ref().map(|w| w.score)
}

/// Build the hindsight note request for one episode, or `None` when the
/// episode has no negative reward (nothing to learn from) or no records.
///
/// `memories` maps memory id to the entry whose content may become a
/// resolution; unknown ids are ignored.
#[must_use]
pub fn request_from_episode(
    records: &[TrajectoryRecord],
    memories: &HashMap<String, MemoryEntry>,
) -> Option<HindsightNoteRequest> {
    let mut sorted: Vec<&TrajectoryRecord> = records.iter().collect();
    sorted.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
    let first = *sorted.first()?;
    let first_negative = sorted
        .iter()
        .position(|r| score(r).is_some_and(|s| s < 0.0))?;

    let mut types = BTreeSet::new();
    let mut parts: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut negatives = 0_usize;
    for r in sorted.iter().filter(|r| score(r).is_some_and(|s| s < 0.0)) {
        negatives += 1;
        if let Some(w) = &r.reward {
            types.insert(w.reward_type.to_string());
        }
        let mut push = |label: &str, text: Option<&str>| {
            let t = text.map(str::trim).filter(|t| !t.is_empty());
            if let Some(t) = t {
                let part = format!("{label}: {t}");
                if seen.insert(part.clone()) {
                    parts.push(part);
                }
            }
        };
        push("query", r.query_text.as_deref());
        push(
            "feedback",
            r.reward.as_ref().and_then(|w| w.reasoning.as_deref()),
        );
        push("reasoning", r.reasoning.as_deref());
    }
    let message_pattern = if parts.is_empty() {
        format!(
            "negative reward feedback ({}) without recorded query or reasoning",
            types.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    } else {
        truncate_chars(&parts.join("\n"), MAX_MESSAGE_PATTERN_CHARS)
    };
    let context_patterns: Vec<String> = types.iter().cloned().collect();

    let signature_id = replay_signature_id(&first.tenant_id, &first.episode_id);

    // Positive rewards after the first negative one, per memory.
    let mut positive: BTreeMap<&str, (f32, u32, i64)> = BTreeMap::new();
    for r in sorted.iter().skip(first_negative + 1) {
        if let Some(s) = score(r).filter(|s| *s > 0.0) {
            let e = positive
                .entry(r.memory_id.as_str())
                .or_insert((0.0, 0, i64::MIN));
            e.0 += s;
            e.1 += 1;
            e.2 = e.2.max(r.created_at);
        }
    }
    let mut ranked: Vec<(&str, f32, u32, i64)> = positive
        .into_iter()
        .map(|(id, (sum, n, last))| (id, sum / n as f32, n, last))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let resolutions: Vec<Resolution> = ranked
        .into_iter()
        .filter_map(|(id, mean, n, last)| {
            let entry = memories.get(id)?;
            Some(Resolution {
                id: format!("{signature_id}:{id}"),
                error_signature_id: signature_id.clone(),
                description: truncate_chars(&entry.content, MAX_RESOLUTION_CHARS),
                changes: Vec::new(),
                success_rate: mean.clamp(0.0, 1.0),
                application_count: n,
                last_success_at: last,
            })
        })
        .take(MAX_RESOLUTIONS)
        .collect();

    let latest = *sorted.last()?;
    let layer = latest.layer.to_string().to_lowercase();
    let mut tags = vec!["replay".to_string(), layer.clone()];
    tags.extend(types.iter().cloned());

    let context = Some(format!(
        "Memory episode in the {layer} layer with {} events, {negatives} with negative reward.",
        sorted.len()
    ));

    Some(HindsightNoteRequest::new(
        ErrorSignature {
            error_type: REPLAY_ERROR_TYPE.to_string(),
            message_pattern,
            stack_patterns: Vec::new(),
            context_patterns,
            embedding: None,
        },
        resolutions,
        context,
        tags,
        ViewMode::Ax,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{MemoryLayer, RewardSignal, RewardType};

    fn rec(
        memory: &str,
        at: i64,
        reward: Option<(RewardType, f32, Option<&str>)>,
        query: Option<&str>,
    ) -> TrajectoryRecord {
        TrajectoryRecord {
            tenant_id: "t1".to_string(),
            user_id: "u1".to_string(),
            agent_id: None,
            episode_id: "session:s1".to_string(),
            memory_id: memory.to_string(),
            layer: MemoryLayer::Session,
            operation: if reward.is_some() {
                MemoryOperation::Update
            } else {
                MemoryOperation::Retrieve
            },
            reward: reward.map(|(reward_type, score, reasoning)| RewardSignal {
                reward_type,
                score,
                reasoning: reasoning.map(ToString::to_string),
                agent_id: None,
                timestamp: at,
            }),
            query_text: query.map(ToString::to_string),
            reasoning: None,
            created_at: at,
        }
    }

    fn memories(ids: &[(&str, &str)]) -> HashMap<String, MemoryEntry> {
        ids.iter()
            .map(|(id, content)| {
                (
                    (*id).to_string(),
                    MemoryEntry {
                        id: (*id).to_string(),
                        content: (*content).to_string(),
                        ..MemoryEntry::default()
                    },
                )
            })
            .collect()
    }

    #[test]
    fn episode_without_negative_reward_yields_none() {
        let records = vec![
            rec("m1", 1, Some((RewardType::Helpful, 1.0, None)), Some("q")),
            rec("m2", 2, None, Some("q2")),
            rec("m3", 3, Some((RewardType::Helpful, 0.0, None)), None),
        ];
        assert!(request_from_episode(&records, &memories(&[("m1", "x")])).is_none());
        assert!(request_from_episode(&[], &HashMap::new()).is_none());
    }

    #[test]
    fn builds_signature_from_negative_events() {
        let records = vec![
            rec("m1", 10, None, Some("how to deploy")),
            rec(
                "m1",
                20,
                Some((RewardType::Outdated, -1.0, Some("docs are stale"))),
                Some("how to deploy"),
            ),
            rec(
                "m2",
                30,
                Some((RewardType::Irrelevant, -0.5, None)),
                Some("rollback steps"),
            ),
        ];
        let req = request_from_episode(&records, &HashMap::new()).unwrap();
        let sig = &req.error_signature;
        assert_eq!(sig.error_type, REPLAY_ERROR_TYPE);
        assert_eq!(
            sig.message_pattern,
            "query: how to deploy\nfeedback: docs are stale\nquery: rollback steps"
        );
        assert_eq!(sig.context_patterns, vec!["irrelevant", "outdated"]);
        assert!(sig.stack_patterns.is_empty() && sig.embedding.is_none());
        assert_eq!(
            req.tags,
            vec!["replay", "session", "irrelevant", "outdated"]
        );
        assert!(req.resolutions.is_empty(), "no positive reward: empty list");
        assert!(req.context.as_deref().unwrap().contains("3 events"));
    }

    #[test]
    fn message_pattern_is_truncated() {
        let long = "q".repeat(5_000);
        let records = vec![rec(
            "m1",
            1,
            Some((RewardType::Inaccurate, -1.0, None)),
            Some(&long),
        )];
        let req = request_from_episode(&records, &HashMap::new()).unwrap();
        assert_eq!(
            req.error_signature.message_pattern.chars().count(),
            MAX_MESSAGE_PATTERN_CHARS
        );
    }

    #[test]
    fn missing_query_and_reasoning_still_produce_a_pattern() {
        let records = vec![rec(
            "m1",
            1,
            Some((RewardType::Duplicate, -1.0, None)),
            None,
        )];
        let req = request_from_episode(&records, &HashMap::new()).unwrap();
        assert!(req.error_signature.message_pattern.contains("duplicate"));
    }

    #[test]
    fn resolutions_only_from_positive_rewards_after_the_first_negative() {
        let records = vec![
            // Positive BEFORE the failure: not a resolution.
            rec("early", 5, Some((RewardType::Helpful, 1.0, None)), None),
            rec(
                "bad",
                10,
                Some((RewardType::Irrelevant, -1.0, None)),
                Some("q"),
            ),
            // Positive after: resolution.
            rec("fix", 20, Some((RewardType::Helpful, 0.8, None)), None),
            rec("fix", 25, Some((RewardType::Helpful, 0.6, None)), None),
            // Zero and negative after: not resolutions.
            rec("meh", 30, Some((RewardType::Helpful, 0.0, None)), None),
            rec(
                "worse",
                40,
                Some((RewardType::Irrelevant, -0.2, None)),
                None,
            ),
            // Positive but unknown memory: skipped.
            rec("ghost", 50, Some((RewardType::Helpful, 1.0, None)), None),
        ];
        let mem = memories(&[
            ("early", "early content"),
            ("bad", "bad content"),
            ("fix", "the fix"),
            ("meh", "meh"),
            ("worse", "worse"),
        ]);
        let req = request_from_episode(&records, &mem).unwrap();
        assert_eq!(req.resolutions.len(), 1);
        let r = &req.resolutions[0];
        assert_eq!(r.description, "the fix");
        assert_eq!(r.application_count, 2);
        assert!((r.success_rate - 0.7).abs() < 1e-6);
        assert_eq!(r.last_success_at, 25);
        assert_eq!(
            r.error_signature_id,
            replay_signature_id("t1", "session:s1")
        );
        assert!(r.id.ends_with(":fix"));
    }

    #[test]
    fn resolution_description_and_count_are_bounded() {
        let mut records = vec![rec(
            "bad",
            1,
            Some((RewardType::Irrelevant, -1.0, None)),
            None,
        )];
        let mut mem = HashMap::new();
        for i in 0..(MAX_RESOLUTIONS + 5) {
            let id = format!("fix{i:02}");
            records.push(rec(
                &id,
                10 + i as i64,
                Some((RewardType::Helpful, 1.0, None)),
                None,
            ));
            mem.insert(
                id.clone(),
                MemoryEntry {
                    id,
                    content: "c".repeat(MAX_RESOLUTION_CHARS + 100),
                    ..MemoryEntry::default()
                },
            );
        }
        let req = request_from_episode(&records, &mem).unwrap();
        assert_eq!(req.resolutions.len(), MAX_RESOLUTIONS);
        assert!(
            req.resolutions
                .iter()
                .all(|r| r.description.chars().count() == MAX_RESOLUTION_CHARS)
        );
        // Equal means: ties broken by memory id.
        assert_eq!(req.resolutions[0].id.rsplit(':').next(), Some("fix00"));
    }

    #[test]
    fn output_is_deterministic_for_shuffled_input() {
        let records = vec![
            rec(
                "a",
                10,
                Some((RewardType::Irrelevant, -1.0, Some("r1"))),
                Some("q1"),
            ),
            rec(
                "b",
                10,
                Some((RewardType::Outdated, -1.0, Some("r2"))),
                Some("q2"),
            ),
            rec("c", 20, Some((RewardType::Helpful, 0.9, None)), None),
            rec("d", 20, Some((RewardType::Helpful, 0.9, None)), None),
            rec("a", 30, None, Some("q3")),
        ];
        let mem = memories(&[("a", "A"), ("b", "B"), ("c", "C"), ("d", "D")]);
        let baseline = request_from_episode(&records, &mem).unwrap();
        // Every rotation and the reversal must give the same request.
        let mut variants = Vec::new();
        for k in 0..records.len() {
            let mut v = records.clone();
            v.rotate_left(k);
            variants.push(v);
        }
        let mut rev = records.clone();
        rev.reverse();
        variants.push(rev);
        for v in variants {
            let req = request_from_episode(&v, &mem).unwrap();
            assert_eq!(req.error_signature, baseline.error_signature);
            assert_eq!(req.resolutions, baseline.resolutions);
            assert_eq!(req.tags, baseline.tags);
            assert_eq!(req.context, baseline.context);
        }
    }

    #[test]
    fn ids_are_stable_and_unambiguous() {
        assert_eq!(replay_hash("t1", "e1"), replay_hash("t1", "e1"));
        assert_eq!(replay_hash("t1", "e1").len(), REPLAY_HASH_LEN);
        assert_ne!(replay_hash("t1", "e1"), replay_hash("t2", "e1"));
        assert_ne!(replay_hash("a", "bc"), replay_hash("ab", "c"));
        let h = replay_hash("t1", "e1");
        assert_eq!(replay_signature_id("t1", "e1"), format!("replay:{h}"));
        assert_eq!(replay_note_id("t1", "e1"), format!("replay-note:{h}"));
        assert_eq!(corrective_memory_id("t1", "e1"), format!("corrective:{h}"));
    }
}
