//! Client for the public HTTP API of a running Aeterna server.
//!
//! Only documented endpoints are used: `POST /api/v1/admin/tenants`,
//! `POST /api/v1/memory/{add,search,list}`, `GET /api/v1/memory/link-status`
//! and the Prometheus `/metrics` endpoint.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::BenchError;
use crate::llm::Usage;

/// Claims of a plugin access token (`cli/src/server/plugin_auth.rs`).
#[must_use]
pub fn token_claims(login: &str, now: i64, ttl_secs: i64) -> Value {
    json!({
        "sub": login,
        "idp_provider": "github",
        "tenant_id": "default",
        "iss": "aeterna",
        "aud": ["aeterna-plugin"],
        "iat": now,
        "exp": now + ttl_secs,
        "jti": uuid::Uuid::new_v4().to_string(),
        "github_id": 1,
        "email": null,
        "kind": "plugin-access",
    })
}

/// Mint an HS256 plugin access token for `login` with the server's
/// `AETERNA_PLUGIN_AUTH_JWT_SECRET`. The login must be the bootstrapped
/// platform admin so that the bench can create tenants.
pub fn mint_token(secret: &str, login: &str, ttl_secs: i64) -> Result<String, BenchError> {
    let claims = token_claims(login, chrono::Utc::now().timestamp(), ttl_secs);
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| BenchError::Config(format!("cannot sign token: {e}")))
}

/// One search hit.
#[derive(Debug, Clone)]
pub struct Hit {
    pub id: String,
    pub content: String,
    pub metadata: HashMap<String, Value>,
}

impl Hit {
    fn from_value(v: &Value) -> Self {
        let metadata = v["metadata"]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        Self {
            id: v["id"].as_str().unwrap_or_default().to_string(),
            content: v["content"].as_str().unwrap_or_default().to_string(),
            metadata,
        }
    }

    /// A compaction summary (`metadata.kind == "summary"`).
    #[must_use]
    pub fn is_summary(&self) -> bool {
        self.metadata.get("kind").and_then(Value::as_str) == Some("summary")
    }

    /// String metadata value.
    #[must_use]
    pub fn meta_str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }
}

/// `GET /memory/link-status` body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkStatus {
    pub linker_enabled: bool,
    pub open: u64,
    pub total: u64,
    pub dead: u64,
    pub skipped: u64,
}

/// Server client.
#[derive(Clone)]
pub struct Server {
    http: reqwest::Client,
    base: String,
    token: String,
    /// Per tenant slug, the project created with it by [`Self::create_tenant`].
    /// `/memory/*` requests of that tenant act in it (Project, Team and Org
    /// memories are visible only within their project, team or org).
    projects: Arc<Mutex<HashMap<String, String>>>,
}

const ATTEMPTS: u32 = 4;

impl Server {
    pub fn new(base: &str, token: String) -> Result<Self, BenchError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_mins(2))
            .build()
            .map_err(|e| BenchError::Config(e.to_string()))?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            token,
            projects: Arc::default(),
        })
    }

    /// Call `/api/v1{path}`; retries transport errors and 5xx/429 a few
    /// times. Returns the status and the JSON body.
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        tenant: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), BenchError> {
        let url = format!("{}/api/v1{path}", self.base);
        let scoped = path.starts_with("/memory/") && !path.starts_with("/memory/link-status");
        let project = scoped.then(|| self.project_of(tenant)).flatten();
        let with_project;
        let body = match (body, project) {
            (Some(b), Some(p)) if b.is_object() && b.get("projectId").is_none() => {
                let mut b = b.clone();
                b["projectId"] = json!(p);
                with_project = b;
                Some(&with_project)
            }
            (b, _) => b,
        };
        let mut last = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt))).await;
            }
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.token)
                .header("X-Tenant-ID", tenant);
            if let Some(b) = body {
                req = req.json(b);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let text = resp.text().await.unwrap_or_default();
                    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
                    if status >= 500 || status == 429 {
                        last = format!("{method} {path}: HTTP {status}: {value}");
                        continue;
                    }
                    return Ok((status, value));
                }
                Err(e) => last = format!("{method} {path}: {e}"),
            }
        }
        Err(BenchError::Server(last))
    }

    fn expect(status: u16, want: u16, what: &str, body: &Value) -> Result<(), BenchError> {
        if status == want {
            Ok(())
        } else {
            Err(BenchError::Server(format!("{what}: HTTP {status}: {body}")))
        }
    }

    fn project_of(&self, tenant: &str) -> Option<String> {
        self.projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tenant)
            .cloned()
    }

    /// Create an org, a team in it and a project in that team in `tenant`;
    /// returns the project id.
    async fn create_project(&self, tenant: &str) -> Result<String, BenchError> {
        let mut parent: Option<String> = None;
        for (path, parent_key) in [
            ("/org", None),
            ("/team", Some("orgId")),
            ("/project", Some("teamId")),
        ] {
            let mut body = json!({"name": format!("{tenant}{}", path.replace('/', "-"))});
            if let (Some(key), Some(id)) = (parent_key, &parent) {
                body[key] = json!(id);
            }
            let (status, resp) = self
                .call(reqwest::Method::POST, path, tenant, Some(&body))
                .await?;
            Self::expect(status, 201, &format!("create {path} in {tenant}"), &resp)?;
            parent = resp["id"].as_str().map(str::to_string);
        }
        parent.ok_or_else(|| BenchError::Server(format!("create project in {tenant}: no id")))
    }

    /// Create a tenant (as the platform admin, from the `default` tenant)
    /// with one project, in which this client's memory requests of the
    /// tenant then act.
    pub async fn create_tenant(&self, slug: &str) -> Result<String, BenchError> {
        let body = json!({"slug": slug, "name": slug});
        let (status, resp) = self
            .call(
                reqwest::Method::POST,
                "/admin/tenants",
                "default",
                Some(&body),
            )
            .await?;
        Self::expect(status, 201, &format!("create tenant {slug}"), &resp)?;
        let id = resp["tenant"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| BenchError::Server(format!("create tenant {slug}: no id in {resp}")))?;
        let project = self.create_project(slug).await?;
        self.projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(slug.to_string(), project);
        Ok(id)
    }

    /// Add a memory that happened at `timestamp` (RFC 3339; default: now);
    /// returns its id.
    pub async fn add(
        &self,
        tenant: &str,
        layer: &str,
        content: &str,
        metadata: Value,
        timestamp: Option<&str>,
    ) -> Result<String, BenchError> {
        let mut body = json!({"content": content, "layer": layer, "metadata": metadata});
        if let (Some(ts), Some(obj)) = (timestamp, body.as_object_mut()) {
            obj.insert("timestamp".to_string(), json!(ts));
        }
        let (status, resp) = self
            .call(reqwest::Method::POST, "/memory/add", tenant, Some(&body))
            .await?;
        Self::expect(status, 200, "memory add", &resp)?;
        resp["memoryId"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| BenchError::Server(format!("memory add: no memoryId in {resp}")))
    }

    /// Search; returns the hits and the wall-clock latency of the request.
    pub async fn search(
        &self,
        tenant: &str,
        body: &Value,
    ) -> Result<(Vec<Hit>, Duration), BenchError> {
        let started = Instant::now();
        let (status, resp) = self
            .call(reqwest::Method::POST, "/memory/search", tenant, Some(body))
            .await?;
        let elapsed = started.elapsed();
        Self::expect(status, 200, "memory search", &resp)?;
        let hits = resp["items"]
            .as_array()
            .map(|items| items.iter().map(Hit::from_value).collect())
            .unwrap_or_default();
        Ok((hits, elapsed))
    }

    /// List a layer (the server caps the page).
    pub async fn list(
        &self,
        tenant: &str,
        layer: &str,
        limit: usize,
    ) -> Result<Vec<Hit>, BenchError> {
        let body = json!({"layer": layer, "limit": limit});
        let (status, resp) = self
            .call(reqwest::Method::POST, "/memory/list", tenant, Some(&body))
            .await?;
        Self::expect(status, 200, "memory list", &resp)?;
        Ok(resp["items"]
            .as_array()
            .map(|items| items.iter().map(Hit::from_value).collect())
            .unwrap_or_default())
    }

    /// Graph-linker job counts of a tenant.
    pub async fn link_status(&self, tenant: &str) -> Result<LinkStatus, BenchError> {
        // The server counts only the jobs of memories the caller can see in
        // the scope named, so name the project the bench writes to.
        let path = match self.project_of(tenant) {
            Some(project) => format!("/memory/link-status?projectId={project}"),
            None => "/memory/link-status".to_string(),
        };
        let (status, resp) = self.call(reqwest::Method::GET, &path, tenant, None).await?;
        Self::expect(status, 200, "link status", &resp)?;
        let n = |k: &str| resp[k].as_u64().unwrap_or(0);
        Ok(LinkStatus {
            linker_enabled: resp["linkerEnabled"].as_bool().unwrap_or(false),
            open: n("open"),
            total: n("total"),
            dead: n("dead"),
            skipped: n("skipped"),
        })
    }
}

/// Fetch a Prometheus text exposition.
pub async fn scrape(http: &reqwest::Client, url: &str) -> Result<String, BenchError> {
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| BenchError::Server(format!("metrics {url}: {e}")))?;
    if !resp.status().is_success() {
        return Err(BenchError::Server(format!(
            "metrics {url}: HTTP {}",
            resp.status()
        )));
    }
    resp.text()
        .await
        .map_err(|e| BenchError::Server(format!("metrics {url}: {e}")))
}

/// Sum of all samples of `name` whose labels include every `(key, value)` of
/// `labels`. Missing metric: 0.
#[must_use]
pub fn metric_sum(exposition: &str, name: &str, labels: &[(&str, &str)]) -> f64 {
    let mut sum = 0.0;
    for line in exposition.lines() {
        if line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(name) else {
            continue;
        };
        let (label_text, value) = if let Some(inner) = rest.strip_prefix('{') {
            let Some(end) = inner.rfind('}') else {
                continue;
            };
            (&inner[..end], inner[end + 1..].trim())
        } else if rest.starts_with(' ') {
            ("", rest.trim())
        } else {
            // Another metric sharing the prefix (e.g. `name_bucket`).
            continue;
        };
        let parsed = parse_labels(label_text);
        if labels
            .iter()
            .all(|(k, v)| parsed.get(*k).is_some_and(|x| x == v))
        {
            let number = value.split_whitespace().next().unwrap_or("0");
            sum += number.parse::<f64>().unwrap_or(0.0);
        }
    }
    sum
}

fn parse_labels(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = text;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_string();
        let after = &rest[eq + 1..];
        let Some(body) = after.strip_prefix('"') else {
            break;
        };
        let mut value = String::new();
        let mut chars = body.char_indices();
        let mut consumed = body.len();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, n)) = chars.next() {
                        value.push(if n == 'n' { '\n' } else { n });
                    }
                }
                '"' => {
                    consumed = i + 1;
                    break;
                }
                _ => value.push(c),
            }
        }
        out.insert(key, value);
        rest = &body[consumed..];
    }
    out
}

/// Server LLM usage from its metrics: every provider's `llm_requests_total`
/// and `llm_tokens_total` (input = everything but `kind="output"`).
#[must_use]
pub fn server_llm_usage(exposition: &str) -> Usage {
    let to_u64 = |x: f64| -> u64 {
        if x.is_finite() && x > 0.0 {
            // Counters are integral; rounding guards float noise.
            x.round() as u64
        } else {
            0
        }
    };
    let all_tokens = metric_sum(exposition, "llm_tokens_total", &[]);
    let output = metric_sum(exposition, "llm_tokens_total", &[("kind", "output")]);
    Usage {
        calls: to_u64(metric_sum(exposition, "llm_requests_total", &[])),
        input_tokens: to_u64(all_tokens - output),
        output_tokens: to_u64(output),
    }
}

/// Completed and cut-short runs of a consolidation job
/// (`consolidation_runs_total{job, complete}`).
#[must_use]
pub fn consolidation_runs(exposition: &str, job: &str) -> (u64, u64) {
    let get = |complete: &str| {
        metric_sum(
            exposition,
            "consolidation_runs_total",
            &[("job", job), ("complete", complete)],
        )
        .round()
        .max(0.0) as u64
    };
    (get("true"), get("false"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const EXPO: &str = "# HELP llm_requests_total x\n# TYPE llm_requests_total counter\n\
llm_requests_total{provider=\"anthropic\",model=\"m\",outcome=\"success\"} 7\n\
llm_requests_total{provider=\"anthropic\",model=\"m\",outcome=\"error\"} 1\n\
llm_requests_total_other 100\n\
llm_tokens_total{provider=\"anthropic\",model=\"m\",kind=\"input\"} 1000\n\
llm_tokens_total{provider=\"anthropic\",model=\"m\",kind=\"cache_read\"} 50\n\
llm_tokens_total{provider=\"anthropic\",model=\"m\",kind=\"output\"} 200\n\
consolidation_runs_total{job=\"compaction\",complete=\"true\"} 3\n\
consolidation_runs_total{job=\"compaction\",complete=\"false\"} 1\n\
consolidation_runs_total{job=\"hindsight_replay\",complete=\"true\"} 9\n\
plain_gauge 4.5\n\
odd{a=\"x\\\"y,z\"} 2 1700000000\n";

    #[test]
    fn prometheus_samples_are_summed_by_label() {
        assert_eq!(metric_sum(EXPO, "llm_requests_total", &[]), 8.0);
        assert_eq!(
            metric_sum(EXPO, "llm_requests_total", &[("outcome", "error")]),
            1.0
        );
        assert_eq!(metric_sum(EXPO, "plain_gauge", &[]), 4.5);
        assert_eq!(metric_sum(EXPO, "odd", &[("a", "x\"y,z")]), 2.0);
        assert_eq!(metric_sum(EXPO, "missing_total", &[]), 0.0);
        assert_eq!(
            server_llm_usage(EXPO),
            Usage {
                calls: 8,
                input_tokens: 1050,
                output_tokens: 200
            }
        );
        assert_eq!(consolidation_runs(EXPO, "compaction"), (3, 1));
        assert_eq!(consolidation_runs("", "compaction"), (0, 0));
    }

    #[test]
    fn tokens_carry_the_plugin_claims() {
        let c = token_claims("admin", 100, 60);
        assert_eq!(c["aud"][0], "aeterna-plugin");
        assert_eq!(c["kind"], "plugin-access");
        assert_eq!(c["exp"], 160);
        assert!(mint_token("s", "admin", 60).is_ok());
    }

    /// A created tenant gets a project, and memory requests of that tenant
    /// act in it.
    #[tokio::test]
    async fn memory_requests_act_in_the_tenants_project() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/admin/tenants"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"tenant": {"id": "tid"}})),
            )
            .mount(&server)
            .await;
        for (unit, id) in [("org", "o1"), ("team", "t1"), ("project", "p1")] {
            Mock::given(method("POST"))
                .and(path(format!("/api/v1/{unit}")))
                .and(header("X-Tenant-ID", "bench-q0001"))
                .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": id})))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/api/v1/memory/add"))
            .and(body_partial_json(
                json!({"projectId": "p1", "timestamp": "2023-04-10T23:07:00Z"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"memoryId": "m1"})))
            .mount(&server)
            .await;

        let api = Server::new(&server.uri(), "tok".into()).expect("client");
        assert_eq!(
            api.create_tenant("bench-q0001").await.expect("tenant"),
            "tid"
        );
        let id = api
            .add(
                "bench-q0001",
                "project",
                "x",
                json!({}),
                Some("2023-04-10T23:07:00Z"),
            )
            .await
            .expect("add in the project");
        assert_eq!(id, "m1");
    }

    #[tokio::test]
    async fn the_client_sends_tenant_and_token_and_retries_5xx() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/memory/add"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/memory/add"))
            .and(header("X-Tenant-ID", "t1"))
            .and(header("authorization", "Bearer tok"))
            .and(body_partial_json(
                json!({"layer": "project", "metadata": {"session_id": "s"}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"memoryId": "m1"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/memory/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [
                {"id": "a", "content": "c", "metadata": {"session_id": "s"}},
                {"id": "cmp_x", "content": "sum", "metadata": {"kind": "summary"}}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/memory/link-status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"linkerEnabled": true, "open": 2, "total": 5, "dead": 0, "skipped": 1}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/admin/tenants"))
            .and(header("X-Tenant-ID", "default"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "bad"})))
            .mount(&server)
            .await;

        let api = Server::new(&server.uri(), "tok".into()).expect("client");
        let id = api
            .add("t1", "project", "x", json!({"session_id": "s"}), None)
            .await
            .expect("add after one retry");
        assert_eq!(id, "m1");
        let (hits, _) = api
            .search("t1", &json!({"query": "q"}))
            .await
            .expect("search");
        assert_eq!(hits[0].meta_str("session_id"), Some("s"));
        assert!(!hits[0].is_summary() && hits[1].is_summary());
        let ls = api.link_status("t1").await.expect("status");
        assert_eq!(
            (ls.linker_enabled, ls.open, ls.total, ls.skipped),
            (true, 2, 5, 1)
        );
        let err = api.create_tenant("x").await.expect_err("400");
        assert!(err.to_string().contains("HTTP 400"), "{err}");
    }
}
