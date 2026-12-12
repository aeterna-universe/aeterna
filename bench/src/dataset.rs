//! LongMemEval loader (`longmemeval_s_cleaned.json` and files of the same
//! shape).
//!
//! The file is a JSON array; each item is one question with its own chat
//! history ("haystack"). Schema, as documented in the dataset card and the
//! LongMemEval README:
//!
//! | field                  | type                                   |
//! | ---------------------- | -------------------------------------- |
//! | `question_id`          | string; ends with `_abs` for abstention |
//! | `question_type`        | one of the six [`QuestionType`] values |
//! | `question`             | string                                 |
//! | `answer`               | string (a few upstream items hold a number) |
//! | `question_date`        | string, e.g. `2023/04/10 (Mon) 23:07`  |
//! | `haystack_session_ids` | list of session ids                    |
//! | `haystack_dates`       | list of session timestamps             |
//! | `haystack_sessions`    | list of sessions; a session is a list of `{role, content, has_answer?}` turns |
//! | `answer_session_ids`   | evidence session ids                   |

use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

use crate::BenchError;

/// Dataset identity recorded in every report.
pub const DATASET_NAME: &str = "xiaowu0162/longmemeval-cleaned";
/// File used by default.
pub const DATASET_FILE: &str = "longmemeval_s_cleaned.json";
/// Licence of the dataset (dataset card `license: mit`).
pub const DATASET_LICENSE: &str = "MIT";
/// Revision the CI workflow downloads (Hugging Face commit of the dataset repo).
pub const DATASET_REVISION: &str = "98d7416c24c778c2fee6e6f3006e7a073259d48f";

/// LongMemEval question categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuestionType {
    SingleSessionUser,
    SingleSessionAssistant,
    SingleSessionPreference,
    MultiSession,
    KnowledgeUpdate,
    TemporalReasoning,
}

impl QuestionType {
    pub const ALL: [QuestionType; 6] = [
        QuestionType::SingleSessionUser,
        QuestionType::SingleSessionAssistant,
        QuestionType::SingleSessionPreference,
        QuestionType::MultiSession,
        QuestionType::KnowledgeUpdate,
        QuestionType::TemporalReasoning,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            QuestionType::SingleSessionUser => "single-session-user",
            QuestionType::SingleSessionAssistant => "single-session-assistant",
            QuestionType::SingleSessionPreference => "single-session-preference",
            QuestionType::MultiSession => "multi-session",
            QuestionType::KnowledgeUpdate => "knowledge-update",
            QuestionType::TemporalReasoning => "temporal-reasoning",
        }
    }

    /// The three `single-session-*` categories.
    #[must_use]
    pub fn is_single_session(self) -> bool {
        matches!(
            self,
            QuestionType::SingleSessionUser
                | QuestionType::SingleSessionAssistant
                | QuestionType::SingleSessionPreference
        )
    }
}

impl std::fmt::Display for QuestionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One chat turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_answer: Option<bool>,
}

/// One LongMemEval question with its haystack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub question_id: String,
    pub question_type: QuestionType,
    pub question: String,
    #[serde(deserialize_with = "string_or_number")]
    pub answer: String,
    pub question_date: String,
    pub haystack_session_ids: Vec<String>,
    pub haystack_dates: Vec<String>,
    pub haystack_sessions: Vec<Vec<Turn>>,
    pub answer_session_ids: Vec<String>,
}

impl Question {
    /// Abstention questions (id ends with `_abs`) ask about something the
    /// history does not contain; the right answer is to abstain.
    #[must_use]
    pub fn is_abstention(&self) -> bool {
        self.question_id.ends_with("_abs")
    }
}

fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "answer must be a string or a number, got {other}"
        ))),
    }
}

/// Parse and validate a dataset file's bytes.
pub fn parse(bytes: &[u8]) -> Result<Vec<Question>, BenchError> {
    let questions: Vec<Question> =
        serde_json::from_slice(bytes).map_err(|e| BenchError::Dataset(e.to_string()))?;
    for q in &questions {
        let n = q.haystack_session_ids.len();
        if q.haystack_dates.len() != n || q.haystack_sessions.len() != n {
            return Err(BenchError::Dataset(format!(
                "{}: {} session ids, {} dates, {} sessions",
                q.question_id,
                n,
                q.haystack_dates.len(),
                q.haystack_sessions.len()
            )));
        }
    }
    let mut ids: Vec<&str> = questions.iter().map(|q| q.question_id.as_str()).collect();
    ids.sort_unstable();
    if let Some([dup, _]) = ids.windows(2).find(|w| w[0] == w[1]) {
        return Err(BenchError::Dataset(format!("duplicate question_id {dup}")));
    }
    Ok(questions)
}

/// Load a dataset file; returns the questions and the file's SHA-256.
pub fn load(path: &Path) -> Result<(Vec<Question>, String), BenchError> {
    use sha2::{Digest, Sha256};
    let bytes =
        std::fs::read(path).map_err(|e| BenchError::Dataset(format!("{}: {e}", path.display())))?;
    let sha = hex::encode(Sha256::digest(&bytes));
    Ok((parse(&bytes)?, sha))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<Question> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/longmemeval_tiny.json");
        load(&path).expect("fixture loads").0
    }

    #[test]
    fn fixture_covers_every_question_type_and_abstention() {
        let qs = fixture();
        for t in QuestionType::ALL {
            assert!(qs.iter().any(|q| q.question_type == t), "missing {t}");
        }
        assert!(qs.iter().any(Question::is_abstention));
        for q in &qs {
            assert_eq!(q.haystack_sessions.len(), q.haystack_session_ids.len());
            if !q.is_abstention() {
                assert!(!q.answer_session_ids.is_empty(), "{}", q.question_id);
                for id in &q.answer_session_ids {
                    assert!(q.haystack_session_ids.contains(id), "{}", q.question_id);
                }
            }
        }
    }

    #[test]
    fn numeric_answers_are_read_as_strings() {
        let json = br#"[{"question_id":"q1","question_type":"multi-session","question":"How many?",
            "answer":3,"question_date":"2023/01/01 (Sun) 10:00","haystack_session_ids":["s1"],
            "haystack_dates":["2023/01/01 (Sun) 09:00"],
            "haystack_sessions":[[{"role":"user","content":"hi","has_answer":true}]],
            "answer_session_ids":["s1"]}]"#;
        let qs = parse(json).expect("parse");
        assert_eq!(qs[0].answer, "3");
        assert_eq!(qs[0].haystack_sessions[0][0].has_answer, Some(true));
    }

    #[test]
    fn mismatched_haystack_lengths_are_rejected() {
        let json = br#"[{"question_id":"q1","question_type":"multi-session","question":"q",
            "answer":"a","question_date":"d","haystack_session_ids":["s1","s2"],
            "haystack_dates":["d"],"haystack_sessions":[[]],"answer_session_ids":[]}]"#;
        assert!(matches!(parse(json), Err(BenchError::Dataset(_))));
    }

    #[test]
    fn duplicate_question_ids_are_rejected() {
        let one = r#"{"question_id":"q1","question_type":"multi-session","question":"q",
            "answer":"a","question_date":"d","haystack_session_ids":[],
            "haystack_dates":[],"haystack_sessions":[],"answer_session_ids":[]}"#;
        let json = format!("[{one},{one}]");
        let err = parse(json.as_bytes()).expect_err("duplicate");
        assert!(
            err.to_string().contains("duplicate question_id q1"),
            "{err}"
        );
    }

    #[test]
    fn unknown_question_types_are_rejected() {
        let json = br#"[{"question_id":"q1","question_type":"trivia","question":"q",
            "answer":"a","question_date":"d","haystack_session_ids":[],
            "haystack_dates":[],"haystack_sessions":[],"answer_session_ids":[]}]"#;
        assert!(parse(json).is_err());
    }
}
