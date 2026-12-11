//! Answer/judge model calls and the cost guards.
//!
//! [`Budget`] counts the benchmark's own model calls and input tokens plus
//! the server's LLM usage (read from its Prometheus metrics), and refuses new
//! calls once `--max-llm-calls` or `--max-input-tokens` would be exceeded.

use std::sync::Mutex;

use memory::llm::anthropic::{AnthropicClient, AnthropicConfig};
use serde::Serialize;

use crate::BenchError;

/// Token and call counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    #[must_use]
    pub fn plus(self, other: Usage) -> Usage {
        Usage {
            calls: self.calls + other.calls,
            input_tokens: self.input_tokens + other.input_tokens,
            output_tokens: self.output_tokens + other.output_tokens,
        }
    }

    #[must_use]
    pub fn minus(self, other: Usage) -> Usage {
        Usage {
            calls: self.calls.saturating_sub(other.calls),
            input_tokens: self.input_tokens.saturating_sub(other.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(other.output_tokens),
        }
    }
}

#[derive(Debug, Default)]
struct BudgetState {
    answer: Usage,
    judge: Usage,
    /// Server usage since the run started (last scrape).
    server: Usage,
    exhausted: Option<String>,
}

/// Cost guard shared by every task of a run.
#[derive(Debug)]
pub struct Budget {
    max_calls: Option<u64>,
    max_input_tokens: Option<u64>,
    state: Mutex<BudgetState>,
}

/// Which bench model a call is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Answer,
    Judge,
}

impl Budget {
    #[must_use]
    pub fn new(max_calls: Option<u64>, max_input_tokens: Option<u64>) -> Self {
        Self {
            max_calls,
            max_input_tokens,
            state: Mutex::new(BudgetState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BudgetState> {
        // A poisoned lock only means a task panicked mid-update; the counts
        // are still the best information available.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn total(state: &BudgetState) -> Usage {
        state.answer.plus(state.judge).plus(state.server)
    }

    fn check_locked(
        &self,
        state: &mut BudgetState,
        estimated_input: u64,
    ) -> Result<(), BenchError> {
        if let Some(reason) = &state.exhausted {
            return Err(BenchError::Budget(reason.clone()));
        }
        let total = Self::total(state);
        let reason = if self.max_calls.is_some_and(|m| total.calls + 1 > m) {
            Some(format!(
                "--max-llm-calls {} reached ({} calls so far, server included)",
                self.max_calls.unwrap_or_default(),
                total.calls
            ))
        } else if self
            .max_input_tokens
            .is_some_and(|m| total.input_tokens + estimated_input > m)
        {
            Some(format!(
                "--max-input-tokens {} reached ({} input tokens so far, server included)",
                self.max_input_tokens.unwrap_or_default(),
                total.input_tokens
            ))
        } else {
            None
        };
        if let Some(reason) = reason {
            state.exhausted = Some(reason.clone());
            return Err(BenchError::Budget(reason));
        }
        Ok(())
    }

    /// Reserve room for one call with about `estimated_input` input tokens.
    pub fn check(&self, estimated_input: u64) -> Result<(), BenchError> {
        let mut state = self.lock();
        self.check_locked(&mut state, estimated_input)
    }

    /// Record a finished bench call.
    pub fn record(&self, role: Role, usage: Usage) {
        let mut state = self.lock();
        match role {
            Role::Answer => state.answer = state.answer.plus(usage),
            Role::Judge => state.judge = state.judge.plus(usage),
        }
    }

    /// Replace the server usage (since run start) with a fresh scrape, and
    /// trip the guard if the server alone went over.
    pub fn set_server(&self, usage: Usage) -> Result<(), BenchError> {
        let mut state = self.lock();
        state.server = usage;
        self.check_locked(&mut state, 0)
    }

    /// Why the guard tripped, if it did.
    #[must_use]
    pub fn exhausted(&self) -> Option<String> {
        self.lock().exhausted.clone()
    }

    /// `(answer, judge, server)` usage so far.
    #[must_use]
    pub fn snapshot(&self) -> (Usage, Usage, Usage) {
        let s = self.lock();
        (s.answer, s.judge, s.server)
    }
}

/// An Anthropic model used by the bench (answer or judge).
pub struct BenchModel {
    client: AnthropicClient,
    role: Role,
    max_tokens: u32,
}

impl BenchModel {
    /// Build a client for `model` at `base_url` (`None`: the public API).
    pub fn new(
        api_key: String,
        model: &str,
        base_url: Option<&str>,
        role: Role,
        max_tokens: u32,
    ) -> Result<Self, BenchError> {
        let mut config = AnthropicConfig::new(api_key);
        config.model = model.to_string();
        if let Some(url) = base_url {
            config.base_url = url.to_string();
        }
        config.max_tokens = max_tokens;
        let client = AnthropicClient::new(config).map_err(|e| BenchError::Llm(e.to_string()))?;
        Ok(Self {
            client,
            role,
            max_tokens,
        })
    }

    /// Model id.
    #[must_use]
    pub fn model(&self) -> &str {
        self.client.model()
    }

    /// One call, guarded by `budget`. Returns the reply text.
    pub async fn ask(
        &self,
        budget: &Budget,
        system: Option<&str>,
        user: &str,
    ) -> Result<String, BenchError> {
        let estimate = crate::metrics::approx_tokens(user) as u64
            + system.map_or(0, |s| crate::metrics::approx_tokens(s) as u64);
        budget.check(estimate)?;
        let resp = self
            .client
            .message(system, user, Some(self.max_tokens))
            .await;
        match resp {
            Ok(r) => {
                budget.record(
                    self.role,
                    Usage {
                        calls: 1,
                        input_tokens: r.usage.input_tokens
                            + r.usage.cache_creation_input_tokens
                            + r.usage.cache_read_input_tokens,
                        output_tokens: r.usage.output_tokens,
                    },
                );
                Ok(r.text)
            }
            Err(e) => {
                // A failed call may still have been billed; count the call.
                budget.record(
                    self.role,
                    Usage {
                        calls: 1,
                        ..Usage::default()
                    },
                );
                Err(BenchError::Llm(e.to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn the_call_guard_counts_server_calls_too() {
        let b = Budget::new(Some(3), None);
        assert!(b.check(10).is_ok());
        b.record(
            Role::Answer,
            Usage {
                calls: 1,
                input_tokens: 5,
                output_tokens: 1,
            },
        );
        b.set_server(Usage {
            calls: 1,
            input_tokens: 0,
            output_tokens: 0,
        })
        .expect("under the cap");
        assert!(b.check(10).is_ok(), "third call fits");
        b.record(
            Role::Judge,
            Usage {
                calls: 1,
                input_tokens: 5,
                output_tokens: 1,
            },
        );
        assert!(matches!(b.check(10), Err(BenchError::Budget(_))));
        // Once tripped it stays tripped.
        assert!(b.exhausted().is_some());
        assert!(b.check(0).is_err());
    }

    #[test]
    fn the_token_guard_uses_the_estimate_of_the_next_call() {
        let b = Budget::new(None, Some(100));
        b.record(
            Role::Answer,
            Usage {
                calls: 1,
                input_tokens: 60,
                output_tokens: 0,
            },
        );
        assert!(b.check(40).is_ok());
        assert!(b.check(41).is_err());
        let b = Budget::new(None, Some(100));
        assert!(
            b.set_server(Usage {
                calls: 9,
                input_tokens: 101,
                output_tokens: 0
            })
            .is_err()
        );
        assert!(Budget::new(None, None).check(u64::MAX / 2).is_ok());
    }

    #[tokio::test]
    async fn a_bench_call_records_usage() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "k"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "m", "type": "message", "role": "assistant", "model": "m1",
                "content": [{"type": "thinking", "thinking": "", "signature": "s"},
                            {"type": "text", "text": "yes"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 12, "output_tokens": 3, "cache_read_input_tokens": 4}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let model = BenchModel::new("k".into(), "m1", Some(&server.uri()), Role::Judge, 64)
            .expect("client");
        let budget = Budget::new(Some(10), Some(1000));
        let text = model.ask(&budget, None, "q").await.expect("reply");
        assert_eq!(text, "yes");
        let (answer, judge, _) = budget.snapshot();
        assert_eq!(answer, Usage::default());
        assert_eq!(
            judge,
            Usage {
                calls: 1,
                input_tokens: 16,
                output_tokens: 3
            }
        );
    }
}
