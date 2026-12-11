use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use knowledge::git_provider::WebhookEvent;
use mk_core::types::{GovernanceEvent, TenantContext};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use super::plugin_auth::resolve_tenant_for_github_user;

/// Largest webhook body accepted (GitHub caps deliveries at 25 MB).
pub(crate) const MAX_WEBHOOK_BODY: usize = 25 * 1024 * 1024;

/// The GitHub webhook. It is mounted outside the bearer-token layer (GitHub
/// cannot present a token): every delivery is authenticated by its
/// `X-Hub-Signature-256` HMAC over the raw body, checked before anything
/// else is read. The signature covers only the body (`X-GitHub-Delivery` and
/// `X-GitHub-Event` are unsigned), so a delivery is accepted once by its
/// delivery id, for a week, on every replica (Postgres), and a body that
/// was already received is refused under a new delivery id for every event
/// that is acted on as sent: a captured body cannot be replayed under a new
/// delivery id or another event type.
///
/// The organisation events (`organization`, `team`, `membership`, `member`)
/// are the exception: they only schedule a debounced full sync that reads
/// the organisation as it is, so a repeat changes nothing a replay could
/// abuse, and GitHub itself repeats them. Their payloads carry no timestamp,
/// so removing a member, adding them back and removing them again sends the
/// first body a second time; refusing it would leave the member in place
/// until the next full sync.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/webhooks/github", post(handle_github_webhook))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_WEBHOOK_BODY))
        .with_state(state)
}

/// Whether `signature` (`sha256=<hex>`) is the HMAC-SHA256 of `body` under
/// `secret` (constant-time comparison).
fn github_signature_is_valid(secret: &str, signature: Option<&str>, body: &[u8]) -> bool {
    use hmac::{KeyInit, Mac};
    let Some(hex_sig) = signature.and_then(|s| s.strip_prefix("sha256=")) else {
        return false;
    };
    let Ok(expected) = hex::decode(hex_sig) else {
        return false;
    };
    let Ok(mut mac) = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// The event types that only schedule a full organisation sync
/// ([`handle_org_sync_webhook`]).
fn is_org_sync_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "organization" | "team" | "membership" | "member"
    )
}

/// Record delivery `id` of `provider` and the SHA-256 of its `body`;
/// `false` for a replay, and then nothing is recorded. A delivery id seen
/// before is always a replay. A body seen before is a replay unless
/// `body_may_repeat` (an event whose handling is idempotent and whose
/// payload legitimately repeats). Deliveries older than a week are
/// forgotten.
async fn first_delivery(
    pool: &sqlx::PgPool,
    provider: &str,
    id: &str,
    body: &[u8],
    body_may_repeat: bool,
) -> Result<bool, sqlx::Error> {
    use sha2::Digest;
    let body_key = format!("{provider}:body");
    let body_hash = hex::encode(sha2::Sha256::digest(body));
    sqlx::query(
        "DELETE FROM webhook_deliveries WHERE received_at < NOW() - INTERVAL '7 days' \
         AND provider NOT LIKE '%:sync-pending'",
    )
    .execute(pool)
    .await?;
    let mut tx = pool.begin().await?;
    let mut first = true;
    for (provider, key, may_repeat) in [
        (provider, id, false),
        (body_key.as_str(), body_hash.as_str(), body_may_repeat),
    ] {
        let inserted = sqlx::query(
            "INSERT INTO webhook_deliveries (provider, delivery_id) VALUES ($1, $2) \
             ON CONFLICT (provider, delivery_id) DO NOTHING",
        )
        .bind(provider)
        .bind(key)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        first &= inserted || may_repeat;
    }
    if first {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(first)
}

fn webhook_error(status: StatusCode, message: &str) -> axum::response::Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[tracing::instrument(skip_all, fields(event_type))]
async fn handle_github_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let Some(secret) = state.webhook_secret.as_deref().filter(|s| !s.is_empty()) else {
        return webhook_error(StatusCode::NOT_FOUND, "Webhooks not configured");
    };
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());

    // Authenticate first: nothing of an unsigned body is parsed or logged.
    if !github_signature_is_valid(secret, header("X-Hub-Signature-256"), &body) {
        return webhook_error(StatusCode::UNAUTHORIZED, "Invalid webhook signature");
    }
    let Some(event_type) = header("X-GitHub-Event") else {
        return webhook_error(StatusCode::BAD_REQUEST, "Missing X-GitHub-Event header");
    };
    let Some(delivery) = header("X-GitHub-Delivery").filter(|d| !d.is_empty() && d.len() <= 128)
    else {
        return webhook_error(StatusCode::BAD_REQUEST, "Missing X-GitHub-Delivery header");
    };
    match first_delivery(
        state.postgres.pool(),
        "github",
        delivery,
        &body,
        is_org_sync_event(event_type),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return webhook_error(StatusCode::CONFLICT, "Delivery already received"),
        Err(err) => {
            tracing::error!(error = %err, "recording a webhook delivery failed");
            return webhook_error(StatusCode::INTERNAL_SERVER_ERROR, "Webhook storage failed");
        }
    }
    tracing::Span::current().record("event_type", event_type);

    if event_type == "ping" {
        return (StatusCode::OK, Json(json!({"status": "pong"}))).into_response();
    }
    if is_org_sync_event(event_type) {
        return handle_org_sync_webhook(&state, event_type, &body).await;
    }

    let Some(git_provider) = &state.git_provider else {
        return webhook_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Git provider not configured",
        );
    };

    let event = match git_provider
        .parse_webhook(event_type, header("X-Hub-Signature-256"), &body)
        .await
    {
        Ok(event) => event,
        Err(err) => {
            tracing::warn!("Webhook parse error: {:?}", err);
            return webhook_error(StatusCode::BAD_REQUEST, "Invalid webhook payload");
        }
    };

    handle_event(&state, event).await;

    (StatusCode::OK, Json(json!({"status": "ok"}))).into_response()
}

#[derive(Debug, Deserialize)]
struct OrgSyncWebhookPayload {
    action: String,
    #[serde(default)]
    member: Option<GitHubMember>,
    #[serde(default)]
    team: Option<GitHubTeamPayload>,
    #[serde(default)]
    membership: Option<GitHubMembershipPayload>,
    #[serde(default)]
    organization: Option<GitHubOrgPayload>,
}

#[derive(Debug, Deserialize)]
struct GitHubMember {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GitHubTeamPayload {
    slug: String,
    name: String,
    #[serde(default)]
    parent: Option<GitHubTeamParent>,
}

#[derive(Debug, Deserialize)]
struct GitHubTeamParent {
    slug: String,
}

#[derive(Debug, Deserialize)]
struct GitHubMembershipPayload {
    user: GitHubMember,
    team: GitHubTeamPayload,
    role: String,
}

#[derive(Debug, Deserialize)]
struct GitHubOrgPayload {
    login: String,
}

#[tracing::instrument(skip_all, fields(event_type, org_name))]
async fn handle_org_sync_webhook(
    state: &Arc<AppState>,
    event_type: &str,
    body: &[u8],
) -> axum::response::Response {
    let payload: OrgSyncWebhookPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(
                event_type,
                "Failed to parse org sync webhook payload: {err:?}"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid webhook payload"})),
            )
                .into_response();
        }
    };

    let org_name = payload
        .organization
        .as_ref()
        .map_or("unknown", |o| o.login.as_str());

    match event_type {
        "organization" => match payload.action.as_str() {
            "member_added" => {
                let login = payload.member.as_ref().map_or("?", |m| m.login.as_str());
                tracing::info!(org = org_name, member = login, "GitHub org member added");
            }
            "member_removed" => {
                let login = payload.member.as_ref().map_or("?", |m| m.login.as_str());
                tracing::info!(org = org_name, member = login, "GitHub org member removed");
            }
            action => {
                tracing::debug!(org = org_name, action, "Ignored organization event action");
                return (StatusCode::OK, Json(json!({"status": "ignored"}))).into_response();
            }
        },
        "team" => {
            let slug = payload.team.as_ref().map_or("?", |t| t.slug.as_str());
            let name = payload.team.as_ref().map_or("?", |t| t.name.as_str());
            match payload.action.as_str() {
                "created" => {
                    let parent = payload
                        .team
                        .as_ref()
                        .and_then(|t| t.parent.as_ref())
                        .map_or("(top-level)", |p| p.slug.as_str());
                    tracing::info!(org = org_name, slug, name, parent, "GitHub team created");
                }
                "deleted" => {
                    tracing::info!(org = org_name, slug, name, "GitHub team deleted");
                }
                "edited" => {
                    let parent = payload
                        .team
                        .as_ref()
                        .and_then(|t| t.parent.as_ref())
                        .map_or("(top-level)", |p| p.slug.as_str());
                    tracing::info!(
                        org = org_name,
                        slug,
                        name,
                        parent,
                        "GitHub team edited (possible reparent)"
                    );
                }
                action => {
                    tracing::debug!(org = org_name, slug, action, "Ignored team event action");
                    return (StatusCode::OK, Json(json!({"status": "ignored"}))).into_response();
                }
            }
        }
        "membership" => {
            if let Some(ref ms) = payload.membership {
                match payload.action.as_str() {
                    "added" => {
                        tracing::info!(
                            org = org_name,
                            user = %ms.user.login,
                            team = %ms.team.slug,
                            role = %ms.role,
                            "GitHub team membership added"
                        );
                    }
                    "removed" => {
                        tracing::info!(
                            org = org_name,
                            user = %ms.user.login,
                            team = %ms.team.slug,
                            "GitHub team membership removed"
                        );
                    }
                    action => {
                        tracing::debug!(org = org_name, action, "Ignored membership event action");
                        return (StatusCode::OK, Json(json!({"status": "ignored"})))
                            .into_response();
                    }
                }
            }
        }
        _ => {
            tracing::debug!(event_type, "Unhandled org sync event type");
            return (StatusCode::OK, Json(json!({"status": "ignored"}))).into_response();
        }
    }

    let sync = match schedule_org_sync(state, org_name).await {
        Ok(true) => "triggered",
        Ok(false) => "coalesced",
        Err(err) => {
            tracing::error!(error = %err, "scheduling the org sync failed");
            return webhook_error(StatusCode::INTERNAL_SERVER_ERROR, "Webhook storage failed");
        }
    };

    (StatusCode::OK, Json(json!({"status": "ok", "sync": sync}))).into_response()
}

/// Provider key of the pending org-sync markers in `webhook_deliveries`.
const SYNC_PENDING: &str = "github:sync-pending";

/// How long a webhook-triggered org sync waits for more deliveries of the
/// same organisation (`AETERNA_WEBHOOK_SYNC_DEBOUNCE_SECS`, default 10).
fn sync_debounce() -> std::time::Duration {
    let secs = std::env::var("AETERNA_WEBHOOK_SYNC_DEBOUNCE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(10);
    std::time::Duration::from_secs(secs)
}

/// How long after its debounce window a pending marker is taken to be
/// orphaned: the replica that held it restarted before running the sync.
const SYNC_ORPHANED_AFTER_SECS: f64 = 60.0;

/// Take over the pending org syncs whose replica did not run them: markers
/// older than the debounce window plus [`SYNC_ORPHANED_AFTER_SECS`], or only
/// the one of `org_name`. The claim removes the marker in one statement, so
/// of several replicas claiming at once exactly one gets each marker.
async fn claim_orphaned_org_syncs(
    pool: &sqlx::PgPool,
    org_name: Option<&str>,
    debounce: std::time::Duration,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "DELETE FROM webhook_deliveries \
          WHERE provider = $1 AND ($2::text IS NULL OR delivery_id = $2) \
            AND received_at < NOW() - make_interval(secs => $3) \
         RETURNING delivery_id",
    )
    .bind(SYNC_PENDING)
    .bind(org_name)
    .bind(debounce.as_secs_f64() + SYNC_ORPHANED_AFTER_SECS)
    .fetch_all(pool)
    .await
}

/// Record that an org sync of `org_name` is pending. `Ok(true)` when this
/// call now owns the sync (it must run it): the organisation had no pending
/// marker, or its marker was orphaned. `Ok(false)` when a live pending sync
/// covers this delivery.
async fn mark_org_sync_pending(
    pool: &sqlx::PgPool,
    org_name: &str,
    debounce: std::time::Duration,
) -> Result<bool, sqlx::Error> {
    // An orphaned marker would otherwise swallow this delivery.
    claim_orphaned_org_syncs(pool, Some(org_name), debounce).await?;
    Ok(sqlx::query(
        "INSERT INTO webhook_deliveries (provider, delivery_id) VALUES ($1, $2) \
         ON CONFLICT (provider, delivery_id) DO NOTHING",
    )
    .bind(SYNC_PENDING)
    .bind(org_name)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Schedule one org sync for `org_name`, debounced across replicas: the
/// first delivery records a pending marker (Postgres) and starts a sync
/// after the debounce window; later deliveries while it is pending are
/// covered by it (`Ok(false)`). The marker is removed just before the sync
/// reads the organisation, so a change after that schedules another sync:
/// nothing is lost. A marker left by a replica that restarted before its
/// sync ran is taken over, by the next delivery for the organisation or by
/// [`recover_orphaned_org_syncs`] on any replica: the sync is not dropped.
async fn schedule_org_sync(state: &Arc<AppState>, org_name: &str) -> Result<bool, sqlx::Error> {
    let debounce = sync_debounce();
    let scheduled = mark_org_sync_pending(state.postgres.pool(), org_name, debounce).await?;
    if scheduled {
        spawn_pending_org_sync(state.clone(), org_name.to_string(), debounce);
    }
    Ok(scheduled)
}

/// After `wait`, clear the pending marker of `org_name` and run its sync.
fn spawn_pending_org_sync(state: Arc<AppState>, org_name: String, wait: std::time::Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        if let Err(err) =
            sqlx::query("DELETE FROM webhook_deliveries WHERE provider = $1 AND delivery_id = $2")
                .bind(SYNC_PENDING)
                .bind(&org_name)
                .execute(state.postgres.pool())
                .await
        {
            tracing::warn!(error = %err, "clearing the pending org sync failed");
        }
        trigger_incremental_sync(&state, &org_name).await;
    });
}

/// Run the webhook-triggered org syncs that were pending on a replica which
/// restarted before running them. Called periodically on every replica; the
/// claim is atomic, so each orphaned sync runs once.
pub(crate) async fn recover_orphaned_org_syncs(state: &Arc<AppState>) {
    match claim_orphaned_org_syncs(state.postgres.pool(), None, sync_debounce()).await {
        Ok(orgs) => {
            for org_name in orgs {
                tracing::info!(org = %org_name, "running an org sync left pending by another replica");
                let state = state.clone();
                tokio::spawn(async move { trigger_incremental_sync(&state, &org_name).await });
            }
        }
        Err(err) => tracing::warn!(error = %err, "recovering pending org syncs failed"),
    }
}

#[tracing::instrument(skip_all, fields(org_name))]
async fn trigger_incremental_sync(state: &Arc<AppState>, org_name: &str) {
    tracing::info!(
        org = org_name,
        "Triggering incremental GitHub org sync from webhook"
    );

    let github_config = match super::admin_sync::build_github_config_from_env() {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!("Cannot trigger org sync — GitHub config not available: {err:?}");
            return;
        }
    };

    let tenant_id =
        match super::admin_sync::resolve_tenant_id_from_pool(state.postgres.pool()).await {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!("Cannot resolve tenant for org sync: {err:?}");
                return;
            }
        };

    tokio::spawn({
        let pool = state.postgres.pool().clone();
        async move {
            // One sync at a time across every replica. A sync that is
            // already running may have read the organisation before this
            // delivery's change, so this one waits for it rather than being
            // dropped (deliveries meanwhile are debounced into this one).
            let Some(lock) = acquire_sync_lock_waiting(&pool, &tenant_id).await else {
                tracing::warn!("GitHub org sync lock not available; webhook sync skipped");
                return;
            };
            match idp_sync::github::run_github_sync(&github_config, &pool, tenant_id).await {
                Ok(report) => {
                    tracing::info!(
                        users_created = report.users_created,
                        users_updated = report.users_updated,
                        groups_synced = report.groups_synced,
                        memberships_added = report.memberships_added,
                        "Webhook-triggered GitHub org sync completed"
                    );
                }
                Err(err) => {
                    tracing::warn!("Webhook-triggered GitHub org sync failed: {err:?}");
                }
            }
            lock.release().await;
        }
    });
}

/// The tenant sync lock ([`super::admin_sync::tenant_sync_lock_name`]),
/// shared with the admin sync routes, retried for up to ten minutes.
async fn acquire_sync_lock_waiting(
    pool: &sqlx::PgPool,
    tenant: &uuid::Uuid,
) -> Option<super::admin_sync::PgAdvisoryLock> {
    let name = super::admin_sync::tenant_sync_lock_name(tenant);
    for _ in 0..300 {
        match super::admin_sync::PgAdvisoryLock::try_acquire(pool, &name).await {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "org sync lock attempt failed"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    None
}

/// Derive the `TenantContext` for webhook-triggered governance events.
///
/// Webhook requests are authenticated by the HMAC signature over the raw
/// body, checked before any event is parsed ([`handle_github_webhook`]), not
/// by per-user bearer tokens.
/// The tenant for webhook events is resolved from the server's plugin auth
/// configuration in the same order as bootstrap: explicit `default_tenant_id`,
/// then the `AETERNA_DEFAULT_TENANT_ID` environment variable.
///
/// If no tenant is configured, the webhook event is published under the
/// hardcoded `"default"` tenant only as a last-resort operational fallback,
/// and a warning is emitted so operators know the deployment needs configuration.
fn webhook_tenant_context(state: &Arc<AppState>) -> TenantContext {
    let cfg = &state.plugin_auth_state.config;
    if let Some(tenant_id) = resolve_tenant_for_github_user("", cfg)
        && let (Some(tid), Some(uid)) = (
            mk_core::types::TenantId::new(tenant_id.clone()),
            mk_core::types::UserId::new("github-webhook".to_string()),
        )
    {
        return TenantContext::new(tid, uid);
    }
    tracing::warn!(
        "No tenant configured for webhook events; using default tenant.          Set AETERNA_DEFAULT_TENANT_ID or configure plugin_auth.default_tenant_id."
    );
    TenantContext::default()
}

#[tracing::instrument(skip_all)]
async fn handle_event(state: &Arc<AppState>, event: WebhookEvent) {
    let ctx = webhook_tenant_context(state);

    match event {
        WebhookEvent::PullRequestOpened { pr } => {
            tracing::info!(pr_number = pr.number, "PR opened: {}", pr.title);
            let _ = state
                .governance_engine
                .publish_event(GovernanceEvent::RequestCreated {
                    request_id: pr.number.to_string(),
                    request_type: "pull_request".to_string(),
                    title: pr.title,
                    tenant_id: ctx.tenant_id.clone(),
                    timestamp: chrono::Utc::now().timestamp(),
                })
                .await
                .map_err(|e| tracing::warn!("Failed to publish RequestCreated: {:?}", e));
        }
        WebhookEvent::PullRequestMerged {
            pr,
            merge_commit_sha,
        } => {
            tracing::info!(
                pr_number = pr.number,
                merge_sha = %merge_commit_sha,
                "PR merged: {}",
                pr.title
            );

            let _ = state
                .governance_engine
                .publish_event(GovernanceEvent::RequestApproved {
                    request_id: pr.number.to_string(),
                    approver_id: "github-webhook".to_string(),
                    fully_approved: true,
                    tenant_id: ctx.tenant_id.clone(),
                    timestamp: chrono::Utc::now().timestamp(),
                })
                .await
                .map_err(|e| tracing::warn!("Failed to publish RequestApproved: {:?}", e));

            let trigger = sync::state::SyncTrigger::CommitMismatch {
                last_commit: "unknown".to_string(),
                head_commit: merge_commit_sha,
            };
            tracing::info!("Webhook requested sync trigger: {:?}", trigger);

            if let Err(err) = state.sync_manager.run_sync_cycle(ctx, 0).await {
                tracing::warn!("Failed to run sync cycle after PR merge: {:?}", err);
            }
        }
        WebhookEvent::PullRequestClosed { pr } => {
            tracing::info!(
                pr_number = pr.number,
                "PR closed without merge: {}",
                pr.title
            );
            let _ = state
                .governance_engine
                .publish_event(GovernanceEvent::RequestRejected {
                    request_id: pr.number.to_string(),
                    rejector_id: "github-webhook".to_string(),
                    reason: "pull request closed without merge".to_string(),
                    tenant_id: ctx.tenant_id.clone(),
                    timestamp: chrono::Utc::now().timestamp(),
                })
                .await
                .map_err(|e| tracing::warn!("Failed to publish RequestRejected: {:?}", e));
        }
        WebhookEvent::Unknown { event_type } => {
            tracing::debug!("Ignored webhook event type: {}", event_type);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A delivery id is accepted once. A body already received is a replay
    /// under a new delivery id, except for the organisation events, whose
    /// payloads repeat (remove, add, remove again) and only schedule a sync.
    #[tokio::test]
    async fn a_repeated_body_is_a_replay_only_where_it_is_acted_on() {
        let Some(fx) = testing::postgres().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = sqlx::PgPool::connect(fx.url()).await.expect("pool");
        let run = uuid::Uuid::new_v4();
        let provider = format!("test-{run}");
        let removed = br#"{"action":"removed","membership":{"user":{"login":"m"}}}"#;
        let id = |n: u32| format!("{run}-{n}");

        assert!(
            first_delivery(&pool, &provider, &id(1), removed, true)
                .await
                .unwrap()
        );
        assert!(
            !first_delivery(&pool, &provider, &id(1), removed, true)
                .await
                .unwrap(),
            "a delivery id was accepted twice"
        );
        assert!(
            first_delivery(&pool, &provider, &id(2), removed, true)
                .await
                .unwrap(),
            "the second removal of the same member was dropped as a replay"
        );
        assert!(
            !first_delivery(&pool, &provider, &id(3), removed, false)
                .await
                .unwrap(),
            "a captured body was replayed as an event that is acted on"
        );
        // The refused delivery recorded nothing: its id is still unused.
        assert!(
            first_delivery(&pool, &provider, &id(3), b"another body", false)
                .await
                .unwrap()
        );
    }
    use crate::server::PluginAuthState;
    use crate::server::plugin_auth::{RefreshTokenStore, RefreshTokenStoreBackend};
    use agent_a2a::config::TrustedIdentityConfig;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use knowledge::governance::GovernanceEngine;
    use knowledge::manager::KnowledgeManager;
    use knowledge::repository::{GitRepository, RepositoryError};
    use knowledge::tenant_repo_resolver::TenantRepositoryResolver;
    use memory::manager::MemoryManager;
    use memory::reasoning::ReflectiveReasoner;
    use mk_core::traits::{AuthorizationService, KnowledgeRepository};
    use mk_core::types::{
        KnowledgeEntry, KnowledgeLayer, ReasoningTrace, Role, RoleIdentifier, UserId,
    };
    use std::collections::HashMap;
    use storage::secret_provider::LocalSecretProvider;
    use storage::tenant_config_provider::KubernetesTenantConfigProvider;
    use storage::tenant_store::{TenantRepositoryBindingStore, TenantStore};
    use sync::state_persister::FilePersister;
    use sync::websocket::{AuthToken, TokenValidator, WsResult, WsServer};
    use tower::ServiceExt;

    use crate::server::AppState;

    struct MockGitProvider;

    #[async_trait]
    impl knowledge::git_provider::GitProvider for MockGitProvider {
        async fn create_branch(
            &self,
            _name: &str,
            _from_sha: &str,
        ) -> Result<(), knowledge::git_provider::GitProviderError> {
            Err(knowledge::git_provider::GitProviderError::Api(
                "not implemented".to_string(),
            ))
        }

        async fn commit_to_branch(
            &self,
            _branch: &str,
            _path: &str,
            _content: &[u8],
            _message: &str,
        ) -> Result<String, knowledge::git_provider::GitProviderError> {
            Err(knowledge::git_provider::GitProviderError::Api(
                "not implemented".to_string(),
            ))
        }

        async fn create_pull_request(
            &self,
            _title: &str,
            _body: &str,
            _head: &str,
            _base: &str,
        ) -> Result<
            knowledge::git_provider::PullRequestInfo,
            knowledge::git_provider::GitProviderError,
        > {
            Err(knowledge::git_provider::GitProviderError::Api(
                "not implemented".to_string(),
            ))
        }

        async fn merge_pull_request(
            &self,
            _pr_number: u64,
            _merge_method: knowledge::git_provider::MergeMethod,
        ) -> Result<String, knowledge::git_provider::GitProviderError> {
            Err(knowledge::git_provider::GitProviderError::Api(
                "not implemented".to_string(),
            ))
        }

        async fn list_open_prs(
            &self,
            _head_prefix: Option<&str>,
        ) -> Result<
            Vec<knowledge::git_provider::PullRequestInfo>,
            knowledge::git_provider::GitProviderError,
        > {
            Ok(Vec::new())
        }

        async fn parse_webhook(
            &self,
            event_type: &str,
            signature: Option<&str>,
            _body: &[u8],
        ) -> Result<knowledge::git_provider::WebhookEvent, knowledge::git_provider::GitProviderError>
        {
            if signature != Some("sha256=valid") {
                return Err(knowledge::git_provider::GitProviderError::InvalidSignature);
            }

            if event_type != "pull_request" {
                return Ok(knowledge::git_provider::WebhookEvent::Unknown {
                    event_type: event_type.to_string(),
                });
            }

            Ok(knowledge::git_provider::WebhookEvent::PullRequestOpened {
                pr: knowledge::git_provider::PullRequestInfo {
                    number: 42,
                    title: "Test PR".to_string(),
                    body: None,
                    head_branch: "governance/test".to_string(),
                    base_branch: "main".to_string(),
                    state: knowledge::git_provider::PullRequestState::Open,
                    html_url: "https://example.invalid/pull/42".to_string(),
                    merged: false,
                    merge_commit_sha: None,
                },
            })
        }

        async fn get_default_branch_sha(
            &self,
        ) -> Result<String, knowledge::git_provider::GitProviderError> {
            Ok("sha".to_string())
        }

        async fn get_installation_token(
            &self,
        ) -> Result<String, knowledge::git_provider::GitProviderError> {
            Ok("mock-token".to_string())
        }
    }

    struct MockRepo;

    #[async_trait]
    impl KnowledgeRepository for MockRepo {
        type Error = RepositoryError;

        async fn get(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _path: &str,
        ) -> Result<Option<KnowledgeEntry>, Self::Error> {
            Ok(None)
        }

        async fn store(
            &self,
            _ctx: TenantContext,
            _entry: KnowledgeEntry,
            _message: &str,
        ) -> Result<String, Self::Error> {
            Ok("mock-commit".to_string())
        }

        async fn list(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _prefix: &str,
        ) -> Result<Vec<KnowledgeEntry>, Self::Error> {
            Ok(Vec::new())
        }

        async fn delete(
            &self,
            _ctx: TenantContext,
            _layer: KnowledgeLayer,
            _path: &str,
            _message: &str,
        ) -> Result<String, Self::Error> {
            Ok("mock-commit".to_string())
        }

        async fn get_head_commit(
            &self,
            _ctx: TenantContext,
        ) -> Result<Option<String>, Self::Error> {
            Ok(None)
        }

        async fn get_affected_items(
            &self,
            _ctx: TenantContext,
            _since_commit: &str,
        ) -> Result<Vec<(KnowledgeLayer, String)>, Self::Error> {
            Ok(Vec::new())
        }

        async fn search(
            &self,
            _ctx: TenantContext,
            _query: &str,
            _layers: Vec<KnowledgeLayer>,
            _limit: usize,
        ) -> Result<Vec<KnowledgeEntry>, Self::Error> {
            Ok(Vec::new())
        }

        fn root_path(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    struct MockAuth;

    #[async_trait]
    impl AuthorizationService for MockAuth {
        type Error = anyhow::Error;

        async fn check_permission(
            &self,
            _ctx: &TenantContext,
            _action: &str,
            _resource: &str,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn get_user_roles(
            &self,
            _ctx: &TenantContext,
        ) -> Result<Vec<RoleIdentifier>, Self::Error> {
            Ok(vec![Role::Admin.into()])
        }

        async fn assign_role(
            &self,
            _ctx: &TenantContext,
            _user_id: &UserId,
            _role: RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn remove_role(
            &self,
            _ctx: &TenantContext,
            _user_id: &UserId,
            _role: RoleIdentifier,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    struct TestNoopReasoner;

    #[async_trait]
    impl ReflectiveReasoner for TestNoopReasoner {
        async fn reason(
            &self,
            query: &str,
            _context_summary: Option<&str>,
        ) -> anyhow::Result<ReasoningTrace> {
            let now = chrono::Utc::now();
            Ok(ReasoningTrace {
                strategy: mk_core::types::ReasoningStrategy::SemanticOnly,
                thought_process: "test".to_string(),
                refined_query: Some(query.to_string()),
                start_time: now,
                end_time: now,
                timed_out: false,
                duration_ms: 0,
                metadata: HashMap::new(),
            })
        }
    }

    struct MockTokenValidator;

    #[async_trait]
    impl TokenValidator for MockTokenValidator {
        async fn validate(&self, token: &str) -> WsResult<AuthToken> {
            Ok(AuthToken {
                user_id: token.to_string(),
                tenant_id: "default".to_string(),
                permissions: vec!["read".to_string(), "write".to_string()],
                expires_at: chrono::Utc::now().timestamp() + 3600,
            })
        }
    }

    async fn test_state(
        git_provider: Option<Arc<dyn knowledge::git_provider::GitProvider>>,
        webhook_secret: Option<String>,
    ) -> Arc<AppState> {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://postgres:postgres@localhost:5432/aeterna")
            .expect("lazy pg");
        let postgres = Arc::new(storage::postgres::PostgresBackend::from_pool(lazy_pool));
        let governance_engine = Arc::new(GovernanceEngine::new());
        let git_repo = Arc::new(GitRepository::new(tempdir.path()).expect("git repo"));
        let knowledge_manager = Arc::new(KnowledgeManager::new(
            git_repo.clone(),
            governance_engine.clone(),
        ));
        let memory_manager = Arc::new(MemoryManager::new());
        let sync_manager = Arc::new(
            sync::bridge::SyncManager::new(
                memory_manager.clone(),
                knowledge_manager.clone(),
                config::config::DeploymentConfig::default(),
                None,
                Arc::new(FilePersister::new(std::env::temp_dir())),
                None,
            )
            .await
            .expect("sync manager"),
        );
        let auth_service: Arc<dyn AuthorizationService<Error = anyhow::Error> + Send + Sync> =
            Arc::new(MockAuth);
        let governance_dashboard = Arc::new(knowledge::api::GovernanceDashboardApi::new(
            governance_engine.clone(),
            postgres.clone(),
            config::config::DeploymentConfig::default(),
        ));
        let mcp_server = Arc::new(tools::server::McpServer::new(
            memory_manager.clone(),
            sync_manager.clone(),
            knowledge_manager.clone(),
            git_repo.clone(),
            postgres.clone(),
            governance_engine.clone(),
            Arc::new(TestNoopReasoner),
            auth_service.clone(),
            None,
            None,
            None,
        ));
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let tenant_store = Arc::new(TenantStore::new(postgres.pool().clone()));
        let tenant_repository_binding_store =
            Arc::new(TenantRepositoryBindingStore::new(postgres.pool().clone()));
        let git_provider_connection_registry = Arc::new(
            storage::git_provider_connection_store::InMemoryGitProviderConnectionStore::new(),
        );
        let tenant_repo_resolver = Arc::new(
            TenantRepositoryResolver::new(
                tenant_repository_binding_store.clone(),
                std::env::temp_dir(),
                Arc::new(LocalSecretProvider::new(HashMap::new())),
            )
            .with_connection_registry(git_provider_connection_registry.clone()),
        );

        Arc::new(AppState {
            config: Arc::new(config::Config::default()),
            postgres: postgres.clone(),
            memory_manager,
            knowledge_manager,
            knowledge_repository: Arc::new(MockRepo),
            governance_engine,
            governance_dashboard,
            auth_service,
            mcp_server,
            sync_manager,
            git_provider,
            webhook_secret,
            event_publisher: None,
            graph_store: None,
            governance_storage: None,
            reasoner: None,
            ws_server: Arc::new(WsServer::new(Arc::new(MockTokenValidator))),
            a2a_config: Arc::new(agent_a2a::Config::default()),
            a2a_auth_state: Arc::new(agent_a2a::AuthState {
                api_key: None,
                jwt_secret: None,
                enabled: false,
                trusted_identity: TrustedIdentityConfig::default(),
            }),
            plugin_auth_state: Arc::new(PluginAuthState {
                config: config::PluginAuthConfig::default(),
                postgres: Some(postgres.clone()),
                refresh_store: RefreshTokenStoreBackend::InMemory(RefreshTokenStore::new()),
            }),
            k8s_auth_config: config::KubernetesAuthConfig::default(),
            idp_config: None,
            idp_sync_service: None,
            idp_client: None,
            shutdown_tx: Arc::new(shutdown_tx),
            tenant_store,
            tenant_repository_binding_store,
            tenant_repo_resolver,
            tenant_config_provider: Arc::new(
                KubernetesTenantConfigProvider::new_in_memory_for_tests("default".to_string()),
            ),
            provider_registry: Arc::new(memory::provider_registry::TenantProviderRegistry::new(
                None, None,
            )),
            git_provider_connection_registry,
            redis_conn: None,
            redis_url: None,
            tenant_runtime_state: std::sync::Arc::new(
                crate::server::tenant_runtime_state::TenantRuntimeRegistry::new(),
            ),
            bootstrap_tracker: std::sync::Arc::new(
                crate::server::bootstrap_tracker::BootstrapTracker::new(),
            ),
        })
    }

    fn sign(secret: &str, body: &str) -> String {
        use hmac::{KeyInit, Mac};
        let mut mac =
            hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
        mac.update(body.as_bytes());
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    async fn post(state: Arc<AppState>, headers: &[(&str, String)], body: &str) -> StatusCode {
        let mut request = Request::builder().method("POST").uri("/webhooks/github");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        router(state)
            .oneshot(request.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response")
            .status()
    }

    /// F8: every event type, the org-sync ones included, needs a valid
    /// signature over the body before anything is parsed.
    #[tokio::test]
    async fn every_event_needs_a_valid_signature() {
        let body = r#"{"action":"added"}"#;
        for event in [
            "pull_request",
            "membership",
            "member",
            "team",
            "organization",
        ] {
            for signature in [
                None,
                Some("sha256=invalid".to_string()),
                Some(sign("wrong", body)),
            ] {
                let state = test_state(
                    Some(Arc::new(MockGitProvider)),
                    Some("configured-secret".to_string()),
                )
                .await;
                let mut headers = vec![
                    ("X-GitHub-Event", event.to_string()),
                    ("X-GitHub-Delivery", "d-1".to_string()),
                ];
                if let Some(signature) = signature.clone() {
                    headers.push(("X-Hub-Signature-256", signature));
                }
                assert_eq!(
                    post(state, &headers, body).await,
                    StatusCode::UNAUTHORIZED,
                    "{event} with {signature:?}"
                );
            }
        }
    }

    /// A correctly signed delivery passes authentication and is then
    /// checked for its event and delivery id.
    #[tokio::test]
    async fn a_signed_delivery_needs_an_event_and_a_delivery_id() {
        let body = r#"{"action":"opened"}"#;
        let state = test_state(
            Some(Arc::new(MockGitProvider)),
            Some("configured-secret".to_string()),
        )
        .await;
        let signature = sign("configured-secret", body);
        assert_eq!(
            post(
                state.clone(),
                &[("X-Hub-Signature-256", signature.clone())],
                body
            )
            .await,
            StatusCode::BAD_REQUEST,
            "no event"
        );
        assert_eq!(
            post(
                state,
                &[
                    ("X-Hub-Signature-256", signature),
                    ("X-GitHub-Event", "pull_request".to_string()),
                ],
                body
            )
            .await,
            StatusCode::BAD_REQUEST,
            "no delivery id"
        );
    }

    #[tokio::test]
    async fn webhook_not_configured_returns_404() {
        let state = test_state(Some(Arc::new(MockGitProvider)), None).await;
        let app = router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhooks/github")
                    .header("X-GitHub-Event", "pull_request")
                    .header("X-Hub-Signature-256", "sha256=valid")
                    .body(Body::from(r#"{"action":"opened"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// A pending org sync whose replica restarted is not dropped: once the
    /// marker is orphaned, exactly one claimer takes it over, and a new
    /// delivery for the organisation owns a sync again.
    #[tokio::test]
    async fn an_orphaned_pending_org_sync_is_taken_over_once() {
        let Some(fx) = testing::postgres().await else {
            eprintln!("skipping: requires Docker (Postgres)");
            return;
        };
        let pool = sqlx::PgPool::connect(fx.url()).await.expect("pool");
        let debounce = std::time::Duration::from_secs(10);
        let org = format!("org-{}", uuid::Uuid::new_v4());
        let other = format!("org-{}", uuid::Uuid::new_v4());

        assert!(mark_org_sync_pending(&pool, &org, debounce).await.unwrap());
        assert!(
            !mark_org_sync_pending(&pool, &org, debounce).await.unwrap(),
            "a delivery within the window scheduled a second sync"
        );
        assert!(
            !claim_orphaned_org_syncs(&pool, None, debounce)
                .await
                .unwrap()
                .contains(&org),
            "a live pending sync was taken over"
        );

        // The replica holding both syncs restarts: the markers age.
        assert!(
            mark_org_sync_pending(&pool, &other, debounce)
                .await
                .unwrap()
        );
        sqlx::query(
            "UPDATE webhook_deliveries SET received_at = NOW() - INTERVAL '5 minutes' \
              WHERE provider = $1 AND delivery_id = ANY($2)",
        )
        .bind(SYNC_PENDING)
        .bind(vec![org.clone(), other.clone()])
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            mark_org_sync_pending(&pool, &org, debounce).await.unwrap(),
            "a delivery was swallowed by an orphaned marker"
        );
        let (a, b) = tokio::join!(
            claim_orphaned_org_syncs(&pool, None, debounce),
            claim_orphaned_org_syncs(&pool, None, debounce)
        );
        let claims = [a.unwrap(), b.unwrap()].concat();
        assert_eq!(
            claims.iter().filter(|o| **o == other).count(),
            1,
            "an orphaned sync was not run exactly once"
        );
        assert!(!claims.contains(&org));
    }
}
