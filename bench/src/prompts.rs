//! Answer and judge prompts.
//!
//! The judge prompts are LongMemEval's (`src/evaluation/evaluate_qa.py`,
//! MIT licence), one per question type plus abstention, kept word for word so
//! the accuracy numbers are comparable in spirit with published LongMemEval
//! results. One adaptation: upstream counts any reply containing "yes";
//! [`parse_judge`] reads the first word and reports anything else as
//! unparseable (scored incorrect and flagged in the report) rather than
//! guessing.

use crate::dataset::{Question, QuestionType};

/// System prompt of the answer model.
pub const ANSWER_SYSTEM: &str = "You answer questions about a user's past conversations \
with a chat assistant. Use only the retrieved memories given to you; do not use outside \
knowledge about the user. Each memory starts with the date of the conversation it comes \
from. If the memories do not contain the information needed, reply exactly: I do not know. \
Otherwise reply with a short, direct answer, then at most two sentences of justification.";

/// Context line used when retrieval returned nothing.
pub const NO_MEMORIES: &str = "(no memories retrieved)";

/// User message of the answer model.
#[must_use]
pub fn answer_prompt(question: &Question, memories: &[String]) -> String {
    let mut context = String::new();
    if memories.is_empty() {
        context.push_str(NO_MEMORIES);
        context.push('\n');
    }
    for (i, m) in memories.iter().enumerate() {
        context.push_str(&format!("[{}] {}\n\n", i + 1, m.trim()));
    }
    format!(
        "Current date: {}\n\nRetrieved memories:\n{}\nQuestion: {}\nAnswer:",
        question.question_date, context, question.question
    )
}

/// LongMemEval judge prompt for a question and a model response.
#[must_use]
pub fn judge_prompt(question: &Question, response: &str) -> String {
    let (q, a, r) = (&question.question, &question.answer, response);
    if question.is_abstention() {
        return format!(
            "I will give you an unanswerable question, an explanation, and a response from a \
             model. Please answer yes if the model correctly identifies the question as \
             unanswerable. The model could say that the information is incomplete, or some \
             other information is given but the asked information is not.\n\nQuestion: \
             {q}\n\nExplanation: {a}\n\nModel Response: {r}\n\nDoes the model correctly \
             identify the question as unanswerable? Answer yes or no only."
        );
    }
    match question.question_type {
        QuestionType::SingleSessionUser
        | QuestionType::SingleSessionAssistant
        | QuestionType::MultiSession => format!(
            "I will give you a question, a correct answer, and a response from a model. Please \
             answer yes if the response contains the correct answer. Otherwise, answer no. If \
             the response is equivalent to the correct answer or contains all the intermediate \
             steps to get the correct answer, you should also answer yes. If the response only \
             contains a subset of the information required by the answer, answer no. \
             \n\nQuestion: {q}\n\nCorrect Answer: {a}\n\nModel Response: {r}\n\nIs the model \
             response correct? Answer yes or no only."
        ),
        QuestionType::TemporalReasoning => format!(
            "I will give you a question, a correct answer, and a response from a model. Please \
             answer yes if the response contains the correct answer. Otherwise, answer no. If \
             the response is equivalent to the correct answer or contains all the intermediate \
             steps to get the correct answer, you should also answer yes. If the response only \
             contains a subset of the information required by the answer, answer no. In \
             addition, do not penalize off-by-one errors for the number of days. If the \
             question asks for the number of days/weeks/months, etc., and the model makes \
             off-by-one errors (e.g., predicting 19 days when the answer is 18), the model's \
             response is still correct. \n\nQuestion: {q}\n\nCorrect Answer: {a}\n\nModel \
             Response: {r}\n\nIs the model response correct? Answer yes or no only."
        ),
        QuestionType::KnowledgeUpdate => format!(
            "I will give you a question, a correct answer, and a response from a model. Please \
             answer yes if the response contains the correct answer. Otherwise, answer no. If \
             the response contains some previous information along with an updated answer, the \
             response should be considered as correct as long as the updated answer is the \
             required answer.\n\nQuestion: {q}\n\nCorrect Answer: {a}\n\nModel Response: \
             {r}\n\nIs the model response correct? Answer yes or no only."
        ),
        QuestionType::SingleSessionPreference => format!(
            "I will give you a question, a rubric for desired personalized response, and a \
             response from a model. Please answer yes if the response satisfies the desired \
             response. Otherwise, answer no. The model does not need to reflect all the points \
             in the rubric. The response is correct as long as it recalls and utilizes the \
             user's personal information correctly.\n\nQuestion: {q}\n\nRubric: {a}\n\nModel \
             Response: {r}\n\nIs the model response correct? Answer yes or no only."
        ),
    }
}

/// A judge reply read as a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JudgeVerdict {
    Yes,
    No,
    /// Neither `yes` nor `no` as the first word, nor alone on the last line.
    Unparseable,
}

fn verdict_of(word: Option<&str>) -> JudgeVerdict {
    match word.map(str::to_ascii_lowercase).as_deref() {
        Some("yes") => JudgeVerdict::Yes,
        Some("no") => JudgeVerdict::No,
        _ => JudgeVerdict::Unparseable,
    }
}

/// Read a judge reply, case-insensitive, ignoring surrounding punctuation
/// and markup: the first word if it is `yes` or `no`; otherwise the last
/// non-empty line if that line holds `yes` or `no` and nothing else (judges
/// sometimes reason first and put the verdict alone at the end). Anything
/// else is [`JudgeVerdict::Unparseable`].
///
/// ```
/// use aeterna_bench::prompts::{parse_judge, JudgeVerdict};
/// assert_eq!(parse_judge("Yes."), JudgeVerdict::Yes);
/// assert_eq!(parse_judge("It matches.\n\n**no**"), JudgeVerdict::No);
/// assert_eq!(parse_judge("so it is yes"), JudgeVerdict::Unparseable);
/// ```
#[must_use]
pub fn parse_judge(reply: &str) -> JudgeVerdict {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_ascii_alphabetic())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let first = verdict_of(words(reply).first().map(String::as_str));
    if first != JudgeVerdict::Unparseable {
        return first;
    }
    let Some(last_line) = reply.lines().rev().find(|l| !l.trim().is_empty()) else {
        return JudgeVerdict::Unparseable;
    };
    match words(last_line).as_slice() {
        [only] => verdict_of(Some(only)),
        _ => JudgeVerdict::Unparseable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, t: QuestionType) -> Question {
        Question {
            question_id: id.to_string(),
            question_type: t,
            question: "Where do I work?".to_string(),
            answer: "Northwind".to_string(),
            question_date: "2024/08/01 (Thu) 09:00".to_string(),
            haystack_session_ids: vec![],
            haystack_dates: vec![],
            haystack_sessions: vec![],
            answer_session_ids: vec![],
        }
    }

    #[test]
    fn judge_replies_are_read_from_the_first_word() {
        assert_eq!(parse_judge("yes"), JudgeVerdict::Yes);
        assert_eq!(parse_judge("Yes."), JudgeVerdict::Yes);
        assert_eq!(parse_judge("  **YES**\n"), JudgeVerdict::Yes);
        assert_eq!(parse_judge("No, the response misses it."), JudgeVerdict::No);
        assert_eq!(parse_judge("no"), JudgeVerdict::No);
        // Upstream's `'yes' in reply` would score these as correct.
        assert_eq!(
            parse_judge("The answer is not yes"),
            JudgeVerdict::Unparseable
        );
        assert_eq!(parse_judge("nope"), JudgeVerdict::Unparseable);
        assert_eq!(parse_judge(""), JudgeVerdict::Unparseable);
    }

    #[test]
    fn a_reasoned_reply_is_read_from_a_final_line_holding_only_the_verdict() {
        // Seen from claude-sonnet-5-5 in the first live run: reasoning first,
        // the verdict alone on the last line.
        assert_eq!(
            parse_judge(
                "The response says \"about two months,\" which matches the correct answer.\n\nyes"
            ),
            JudgeVerdict::Yes
        );
        assert_eq!(
            parse_judge("Three months minus one is two, which matches.\n\n**Yes**\n"),
            JudgeVerdict::Yes
        );
        assert_eq!(
            parse_judge("It names only one of the two items.\nNo."),
            JudgeVerdict::No
        );
        // The first word still wins when it is a verdict.
        assert_eq!(parse_judge("No.\n\nyes"), JudgeVerdict::No);
        // A final line with more than the verdict stays unparseable.
        assert_eq!(
            parse_judge("Some reasoning.\nSo the answer is yes"),
            JudgeVerdict::Unparseable
        );
        assert_eq!(
            parse_judge("Some reasoning.\nmaybe"),
            JudgeVerdict::Unparseable
        );
    }

    #[test]
    fn each_type_gets_its_longmemeval_judge_prompt() {
        let ku = judge_prompt(&q("a", QuestionType::KnowledgeUpdate), "Northwind");
        assert!(ku.contains("updated answer is the required answer"));
        assert!(ku.contains("Correct Answer: Northwind"));
        let tr = judge_prompt(&q("a", QuestionType::TemporalReasoning), "r");
        assert!(tr.contains("do not penalize off-by-one errors"));
        let pref = judge_prompt(&q("a", QuestionType::SingleSessionPreference), "r");
        assert!(pref.contains("Rubric: Northwind"));
        let abs = judge_prompt(&q("a_abs", QuestionType::MultiSession), "I do not know.");
        assert!(abs.contains("unanswerable question"));
        assert!(abs.contains("Explanation: Northwind"));
        for t in QuestionType::ALL {
            assert!(judge_prompt(&q("a", t), "r").ends_with("Answer yes or no only."));
        }
    }

    #[test]
    fn prompts_match_upstream_word_for_word() {
        // Upstream templates with `{}` filled by question, answer, response.
        let generic = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. \n\nQuestion: Where do I work?\n\nCorrect Answer: Northwind\n\nModel Response: R\n\nIs the model response correct? Answer yes or no only.";
        assert_eq!(
            judge_prompt(&q("a", QuestionType::MultiSession), "R"),
            generic
        );
        let temporal = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. In addition, do not penalize off-by-one errors for the number of days. If the question asks for the number of days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days when the answer is 18), the model's response is still correct. \n\nQuestion: Where do I work?\n\nCorrect Answer: Northwind\n\nModel Response: R\n\nIs the model response correct? Answer yes or no only.";
        assert_eq!(
            judge_prompt(&q("a", QuestionType::TemporalReasoning), "R"),
            temporal
        );
        let ku = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response contains some previous information along with an updated answer, the response should be considered as correct as long as the updated answer is the required answer.\n\nQuestion: Where do I work?\n\nCorrect Answer: Northwind\n\nModel Response: R\n\nIs the model response correct? Answer yes or no only.";
        assert_eq!(
            judge_prompt(&q("a", QuestionType::KnowledgeUpdate), "R"),
            ku
        );
        let pref = "I will give you a question, a rubric for desired personalized response, and a response from a model. Please answer yes if the response satisfies the desired response. Otherwise, answer no. The model does not need to reflect all the points in the rubric. The response is correct as long as it recalls and utilizes the user's personal information correctly.\n\nQuestion: Where do I work?\n\nRubric: Northwind\n\nModel Response: R\n\nIs the model response correct? Answer yes or no only.";
        assert_eq!(
            judge_prompt(&q("a", QuestionType::SingleSessionPreference), "R"),
            pref
        );
        let abs = "I will give you an unanswerable question, an explanation, and a response from a model. Please answer yes if the model correctly identifies the question as unanswerable. The model could say that the information is incomplete, or some other information is given but the asked information is not.\n\nQuestion: Where do I work?\n\nExplanation: Northwind\n\nModel Response: R\n\nDoes the model correctly identify the question as unanswerable? Answer yes or no only.";
        assert_eq!(
            judge_prompt(&q("a_abs", QuestionType::KnowledgeUpdate), "R"),
            abs
        );
    }

    #[test]
    fn the_answer_prompt_carries_date_memories_and_question() {
        let p = answer_prompt(
            &q("a", QuestionType::KnowledgeUpdate),
            &["m1".into(), "m2".into()],
        );
        assert!(p.starts_with("Current date: 2024/08/01 (Thu) 09:00"));
        assert!(p.contains("Retrieved memories:\n[1] m1\n\n[2] m2"));
        assert!(p.ends_with("Question: Where do I work?\nAnswer:"));
        assert!(!p.contains("Answer yes or no only."));
        let empty = answer_prompt(&q("a", QuestionType::KnowledgeUpdate), &[]);
        assert!(empty.contains(NO_MEMORIES));
    }
}
