//! Shared harness for tests that drive the real `aeterna serve` binary over
//! HTTP against real Postgres 16, Redis 7 and Qdrant 1.12 containers: the
//! containers ([`Backends`]), an in-process stub of the OpenAI-compatible and
//! Anthropic Messages APIs ([`Stub`]), the server process ([`Server`]) and a
//! small API client ([`Api`]).
//!
//! Used by `e2e_product.rs` and `bench_smoke.rs` (`mod e2e_support;`).

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::File;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aeterna::server::plugin_auth::PluginTokenClaims;
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use jsonwebtoken::{EncodingKey, Header, encode};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::postgres::{PgPool, PgPoolOptions};
use testcontainers::core::{ContainerPort, WaitFor};
use testcontainers::{ContainerAsync, GenericImage, ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::Redis;

pub const JWT_SECRET: &str = "e2e-only-signing-secret-0123456789abcdef";
pub const ADMIN_LOGIN: &str = "e2e-admin";
pub const EMBEDDING_DIM: usize = 1536;
pub const PG_DB: &str = "testdb";
pub const PG_USER: &str = "aeterna";
pub const PG_PASSWORD: &str = "testpass";

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

/// Postgres, Redis and Qdrant containers owned by one test.
pub struct Backends {
    pub pg: ContainerAsync<Postgres>,
    pub redis: ContainerAsync<Redis>,
    pub qdrant: ContainerAsync<GenericImage>,
    pub pg_port: u16,
    pub redis_port: u16,
    pub qdrant_http_port: u16,
    pub qdrant_grpc_port: u16,
}

impl Backends {
    pub async fn start() -> Self {
        let pg = Postgres::default()
            .with_db_name(PG_DB)
            .with_user(PG_USER)
            .with_password(PG_PASSWORD)
            .with_tag("16-alpine")
            .start()
            .await
            .expect("start postgres container");
        let redis = Redis::default()
            .with_tag("7-alpine")
            .start()
            .await
            .expect("start redis container");
        let qdrant = GenericImage::new("qdrant/qdrant", "v1.12.4")
            .with_exposed_port(ContainerPort::Tcp(6333))
            .with_exposed_port(ContainerPort::Tcp(6334))
            .with_wait_for(WaitFor::message_on_stdout("Qdrant gRPC listening on 6334"))
            .with_startup_timeout(Duration::from_secs(90))
            .start()
            .await
            .expect("start qdrant container");
        let pg_port = pg.get_host_port_ipv4(5432).await.expect("pg port");
        let redis_port = redis.get_host_port_ipv4(6379).await.expect("redis port");
        let qdrant_http_port = qdrant.get_host_port_ipv4(6333).await.expect("qdrant port");
        let qdrant_grpc_port = qdrant.get_host_port_ipv4(6334).await.expect("qdrant port");
        Self {
            pg,
            redis,
            qdrant,
            pg_port,
            redis_port,
            qdrant_http_port,
            qdrant_grpc_port,
        }
    }

    pub fn database_url(&self) -> String {
        format!(
            "postgres://{PG_USER}:{PG_PASSWORD}@127.0.0.1:{}/{PG_DB}",
            self.pg_port
        )
    }

    pub async fn pool(&self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&self.database_url())
            .await
            .expect("connect inspection pool")
    }

    /// Apply the schema the way a deployment does: `aeterna admin migrate up`
    /// (the Helm post-install job), using the same binary.
    pub fn migrate(&self, log_dir: &Path) {
        let log = File::create(log_dir.join("migrate.log")).expect("migrate log");
        let status = Command::new(env!("CARGO_BIN_EXE_aeterna"))
            .args(["admin", "migrate", "up"])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", log_dir)
            .env("PG_HOST", "127.0.0.1")
            .env("PG_PORT", self.pg_port.to_string())
            .env("PG_DATABASE", PG_DB)
            .env("PG_USERNAME", PG_USER)
            .env("PG_PASSWORD", PG_PASSWORD)
            .stdout(log.try_clone().expect("clone log"))
            .stderr(log)
            .status()
            .expect("run aeterna admin migrate up");
        assert!(
            status.success(),
            "aeterna admin migrate up failed: {}",
            read_tail(&log_dir.join("migrate.log"))
        );
    }

    pub async fn remove(self) {
        let _ = self.pg.rm().await;
        let _ = self.redis.rm().await;
        let _ = self.qdrant.rm().await;
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible and Anthropic Messages API stub
// ---------------------------------------------------------------------------

/// Which product component a chat prompt came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptKind {
    Link,
    Summary,
    Hindsight,
    /// The value benchmark's answer prompt (`aeterna-bench`).
    BenchAnswer,
    /// The value benchmark's judge prompt (`aeterna-bench`).
    BenchJudge,
    Other,
}

pub fn classify(prompt: &str) -> PromptKind {
    if prompt.contains("You are a memory-linking component") {
        PromptKind::Link
    } else if prompt.contains("Compress the following related memories") {
        PromptKind::Summary
    } else if prompt.contains("You are a hindsight learning assistant") {
        PromptKind::Hindsight
    } else if prompt.contains("Answer yes or no only.") {
        PromptKind::BenchJudge
    } else if prompt.contains("Retrieved memories:") {
        PromptKind::BenchAnswer
    } else {
        PromptKind::Other
    }
}

/// Link every candidate whose content contains `target` to a subject whose
/// content contains `subject`, with `relation` (first matching rule wins).
#[derive(Debug, Clone)]
pub struct LinkRule {
    pub subject: &'static str,
    pub target: &'static str,
    pub relation: &'static str,
}

#[derive(Debug, Clone)]
pub struct ChatCall {
    pub kind: PromptKind,
    pub prompt: String,
}

pub struct StubState {
    pub chats: Mutex<Vec<ChatCall>>,
    pub embeddings: AtomicUsize,
    pub link_rules: Mutex<Vec<LinkRule>>,
    /// Embedding vector size.
    pub dim: usize,
    /// Calls to `POST /v1/messages` (Anthropic wire format).
    pub anthropic_calls: AtomicUsize,
}

impl Default for StubState {
    fn default() -> Self {
        Self {
            chats: Mutex::default(),
            embeddings: AtomicUsize::new(0),
            link_rules: Mutex::default(),
            dim: EMBEDDING_DIM,
            anthropic_calls: AtomicUsize::new(0),
        }
    }
}

pub struct Stub {
    /// OpenAI-compatible base URL (`http://host:port/v1`).
    pub base_url: String,
    /// Anthropic base URL (`http://host:port`, the client appends
    /// `/v1/messages`).
    pub root_url: String,
    pub state: Arc<StubState>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Stub {
    pub async fn start() -> Self {
        Self::start_with_dim(EMBEDDING_DIM).await
    }

    /// A stub whose embeddings have `dim` dimensions.
    pub async fn start_with_dim(dim: usize) -> Self {
        let state = Arc::new(StubState {
            dim,
            ..StubState::default()
        });
        let app = Router::new()
            .route("/v1/embeddings", post(stub_embeddings))
            .route("/v1/chat/completions", post(stub_chat))
            .route("/v1/messages", post(stub_messages))
            .route("/user", axum::routing::get(stub_github_user))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            root_url: format!("http://{addr}"),
            state,
            task,
        }
    }

    pub fn set_link_rules(&self, rules: Vec<LinkRule>) {
        *self.state.link_rules.lock().expect("rules lock") = rules;
    }

    pub fn calls(&self, kind: PromptKind) -> Vec<ChatCall> {
        self.state
            .chats
            .lock()
            .expect("chats lock")
            .iter()
            .filter(|c| c.kind == kind)
            .cloned()
            .collect()
    }

    pub fn count(&self, kind: PromptKind) -> usize {
        self.calls(kind).len()
    }
}

pub const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "are", "was", "has", "into", "its",
];

pub fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3 && !STOPWORDS.contains(t))
        .map(str::to_string)
        .collect()
}

/// Hashed bag of words, L2-normalised, [`EMBEDDING_DIM`] dimensions.
pub fn embed(text: &str) -> Vec<f32> {
    embed_dim(text, EMBEDDING_DIM)
}

/// Hashed bag of words, L2-normalised, `dim` dimensions.
pub fn embed_dim(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0_f32; dim];
    for t in tokens(text) {
        // FNV-1a
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in t.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        v[(h % dim as u64) as usize] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 {
        v[0] = 1.0;
    } else {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

/// GitHub's `GET /user` for the OAuth bootstrap: the access token
/// `gh:<login>` belongs to `<login>`, whose email is `<login>@example.com`.
pub async fn stub_github_user(headers: axum::http::HeaderMap) -> axum::response::Response {
    use axum::response::IntoResponse;
    let login = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer gh:"))
        .map(str::to_string);
    match login {
        Some(login) => axum::Json(json!({
            "id": 4242,
            "login": login,
            "email": format!("{login}@example.com"),
        }))
        .into_response(),
        None => axum::http::StatusCode::UNAUTHORIZED.into_response(),
    }
}

pub async fn stub_embeddings(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .map(|i| i.as_str().unwrap_or_default().to_string())
            .collect(),
        _ => Vec::new(),
    };
    state.embeddings.fetch_add(inputs.len(), Ordering::SeqCst);
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, text)| json!({"object": "embedding", "index": i, "embedding": embed_dim(text, state.dim)}))
        .collect();
    Json(json!({
        "object": "list",
        "data": data,
        "model": body["model"].as_str().unwrap_or("stub-embedding"),
        "usage": {"prompt_tokens": 0, "total_tokens": 0}
    }))
}

pub fn message_text(body: &Value) -> String {
    let mut out = String::new();
    for m in body["messages"].as_array().into_iter().flatten() {
        match &m["content"] {
            Value::String(s) => out.push_str(s),
            Value::Array(parts) => {
                for p in parts {
                    out.push_str(p["text"].as_str().unwrap_or_default());
                }
            }
            _ => {}
        }
        out.push('\n');
    }
    out
}

/// `(id, role, content)` of every `<memory>` block in a linker prompt.
pub fn memory_blocks(prompt: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut rest = prompt;
    while let Some(start) = rest.find("<memory id=\"") {
        rest = &rest[start + "<memory id=\"".len()..];
        let Some(id_end) = rest.find('"') else { break };
        let id = rest[..id_end].to_string();
        let Some(role_start) = rest.find("role=\"") else {
            break;
        };
        let after_role = &rest[role_start + "role=\"".len()..];
        let Some(role_end) = after_role.find('"') else {
            break;
        };
        let role = after_role[..role_end].to_string();
        let Some(body_start) = after_role.find(">\n") else {
            break;
        };
        let body = &after_role[body_start + 2..];
        let Some(body_end) = body.find("\n</memory>") else {
            break;
        };
        out.push((id, role, body[..body_end].to_string()));
        rest = &body[body_end..];
    }
    out
}

pub fn link_answer(state: &StubState, prompt: &str) -> String {
    let blocks = memory_blocks(prompt);
    let Some((_, _, subject)) = blocks.iter().find(|(_, role, _)| role == "subject") else {
        return json!({"links": []}).to_string();
    };
    let rules = state.link_rules.lock().expect("rules lock").clone();
    let links: Vec<Value> = blocks
        .iter()
        .filter(|(_, role, _)| role == "candidate")
        .filter_map(|(id, _, content)| {
            rules
                .iter()
                .find(|r| subject.contains(r.subject) && content.contains(r.target))
                .map(|r| {
                    json!({
                        "target_id": id,
                        "relation": r.relation,
                        "direction": "subject_to_target",
                        "confidence": 0.9,
                        "rationale": format!("stub rule {} -> {}", r.subject, r.target),
                    })
                })
        })
        .collect();
    json!({ "links": links }).to_string()
}

/// The summary repeats the memories' text, so it embeds near them.
pub fn summary_answer(prompt: &str) -> String {
    let items: Vec<&str> = prompt
        .lines()
        .filter_map(|l| {
            let (n, rest) = l.split_once(". ")?;
            n.parse::<usize>().ok().map(|_| rest)
        })
        .collect();
    format!(
        "Summary of {} related memories: {}",
        items.len(),
        items.join(" / ")
    )
}

pub async fn stub_chat(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let prompt = message_text(&body);
    let kind = classify(&prompt);
    let content = stub_text(&state, kind, &prompt);
    state
        .chats
        .lock()
        .expect("chats lock")
        .push(ChatCall { kind, prompt });
    Json(json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion",
        "created": 0,
        "model": body["model"].as_str().unwrap_or("stub-chat"),
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
    }))
}

/// Answer of the benchmark answer prompt: the retrieved memories themselves,
/// so an answer contains the gold answer exactly when retrieval found it.
pub fn bench_answer(prompt: &str) -> String {
    let start = prompt
        .find("Retrieved memories:")
        .map_or(0, |i| i + "Retrieved memories:".len());
    let end = prompt[start..]
        .find("Question:")
        .map_or(prompt.len(), |i| start + i);
    let context = prompt[start..end].trim();
    if context.is_empty() || context.contains("(no memories retrieved)") {
        "I do not know.".to_string()
    } else {
        context.chars().take(4000).collect()
    }
}

/// Judge verdict: `yes` when the model response contains the gold answer
/// (case-insensitive); abstention prompts: `yes` when it says it does not
/// know.
pub fn bench_judge(prompt: &str) -> String {
    let field = |name: &str| -> String {
        prompt
            .split(name)
            .nth(1)
            .and_then(|rest| rest.split("\n\n").next())
            .unwrap_or_default()
            .trim()
            .trim_matches('"')
            .to_lowercase()
    };
    // The response can span paragraphs: it runs to the closing question.
    let response = prompt
        .split("Model Response:")
        .nth(1)
        .and_then(|rest| rest.rsplit_once("\n\n"))
        .map(|(r, _)| r.trim().to_lowercase())
        .unwrap_or_default();
    let verdict = if prompt.contains("unanswerable") {
        response.contains("do not know")
    } else {
        let gold = field("Correct Answer:");
        let gold = if gold.is_empty() {
            field("Rubric:")
        } else {
            gold
        };
        !gold.is_empty() && response.contains(&gold)
    };
    if verdict { "yes" } else { "no" }.to_string()
}

fn stub_text(state: &StubState, kind: PromptKind, prompt: &str) -> String {
    match kind {
        PromptKind::Link => link_answer(state, prompt),
        PromptKind::Summary => summary_answer(prompt),
        PromptKind::Hindsight => "## Hindsight\n\nThe episode failed because the cached \
                                  answer was stale. Re-validate cached answers before reuse."
            .to_string(),
        PromptKind::BenchAnswer => bench_answer(prompt),
        PromptKind::BenchJudge => bench_judge(prompt),
        PromptKind::Other => "{}".to_string(),
    }
}

/// `POST /v1/messages` in the Anthropic wire format. Usage counts are
/// approximated as characters / 4.
pub async fn stub_messages(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.anthropic_calls.fetch_add(1, Ordering::SeqCst);
    let mut prompt = body["system"].as_str().unwrap_or_default().to_string();
    prompt.push('\n');
    prompt.push_str(&message_text(&body));
    let kind = classify(&prompt);
    let text = stub_text(&state, kind, &prompt);
    let output_tokens = text.len() / 4 + 1;
    state.chats.lock().expect("chats lock").push(ChatCall {
        kind,
        prompt: prompt.clone(),
    });
    Json(json!({
        "id": "msg_stub",
        "type": "message",
        "role": "assistant",
        "model": body["model"].as_str().unwrap_or("stub-model"),
        "content": [
            {"type": "thinking", "thinking": "", "signature": "stub"},
            {"type": "text", "text": text}
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": prompt.len() / 4 + 1, "output_tokens": output_tokens}
    }))
}

// ---------------------------------------------------------------------------
// Server process
// ---------------------------------------------------------------------------

/// The policy backend e2e servers run with: `AETERNA_E2E_AUTH_BACKEND`, or
/// the server's default (the shipped Cedar policies).
pub fn e2e_auth_backend() -> String {
    std::env::var("AETERNA_E2E_AUTH_BACKEND").unwrap_or_else(|_| "cedar".to_string())
}

/// A port no other test in this process has been given and nothing holds.
///
/// Asking the kernel for port 0 and closing the socket is a race: the
/// kernel may hand the same port to another test, or to an outgoing
/// connection, before the server binds it ("Address already in use"). So
/// ports come from a process-wide counter over a range below the kernel's
/// ephemeral range (32768 and up on Linux), which outgoing connections and
/// Docker's published ports never use. The start depends on the process id
/// so that test binaries running side by side begin apart.
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    const FIRST: u16 = 12_000;
    const SPAN: u16 = 18_000;
    static NEXT: AtomicU16 = AtomicU16::new(0);
    static START: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    let start = *START.get_or_init(|| (std::process::id() % u32::from(SPAN)) as u16);
    for _ in 0..SPAN {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed) % SPAN;
        let port = FIRST + (start + offset) % SPAN;
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port between {FIRST} and {}", FIRST + SPAN);
}

pub fn read_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(60)..].join("\n")
}

/// Knobs that differ between scenarios.
#[derive(Clone, Default)]
pub struct ServerOpts {
    /// Point Redis at a closed port (Redis "absent").
    pub no_redis: bool,
    pub extra_env: Vec<(String, String)>,
}

pub struct Server {
    pub child: Option<Child>,
    pub base: String,
    /// Prometheus endpoint (`http://127.0.0.1:<metrics-port>/metrics`).
    pub metrics_url: String,
    pub log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Server {
    pub async fn start(
        name: &str,
        dir: &Path,
        backends: &Backends,
        stub: &Stub,
        opts: &ServerOpts,
    ) -> Self {
        let mut server = Self::spawn(name, dir, backends, stub, opts);
        server.wait_ready().await;
        server
    }

    /// Start the process without waiting for it to become ready.
    fn spawn(name: &str, dir: &Path, backends: &Backends, stub: &Stub, opts: &ServerOpts) -> Self {
        let port = free_port();
        let metrics_port = free_port();
        let home = dir.join(format!("{name}-home"));
        std::fs::create_dir_all(&home).expect("server home");
        let log = dir.join(format!("{name}.log"));
        let log_file = File::create(&log).expect("server log");
        let redis_port = if opts.no_redis {
            free_port()
        } else {
            backends.redis_port
        };
        let mut env: Vec<(String, String)> = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", home.display().to_string()),
            ("RUST_LOG", "info".to_string()),
            ("PG_HOST", "127.0.0.1".to_string()),
            ("PG_PORT", backends.pg_port.to_string()),
            ("PG_DATABASE", PG_DB.to_string()),
            ("PG_USERNAME", PG_USER.to_string()),
            ("PG_PASSWORD", PG_PASSWORD.to_string()),
            ("RD_HOST", "127.0.0.1".to_string()),
            ("RD_PORT", redis_port.to_string()),
            ("QD_HOST", "127.0.0.1".to_string()),
            ("QD_PORT", backends.qdrant_http_port.to_string()),
            ("QD_GRPC_PORT", backends.qdrant_grpc_port.to_string()),
            ("AETERNA_LLM_PROVIDER", "openai".to_string()),
            ("OPENAI_API_KEY", "sk-e2e-stub".to_string()),
            ("AETERNA_OPENAI_BASE_URL", stub.base_url.clone()),
            ("AETERNA_OPENAI_MODEL", "stub-chat".to_string()),
            (
                "AETERNA_OPENAI_EMBEDDING_MODEL",
                "text-embedding-3-small".to_string(),
            ),
            ("AETERNA_PLUGIN_AUTH_ENABLED", "true".to_string()),
            ("AETERNA_PLUGIN_AUTH_JWT_SECRET", JWT_SECRET.to_string()),
            (
                "AETERNA_ADMIN_BOOTSTRAP_EMAIL",
                "admin@example.com".to_string(),
            ),
            ("AETERNA_ADMIN_BOOTSTRAP_PROVIDER", "github".to_string()),
            (
                "AETERNA_ADMIN_BOOTSTRAP_PROVIDER_SUBJECT",
                ADMIN_LOGIN.to_string(),
            ),
            // The policy engine: the server's default (the shipped Cedar
            // policies) unless `AETERNA_E2E_AUTH_BACKEND` names another,
            // e.g. `allow-all` (development only, hence the dev flag).
            ("AETERNA_AUTH_BACKEND", e2e_auth_backend()),
            // Dev/CI KMS: base64 of 32 fixed test bytes.
            (
                "AETERNA_LOCAL_KMS_KEY",
                "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=".to_string(),
            ),
            (
                "AETERNA_KNOWLEDGE_REPO_PATH",
                home.join("knowledge").display().to_string(),
            ),
            ("GR_ENABLED", "true".to_string()),
            ("GR_DATABASE_PATH", ":memory:".to_string()),
            ("GR_EVENT_SOURCING_ENABLED", "true".to_string()),
            ("GR_PROJECTOR_POLL_INTERVAL_MS", "200".to_string()),
            ("GR_LINKER_ENABLED", "true".to_string()),
            ("GR_LINKER_POLL_INTERVAL_MS", "200".to_string()),
            ("HOSTNAME", format!("e2e-{name}")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        // The development flag only where the allow-all backend needs it:
        // every other run starts the way production does, without it.
        if e2e_auth_backend() == "allow-all" {
            env.push(("AETERNA_ALLOW_PERMISSIVE_AUTH".into(), "dev".into()));
        }
        env.extend(opts.extra_env.iter().cloned());

        let child = Command::new(env!("CARGO_BIN_EXE_aeterna"))
            .args([
                "serve",
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--metrics-port",
                &metrics_port.to_string(),
            ])
            .current_dir(&home)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(log_file.try_clone().expect("clone log"))
            .stderr(log_file)
            .spawn()
            .expect("spawn aeterna serve");
        Self {
            child: Some(child),
            base: format!("http://127.0.0.1:{port}"),
            metrics_url: format!("http://127.0.0.1:{metrics_port}/metrics"),
            log,
        }
    }

    /// Like [`Self::start`], but a server that exits (or is not ready)
    /// during startup is `Err(<its log tail>)` instead of a panic.
    pub async fn try_start(
        name: &str,
        dir: &Path,
        backends: &Backends,
        stub: &Stub,
        opts: &ServerOpts,
    ) -> Result<Self, String> {
        let mut server = Self::spawn(name, dir, backends, stub, opts);
        server.try_wait_ready().await?;
        Ok(server)
    }

    pub async fn wait_ready(&mut self) {
        if let Err(log) = self.try_wait_ready().await {
            panic!("{log}");
        }
    }

    async fn try_wait_ready(&mut self) -> Result<(), String> {
        let http = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                return Err(format!(
                    "aeterna serve exited during startup ({status}):\n{}",
                    read_tail(&self.log)
                ));
            }
            if let Ok(resp) = http.get(format!("{}/ready", self.base)).send().await
                && resp.status() == StatusCode::OK
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "aeterna serve not ready after 90s:\n{}",
                    read_tail(&self.log)
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

/// Output of one `aeterna` CLI run.
#[derive(Debug)]
pub struct CliRun {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CliRun {
    /// The JSON document the command printed on stdout (`--json`).
    pub fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "CLI printed no JSON ({e}): stdout={} stderr={}",
                self.stdout, self.stderr
            )
        })
    }
}

/// Run the `aeterna` CLI against `server` as `login` (a minted bearer
/// token in `AETERNA_API_TOKEN`), with `home` as its home directory.
pub async fn run_cli(server: &Server, login: &str, home: &Path, args: &[&str]) -> CliRun {
    std::fs::create_dir_all(home).expect("cli home");
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_aeterna"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("AETERNA_SERVER_URL", &server.base)
        .env("AETERNA_API_TOKEN", mint_token(login))
        .current_dir(home);
    let out = cmd.output().await.expect("run aeterna cli");
    CliRun {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

// ---------------------------------------------------------------------------
// API client
// ---------------------------------------------------------------------------

pub fn mint_token(login: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "sub": login,
        "idp_provider": "github",
        "tenant_id": "default",
        "iss": "aeterna",
        "aud": [PluginTokenClaims::AUDIENCE],
        "iat": now,
        "exp": now + 3600,
        "jti": uuid::Uuid::new_v4().to_string(),
        "github_id": 1,
        "email": null,
        "kind": PluginTokenClaims::KIND,
    });
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .expect("encode jwt")
}

#[derive(Clone)]
pub struct Api {
    pub http: reqwest::Client,
    pub base: String,
    pub token: String,
    /// Per tenant, the project `/memory/*` requests act in when they name
    /// none (Project, Team and Org memories need one, design D5). `None`:
    /// requests are sent as written.
    default_projects: Option<Arc<tokio::sync::Mutex<HashMap<String, String>>>>,
}

impl Api {
    pub fn new(server: &Server, login: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: server.base.clone(),
            token: mint_token(login),
            default_projects: Some(Arc::new(tokio::sync::Mutex::new(HashMap::new()))),
        }
    }

    /// A client with a raw bearer `token` (e.g. a service token).
    #[must_use]
    pub fn with_token(server: &Server, token: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: server.base.clone(),
            token: token.to_string(),
            default_projects: None,
        }
    }

    /// Mint a service token for `tenant` (slug or id) with `capabilities`
    /// (`POST /auth/tokens`, platform admin only); returns the token.
    pub async fn mint_service_token(&self, tenant: &str, capabilities: &[&str]) -> String {
        let (status, body) = self
            .send(
                reqwest::Method::POST,
                "/auth/tokens",
                Some("default"),
                Some(json!({
                    "name": format!("svc-{}", uuid::Uuid::new_v4().simple()),
                    "tenantId": tenant,
                    "capabilities": capabilities,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "mint service token: {body}");
        body["token"].as_str().expect("token").to_string()
    }

    /// Send `/memory/*` requests exactly as written, without a default
    /// `projectId`.
    #[must_use]
    pub fn without_default_project(mut self) -> Self {
        self.default_projects = None;
        self
    }

    /// The tenant's default project (`<tenant>-default-project`), created
    /// with its team and org on first use. Looked up by name, so every
    /// replica's `Api` of one tenant agrees on it.
    async fn default_project(&self, tenant: &str) -> Option<String> {
        let cache = self.default_projects.as_ref()?;
        let mut cache = cache.lock().await;
        if let Some(p) = cache.get(tenant) {
            return Some(p.clone());
        }
        let name = format!("{tenant}-default-project");
        let (status, listed) = self
            .send(reqwest::Method::GET, "/project", Some(tenant), None)
            .await;
        if status != StatusCode::OK {
            // A caller who may not list projects (e.g. an unprovisioned
            // identity) sends its request as written, to be refused.
            return None;
        }
        let existing = listed.as_array().and_then(|units| {
            units
                .iter()
                .find(|u| u["name"] == name.as_str())
                .and_then(|u| u["id"].as_str())
                .map(str::to_string)
        });
        let project = match existing {
            Some(p) => p,
            None => {
                let mut parent = None;
                for (path, unit, parent_key) in [
                    ("/org", format!("{tenant}-default-org"), None),
                    ("/team", format!("{tenant}-default-team"), Some("orgId")),
                    ("/project", name.clone(), Some("teamId")),
                ] {
                    let mut body = json!({"name": unit});
                    if let (Some(key), Some(id)) = (parent_key, &parent) {
                        body[key] = json!(id);
                    }
                    let (status, resp) = self
                        .send(reqwest::Method::POST, path, Some(tenant), Some(body))
                        .await;
                    assert_eq!(status, StatusCode::CREATED, "create {path}: {resp}");
                    parent = resp["id"].as_str().map(str::to_string);
                }
                parent.expect("project id")
            }
        };
        cache.insert(tenant.to_string(), project.clone());
        Some(project)
    }

    /// Like [`Self::send`], but a `/memory/*` request that names no
    /// `projectId` acts in the tenant's default project (unless
    /// [`Self::without_default_project`]).
    pub async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        tenant: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let scoped = path.starts_with("/memory/") && !path.starts_with("/memory/link-status");
        let project = match tenant {
            Some(t) if scoped => self.default_project(t).await,
            _ => None,
        };
        let Some(project) = project else {
            return self.send(method, path, tenant, body).await;
        };
        if path.ends_with("/uncompact") && !path.contains('?') {
            let path = format!("{path}?projectId={project}");
            return self.send(method, &path, tenant, body).await;
        }
        let body = body.map(|mut b| {
            if let Some(obj) = b.as_object_mut() {
                obj.entry("projectId").or_insert_with(|| json!(project));
            }
            b
        });
        self.send(method, path, tenant, body).await
    }

    /// One request, sent as written.
    pub async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        tenant: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(t) = tenant {
            req = req.header("X-Tenant-ID", t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.expect("http request");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    /// One request, sent as written, with extra `headers`.
    pub async fn send_with_headers(
        &self,
        method: reqwest::Method,
        path: &str,
        tenant: Option<&str>,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(t) = tenant {
            req = req.header("X-Tenant-ID", t);
        }
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.expect("http request");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    /// One request with a raw `body` of `content_type`.
    pub async fn send_bytes(
        &self,
        method: reqwest::Method,
        path: &str,
        tenant: Option<&str>,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.token)
            .header("Content-Type", content_type)
            .body(body);
        if let Some(t) = tenant {
            req = req.header("X-Tenant-ID", t);
        }
        let resp = req.send().await.expect("http request");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    /// `GET` `path` and return the raw body.
    pub async fn get_bytes(&self, path: &str, tenant: Option<&str>) -> (StatusCode, Vec<u8>) {
        let mut req = self
            .http
            .get(format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(t) = tenant {
            req = req.header("X-Tenant-ID", t);
        }
        let resp = req.send().await.expect("http request");
        let status = resp.status();
        (
            status,
            resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
        )
    }

    pub async fn post(&self, path: &str, tenant: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.call(reqwest::Method::POST, path, tenant, Some(body))
            .await
    }

    /// Create a tenant; returns its id.
    pub async fn create_tenant(&self, slug: &str) -> String {
        let (status, body) = self
            // The platform admin acts from the bootstrap tenant; creating a
            // tenant without any X-Tenant-ID is answered with `select_tenant`.
            .post("/admin/tenants", Some("default"), json!({"slug": slug, "name": slug}))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create tenant {slug}: {body}");
        body["tenant"]["id"]
            .as_str()
            .expect("tenant id")
            .to_string()
    }

    pub async fn add(&self, tenant: &str, layer: &str, content: &str) -> String {
        let (status, body) = self
            .post(
                "/memory/add",
                Some(tenant),
                json!({"content": content, "layer": layer}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "memory add: {body}");
        body["memoryId"].as_str().expect("memoryId").to_string()
    }

    pub async fn search(&self, tenant: &str, body: Value) -> Vec<Value> {
        let (status, resp) = self.post("/memory/search", Some(tenant), body).await;
        assert_eq!(status, StatusCode::OK, "memory search: {resp}");
        resp["items"].as_array().cloned().unwrap_or_default()
    }

    /// Create an organizational unit (`/org`, `/team` or `/project`) in
    /// `tenant`; returns its id.
    pub async fn create_unit(&self, tenant: &str, path: &str, body: Value) -> String {
        let (status, resp) = self.post(path, Some(tenant), body).await;
        assert_eq!(status, StatusCode::CREATED, "create {path}: {resp}");
        resp["id"].as_str().expect("unit id").to_string()
    }

    /// Create an org, a team in it and `n` projects in that team; returns
    /// `(org_id, team_id, project_ids)`.
    pub async fn create_hierarchy(&self, tenant: &str, n: usize) -> (String, String, Vec<String>) {
        let org = self
            .create_unit(tenant, "/org", json!({"name": format!("{tenant}-org")}))
            .await;
        let team = self
            .create_unit(
                tenant,
                "/team",
                json!({"name": format!("{tenant}-team"), "orgId": org}),
            )
            .await;
        let mut projects = Vec::new();
        for i in 0..n {
            projects.push(
                self.create_unit(
                    tenant,
                    "/project",
                    json!({"name": format!("{tenant}-project-{i}"), "teamId": team}),
                )
                .await,
            );
        }
        (org, team, projects)
    }

    /// Make `user_id` a `developer` of `project` in `tenant`.
    pub async fn add_project_member(&self, tenant: &str, project: &str, user_id: &str) {
        let (status, body) = self
            .post(
                &format!("/project/{project}/members"),
                Some(tenant),
                json!({"userId": user_id, "role": "developer"}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "add project member: {body}");
    }

    /// `POST /mcp/message` `tools/call` of `tool` with `tenant_context` and
    /// `arguments`; returns the JSON-RPC response.
    pub async fn mcp_call(&self, tool: &str, tenant_context: Value, arguments: Value) -> Value {
        let resp = self
            .http
            .post(format!("{}/mcp/message", self.base))
            .bearer_auth(&self.token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "tenantContext": tenant_context,
                    "arguments": arguments,
                }
            }))
            .send()
            .await
            .expect("mcp request");
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    pub async fn feedback(&self, tenant: &str, id: &str, layer: &str, kind: &str, score: f32) {
        let (status, body) = self
            .post(
                "/memory/feedback",
                Some(tenant),
                json!({"memoryId": id, "layer": layer, "rewardType": kind, "score": score}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "memory feedback: {body}");
    }
}

pub fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|i| i["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

pub fn find<'a>(items: &'a [Value], id: &str) -> Option<&'a Value> {
    items.iter().find(|i| i["id"].as_str() == Some(id))
}

/// Poll `check` until it returns `Some`, or panic after `timeout`.
pub async fn eventually<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = check().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Provision a GitHub identity `login` as an Aeterna user (the IdP-sync
/// service does this in production; the public API has no such route).
/// Returns the user id. The user belongs to no tenant until a role is
/// granted.
pub async fn provision_user(pool: &PgPool, login: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO users (email, name, idp_provider, idp_subject, status, created_at, updated_at)
         VALUES ($1, $2, 'github', $2, 'active', NOW(), NOW())
         RETURNING id::text",
    )
    .bind(format!("{login}@example.com"))
    .bind(login)
    .fetch_one(pool)
    .await
    .expect("provision user")
}

/// Link-job status counts for a tenant.
pub async fn job_counts(pool: &PgPool, tenant_id: &str) -> HashMap<String, i64> {
    sqlx::query(
        "SELECT status, COUNT(*) AS n FROM graph_link_jobs WHERE tenant_id = $1 GROUP BY status",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .expect("job counts")
    .into_iter()
    .map(|r| (r.get::<String, _>("status"), r.get::<i64, _>("n")))
    .collect()
}

/// Wait until `expected` jobs exist for the tenant and none is pending or
/// leased.
pub async fn wait_jobs_settled(
    pool: &PgPool,
    tenant_id: &str,
    expected: i64,
) -> HashMap<String, i64> {
    eventually("link jobs to settle", Duration::from_mins(1), || async {
        let c = job_counts(pool, tenant_id).await;
        let total: i64 = c.values().sum();
        let open = c.get("pending").copied().unwrap_or(0) + c.get("leased").copied().unwrap_or(0);
        (total >= expected && open == 0).then_some(c)
    })
    .await
}

/// Graph events (kind, payload) for a tenant, in log order.
pub async fn graph_events(pool: &PgPool, tenant_id: &str) -> Vec<(String, Value)> {
    sqlx::query("SELECT kind, payload FROM graph_events WHERE tenant_id = $1 ORDER BY seq")
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .expect("graph events")
        .into_iter()
        .map(|r| (r.get::<String, _>("kind"), r.get::<Value, _>("payload")))
        .collect()
}

/// Per-test scratch directory (kept for the logs).
pub fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e_product")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test dir");
    dir
}

/// Containers, stub and migrated schema for one test.
pub struct Env {
    pub backends: Option<Backends>,
    pub stub: Stub,
    pub dir: PathBuf,
    pub pool: PgPool,
}

impl Env {
    pub async fn new(name: &str) -> Self {
        Self::new_with_dim(name, EMBEDDING_DIM).await
    }

    /// Like [`Env::new`] with a stub embedding `dim` dimensions.
    pub async fn new_with_dim(name: &str, dim: usize) -> Self {
        let dir = test_dir(name);
        let backends = Backends::start().await;
        backends.migrate(&dir);
        let pool = backends.pool().await;
        let stub = Stub::start_with_dim(dim).await;
        Self {
            backends: Some(backends),
            stub,
            dir,
            pool,
        }
    }

    pub fn backends(&self) -> &Backends {
        self.backends.as_ref().expect("backends")
    }

    pub async fn server(&self, name: &str, opts: &ServerOpts) -> Server {
        Server::start(name, &self.dir, self.backends(), &self.stub, opts).await
    }

    /// Like [`Self::server`]; a server that does not start is `Err(log)`.
    pub async fn try_server(&self, name: &str, opts: &ServerOpts) -> Result<Server, String> {
        Server::try_start(name, &self.dir, self.backends(), &self.stub, opts).await
    }

    pub async fn teardown(mut self) {
        self.pool.close().await;
        if let Some(b) = self.backends.take() {
            b.remove().await;
        }
    }
}

// ---------------------------------------------------------------------------
// Object storage (backup archives)
// ---------------------------------------------------------------------------

pub const S3_BUCKET: &str = "aeterna-backups";
pub const S3_ACCESS_KEY: &str = "e2eaccess";
pub const S3_SECRET_KEY: &str = "e2esecret123";

/// An S3-compatible store (MinIO) with the bucket [`S3_BUCKET`].
pub struct ObjectStore {
    pub container: ContainerAsync<GenericImage>,
    pub endpoint: String,
}

impl ObjectStore {
    pub async fn start() -> Self {
        let container = GenericImage::new("bitnamilegacy/minio", "2025.7.23")
            .with_exposed_port(ContainerPort::Tcp(9000))
            .with_wait_for(WaitFor::message_on_either_std("API:"))
            .with_env_var("MINIO_ROOT_USER", S3_ACCESS_KEY)
            .with_env_var("MINIO_ROOT_PASSWORD", S3_SECRET_KEY)
            .with_env_var("MINIO_DEFAULT_BUCKETS", S3_BUCKET)
            .with_startup_timeout(Duration::from_secs(90))
            .start()
            .await
            .expect("start minio container");
        let port = container
            .get_host_port_ipv4(9000)
            .await
            .expect("minio port");
        Self {
            container,
            endpoint: format!("http://127.0.0.1:{port}"),
        }
    }

    /// Server environment that makes this store the platform's backup
    /// destination.
    pub fn server_env(&self) -> Vec<(String, String)> {
        [
            ("AETERNA_BACKUP_S3_BUCKET", S3_BUCKET),
            ("AETERNA_BACKUP_S3_ENDPOINT", self.endpoint.as_str()),
            ("AETERNA_BACKUP_S3_REGION", "us-east-1"),
            ("AWS_ACCESS_KEY_ID", S3_ACCESS_KEY),
            ("AWS_SECRET_ACCESS_KEY", S3_SECRET_KEY),
            ("AWS_REGION", "us-east-1"),
            // The replicas' shared key for signing export manifests.
            ("AETERNA_BACKUP_SIGNING_KEY", "e2e-backup-signing-key"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    pub async fn remove(self) {
        let _ = self.container.rm().await;
    }
}
