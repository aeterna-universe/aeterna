use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use super::memory_api::ScopeParams;
use super::plugin_auth::validate_plugin_bearer;
use super::{AppState, authenticated_tenant_context};
use mk_core::types::{MemoryLayer, TenantContext};
use mk_core::visibility::{OwnerCondition, layer_conditions};
use storage::postgres::PostgresBackend;

/// A push of local entries. The scope (`projectId` / `projectName`,
/// `sessionId`) is resolved and authorised as for the memory API; each
/// entry is stored with the caller's owner identifiers and is visible to
/// others only by the memory visibility rule (`mk_core::visibility`).
#[derive(Debug, Deserialize)]
pub struct SyncPushRequest {
    pub entries: Vec<SyncPushEntry>,
    pub device_id: String,
    #[serde(flatten)]
    pub scope: ScopeParams,
}

#[derive(Debug, Deserialize)]
pub struct SyncPushEntry {
    pub id: String,
    pub content: String,
    pub layer: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub importance: f64,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SyncPushResponse {
    pub cursor: String,
    pub conflicts: Vec<SyncConflictEntry>,
    pub embeddings: HashMap<String, Vec<f32>>,
    /// Entries that were not stored, with the reason. `not_found` covers an
    /// id the caller cannot see and one it did not write, alike.
    pub rejected: Vec<SyncRejectedEntry>,
}

#[derive(Debug, Serialize)]
pub struct SyncRejectedEntry {
    pub id: String,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct SyncConflictEntry {
    pub id: String,
    pub remote_content: String,
    pub remote_updated_at: String,
}

#[derive(Debug, Deserialize)]
pub struct SyncPullQuery {
    pub since_cursor: Option<String>,
    pub layers: Option<String>,
    #[serde(default = "default_pull_limit")]
    pub limit: i64,
    #[serde(rename = "projectId")]
    pub project_id: Option<String>,
    #[serde(rename = "projectName")]
    pub project_name: Option<String>,
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
}

fn default_pull_limit() -> i64 {
    100
}

#[derive(Debug, Serialize)]
pub struct SyncPullResponse {
    pub entries: Vec<SyncPullEntry>,
    pub cursor: String,
    pub has_more: bool,
}

#[derive(Debug, Serialize)]
pub struct SyncPullEntry {
    pub id: String,
    pub content: String,
    pub layer: String,
    pub embedding: Option<Vec<f32>>,
    pub tags: Vec<String>,
    pub metadata: Option<serde_json::Value>,
    pub importance: f64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
    message: String,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/sync/push", post(push_handler))
        .route("/sync/pull", get(pull_handler))
        .with_state(state)
}

#[tracing::instrument(skip_all)]
async fn push_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SyncPushRequest>,
) -> axum::response::Response {
    if extract_auth_token(&headers).is_none() {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "Bearer token required",
        );
    }

    if let Some(response) = reject_invalid_plugin_bearer(&state, &headers) {
        return response;
    }

    let ctx = match tenant_context_from_request(&state, &headers, &req.scope).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pool = state.postgres.pool();

    // Begin an explicit transaction so that SET LOCAL app.tenant_id is scoped
    // to this request only and cannot leak to the next user of this pooled
    // connection (see issue #57).
    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("Failed to begin database transaction: {e}");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database_error",
                "Failed to begin database transaction",
            );
        }
    };
    if let Err(e) = PostgresBackend::activate_tenant_context(&mut tx, ctx.tenant_id.as_str()).await
    {
        tracing::error!("Failed to activate tenant RLS context: {e}");
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database_error",
            "Failed to activate tenant context",
        );
    }

    let mut conflicts = Vec::new();
    let mut rejected = Vec::new();
    let embeddings = HashMap::new();
    let owner = Owner::of(&ctx);

    for entry in &req.entries {
        let reject = |reason| SyncRejectedEntry {
            id: entry.id.clone(),
            reason,
        };
        let Some(layer) = super::memory_api::parse_memory_layer(&entry.layer).ok() else {
            rejected.push(reject("invalid_layer"));
            continue;
        };
        if mk_core::visibility::missing_identifier(layer, &ctx).is_some() {
            rejected.push(reject("missing_identifier"));
            continue;
        }
        let created_at = parse_timestamp(&entry.created_at).unwrap_or(0);
        let updated_at = parse_timestamp(&entry.updated_at).unwrap_or(0);
        let deleted_at = entry.deleted_at.as_ref().and_then(|s| parse_timestamp(s));

        // The stored entry, if the caller may change it: it sees it and
        // wrote it. Anything else (another owner's, another tenant's, or
        // unknown for a delete) is answered alike, without its content.
        let existing = match stored_entry(&mut tx, &ctx, &entry.id).await {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(error = %e, "sync push lookup failed");
                rejected.push(reject("database_error"));
                continue;
            }
        };
        let writable = existing.as_ref().map(|row| row.writable_by(&ctx));
        if writable == Some(false) {
            rejected.push(reject("not_found"));
            continue;
        }
        // Shared-layer write rights, as for the memory API (a stored entry
        // the caller may change is its own).
        let op = if existing.is_some() {
            mk_core::visibility::WriteOp::Change {
                author: Some(ctx.user_id.as_str()),
            }
        } else {
            mk_core::visibility::WriteOp::Add
        };
        if !mk_core::visibility::may_write(layer, &ctx, op) {
            rejected.push(reject("forbidden_layer"));
            continue;
        }
        if let Some(row) = existing
            && row.updated_at > updated_at
        {
            conflicts.push(SyncConflictEntry {
                id: entry.id.clone(),
                remote_content: row.content,
                remote_updated_at: format_timestamp(row.updated_at),
            });
            continue;
        }

        let properties = strip_owner_keys(entry.metadata.clone().unwrap_or(serde_json::json!({})));
        let tags_value = serde_json::to_value(&entry.tags).unwrap_or(serde_json::json!([]));
        let merged_properties = merge_tags_into_properties(properties, tags_value);

        let written = if let Some(deleted_at_value) = deleted_at {
            sqlx::query(
                "UPDATE memory_entries SET deleted_at = $1, updated_at = $2, device_id = $3 \
                 WHERE id = $4 AND tenant_id = $5 AND user_id = $6",
            )
            .bind(deleted_at_value)
            .bind(updated_at)
            .bind(&req.device_id)
            .bind(&entry.id)
            .bind(ctx.tenant_id.as_str())
            .bind(ctx.user_id.as_str())
            .execute(&mut *tx)
            .await
        } else {
            // The conflict update applies only to the caller's own entry in
            // this tenant, so an id that exists elsewhere is never taken over
            // (also not by a concurrent push).
            sqlx::query(
                "INSERT INTO memory_entries (id, tenant_id, content, memory_layer, properties, \
                 importance_score, device_id, created_at, updated_at, deleted_at, user_id, agent_id, \
                 session_id, project_id, team_id, org_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, $10, $11, $12, $13, $14, $15) \
                 ON CONFLICT (id) DO UPDATE SET content = EXCLUDED.content, \
                 memory_layer = EXCLUDED.memory_layer, properties = EXCLUDED.properties, \
                 importance_score = EXCLUDED.importance_score, device_id = EXCLUDED.device_id, \
                 updated_at = EXCLUDED.updated_at, deleted_at = NULL, \
                 agent_id = EXCLUDED.agent_id, session_id = EXCLUDED.session_id, \
                 project_id = EXCLUDED.project_id, team_id = EXCLUDED.team_id, \
                 org_id = EXCLUDED.org_id \
                 WHERE memory_entries.tenant_id = EXCLUDED.tenant_id \
                 AND memory_entries.user_id = EXCLUDED.user_id",
            )
            .bind(&entry.id)
            .bind(ctx.tenant_id.as_str())
            .bind(&entry.content)
            .bind(layer_name(layer))
            .bind(&merged_properties)
            .bind(entry.importance as f32)
            .bind(&req.device_id)
            .bind(created_at)
            .bind(updated_at)
            .bind(owner.user)
            .bind(owner.agent)
            .bind(owner.session)
            .bind(owner.project)
            .bind(owner.team)
            .bind(owner.org)
            .execute(&mut *tx)
            .await
        };
        match written {
            Ok(done) if done.rows_affected() == 0 => rejected.push(reject("not_found")),
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "sync push write failed");
                rejected.push(reject("database_error"));
            }
        }
    }

    if let Err(e) = tx.commit().await {
        tracing::error!("Failed to commit sync push transaction: {e}");
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database_error",
            "Failed to commit transaction",
        );
    }

    let cursor = chrono::Utc::now().timestamp_millis().to_string();
    (
        StatusCode::OK,
        Json(SyncPushResponse {
            cursor,
            conflicts,
            embeddings,
            rejected,
        }),
    )
        .into_response()
}

#[tracing::instrument(skip_all)]
async fn pull_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SyncPullQuery>,
) -> axum::response::Response {
    if extract_auth_token(&headers).is_none() {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "Bearer token required",
        );
    }

    if let Some(response) = reject_invalid_plugin_bearer(&state, &headers) {
        return response;
    }

    let scope = ScopeParams {
        project_id: query.project_id.clone(),
        project_name: query.project_name.clone(),
        session_id: query.session_id.clone(),
    };
    let ctx = match tenant_context_from_request(&state, &headers, &scope).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pool = state.postgres.pool();

    // See issue #57: SET LOCAL requires an active transaction so the setting
    // cannot leak to the next user of this pooled connection.
    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("Failed to begin database transaction: {e}");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database_error",
                "Failed to begin database transaction",
            );
        }
    };
    if let Err(e) = PostgresBackend::activate_tenant_context(&mut tx, ctx.tenant_id.as_str()).await
    {
        tracing::error!("Failed to activate tenant RLS context: {e}");
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database_error",
            "Failed to activate tenant context",
        );
    }

    let since_cursor = query
        .since_cursor
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);

    // Unknown layer names match nothing.
    let layers: Vec<MemoryLayer> = query
        .layers
        .as_deref()
        .map(|s| {
            s.split(',')
                .filter_map(|l| super::memory_api::parse_memory_layer(l.trim()).ok())
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                MemoryLayer::Project,
                MemoryLayer::Team,
                MemoryLayer::Org,
                MemoryLayer::Tenant,
            ]
        });

    let limit = query.limit.max(1);
    let fetch_limit = limit + 1;

    let mut select = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "SELECT id, content, memory_layer, properties, \
         COALESCE(importance_score, 0.0) as importance_score, created_at, updated_at \
         FROM memory_entries WHERE tenant_id = ",
    );
    select
        .push_bind(ctx.tenant_id.as_str().to_string())
        .push(" AND updated_at > ")
        .push_bind(since_cursor)
        .push(" AND deleted_at IS NULL AND ");
    push_visible(&mut select, &ctx, &layers);
    select
        .push(" ORDER BY updated_at ASC, id ASC LIMIT ")
        .push_bind(fetch_limit);
    let rows: Vec<(
        String,
        String,
        String,
        Option<serde_json::Value>,
        f32,
        i64,
        i64,
    )> = match select.build_query_as().fetch_all(&mut *tx).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "sync pull query failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database_error",
                "Failed to read entries",
            );
        }
    };

    // Pull is read-only: rollback instead of commit. The SET LOCAL is
    // discarded either way, so correctness is unaffected.
    let _ = tx.rollback().await;

    let all_matching: Vec<_> = rows.iter().collect();

    let entries: Vec<SyncPullEntry> = all_matching
        .iter()
        .take(limit as usize)
        .map(|row| {
            let tags = row
                .3
                .as_ref()
                .and_then(|p| p.get("tags"))
                .and_then(|t| serde_json::from_value::<Vec<String>>(t.clone()).ok())
                .unwrap_or_default();

            // Redact PII before returning content to devices
            let redacted_content = utils::redact_pii(&row.1);

            SyncPullEntry {
                id: row.0.clone(),
                content: redacted_content,
                layer: row.2.clone(),
                embedding: None,
                tags,
                metadata: row.3.clone(),
                importance: f64::from(row.4),
                created_at: format_timestamp(row.5),
                updated_at: format_timestamp(row.6),
            }
        })
        .collect();

    let has_more = all_matching.len() > limit as usize;
    let cursor = entries.last().map_or_else(
        || since_cursor.to_string(),
        |entry| parse_timestamp(&entry.updated_at).unwrap_or(0).to_string(),
    );

    (
        StatusCode::OK,
        Json(SyncPullResponse {
            entries,
            cursor,
            has_more,
        }),
    )
        .into_response()
}

fn extract_auth_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(ToString::to_string)
}

/// The caller's `TenantContext` ([`authenticated_tenant_context`]) with the
/// request's memory scope resolved and authorised
/// ([`super::memory_api::apply_scope`]), exactly as for the memory API.
async fn tenant_context_from_request(
    state: &AppState,
    headers: &HeaderMap,
    scope: &ScopeParams,
) -> Result<TenantContext, axum::response::Response> {
    let ctx = authenticated_tenant_context(state, headers).await?;
    super::memory_api::apply_scope(state, ctx, scope).await
}

/// The owner identifiers stamped on a pushed entry: the caller's user and
/// agent and the scope it acts in (as `memory::scope::stamp` does for
/// provider-backed memories).
struct Owner<'a> {
    user: &'a str,
    agent: Option<&'a str>,
    session: Option<&'a str>,
    project: Option<&'a str>,
    team: Option<&'a str>,
    org: Option<&'a str>,
}

impl<'a> Owner<'a> {
    fn of(ctx: &'a TenantContext) -> Self {
        let id = |v: &'a Option<String>| v.as_deref().filter(|s| !s.is_empty());
        Self {
            user: ctx.user_id.as_str(),
            agent: id(&ctx.agent_id),
            session: id(&ctx.scope.session_id),
            project: id(&ctx.scope.project_id),
            team: id(&ctx.scope.team_id),
            org: id(&ctx.scope.org_id),
        }
    }
}

/// A stored entry of the caller's tenant, with its owner identifiers.
#[derive(sqlx::FromRow)]
struct StoredEntry {
    content: String,
    memory_layer: String,
    updated_at: i64,
    user_id: Option<String>,
    agent_id: Option<String>,
    session_id: Option<String>,
    project_id: Option<String>,
    team_id: Option<String>,
    org_id: Option<String>,
}

impl StoredEntry {
    /// `true` when `ctx` sees the entry (`mk_core::visibility`) and wrote it.
    fn writable_by(&self, ctx: &TenantContext) -> bool {
        let Ok(layer) = super::memory_api::parse_memory_layer(&self.memory_layer) else {
            return false;
        };
        let column = |key: &str| {
            match key {
                "user_id" => self.user_id.as_deref(),
                "agent_id" => self.agent_id.as_deref(),
                "session_id" => self.session_id.as_deref(),
                "project_id" => self.project_id.as_deref(),
                "team_id" => self.team_id.as_deref(),
                "org_id" => self.org_id.as_deref(),
                _ => None,
            }
            .filter(|v| !v.is_empty())
        };
        mk_core::visibility::owner_visible(layer, ctx, column)
            && self.user_id.as_deref() == Some(ctx.user_id.as_str())
    }
}

async fn stored_entry(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ctx: &TenantContext,
    id: &str,
) -> Result<Option<StoredEntry>, sqlx::Error> {
    sqlx::query_as(
        "SELECT content, memory_layer, updated_at, user_id, agent_id, session_id, project_id, \
         team_id, org_id FROM memory_entries WHERE id = $1 AND tenant_id = $2",
    )
    .bind(id)
    .bind(ctx.tenant_id.as_str())
    .fetch_optional(&mut **tx)
    .await
}

/// The stored name of `layer` (`memory_entries.memory_layer`).
fn layer_name(layer: MemoryLayer) -> &'static str {
    match layer {
        MemoryLayer::Agent => "agent",
        MemoryLayer::User => "user",
        MemoryLayer::Session => "session",
        MemoryLayer::Project => "project",
        MemoryLayer::Team => "team",
        MemoryLayer::Org => "org",
        MemoryLayer::Tenant => "tenant",
    }
}

/// Push `(<entries of one of layers visible to ctx>)` onto `query`: the
/// memory visibility rule (`mk_core::visibility::layer_conditions`) over
/// the owner columns of `memory_entries`. A layer with no visible entries
/// for `ctx` contributes nothing; no layer at all matches no row.
pub(crate) fn push_visible(
    query: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    ctx: &TenantContext,
    layers: &[MemoryLayer],
) {
    query.push("(FALSE");
    for layer in layers {
        let Some(conditions) = layer_conditions(*layer, ctx) else {
            continue;
        };
        query
            .push(" OR (lower(memory_layer) = ")
            .push_bind(layer_name(*layer));
        for condition in conditions {
            // Keys are the fixed owner keys of `mk_core::visibility`, which
            // are also the column names; values are bound.
            match condition {
                OwnerCondition::Equals(key, value) => {
                    query.push(format!(" AND {key} = ")).push_bind(value);
                }
                OwnerCondition::Absent(key) => {
                    query.push(format!(" AND COALESCE({key}, '') = ''"));
                }
            }
        }
        query.push(")");
    }
    query.push(")");
}

/// `properties` without the tenant and owner keys: ownership lives in the
/// owner columns, and a client must not be able to suggest another one.
fn strip_owner_keys(mut properties: serde_json::Value) -> serde_json::Value {
    if let serde_json::Value::Object(map) = &mut properties {
        map.remove(mk_core::visibility::TENANT_KEY);
        for key in mk_core::visibility::OWNER_KEYS {
            map.remove(key);
        }
    }
    properties
}

fn reject_invalid_plugin_bearer(
    state: &AppState,
    headers: &HeaderMap,
) -> Option<axum::response::Response> {
    if !state.plugin_auth_state.config.enabled {
        return None;
    }

    let Some(secret) = state.plugin_auth_state.config.jwt_secret.as_deref() else {
        return Some(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "Plugin auth JWT secret is not configured",
        ));
    };

    if validate_plugin_bearer(headers, secret).is_none() {
        return Some(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_plugin_token",
            "Valid plugin bearer token required",
        ));
    }

    None
}

fn parse_timestamp(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp_millis())
        .ok()
        .or_else(|| s.parse::<i64>().ok())
}

fn format_timestamp(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map_or_else(|| millis.to_string(), |dt| dt.to_rfc3339())
}

fn merge_tags_into_properties(
    mut properties: serde_json::Value,
    tags: serde_json::Value,
) -> serde_json::Value {
    if let serde_json::Value::Object(ref mut map) = properties {
        map.insert("tags".to_string(), tags);
    }
    properties
}

fn error_response(status: StatusCode, error: &str, message: &str) -> axum::response::Response {
    (
        status,
        Json(ErrorBody {
            error: error.to_string(),
            message: message.to_string(),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{TenantId, UserId};

    fn ctx(user: &str, project: Option<&str>) -> TenantContext {
        let mut c = TenantContext::new(
            TenantId::new("t1".to_string()).expect("tenant"),
            UserId::new(user.to_string()).expect("user"),
        );
        c.scope.project_id = project.map(str::to_string);
        c
    }

    fn entry(layer: &str, user: &str, project: Option<&str>) -> StoredEntry {
        StoredEntry {
            content: "c".to_string(),
            memory_layer: layer.to_string(),
            updated_at: 0,
            user_id: Some(user.to_string()),
            agent_id: None,
            session_id: None,
            project_id: project.map(str::to_string),
            team_id: None,
            org_id: None,
        }
    }

    #[test]
    fn pull_filters_each_layer_by_its_owner_columns() {
        let mut q = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
        push_visible(
            &mut q,
            &ctx("u1", None),
            &[MemoryLayer::User, MemoryLayer::Project, MemoryLayer::Tenant],
        );
        let sql = q.sql().as_str().to_string();
        // User: same user. Project: no project in the context, so nothing.
        // Tenant: every entry of the tenant.
        assert_eq!(
            sql,
            "(FALSE OR (lower(memory_layer) = $1 AND user_id = $2) \
             OR (lower(memory_layer) = $3))"
        );
        let mut none = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
        push_visible(&mut none, &ctx("u1", None), &[]);
        assert_eq!(none.sql().as_str(), "(FALSE)");
    }

    #[test]
    fn only_the_writer_who_sees_an_entry_may_change_it() {
        let a = ctx("u1", Some("px"));
        assert!(entry("user", "u1", None).writable_by(&a));
        assert!(!entry("user", "u2", None).writable_by(&a));
        assert!(entry("project", "u1", Some("px")).writable_by(&a));
        // Written by u1 in px, but the caller now acts in py.
        assert!(!entry("project", "u1", Some("px")).writable_by(&ctx("u1", Some("py"))));
        // Seen (Tenant layer) but written by someone else.
        assert!(!entry("tenant", "u2", None).writable_by(&a));
        let mut legacy = entry("tenant", "u1", None);
        legacy.user_id = None;
        assert!(!legacy.writable_by(&a));
    }

    #[test]
    fn pushed_properties_cannot_name_an_owner() {
        let props = strip_owner_keys(serde_json::json!({
            "tenant_id": "t2", "user_id": "u2", "project_id": "p", "source": "x"
        }));
        assert_eq!(props, serde_json::json!({"source": "x"}));
    }
}
