//! Anthropic Messages API provider (`POST /v1/messages`).
//!
//! The client speaks the wire format directly over `reqwest`:
//!
//! * headers `x-api-key`, `anthropic-version` ([`ANTHROPIC_API_VERSION`]) and
//!   `content-type: application/json`;
//! * body `{model, max_tokens, system?, messages: [{role: "user", content}],
//!   output_config?: {effort}}`. No sampling parameters are sent: on API
//!   version `2026-10-21` any `temperature`, `top_p` or `top_k` is rejected.
//!
//! A response's text is the concatenation of its `text` blocks, in order.
//! Other blocks (`thinking`, `redacted_thinking`, tool blocks) are skipped:
//! current models run adaptive thinking by default, so a response can start
//! with a `thinking` block. A `refusal` stop reason or a response without any
//! text is an error, never an empty string.
//!
//! `429`, `5xx` and `529` are retried with exponential backoff (honouring
//! `retry-after`) up to [`AnthropicConfig::max_retries`] times; every other
//! status is returned as [`AnthropicError::Api`] at once.
//!
//! Each request increments `llm_requests_total{provider="anthropic",model,outcome}`
//! and, on success, `llm_tokens_total{provider="anthropic",model,kind}` with
//! `kind` = `input` / `output` / `cache_read` / `cache_creation`, so the
//! token cost of server-side jobs (graph linker, compaction) is visible on the
//! Prometheus endpoint.
//!
//! ```no_run
//! # async fn demo() -> Result<(), memory::llm::anthropic::AnthropicError> {
//! use memory::llm::anthropic::{AnthropicClient, AnthropicConfig};
//! let client = AnthropicClient::new(AnthropicConfig::new("sk-ant-...".into()))?;
//! let reply = client.message(Some("Answer in one word."), "Capital of France?", None).await?;
//! println!("{} ({} input tokens)", reply.text, reply.usage.input_tokens);
//! # Ok(()) }
//! ```

use std::time::Duration;

use async_trait::async_trait;
use mk_core::traits::LlmService;
use mk_core::types::{Policy, ValidationResult};
use serde::{Deserialize, Serialize};

/// `anthropic-version` header value sent on every request.
pub const ANTHROPIC_API_VERSION: &str = "2026-10-21";
/// Default model: the current Haiku.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-haiku-5-5";
/// Default API base URL (without the `/v1/messages` path).
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// Default `max_tokens`. Thinking counts toward it, so it is not sized for
/// the visible answer alone.
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 4096;
/// Default `output_config.effort` for server-side jobs.
pub const DEFAULT_ANTHROPIC_EFFORT: &str = "low";

/// Errors of the Anthropic client.
#[derive(Debug, thiserror::Error)]
pub enum AnthropicError {
    #[error("Anthropic configuration error: {0}")]
    Configuration(String),
    #[error("Anthropic API returned {status} ({error_type}): {message}")]
    Api {
        status: u16,
        error_type: String,
        message: String,
        request_id: Option<String>,
    },
    #[error("Anthropic request failed: {0}")]
    Transport(String),
    #[error("Anthropic response could not be decoded: {0}")]
    Decode(String),
    #[error("Anthropic model declined the request (category: {category:?})")]
    Refusal { category: Option<String> },
    #[error("Anthropic response contained no text (stop_reason: {stop_reason:?})")]
    NoText { stop_reason: Option<String> },
}

impl AnthropicError {
    /// Whether a retry can help: rate limits, overload, server errors and
    /// transport failures.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            AnthropicError::Api { status, .. } => *status == 429 || *status >= 500,
            AnthropicError::Transport(_) => true,
            _ => false,
        }
    }
}

/// Client settings.
#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub api_key: String,
    pub model: String,
    /// Base URL without the `/v1/messages` path; overridable for tests and
    /// gateways.
    pub base_url: String,
    pub max_tokens: u32,
    /// `output_config.effort`; `None` leaves the model default.
    pub effort: Option<String>,
    pub max_retries: u32,
    pub initial_backoff: Duration,
    /// Upper bound on a single wait, including a server `retry-after`.
    pub max_backoff: Duration,
    pub timeout: Duration,
}

impl AnthropicConfig {
    /// Defaults for everything but the key.
    #[must_use]
    pub fn new(api_key: String) -> Self {
        Self {
            api_key,
            model: DEFAULT_ANTHROPIC_MODEL.to_string(),
            base_url: DEFAULT_ANTHROPIC_BASE_URL.to_string(),
            max_tokens: DEFAULT_ANTHROPIC_MAX_TOKENS,
            effort: Some(DEFAULT_ANTHROPIC_EFFORT.to_string()),
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(60),
            timeout: Duration::from_secs(120),
        }
    }
}

/// Token usage of one response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

/// A successful response.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageResponse {
    pub text: String,
    pub model: String,
    pub stop_reason: Option<String>,
    pub usage: Usage,
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    messages: [WireMessage<'a>; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<WireOutputConfig<'a>>,
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct WireOutputConfig<'a> {
    effort: &'a str,
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(default)]
    model: String,
    #[serde(default)]
    content: Vec<WireBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<WireStopDetails>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Deserialize)]
struct WireBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct WireStopDetails {
    #[serde(default)]
    category: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    error: WireError,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct WireError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
}

/// Raw Messages API client.
#[derive(Clone)]
pub struct AnthropicClient {
    http: reqwest::Client,
    config: AnthropicConfig,
}

impl std::fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicClient")
            .field("model", &self.config.model)
            .field("base_url", &self.config.base_url)
            .finish_non_exhaustive()
    }
}

impl AnthropicClient {
    pub fn new(config: AnthropicConfig) -> Result<Self, AnthropicError> {
        if config.api_key.trim().is_empty() {
            return Err(AnthropicError::Configuration("API key is empty".into()));
        }
        if config.model.trim().is_empty() {
            return Err(AnthropicError::Configuration("model is empty".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| AnthropicError::Configuration(e.to_string()))?;
        Ok(Self { http, config })
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.config.model
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'))
    }

    /// One user turn, with an optional system prompt. `max_tokens` overrides
    /// the configured value for this call.
    pub async fn message(
        &self,
        system: Option<&str>,
        user: &str,
        max_tokens: Option<u32>,
    ) -> Result<MessageResponse, AnthropicError> {
        let body = WireRequest {
            model: &self.config.model,
            max_tokens: max_tokens.unwrap_or(self.config.max_tokens),
            system: system.filter(|s| !s.is_empty()),
            messages: [WireMessage {
                role: "user",
                content: user,
            }],
            output_config: self
                .config
                .effort
                .as_deref()
                .filter(|e| !e.is_empty())
                .map(|effort| WireOutputConfig { effort }),
        };
        let mut attempt = 0u32;
        loop {
            let (result, retry_after) = self.send_once(&body).await;
            match result {
                Ok(resp) => {
                    self.record(&resp);
                    return Ok(resp);
                }
                Err(err) if err.is_retryable() && attempt < self.config.max_retries => {
                    let backoff = self
                        .config
                        .initial_backoff
                        .saturating_mul(2u32.saturating_pow(attempt));
                    let wait = retry_after.unwrap_or(backoff).min(self.config.max_backoff);
                    tracing::warn!(error = %err, attempt, wait_ms = wait.as_millis() as u64, "retrying Anthropic request");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err(err) => {
                    metrics::counter!(
                        "llm_requests_total",
                        "provider" => "anthropic",
                        "model" => self.config.model.clone(),
                        "outcome" => error_outcome(&err)
                    )
                    .increment(1);
                    return Err(err);
                }
            }
        }
    }

    fn record(&self, resp: &MessageResponse) {
        let model = self.config.model.clone();
        metrics::counter!("llm_requests_total", "provider" => "anthropic", "model" => model.clone(), "outcome" => "ok")
            .increment(1);
        for (kind, n) in [
            ("input", resp.usage.input_tokens),
            ("output", resp.usage.output_tokens),
            ("cache_read", resp.usage.cache_read_input_tokens),
            ("cache_creation", resp.usage.cache_creation_input_tokens),
        ] {
            metrics::counter!("llm_tokens_total", "provider" => "anthropic", "model" => model.clone(), "kind" => kind)
                .increment(n);
        }
    }

    async fn send_once(
        &self,
        body: &WireRequest<'_>,
    ) -> (Result<MessageResponse, AnthropicError>, Option<Duration>) {
        let sent = self
            .http
            .post(self.endpoint())
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("content-type", "application/json")
            .json(body)
            .send()
            .await;
        let response = match sent {
            Ok(r) => r,
            Err(e) => return (Err(AnthropicError::Transport(e.to_string())), None),
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map(Duration::from_secs_f64);
        let text = match response.text().await {
            Ok(t) => t,
            Err(e) => return (Err(AnthropicError::Transport(e.to_string())), retry_after),
        };
        if !status.is_success() {
            let (error_type, message, request_id) =
                match serde_json::from_str::<WireErrorEnvelope>(&text) {
                    Ok(env) => (env.error.kind, env.error.message, env.request_id),
                    Err(_) => (String::new(), truncate(&text, 500), None),
                };
            return (
                Err(AnthropicError::Api {
                    status: status.as_u16(),
                    error_type,
                    message,
                    request_id,
                }),
                retry_after,
            );
        }
        (parse_response(&text), None)
    }
}

fn error_outcome(err: &AnthropicError) -> &'static str {
    match err {
        AnthropicError::Api { status: 429, .. } => "rate_limited",
        AnthropicError::Api { status, .. } if *status >= 500 => "server_error",
        AnthropicError::Api { .. } => "client_error",
        AnthropicError::Transport(_) => "transport",
        AnthropicError::Refusal { .. } => "refusal",
        AnthropicError::NoText { .. } => "no_text",
        AnthropicError::Decode(_) | AnthropicError::Configuration(_) => "invalid",
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn parse_response(body: &str) -> Result<MessageResponse, AnthropicError> {
    let wire: WireResponse =
        serde_json::from_str(body).map_err(|e| AnthropicError::Decode(e.to_string()))?;
    if wire.stop_reason.as_deref() == Some("refusal") {
        return Err(AnthropicError::Refusal {
            category: wire.stop_details.and_then(|d| d.category),
        });
    }
    let text: String = wire
        .content
        .iter()
        .filter(|b| b.kind == "text")
        .filter_map(|b| b.text.as_deref())
        .collect();
    if text.trim().is_empty() {
        return Err(AnthropicError::NoText {
            stop_reason: wire.stop_reason,
        });
    }
    Ok(MessageResponse {
        text,
        model: wire.model,
        stop_reason: wire.stop_reason,
        usage: wire.usage,
    })
}

/// [`LlmService`] backed by [`AnthropicClient`].
#[derive(Debug, Clone)]
pub struct AnthropicLlmService {
    client: AnthropicClient,
}

impl AnthropicLlmService {
    pub fn new(config: AnthropicConfig) -> Result<Self, AnthropicError> {
        Ok(Self {
            client: AnthropicClient::new(config)?,
        })
    }
}

const DRIFT_SYSTEM_PROMPT: &str = "Analyze the content the user sends against the governance \
policies it lists. Return only a JSON object with 'isValid' (boolean) and 'violations' (array of \
PolicyViolation objects).";

#[async_trait]
impl LlmService for AnthropicLlmService {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn generate(&self, prompt: &str) -> Result<String, Self::Error> {
        Ok(self.client.message(None, prompt, None).await?.text)
    }

    async fn analyze_drift(
        &self,
        content: &str,
        policies: &[Policy],
    ) -> Result<ValidationResult, Self::Error> {
        let policies_json = serde_json::to_string_pretty(policies)?;
        let user = format!("Content:\n{content}\n\nPolicies:\n{policies_json}");
        let text = self
            .client
            .message(Some(DRIFT_SYSTEM_PROMPT), &user, None)
            .await?
            .text;
        let json = match (text.find('{'), text.rfind('}')) {
            (Some(start), Some(end)) if end >= start => &text[start..=end],
            _ => text.as_str(),
        };
        Ok(serde_json::from_str(json)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn config(server: &MockServer) -> AnthropicConfig {
        AnthropicConfig {
            base_url: server.uri(),
            initial_backoff: Duration::from_millis(1),
            ..AnthropicConfig::new("sk-test".into())
        }
    }

    fn ok_body(blocks: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": blocks,
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 12, "output_tokens": 3, "cache_read_input_tokens": 0}
        })
    }

    async fn mount_ok(server: &MockServer, blocks: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body(blocks)))
            .mount(server)
            .await;
    }

    fn body_of(req: &Request) -> serde_json::Value {
        serde_json::from_slice(&req.body).expect("json body")
    }

    #[tokio::test]
    async fn request_has_headers_system_user_and_max_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "sk-test"))
            .and(header("anthropic-version", ANTHROPIC_API_VERSION))
            .and(header("content-type", "application/json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(ok_body(serde_json::json!([{"type": "text", "text": "ok"}]))),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let resp = client
            .message(Some("be brief"), "hello", Some(77))
            .await
            .expect("message");
        assert_eq!(resp.text, "ok");
        let reqs = server.received_requests().await.expect("recorded");
        let body = body_of(&reqs[0]);
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 77);
        assert_eq!(body["system"], "be brief");
        assert_eq!(
            body["messages"],
            serde_json::json!([{"role": "user", "content": "hello"}])
        );
        assert_eq!(body["output_config"]["effort"], "low");
        for banned in ["temperature", "top_p", "top_k"] {
            assert!(body.get(banned).is_none(), "{banned} must not be sent");
        }
    }

    #[tokio::test]
    async fn generate_sends_no_system_prompt_and_the_default_max_tokens() {
        let server = MockServer::start().await;
        mount_ok(&server, serde_json::json!([{"type": "text", "text": "x"}])).await;
        let svc = AnthropicLlmService::new(AnthropicConfig {
            effort: None,
            ..config(&server)
        })
        .expect("svc");
        assert_eq!(svc.generate("prompt").await.expect("gen"), "x");
        let body = body_of(&server.received_requests().await.expect("reqs")[0]);
        assert!(body.get("system").is_none());
        assert!(body.get("output_config").is_none());
        assert_eq!(body["max_tokens"], DEFAULT_ANTHROPIC_MAX_TOKENS);
    }

    #[tokio::test]
    async fn success_parses_text_model_and_usage() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            serde_json::json!([{"type": "text", "text": "Paris"}]),
        )
        .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let resp = client.message(None, "q", None).await.expect("ok");
        assert_eq!(resp.text, "Paris");
        assert_eq!(resp.model, "claude-haiku-5-5");
        assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(resp.usage.input_tokens, 12);
        assert_eq!(resp.usage.output_tokens, 3);
    }

    #[tokio::test]
    async fn thinking_blocks_are_skipped_and_text_blocks_joined() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            serde_json::json!([
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "text", "text": "{\"links\":"},
                {"type": "redacted_thinking", "data": "abc"},
                {"type": "text", "text": " []}"}
            ]),
        )
        .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let resp = client.message(None, "q", None).await.expect("ok");
        assert_eq!(resp.text, "{\"links\": []}");
    }

    #[tokio::test]
    async fn a_response_without_text_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "claude-haiku-5-5",
                "content": [{"type": "thinking", "thinking": "", "signature": "s"}],
                "stop_reason": "max_tokens",
                "usage": {"input_tokens": 1, "output_tokens": 4096}
            })))
            .mount(&server)
            .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let err = client.message(None, "q", None).await.expect_err("no text");
        assert!(
            matches!(&err, AnthropicError::NoText { stop_reason } if stop_reason.as_deref() == Some("max_tokens")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_with_its_category() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "claude-haiku-5-5",
                "content": [],
                "stop_reason": "refusal",
                "stop_details": {"type": "refusal", "category": "cyber", "explanation": "x"},
                "usage": {"input_tokens": 1, "output_tokens": 0}
            })))
            .mount(&server)
            .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let err = client.message(None, "q", None).await.expect_err("refusal");
        assert!(
            matches!(&err, AnthropicError::Refusal { category } if category.as_deref() == Some("cyber")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn rate_limit_is_retried_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "0")
                    .set_body_json(serde_json::json!({
                        "type": "error",
                        "error": {"type": "rate_limit_error", "message": "slow down"}
                    })),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        mount_ok(&server, serde_json::json!([{"type": "text", "text": "ok"}])).await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let resp = client
            .message(None, "q", None)
            .await
            .expect("eventually ok");
        assert_eq!(resp.text, "ok");
        assert_eq!(server.received_requests().await.expect("reqs").len(), 3);
    }

    #[tokio::test]
    async fn overload_after_the_last_retry_maps_to_an_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(529).set_body_json(serde_json::json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "busy"},
                "request_id": "req_1"
            })))
            .mount(&server)
            .await;
        let client = AnthropicClient::new(AnthropicConfig {
            max_retries: 2,
            ..config(&server)
        })
        .expect("client");
        let err = client
            .message(None, "q", None)
            .await
            .expect_err("overloaded");
        match &err {
            AnthropicError::Api {
                status,
                error_type,
                request_id,
                ..
            } => {
                assert_eq!(*status, 529);
                assert_eq!(error_type, "overloaded_error");
                assert_eq!(request_id.as_deref(), Some("req_1"));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(err.is_retryable());
        assert_eq!(server.received_requests().await.expect("reqs").len(), 3);
    }

    #[tokio::test]
    async fn server_error_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("oops"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_ok(&server, serde_json::json!([{"type": "text", "text": "ok"}])).await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        assert_eq!(
            client.message(None, "q", None).await.expect("ok").text,
            "ok"
        );
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "bad"}
            })))
            .mount(&server)
            .await;
        let client = AnthropicClient::new(config(&server)).expect("client");
        let err = client.message(None, "q", None).await.expect_err("400");
        assert!(matches!(err, AnthropicError::Api { status: 400, .. }));
        assert!(!err.is_retryable());
        assert_eq!(server.received_requests().await.expect("reqs").len(), 1);
    }

    #[tokio::test]
    async fn analyze_drift_uses_a_system_prompt_and_parses_json() {
        let server = MockServer::start().await;
        mount_ok(
            &server,
            serde_json::json!([{"type": "text", "text": "Result: {\"isValid\": true, \"violations\": []}"}]),
        )
        .await;
        let svc = AnthropicLlmService::new(config(&server)).expect("svc");
        let result = svc.analyze_drift("code", &[]).await.expect("drift");
        assert!(result.is_valid);
        let body = body_of(&server.received_requests().await.expect("reqs")[0]);
        assert_eq!(body["system"], DRIFT_SYSTEM_PROMPT);
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Content:\ncode")
        );
    }

    #[test]
    fn an_empty_key_is_rejected() {
        let err = AnthropicClient::new(AnthropicConfig::new("  ".into())).expect_err("empty");
        assert!(matches!(err, AnthropicError::Configuration(_)));
    }

    #[test]
    fn usage_metrics_are_recorded_per_kind() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let server = MockServer::start().await;
                mount_ok(&server, serde_json::json!([{"type": "text", "text": "ok"}])).await;
                let client = AnthropicClient::new(config(&server)).expect("client");
                client.message(None, "q", None).await.expect("ok");
            });
        });
        let snapshot = snapshotter.snapshot().into_vec();
        let input = snapshot.iter().find(|(key, ..)| {
            key.key().name() == "llm_tokens_total"
                && key
                    .key()
                    .labels()
                    .any(|l| l.key() == "kind" && l.value() == "input")
        });
        assert!(
            matches!(input, Some((_, _, _, DebugValue::Counter(12)))),
            "{snapshot:?}"
        );
    }
}
