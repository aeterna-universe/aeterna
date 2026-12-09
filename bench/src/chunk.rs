//! Ingestion granularity: one memory per *round*.
//!
//! A round is one user turn followed by the assistant turns that answer it
//! (assistant turns before the first user turn of a session form their own
//! round). This mirrors LongMemEval's "round" value granularity, which its
//! paper found to retrieve better than whole sessions, and it keeps each
//! memory within the linker's per-memory prompt cap more often than whole
//! sessions would.
//!
//! Each memory is added with its session's time as `timestamp`, so its
//! creation time and its graph edges' valid-from are when the session
//! happened, not when the benchmark ingested it. The content also starts with
//! the session date, because the answer prompt reads memory content only;
//! without it no arm could answer temporal questions. The same text goes to
//! every arm.

use serde::Serialize;

use crate::dataset::Question;

/// One memory to ingest.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Chunk {
    pub session_id: String,
    pub session_date: String,
    /// The session date as RFC 3339 (UTC), the add's `timestamp`; `None`
    /// when the dataset's date does not parse.
    pub timestamp: Option<String>,
    /// Index of the session in the haystack.
    pub session_index: usize,
    /// Index of the round within its session.
    pub round: usize,
    pub content: String,
    /// Any turn of the round is marked `has_answer` in the dataset.
    pub has_answer: bool,
}

/// Split a question's haystack into rounds, in haystack order.
#[must_use]
pub fn rounds(question: &Question) -> Vec<Chunk> {
    let mut out = Vec::new();
    for (si, ((session_id, date), turns)) in question
        .haystack_session_ids
        .iter()
        .zip(&question.haystack_dates)
        .zip(&question.haystack_sessions)
        .enumerate()
    {
        let timestamp = session_timestamp(date);
        let mut current: Vec<String> = Vec::new();
        let mut has_answer = false;
        let mut round = 0;
        let mut flush = |current: &mut Vec<String>, has_answer: &mut bool, round: &mut usize| {
            if current.is_empty() {
                return;
            }
            out.push(Chunk {
                session_id: session_id.clone(),
                session_date: date.clone(),
                timestamp: timestamp.clone(),
                session_index: si,
                round: *round,
                content: format!("Session date: {date}\n{}", current.join("\n")),
                has_answer: *has_answer,
            });
            current.clear();
            *has_answer = false;
            *round += 1;
        };
        for turn in turns {
            if turn.role == "user" {
                flush(&mut current, &mut has_answer, &mut round);
            }
            if turn.content.trim().is_empty() {
                continue;
            }
            current.push(format!("{}: {}", turn.role, turn.content.trim()));
            has_answer |= turn.has_answer.unwrap_or(false);
        }
        flush(&mut current, &mut has_answer, &mut round);
    }
    out
}

/// A LongMemEval session date (`2023/04/10 (Mon) 23:07`, or the date
/// alone) as RFC 3339 in UTC; the dataset gives no time zone.
#[must_use]
pub fn session_timestamp(date: &str) -> Option<String> {
    let mut parts = date.split_whitespace();
    let day = chrono::NaiveDate::parse_from_str(parts.next()?, "%Y/%m/%d").ok()?;
    let time = parts
        .find(|p| p.contains(':'))
        .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
        .unwrap_or(chrono::NaiveTime::MIN);
    Some(
        day.and_time(time)
            .and_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::Turn;

    fn turn(role: &str, content: &str) -> Turn {
        Turn {
            role: role.to_string(),
            content: content.to_string(),
            has_answer: None,
        }
    }

    fn question(sessions: Vec<Vec<Turn>>) -> Question {
        let n = sessions.len();
        Question {
            question_id: "q".to_string(),
            question_type: crate::dataset::QuestionType::MultiSession,
            question: "?".to_string(),
            answer: "a".to_string(),
            question_date: "2024/01/02 (Tue) 10:00".to_string(),
            haystack_session_ids: (0..n).map(|i| format!("s{i}")).collect(),
            haystack_dates: (0..n)
                .map(|i| format!("2024/01/0{} (X) 09:00", i + 1))
                .collect(),
            haystack_sessions: sessions,
            answer_session_ids: vec![],
        }
    }

    #[test]
    fn a_round_is_a_user_turn_and_the_replies_that_follow() {
        let mut answer = turn("user", "my dog is a collie");
        answer.has_answer = Some(true);
        let q = question(vec![
            vec![
                turn("assistant", "Hello!"),
                answer,
                turn("assistant", "Nice."),
                turn("assistant", "Anything else?"),
                turn("user", "no"),
            ],
            vec![turn("user", "hi"), turn("assistant", "   ")],
        ]);
        let chunks = rounds(&q);
        let shape: Vec<(&str, usize, bool)> = chunks
            .iter()
            .map(|c| (c.session_id.as_str(), c.round, c.has_answer))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("s0", 0, false),
                ("s0", 1, true),
                ("s0", 2, false),
                ("s1", 0, false)
            ]
        );
        assert_eq!(
            chunks[1].content,
            "Session date: 2024/01/01 (X) 09:00\nuser: my dog is a collie\n\
             assistant: Nice.\nassistant: Anything else?"
        );
        assert_eq!(
            chunks[3].content,
            "Session date: 2024/01/02 (X) 09:00\nuser: hi"
        );
    }

    #[test]
    fn rounds_carry_the_session_time() {
        let chunks = rounds(&question(vec![vec![turn("user", "hi")]]));
        assert_eq!(chunks[0].timestamp.as_deref(), Some("2024-01-01T09:00:00Z"));
    }

    #[test]
    fn session_dates_become_rfc3339() {
        assert_eq!(
            session_timestamp("2023/04/10 (Mon) 23:07").as_deref(),
            Some("2023-04-10T23:07:00Z")
        );
        assert_eq!(
            session_timestamp("2023/05/20").as_deref(),
            Some("2023-05-20T00:00:00Z")
        );
        assert_eq!(session_timestamp("someday"), None);
    }

    #[test]
    fn empty_sessions_produce_no_memories() {
        assert!(rounds(&question(vec![vec![], vec![turn("user", " ")]])).is_empty());
    }
}
