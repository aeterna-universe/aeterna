//! Deterministic stratified sampling of questions.
//!
//! Strata are `(question_type, abstention)`. A sample of `n` questions is
//! allocated to strata in proportion to their size (largest remainder), with
//! at least one question per non-empty stratum when `n` allows it. Within a
//! stratum, questions are ordered by id and shuffled with a seeded
//! [`SplitMix64`], so the same file, `n` and seed always give the same sample
//! on every platform.

use std::collections::BTreeMap;

use crate::dataset::{Question, QuestionType};

/// Seed used when none is given.
pub const DEFAULT_SEED: u64 = 0x00ae_7e2a_be2c_0001;

/// SplitMix64 (Steele, Lea, Flood 2014): small, fast and fully specified, so
/// results do not depend on a crate's RNG version.
#[derive(Debug, Clone)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform integer in `0..bound` (`bound > 0`), by rejection sampling.
    pub fn below(&mut self, bound: usize) -> usize {
        let bound = bound as u64;
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let x = self.next_u64();
            if x < zone {
                // `x % bound < bound`, which came from a usize.
                return usize::try_from(x % bound).unwrap_or(0);
            }
        }
    }

    /// Fisher–Yates shuffle.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// Stratum key.
pub type Stratum = (QuestionType, bool);

/// Indices (into `questions`) of a stratified sample of `n` questions, or of
/// every question when `n` is `None` or at least the number of questions.
/// The result is sorted by question id.
#[must_use]
pub fn stratified(questions: &[Question], n: Option<usize>, seed: u64) -> Vec<usize> {
    let mut strata: BTreeMap<Stratum, Vec<usize>> = BTreeMap::new();
    for (i, q) in questions.iter().enumerate() {
        strata
            .entry((q.question_type, q.is_abstention()))
            .or_default()
            .push(i);
    }
    let total = questions.len();
    let n = n.map_or(total, |n| n.min(total));
    let alloc = allocate(&strata, n, total);

    let mut rng = SplitMix64::new(seed);
    let mut picked = Vec::with_capacity(n);
    for (key, members) in &strata {
        let mut members = members.clone();
        members.sort_by(|a, b| questions[*a].question_id.cmp(&questions[*b].question_id));
        rng.shuffle(&mut members);
        let take = alloc.get(key).copied().unwrap_or(0);
        picked.extend(members.into_iter().take(take));
    }
    picked.sort_by(|a, b| questions[*a].question_id.cmp(&questions[*b].question_id));
    picked
}

/// Largest-remainder allocation of `n` over strata, at least one each when
/// `n >= number of strata`.
fn allocate(
    strata: &BTreeMap<Stratum, Vec<usize>>,
    n: usize,
    total: usize,
) -> BTreeMap<Stratum, usize> {
    let mut alloc: BTreeMap<Stratum, usize> = BTreeMap::new();
    if n == 0 || total == 0 {
        return alloc;
    }
    let floor_one = n >= strata.len();
    let mut remainders: Vec<(usize, Stratum)> = Vec::new();
    let mut used = 0;
    for (key, members) in strata {
        let exact = members.len() * n;
        let mut k = exact / total;
        if floor_one {
            k = k.max(1);
        }
        k = k.min(members.len());
        used += k;
        alloc.insert(*key, k);
        remainders.push((exact % total, *key));
    }
    // Largest remainder first; ties by stratum order (deterministic).
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    while used < n {
        let mut progressed = false;
        for (_, key) in &remainders {
            if used == n {
                break;
            }
            let cap = strata.get(key).map_or(0, Vec::len);
            let k = alloc.entry(*key).or_insert(0);
            if *k < cap {
                *k += 1;
                used += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    // The minimum of one per stratum can overshoot: take back from the
    // largest allocations.
    while used > n {
        let Some((key, _)) = alloc
            .iter()
            .filter(|(_, k)| **k > 1)
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(k, v)| (*k, *v))
        else {
            break;
        };
        if let Some(k) = alloc.get_mut(&key) {
            *k -= 1;
            used -= 1;
        }
    }
    alloc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, t: QuestionType) -> Question {
        Question {
            question_id: id.to_string(),
            question_type: t,
            question: String::new(),
            answer: String::new(),
            question_date: String::new(),
            haystack_session_ids: vec![],
            haystack_dates: vec![],
            haystack_sessions: vec![],
            answer_session_ids: vec![],
        }
    }

    fn pool() -> Vec<Question> {
        let mut qs = Vec::new();
        for i in 0..50 {
            qs.push(q(&format!("ms{i:03}"), QuestionType::MultiSession));
        }
        for i in 0..30 {
            qs.push(q(&format!("tr{i:03}"), QuestionType::TemporalReasoning));
        }
        for i in 0..15 {
            qs.push(q(&format!("su{i:03}"), QuestionType::SingleSessionUser));
        }
        for i in 0..5 {
            qs.push(q(&format!("ms{i:03}_abs"), QuestionType::MultiSession));
        }
        qs
    }

    #[test]
    fn splitmix64_matches_the_reference_sequence() {
        // Reference values for seed 1234567 from the published C code.
        let mut r = SplitMix64::new(1_234_567);
        assert_eq!(r.next_u64(), 6_457_827_717_110_365_317);
        assert_eq!(r.next_u64(), 3_203_168_211_198_807_973);
        assert_eq!(r.next_u64(), 9_817_491_932_198_370_423);
    }

    #[test]
    fn sampling_is_deterministic_for_a_seed() {
        let qs = pool();
        let a = stratified(&qs, Some(20), 7);
        let b = stratified(&qs, Some(20), 7);
        assert_eq!(a, b);
        assert_eq!(a.len(), 20);
        let c = stratified(&qs, Some(20), 8);
        assert_ne!(a, c, "another seed picks other questions");
        let mut dedup = a.clone();
        dedup.dedup();
        assert_eq!(dedup.len(), a.len());
    }

    #[test]
    fn sampling_does_not_depend_on_input_order() {
        let qs = pool();
        let mut reversed = qs.clone();
        reversed.reverse();
        let ids = |qs: &[Question], idx: Vec<usize>| -> Vec<String> {
            idx.into_iter().map(|i| qs[i].question_id.clone()).collect()
        };
        assert_eq!(
            ids(&qs, stratified(&qs, Some(12), 3)),
            ids(&reversed, stratified(&reversed, Some(12), 3))
        );
    }

    #[test]
    fn allocation_is_proportional_with_one_per_stratum() {
        let qs = pool();
        let picked = stratified(&qs, Some(20), 1);
        let count =
            |pred: &dyn Fn(&Question) -> bool| picked.iter().filter(|i| pred(&qs[**i])).count();
        // 50/100*20 = 10, 30/100*20 = 6, 15/100*20 = 3, 5/100*20 = 1.
        assert_eq!(
            count(&|q| q.question_type == QuestionType::MultiSession && !q.is_abstention()),
            10
        );
        assert_eq!(
            count(&|q| q.question_type == QuestionType::TemporalReasoning),
            6
        );
        assert_eq!(
            count(&|q| q.question_type == QuestionType::SingleSessionUser),
            3
        );
        assert_eq!(count(&Question::is_abstention), 1);

        // Four strata, four questions: one each.
        let picked = stratified(&qs, Some(4), 1);
        assert_eq!(picked.len(), 4);
        assert_eq!(picked.iter().filter(|i| qs[**i].is_abstention()).count(), 1);
    }

    #[test]
    fn all_or_more_than_available_takes_everything() {
        let qs = pool();
        assert_eq!(stratified(&qs, None, 1).len(), qs.len());
        assert_eq!(stratified(&qs, Some(1000), 1).len(), qs.len());
        assert!(stratified(&qs, Some(0), 1).is_empty());
        assert!(stratified(&[], Some(5), 1).is_empty());
    }
}
