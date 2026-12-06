//! End-to-end product tests.
//!
//! Every test drives the real `aeterna serve` binary over HTTP against real
//! Postgres 16, Redis 7 and Qdrant 1.12 containers. The only stubbed
//! dependency is the OpenAI-compatible embedding and chat API, served by an
//! in-process axum app ([`Stub`]):
//!
//! * `POST /v1/embeddings` returns a deterministic hashed bag-of-words vector
//!   (1536 dimensions, L2-normalised), so texts that share words are near
//!   each other and texts that share none are orthogonal.
//! * `POST /v1/chat/completions` recognises the prompt type (graph linker,
//!   compaction summary, hindsight note) and answers with canned output in
//!   the shape the product parses. Every call is recorded so tests can
//!   assert on call counts.
//!
//! Each test owns its containers and server processes and removes them on
//! drop, also when an assertion fails.
//!
//! Run (one test binary, sequentially):
//!
//! ```text
//! # scenarios s1..s6 (expected to pass)
//! cargo test -p aeterna --test e2e_product -- --ignored --test-threads=1 --skip gap_
//! # known product gaps (expected to fail until fixed; see each #[ignore] reason)
//! cargo test -p aeterna --test e2e_product -- --ignored --test-threads=1 gap_
//! ```
//!
//! Server logs are kept under `target/tmp/e2e_product/<test>/`.

use std::collections::{BTreeSet, HashMap};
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

const JWT_SECRET: &str = "e2e-only-signing-secret-0123456789abcdef";
const ADMIN_LOGIN: &str = "e2e-admin";
const EMBEDDING_DIM: usize = 1536;
const PG_DB: &str = "testdb";
const PG_USER: &str = "aeterna";
const PG_PASSWORD: &str = "testpass";

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

/// Postgres, Redis and Qdrant containers owned by one test.
struct Backends {
    pg: ContainerAsync<Postgres>,
    redis: ContainerAsync<Redis>,
    qdrant: ContainerAsync<GenericImage>,
    pg_port: u16,
    redis_port: u16,
    qdrant_http_port: u16,
    qdrant_grpc_port: u16,
}

impl Backends {
    async fn start() -> Self {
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

    fn database_url(&self) -> String {
        format!(
            "postgres://{PG_USER}:{PG_PASSWORD}@127.0.0.1:{}/{PG_DB}",
            self.pg_port
        )
    }

    async fn pool(&self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&self.database_url())
            .await
            .expect("connect inspection pool")
    }

    /// Apply the schema the way a deployment does: `aeterna admin migrate up`
    /// (the Helm post-install job), using the same binary.
    fn migrate(&self, log_dir: &Path) {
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

    async fn remove(self) {
        let _ = self.pg.rm().await;
        let _ = self.redis.rm().await;
        let _ = self.qdrant.rm().await;
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible stub
// ---------------------------------------------------------------------------

/// Which product component a chat prompt came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PromptKind {
    Link,
    Summary,
    Hindsight,
    Other,
}

fn classify(prompt: &str) -> PromptKind {
    if prompt.contains("You are a memory-linking component") {
        PromptKind::Link
    } else if prompt.contains("Compress the following related memories") {
        PromptKind::Summary
    } else if prompt.contains("You are a hindsight learning assistant") {
        PromptKind::Hindsight
    } else {
        PromptKind::Other
    }
}

/// Link every candidate whose content contains `target` to a subject whose
/// content contains `subject`, with `relation` (first matching rule wins).
#[derive(Debug, Clone)]
struct LinkRule {
    subject: &'static str,
    target: &'static str,
    relation: &'static str,
}

#[derive(Debug, Clone)]
struct ChatCall {
    kind: PromptKind,
    prompt: String,
}

#[derive(Default)]
struct StubState {
    chats: Mutex<Vec<ChatCall>>,
    embeddings: AtomicUsize,
    link_rules: Mutex<Vec<LinkRule>>,
}

struct Stub {
    base_url: String,
    state: Arc<StubState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Stub {
    async fn start() -> Self {
        let state = Arc::new(StubState::default());
        let app = Router::new()
            .route("/v1/embeddings", post(stub_embeddings))
            .route("/v1/chat/completions", post(stub_chat))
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
            state,
            task,
        }
    }

    fn set_link_rules(&self, rules: Vec<LinkRule>) {
        *self.state.link_rules.lock().expect("rules lock") = rules;
    }

    fn calls(&self, kind: PromptKind) -> Vec<ChatCall> {
        self.state
            .chats
            .lock()
            .expect("chats lock")
            .iter()
            .filter(|c| c.kind == kind)
            .cloned()
            .collect()
    }

    fn count(&self, kind: PromptKind) -> usize {
        self.calls(kind).len()
    }
}

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "are", "was", "has", "into", "its",
];

fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3 && !STOPWORDS.contains(t))
        .map(str::to_string)
        .collect()
}

/// Hashed bag of words, L2-normalised.
fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0.0_f32; EMBEDDING_DIM];
    for t in tokens(text) {
        // FNV-1a
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in t.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        v[(h % EMBEDDING_DIM as u64) as usize] += 1.0;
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

async fn stub_embeddings(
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
        .map(|(i, text)| json!({"object": "embedding", "index": i, "embedding": embed(text)}))
        .collect();
    Json(json!({
        "object": "list",
        "data": data,
        "model": body["model"].as_str().unwrap_or("stub-embedding"),
        "usage": {"prompt_tokens": 0, "total_tokens": 0}
    }))
}

fn message_text(body: &Value) -> String {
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
fn memory_blocks(prompt: &str) -> Vec<(String, String, String)> {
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

fn link_answer(state: &StubState, prompt: &str) -> String {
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
fn summary_answer(prompt: &str) -> String {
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

async fn stub_chat(State(state): State<Arc<StubState>>, Json(body): Json<Value>) -> Json<Value> {
    let prompt = message_text(&body);
    let kind = classify(&prompt);
    let content = match kind {
        PromptKind::Link => link_answer(&state, &prompt),
        PromptKind::Summary => summary_answer(&prompt),
        PromptKind::Hindsight => "## Hindsight\n\nThe episode failed because the cached \
                                  answer was stale. Re-validate cached answers before reuse."
            .to_string(),
        PromptKind::Other => "{}".to_string(),
    };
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

// ---------------------------------------------------------------------------
// Server process
// ---------------------------------------------------------------------------

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .expect("free port")
}

fn read_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(60)..].join("\n")
}

/// Knobs that differ between scenarios.
#[derive(Clone, Default)]
struct ServerOpts {
    /// Point Redis at a closed port (Redis "absent").
    no_redis: bool,
    extra_env: Vec<(String, String)>,
}

struct Server {
    child: Option<Child>,
    base: String,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Server {
    async fn start(
        name: &str,
        dir: &Path,
        backends: &Backends,
        stub: &Stub,
        opts: &ServerOpts,
    ) -> Self {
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
            ("AETERNA_ALLOW_PERMISSIVE_AUTH", "dev".to_string()),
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
        let mut server = Self {
            child: Some(child),
            base: format!("http://127.0.0.1:{port}"),
            log,
        };
        server.wait_ready().await;
        server
    }

    async fn wait_ready(&mut self) {
        let http = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                panic!(
                    "aeterna serve exited during startup ({status}):\n{}",
                    read_tail(&self.log)
                );
            }
            if let Ok(resp) = http.get(format!("{}/ready", self.base)).send().await
                && resp.status() == StatusCode::OK
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "aeterna serve not ready after 90s:\n{}",
                read_tail(&self.log)
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// API client
// ---------------------------------------------------------------------------

fn mint_token(login: &str) -> String {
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
struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Api {
    fn new(server: &Server, login: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: server.base.clone(),
            token: mint_token(login),
        }
    }

    async fn call(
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

    async fn post(&self, path: &str, tenant: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.call(reqwest::Method::POST, path, tenant, Some(body))
            .await
    }

    /// Create a tenant; returns its id.
    async fn create_tenant(&self, slug: &str) -> String {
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

    async fn add(&self, tenant: &str, layer: &str, content: &str) -> String {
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

    async fn search(&self, tenant: &str, body: Value) -> Vec<Value> {
        let (status, resp) = self.post("/memory/search", Some(tenant), body).await;
        assert_eq!(status, StatusCode::OK, "memory search: {resp}");
        resp["items"].as_array().cloned().unwrap_or_default()
    }

    async fn feedback(&self, tenant: &str, id: &str, layer: &str, kind: &str, score: f32) {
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

fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|i| i["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn find<'a>(items: &'a [Value], id: &str) -> Option<&'a Value> {
    items.iter().find(|i| i["id"].as_str() == Some(id))
}

/// Poll `check` until it returns `Some`, or panic after `timeout`.
async fn eventually<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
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

/// Link-job status counts for a tenant.
async fn job_counts(pool: &PgPool, tenant_id: &str) -> HashMap<String, i64> {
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
async fn wait_jobs_settled(pool: &PgPool, tenant_id: &str, expected: i64) -> HashMap<String, i64> {
    eventually("link jobs to settle", Duration::from_secs(60), || async {
        let c = job_counts(pool, tenant_id).await;
        let total: i64 = c.values().sum();
        let open = c.get("pending").copied().unwrap_or(0) + c.get("leased").copied().unwrap_or(0);
        (total >= expected && open == 0).then_some(c)
    })
    .await
}

/// Graph events (kind, payload) for a tenant, in log order.
async fn graph_events(pool: &PgPool, tenant_id: &str) -> Vec<(String, Value)> {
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
fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e_product")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test dir");
    dir
}

/// Containers, stub and migrated schema for one test.
struct Env {
    backends: Option<Backends>,
    stub: Stub,
    dir: PathBuf,
    pool: PgPool,
}

impl Env {
    async fn new(name: &str) -> Self {
        let dir = test_dir(name);
        let backends = Backends::start().await;
        backends.migrate(&dir);
        let pool = backends.pool().await;
        let stub = Stub::start().await;
        Self {
            backends: Some(backends),
            stub,
            dir,
            pool,
        }
    }

    fn backends(&self) -> &Backends {
        self.backends.as_ref().expect("backends")
    }

    async fn server(&self, name: &str, opts: &ServerOpts) -> Server {
        Server::start(name, &self.dir, self.backends(), &self.stub, opts).await
    }

    async fn teardown(mut self) {
        self.pool.close().await;
        if let Some(b) = self.backends.take() {
            b.remove().await;
        }
    }
}

// Texts for the graph scenarios. The query shares four words with
// `ANCHOR`, one word with each distractor and none with `LINKED`; `LINKED`
// shares five words with `ANCHOR` (cosine 0.59, above the linker's 0.55
// similarity floor) and contains the `postgres` rule word.
const QUERY: &str = "kubernetes deploy pipeline rollout";
const ANCHOR: &str = "kubernetes deploy pipeline rollout payments ledger service helm charts";
const LINKED: &str = "payments ledger service helm charts pin postgres operator version";
const SUPERSEDER: &str =
    "operator upgrade replaces pinned operator version payments ledger helm charts";
const DISTRACTORS: [&str; 4] = [
    "rollout office coffee machine schedule",
    "rollout marketing newsletter template draft",
    "rollout cafeteria menu winter season",
    "rollout parking garage access badges",
];

fn graph_rules() -> Vec<LinkRule> {
    vec![
        LinkRule {
            subject: "postgres",
            target: "kubernetes",
            relation: "relates_to",
        },
        LinkRule {
            subject: "replaces",
            target: "postgres",
            relation: "supersedes",
        },
    ]
}

fn graph_search(mode: &str, as_of: Option<&str>) -> Value {
    let mut body = json!({"query": QUERY, "limit": 4, "graphMode": mode});
    if let Some(t) = as_of {
        body["asOf"] = json!(t);
    }
    body
}

/// Adds the anchor, the distractors and the linked memory; returns
/// `(anchor_id, linked_id, memory_count)`.
async fn seed_graph_memories(api: &Api, tenant: &str) -> (String, String, i64) {
    let anchor = api.add(tenant, "project", ANCHOR).await;
    for d in DISTRACTORS {
        api.add(tenant, "project", d).await;
    }
    let linked = api.add(tenant, "project", LINKED).await;
    (anchor, linked, 2 + DISTRACTORS.len() as i64)
}

// ---------------------------------------------------------------------------
// Scenario 1: memory round trip
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s1_memory_round_trip_survives_restart() {
    let env = Env::new("s1_round_trip").await;
    let opts = ServerOpts::default();
    let mut server = env.server("server", &opts).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;

    let texts = [
        "the billing service retries failed card payments three times",
        "office plants are watered every monday morning",
        "quarterly planning offsite happens in the mountains",
        "the search cluster rebuilds its index nightly",
    ];
    let mut added = Vec::new();
    for t in texts {
        added.push(admin.add("tenant-a", "project", t).await);
    }
    let query = json!({"query": "how many times are failed card payments retried", "limit": 3});
    let items = admin.search("tenant-a", query.clone()).await;
    assert!(!items.is_empty(), "search returned nothing");
    assert_eq!(
        items[0]["id"].as_str(),
        Some(added[0].as_str()),
        "{items:#?}"
    );
    assert_eq!(items[0]["content"].as_str(), Some(texts[0]));

    // The vectors are in Qdrant, not in the process: a fresh process finds them.
    server.stop();
    let server = env.server("server-restarted", &opts).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let items = admin.search("tenant-a", query).await;
    assert_eq!(
        items.first().and_then(|i| i["id"].as_str()),
        Some(added[0].as_str()),
        "after restart: {items:#?}"
    );
    let http = reqwest::Client::new();
    let count: Value = http
        .post(format!(
            "http://127.0.0.1:{}/collections/memory_embeddings_project/points/count",
            env.backends().qdrant_http_port
        ))
        .json(&json!({"exact": true}))
        .send()
        .await
        .expect("qdrant count")
        .json()
        .await
        .expect("qdrant json");
    assert_eq!(
        count["result"]["count"].as_u64(),
        Some(texts.len() as u64),
        "{count}"
    );

    drop(server);
    env.teardown().await;
}

// ---------------------------------------------------------------------------
// Scenario 2: tenant isolation
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s2_tenant_isolation() {
    let env = Env::new("s2_isolation").await;
    env.stub.set_link_rules(graph_rules());
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let ta = admin.create_tenant("tenant-a").await;
    let tb = admin.create_tenant("tenant-b").await;

    // Same content in both tenants: identical vectors, identical prompts.
    let (a_anchor, a_linked, n) = seed_graph_memories(&admin, "tenant-a").await;
    let (b_anchor, b_linked, _) = seed_graph_memories(&admin, "tenant-b").await;
    wait_jobs_settled(&env.pool, &ta, n).await;
    wait_jobs_settled(&env.pool, &tb, n).await;

    let a_ids: BTreeSet<String> = ids(&admin
        .search("tenant-a", json!({"query": QUERY, "limit": 20}))
        .await)
    .into_iter()
    .collect();
    let b_ids: BTreeSet<String> = ids(&admin
        .search("tenant-b", json!({"query": QUERY, "limit": 20}))
        .await)
    .into_iter()
    .collect();
    assert!(
        a_ids.contains(&a_anchor) && !a_ids.contains(&b_anchor),
        "{a_ids:?}"
    );
    assert!(
        b_ids.contains(&b_anchor) && !b_ids.contains(&a_anchor),
        "{b_ids:?}"
    );
    assert!(a_ids.is_disjoint(&b_ids), "tenant results overlap");

    // Graph-aware search stays inside the tenant.
    for mode in ["ppr", "fixed_depth", "anchor_intersection"] {
        let items = admin.search("tenant-b", graph_search(mode, None)).await;
        let got: BTreeSet<String> = ids(&items).into_iter().collect();
        assert!(
            got.is_disjoint(&a_ids),
            "{mode}: tenant-b saw tenant-a: {got:?}"
        );
    }
    // Graph events carry only the tenant's own memory ids.
    for (_, payload) in graph_events(&env.pool, &tb).await {
        let text = payload.to_string();
        assert!(
            !text.contains(&a_anchor) && !text.contains(&a_linked),
            "{text}"
        );
    }
    assert!(
        !graph_events(&env.pool, &ta).await.is_empty(),
        "tenant-a has no edges"
    );
    assert!(
        !graph_events(&env.pool, &tb).await.is_empty(),
        "tenant-b has no edges"
    );

    // tenant-b addresses tenant-a's ids: nothing of tenant-a changes.
    let (status, body) = admin
        .post(
            "/memory/feedback",
            Some("tenant-b"),
            json!({
                "memoryId": a_anchor, "layer": "project", "rewardType": "irrelevant", "score": -1.0
            }),
        )
        .await;
    assert_ne!(
        status,
        StatusCode::OK,
        "feedback on a foreign id succeeded: {body}"
    );
    let (status, body) = admin
        .post(
            &format!("/memory/{a_anchor}/uncompact"),
            Some("tenant-b"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = admin
        .call(
            reqwest::Method::DELETE,
            &format!("/memory/{a_linked}"),
            Some("tenant-b"),
            Some(json!({"layer": "project"})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "tenant-b DELETE of a tenant-a id: {body}"
    );
    let a_after = admin
        .search("tenant-a", json!({"query": QUERY, "limit": 20}))
        .await;
    let anchor_after = find(&a_after, &a_anchor).expect("tenant-a anchor still visible");
    assert!(
        find(&a_after, &a_linked).is_some() || {
            // the linked memory shares no query word; look it up by its own text
            let items = admin
                .search("tenant-a", json!({"query": LINKED, "limit": 3}))
                .await;
            find(&items, &a_linked).is_some()
        },
        "tenant-b deleted tenant-a's memory"
    );
    assert!(
        anchor_after["importanceScore"].is_null()
            || anchor_after["importanceScore"].as_f64() != Some(0.0),
        "tenant-b's feedback changed tenant-a's importance: {anchor_after}"
    );
    // tenant-b's own linked memory is still there too.
    let items = admin
        .search("tenant-b", json!({"query": LINKED, "limit": 3}))
        .await;
    assert!(find(&items, &b_linked).is_some());

    // An identity that is not provisioned is rejected outright.
    let stranger = Api::new(&server, "not-provisioned");
    let (status, _) = stranger
        .post("/memory/search", Some("tenant-a"), json!({"query": QUERY}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    drop(server);
    env.teardown().await;
}

// ---------------------------------------------------------------------------
// Scenario 3: automatic linking and graph-aware recall
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s3_linker_links_and_graph_search_recalls() {
    let env = Env::new("s3_linking").await;
    env.stub.set_link_rules(graph_rules());
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let ta = admin.create_tenant("tenant-a").await;

    let (anchor, linked, n) = seed_graph_memories(&admin, "tenant-a").await;
    let counts = wait_jobs_settled(&env.pool, &ta, n).await;
    eprintln!("job statuses: {counts:?}");
    assert_eq!(counts.get("dead"), None, "dead link jobs: {counts:?}");
    assert!(
        env.stub.count(PromptKind::Link) >= 1,
        "linker never called the LLM"
    );
    let edges: Vec<Value> = graph_events(&env.pool, &ta)
        .await
        .into_iter()
        .filter(|(k, _)| k.contains("edge"))
        .map(|(_, p)| p)
        .collect();
    assert!(
        edges.iter().any(|e| {
            let t = e.to_string();
            t.contains(&anchor) && t.contains(&linked)
        }),
        "no anchor-linked edge in the event log: {edges:#?}"
    );

    let plain = admin.search("tenant-a", graph_search("off", None)).await;
    assert!(
        find(&plain, &anchor).is_some(),
        "anchor not in plain results"
    );
    assert!(
        find(&plain, &linked).is_none(),
        "linked memory already in plain top results: {:?}",
        ids(&plain)
    );

    let graph = eventually(
        "graph search to surface the linked memory",
        Duration::from_secs(20),
        || {
            let admin = admin.clone();
            let linked = linked.clone();
            async move {
                let items = admin.search("tenant-a", graph_search("ppr", None)).await;
                find(&items, &linked).is_some().then_some(items)
            }
        },
    )
    .await;
    let hit = find(&graph, &linked).expect("linked hit");
    assert_eq!(hit["metadata"]["graph"]["viaGraph"], json!(true), "{hit}");
    assert!(
        graph.iter().all(|i| i["metadata"]["graph"].is_object()),
        "metadata.graph missing: {graph:#?}"
    );
    assert_eq!(hit["metadata"]["graph"]["fallback"], Value::Null, "{hit}");

    drop(server);
    env.teardown().await;
}

/// Scenario 3 with the configured default graph mode (`graphMode` omitted,
/// i.e. `anchor_intersection`) instead of `ppr`: does the default mode bring
/// back the linked memory that vector-only search misses?
///
/// Observed answer: no. The linked memory is reached from one anchor only;
/// with more than one vector anchor (here four: the anchor and three
/// distractors) design D19 makes a node reached by a single anchor
/// ineligible, so its graph score is 0 and the default result equals the
/// vector top-k. Which mode is the default is a product decision; this test
/// documents the behaviour and is not forced green.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant); product decision pending: the default mode anchor_intersection only surfaces nodes reached by two or more vector anchors, so a memory linked to a single anchor is not recalled (ppr recalls it)"]
async fn gap_default_graph_mode_recalls_the_linked_memory() {
    let env = Env::new("s3_default_mode").await;
    env.stub.set_link_rules(graph_rules());
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let ta = admin.create_tenant("tenant-a").await;

    let (anchor, linked, n) = seed_graph_memories(&admin, "tenant-a").await;
    wait_jobs_settled(&env.pool, &ta, n).await;
    let plain = admin.search("tenant-a", graph_search("off", None)).await;
    assert!(find(&plain, &linked).is_none(), "{:?}", ids(&plain));
    // ppr finds it (scenario 3); wait for that so the projector has caught up
    // before the default mode is judged.
    eventually(
        "ppr to surface the linked memory",
        Duration::from_secs(20),
        || {
            let admin = admin.clone();
            let linked = linked.clone();
            async move {
                let items = admin.search("tenant-a", graph_search("ppr", None)).await;
                find(&items, &linked).is_some().then_some(())
            }
        },
    )
    .await;

    let summary = |items: &[Value]| -> Vec<String> {
        items
            .iter()
            .map(|i| {
                format!(
                    "{} {} graph={}",
                    if i["id"] == json!(anchor) {
                        "ANCHOR"
                    } else if i["id"] == json!(linked) {
                        "LINKED"
                    } else {
                        "other"
                    },
                    i["content"].as_str().unwrap_or(""),
                    i["metadata"]["graph"]
                )
            })
            .collect()
    };
    let omitted = admin
        .search("tenant-a", json!({"query": QUERY, "limit": 4}))
        .await;
    let explicit = admin
        .search("tenant-a", graph_search("anchor_intersection", None))
        .await;
    eprintln!("default (omitted): {:#?}", summary(&omitted));
    eprintln!("anchor_intersection: {:#?}", summary(&explicit));
    drop(server);
    env.teardown().await;
    for (name, items) in [("omitted", &omitted), ("anchor_intersection", &explicit)] {
        assert!(
            find(items, &linked).is_some(),
            "{name}: the default graph mode does not recall the linked memory: {:#?}",
            summary(items)
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 4: time travel
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s4_superseded_edge_time_travel() {
    let env = Env::new("s4_time_travel").await;
    env.stub.set_link_rules(graph_rules());
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let ta = admin.create_tenant("tenant-a").await;

    let (_anchor, linked, n) = seed_graph_memories(&admin, "tenant-a").await;
    wait_jobs_settled(&env.pool, &ta, n).await;
    // Valid time has second resolution: leave a clear gap on both sides.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = chrono::Utc::now();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let superseder = admin.add("tenant-a", "project", SUPERSEDER).await;
    wait_jobs_settled(&env.pool, &ta, n + 1).await;
    let after = chrono::Utc::now() + chrono::Duration::seconds(1);
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let events = graph_events(&env.pool, &ta).await;
    let text: Vec<String> = events.iter().map(|(k, p)| format!("{k} {p}")).collect();
    assert!(
        text.iter()
            .any(|t| t.contains(&superseder) && t.contains("supersedes")),
        "no supersedes edge: {text:#?}"
    );
    assert!(
        events.iter().any(|(k, _)| k.contains("invalidat")),
        "no invalidation event: {text:#?}"
    );

    let before_s = before.to_rfc3339();
    let after_s = after.to_rfc3339();
    let past = eventually(
        "linked memory visible as of before",
        Duration::from_secs(20),
        || {
            let admin = admin.clone();
            let before_s = before_s.clone();
            let linked = linked.clone();
            async move {
                let items = admin
                    .search("tenant-a", graph_search("ppr", Some(&before_s)))
                    .await;
                find(&items, &linked).is_some().then_some(items)
            }
        },
    )
    .await;
    assert_eq!(
        find(&past, &linked).expect("hit")["metadata"]["graph"]["viaGraph"],
        json!(true)
    );

    let now = admin
        .search("tenant-a", graph_search("ppr", Some(&after_s)))
        .await;
    assert!(
        find(&now, &linked).is_none(),
        "invalidated edge still used after T: {now:#?}"
    );
    let current = admin.search("tenant-a", graph_search("ppr", None)).await;
    assert!(find(&current, &linked).is_none(), "{current:#?}");

    drop(server);
    env.teardown().await;
}

// ---------------------------------------------------------------------------
// Scenario 5: three replicas
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s5_three_replicas_share_the_graph_and_link_once() {
    let env = Env::new("s5_replicas").await;
    env.stub.set_link_rules(graph_rules());
    let opts = ServerOpts::default();
    let r1 = env.server("replica-1", &opts).await;
    let r2 = env.server("replica-2", &opts).await;
    let r3 = env.server("replica-3", &opts).await;
    let a1 = Api::new(&r1, ADMIN_LOGIN);
    let ta = a1.create_tenant("tenant-a").await;

    let (_anchor, linked, n) = seed_graph_memories(&a1, "tenant-a").await;
    let counts = wait_jobs_settled(&env.pool, &ta, n).await;

    // Every replica projects the shared event log into its own DuckDB. The
    // projector polls every 200 ms here, so a few seconds is generous.
    let settled = Instant::now();
    for (name, server) in [("replica-1", &r1), ("replica-2", &r2), ("replica-3", &r3)] {
        let api = Api::new(server, ADMIN_LOGIN);
        let items = eventually(
            &format!("{name} to see the linked memory through the graph"),
            Duration::from_secs(5),
            || {
                let api = api.clone();
                let linked = linked.clone();
                async move {
                    let items = api.search("tenant-a", graph_search("ppr", None)).await;
                    find(&items, &linked).is_some().then_some(items)
                }
            },
        )
        .await;
        eprintln!(
            "{name} saw the edge {:?} after the jobs settled",
            settled.elapsed()
        );
        assert_eq!(
            find(&items, &linked).expect("hit")["metadata"]["graph"]["viaGraph"],
            json!(true),
            "{name}"
        );
    }

    // Exactly once: one LLM call per job that reached the proposer, and no
    // subject was proposed twice.
    let calls = env.stub.calls(PromptKind::Link);
    let mut subjects: HashMap<String, usize> = HashMap::new();
    for c in &calls {
        for (id, role, _) in memory_blocks(&c.prompt) {
            if role == "subject" {
                *subjects.entry(id).or_default() += 1;
            }
        }
    }
    let dupes: Vec<_> = subjects.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        dupes.is_empty(),
        "subjects linked more than once: {dupes:?}"
    );
    let done = counts.get("done").copied().unwrap_or(0) as usize;
    assert_eq!(calls.len(), done, "LLM calls vs done jobs: {counts:?}");
    let attempts: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(attempts), 0)::BIGINT FROM graph_link_jobs WHERE tenant_id = $1",
    )
    .bind(&ta)
    .fetch_one(&env.pool)
    .await
    .expect("attempts");
    assert!(attempts <= 1, "a job needed {attempts} attempts");
    let owners: BTreeSet<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT lease_owner FROM graph_link_jobs WHERE tenant_id = $1",
    )
    .bind(&ta)
    .fetch_all(&env.pool)
    .await
    .expect("owners")
    .into_iter()
    .flatten()
    .collect();
    eprintln!("lease owners: {owners:?}");

    drop((r1, r2, r3));
    env.teardown().await;
}

// ---------------------------------------------------------------------------
// Scenario 6: consolidation
// ---------------------------------------------------------------------------

fn consolidation_opts(no_redis: bool) -> ServerOpts {
    let extra = [
        ("AETERNA_CONSOLIDATION_ENABLED", "true"),
        ("AETERNA_HINDSIGHT_REPLAY_INTERVAL_SECS", "3"),
        ("AETERNA_HINDSIGHT_REPLAY_EPISODE_IDLE_SECS", "2"),
        ("AETERNA_COMPACTION_INTERVAL_SECS", "3"),
        ("AETERNA_COMPACTION_MIN_AGE_SECS", "1"),
        ("AETERNA_REWARD_PROPOSAL_ENABLED", "false"),
    ];
    ServerOpts {
        no_redis,
        extra_env: extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    }
}

const BACKUP: [&str; 3] = [
    "nightly backup job billing database failed timeout storage volume alpha",
    "nightly backup job billing database failed timeout storage volume beta",
    "nightly backup job billing database failed timeout storage volume gamma",
];
const BACKUP_QUERY: &str = "nightly backup job billing database failed timeout storage volume";

/// A failed episode: two agent-layer memories, each with a negative reward.
async fn seed_failed_episode(api: &Api) -> Vec<String> {
    let mut episode = Vec::new();
    for t in [
        "agent answered from a stale cached quote for the customer",
        "agent reused the stale cached quote again",
    ] {
        let id = api.add("tenant-a", "agent", t).await;
        api.feedback("tenant-a", &id, "agent", "inaccurate", -0.8)
            .await;
        episode.push(id);
    }
    episode
}

/// Three near-identical project memories made low-importance by negative
/// feedback (the add API takes no importance).
async fn seed_cluster(api: &Api) -> Vec<String> {
    let mut cluster = Vec::new();
    for t in BACKUP {
        let id = api.add("tenant-a", "project", t).await;
        api.feedback("tenant-a", &id, "project", "irrelevant", -0.6)
            .await;
        cluster.push(id);
    }
    cluster
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s6_consolidation_hindsight_and_reversible_compaction() {
    let env = Env::new("s6_consolidation").await;
    let server = env.server("server", &consolidation_opts(false)).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    let ta = admin.create_tenant("tenant-a").await;
    seed_failed_episode(&admin).await;

    // Hindsight: exactly one note for the failed episode.
    eventually("a hindsight note", Duration::from_secs(60), || async {
        (env.stub.count(PromptKind::Hindsight) >= 1).then_some(())
    })
    .await;
    let notes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM hindsight_notes")
        .fetch_one(&env.pool)
        .await
        .expect("notes");
    assert_eq!(notes, 1, "hindsight notes in Postgres");

    // Compaction: one summary replaces the three sources in default search.
    let cluster = seed_cluster(&admin).await;
    eventually("a compaction summary", Duration::from_secs(60), || async {
        (env.stub.count(PromptKind::Summary) >= 1).then_some(())
    })
    .await;
    let summary = eventually("the summary in search", Duration::from_secs(20), || {
        let admin = admin.clone();
        async move {
            let items = admin
                .search("tenant-a", json!({"query": BACKUP_QUERY, "limit": 5}))
                .await;
            items
                .iter()
                .find(|i| i["metadata"]["kind"] == json!("summary"))
                .cloned()
        }
    })
    .await;
    let summary_id = summary["id"].as_str().expect("summary id").to_string();
    let default = admin
        .search("tenant-a", json!({"query": BACKUP_QUERY, "limit": 5}))
        .await;
    for id in &cluster {
        assert!(
            find(&default, id).is_none(),
            "source {id} visible: {:?}",
            ids(&default)
        );
    }
    // Zoom-in (as designed in docs/architecture/memory-consolidation.md):
    // `expandCompacted` replaces a summary by those sources that score at
    // least as well as the summary for the query. A query aimed at one
    // source brings that source back, tagged with `expanded_from`.
    let expanded = admin
        .search(
            "tenant-a",
            json!({"query": "backup storage volume alpha", "limit": 5, "expandCompacted": true}),
        )
        .await;
    let alpha = find(&expanded, &cluster[0])
        .unwrap_or_else(|| panic!("expandCompacted lacks the alpha source: {expanded:#?}"));
    assert_eq!(
        alpha["metadata"]["expanded_from"],
        json!(summary_id),
        "{alpha}"
    );

    // Further runs create nothing new.
    let hindsight_calls = env.stub.count(PromptKind::Hindsight);
    let summary_calls = env.stub.count(PromptKind::Summary);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(env.stub.count(PromptKind::Hindsight), hindsight_calls);
    assert_eq!(env.stub.count(PromptKind::Summary), summary_calls);
    assert_eq!(hindsight_calls, 1, "hindsight LLM calls");
    assert_eq!(summary_calls, 1, "summary LLM calls");

    // Uncompact brings the sources back and the summary goes away.
    let (status, body) = admin
        .post(
            &format!("/memory/{summary_id}/uncompact"),
            Some("tenant-a"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let restored = admin
        .search("tenant-a", json!({"query": BACKUP_QUERY, "limit": 5}))
        .await;
    for id in &cluster {
        assert!(
            find(&restored, id).is_some(),
            "uncompact lacks {id}: {:?}",
            ids(&restored)
        );
    }
    assert!(
        find(&restored, &summary_id).is_none(),
        "summary survived uncompact"
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        env.stub.count(PromptKind::Summary),
        summary_calls,
        "reverted cluster recompacted"
    );
    let ledger: Vec<(String, String)> = sqlx::query(
        "SELECT job_kind, status FROM consolidation_ledger WHERE tenant_id = $1 ORDER BY job_kind",
    )
    .bind(&ta)
    .fetch_all(&env.pool)
    .await
    .map(|rows| {
        rows.into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
            .collect()
    })
    .unwrap_or_default();
    eprintln!("ledger: {ledger:?}");

    drop(server);
    env.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s6_consolidation_does_not_run_without_redis() {
    let env = Env::new("s6_no_redis").await;
    let server = env.server("server", &consolidation_opts(true)).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;
    seed_failed_episode(&admin).await;
    seed_cluster(&admin).await;

    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(
        env.stub.count(PromptKind::Hindsight),
        0,
        "replay ran without Redis"
    );
    assert_eq!(
        env.stub.count(PromptKind::Summary),
        0,
        "compaction ran without Redis"
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM consolidation_ledger")
        .fetch_one(&env.pool)
        .await
        .expect("ledger");
    assert_eq!(rows, 0);
    let log = server.log_text();
    for task in ["hindsight_replay", "memory_compaction"] {
        assert!(
            log.lines()
                .any(|l| l.contains("requires a Redis distributed lock")
                    && l.contains(&format!("\"{task}\""))),
            "no 'will not run without Redis' warning for {task}"
        );
    }

    drop(server);
    env.teardown().await;
}

/// Without a client session id every event of a user in the same hour forms
/// one episode. A failed agent episode followed by a project-layer write in
/// that window is still replayed: replay selects episodes with any event in
/// the agent/session layers (formerly: only when the *last* event was).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s6_failed_agent_episode_followed_by_project_activity_is_replayed() {
    let env = Env::new("s6_episode_layers").await;
    let server = env.server("server", &consolidation_opts(false)).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;
    seed_failed_episode(&admin).await;
    admin
        .add("tenant-a", "project", "release checklist lives in the wiki")
        .await;
    let replayed = tokio::time::timeout(Duration::from_secs(30), async {
        while env.stub.count(PromptKind::Hindsight) == 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .is_ok();
    drop(server);
    env.teardown().await;
    assert!(replayed, "the failed agent episode was never replayed");
}

/// `expandCompacted: true` replaces every compaction summary by all of the
/// memories it replaced, also for a broad query where the summary scores at
/// least as well as each source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s6_expand_compacted_returns_the_replaced_memories() {
    let env = Env::new("s6_expand").await;
    let server = env.server("server", &consolidation_opts(false)).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;
    let cluster = seed_cluster(&admin).await;
    // Wait until default search returns the summary instead of the sources.
    let summary_id = eventually("the summary in search", Duration::from_secs(60), || {
        let admin = admin.clone();
        async move {
            let items = admin
                .search("tenant-a", json!({"query": BACKUP_QUERY, "limit": 5}))
                .await;
            items
                .iter()
                .find(|i| i["metadata"]["kind"] == json!("summary"))
                .and_then(|i| i["id"].as_str().map(str::to_string))
        }
    })
    .await;
    let expanded = admin
        .search(
            "tenant-a",
            json!({"query": BACKUP_QUERY, "limit": 5, "expandCompacted": true}),
        )
        .await;
    drop(server);
    env.teardown().await;
    let missing: Vec<&String> = cluster
        .iter()
        .filter(|id| find(&expanded, id).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "expandCompacted lacks {missing:?}: {:?}",
        ids(&expanded)
    );
    for id in &cluster {
        assert_eq!(
            find(&expanded, id).expect("source")["metadata"]["expanded_from"],
            json!(summary_id)
        );
    }
    assert!(
        find(&expanded, &summary_id).is_none(),
        "the summary survived an explicit expansion: {:?}",
        ids(&expanded)
    );
}

/// `POST /memory/add` stores the caller's `metadata` and returns it on
/// search; reserved keys used internally are rejected with 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s1_add_keeps_client_metadata() {
    let env = Env::new("s1_metadata").await;
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;
    let (status, body) = admin
        .post(
            "/memory/add",
            Some("tenant-a"),
            json!({
                "content": "the billing service retries failed card payments",
                "layer": "project",
                "metadata": {"session_id": "s-42", "source": "e2e"}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = admin
        .search(
            "tenant-a",
            json!({"query": "billing card payments", "limit": 1}),
        )
        .await;
    let mut rejected = Vec::new();
    for key in ["compacted_into", "kind", "tenant_id"] {
        let (status, body) = admin
            .post(
                "/memory/add",
                Some("tenant-a"),
                json!({
                    "content": "forged entry",
                    "layer": "project",
                    "metadata": {key: "tenant-b"}
                }),
            )
            .await;
        rejected.push((key, status, body));
    }
    let forged = admin
        .search("tenant-a", json!({"query": "forged entry", "limit": 5}))
        .await;
    drop(server);
    env.teardown().await;
    let meta = &items.first().expect("hit")["metadata"];
    assert_eq!(
        meta["session_id"],
        json!("s-42"),
        "metadata dropped: {meta}"
    );
    assert_eq!(meta["source"], json!("e2e"), "{meta}");
    for (key, status, body) in rejected {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {body}");
        assert_eq!(body["error"], json!("reserved_metadata_key"), "{body}");
    }
    assert!(
        forged.iter().all(|i| i["content"] != json!("forged entry")),
        "a rejected add was stored: {forged:#?}"
    );
}

/// The search request's `threshold` drops hits below that similarity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker (Postgres, Redis, Qdrant)"]
async fn s1_search_honours_threshold() {
    let env = Env::new("s1_threshold").await;
    let server = env.server("server", &ServerOpts::default()).await;
    let admin = Api::new(&server, ADMIN_LOGIN);
    admin.create_tenant("tenant-a").await;
    admin
        .add(
            "tenant-a",
            "project",
            "the billing service retries failed card payments",
        )
        .await;
    admin
        .add(
            "tenant-a",
            "project",
            "office plants are watered every monday",
        )
        .await;
    let items = admin
        .search(
            "tenant-a",
            json!({"query": "billing card payments", "limit": 5, "threshold": 0.5}),
        )
        .await;
    let unfiltered = admin
        .search(
            "tenant-a",
            json!({"query": "billing card payments", "limit": 5}),
        )
        .await;
    drop(server);
    env.teardown().await;
    assert_eq!(unfiltered.len(), 2, "without threshold: {unfiltered:#?}");
    assert_eq!(items.len(), 1, "threshold 0.5 returned: {items:#?}");
    assert_eq!(
        items[0]["content"],
        json!("the billing service retries failed card payments")
    );
}
