use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

use crate::config::{RoleMapping, TrustedIdentityConfig};

#[derive(Debug, Clone)]
pub struct TenantContext {
    pub tenant_id: String,
    pub user_id: Option<String>,
    pub agent_id: Option<String>,
    pub user_email: Option<String>,
    pub groups: Vec<String>,
    pub roles: Vec<String>,
}

impl TenantContext {
    pub fn from_headers(request: &Request) -> Option<Self> {
        Self::from_standard_headers(request.headers())
    }

    pub fn from_standard_headers(headers: &HeaderMap) -> Option<Self> {
        let tenant_id = header_value(headers, "x-tenant-id")?;

        let user_id = header_value(headers, "x-user-id");

        let agent_id = header_value(headers, "x-agent-id");

        Some(Self {
            tenant_id,
            user_id,
            agent_id,
            user_email: None,
            groups: Vec::new(),
            roles: Vec::new(),
        })
    }

    pub fn from_trusted_identity_headers(
        headers: &HeaderMap,
        config: &TrustedIdentityConfig,
    ) -> Option<Self> {
        let tenant_hint = header_value(headers, &config.tenant_header)?;
        let user_id = header_value(headers, &config.user_header)?;
        let user_email = header_value(headers, &config.email_header)?;
        let groups = header_value(headers, &config.groups_header)
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|group| !group.is_empty())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let tenant_id = config.resolve_tenant(&tenant_hint, &user_email)?;
        let roles = config.resolve_roles(&groups)?;

        Some(Self {
            tenant_id,
            user_id: Some(user_id),
            agent_id: None,
            user_email: Some(user_email),
            groups,
            roles,
        })
    }

    pub fn has_trusted_identity_headers(
        headers: &HeaderMap,
        config: &TrustedIdentityConfig,
    ) -> bool {
        [
            config.proxy_header.as_str(),
            config.tenant_header.as_str(),
            config.user_header.as_str(),
            config.email_header.as_str(),
            config.groups_header.as_str(),
        ]
        .iter()
        .any(|header| headers.contains_key(*header))
    }

    /// Whether the trusted proxy marked the request: its marker header
    /// carries the configured value. A wildcard or empty value proves
    /// nothing (any client can send the header) and never verifies.
    pub fn trusted_proxy_verified(headers: &HeaderMap, config: &TrustedIdentityConfig) -> bool {
        proxy_marker_is_usable(&config.proxy_header_value)
            && header_value(headers, &config.proxy_header)
                .is_some_and(|value| value == config.proxy_header_value)
    }

    pub fn from_auth_header(auth_header: &str) -> Option<Self> {
        if let Some(token) = auth_header.strip_prefix("Bearer ") {
            Self::from_jwt(token)
        } else {
            None
        }
    }

    fn from_jwt(_token: &str) -> Option<Self> {
        None
    }
}

impl TrustedIdentityConfig {
    fn resolve_tenant(&self, tenant_hint: &str, user_email: &str) -> Option<String> {
        let candidate = self
            .tenant_mapping
            .pattern
            .replace("{tenant}", tenant_hint)
            .replace("{email}", user_email);

        let resolved = if candidate.trim().is_empty() {
            self.tenant_mapping.default_tenant.clone()?
        } else {
            candidate
        };

        let normalized = resolved.trim().to_string();
        if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        }
    }

    fn resolve_roles(&self, groups: &[String]) -> Option<Vec<String>> {
        let roles = self
            .role_mappings
            .iter()
            .filter(|mapping| groups.iter().any(|group| group == &mapping.group))
            .flat_map(|mapping| mapping.roles.iter().cloned())
            .fold(Vec::<String>::new(), |mut acc, role| {
                if !acc.contains(&role) {
                    acc.push(role);
                }
                acc
            });

        if roles.is_empty() { None } else { Some(roles) }
    }
}

/// A proxy marker value that only the trusted proxy can know: not empty and
/// not the wildcard.
fn proxy_marker_is_usable(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value != "*"
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

#[derive(Clone)]
pub struct AuthState {
    pub api_key: Option<String>,
    pub jwt_secret: Option<String>,
    pub enabled: bool,
    pub trusted_identity: TrustedIdentityConfig,
}

impl AuthState {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }

        if self.api_key.is_some() {
            return Ok(());
        }

        if self.trusted_identity.enabled {
            if self.trusted_identity.proxy_header.trim().is_empty()
                || self.trusted_identity.tenant_header.trim().is_empty()
                || self.trusted_identity.user_header.trim().is_empty()
                || self.trusted_identity.email_header.trim().is_empty()
                || self.trusted_identity.groups_header.trim().is_empty()
            {
                anyhow::bail!(
                    "Trusted identity auth is enabled but one or more required header names are empty."
                );
            }
            if !proxy_marker_is_usable(&self.trusted_identity.proxy_header_value) {
                anyhow::bail!(
                    "Trusted identity auth needs a proxy marker value only the proxy sends \
                     (AGENT_A2A_AUTH_TRUSTED_PROXY_HEADER_VALUE); a wildcard or empty value is refused."
                );
            }
            if self
                .trusted_identity
                .tenant_mapping
                .pattern
                .trim()
                .is_empty()
                && self
                    .trusted_identity
                    .tenant_mapping
                    .default_tenant
                    .is_none()
            {
                anyhow::bail!(
                    "Trusted identity auth is enabled but no tenant mapping pattern or default tenant is configured."
                );
            }
            if self.trusted_identity.role_mappings.is_empty() {
                anyhow::bail!(
                    "Trusted identity auth is enabled but no Okta group-to-role mappings are configured."
                );
            }
            for RoleMapping { group, roles } in &self.trusted_identity.role_mappings {
                if group.trim().is_empty()
                    || roles.is_empty()
                    || roles.iter().any(|role| role.trim().is_empty())
                {
                    anyhow::bail!(
                        "Trusted identity auth has an invalid role mapping with an empty group or role."
                    );
                }
            }
            return Ok(());
        }

        if self.jwt_secret.is_some() {
            anyhow::bail!(
                "JWT auth is configured but not yet implemented. Set AGENT_A2A_AUTH_API_KEY or disable auth."
            );
        }

        anyhow::bail!(
            "Authentication is enabled but no supported auth backend is configured. Set AGENT_A2A_AUTH_API_KEY or disable auth."
        )
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.validate().is_ok()
    }
}

pub async fn auth_middleware(
    State(state): State<Arc<AuthState>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if !state.enabled {
        return Ok(next.run(request).await);
    }

    if let Some(api_key) = &state.api_key {
        if let Some(auth_header) = request.headers().get(AUTHORIZATION)
            && let Ok(auth_str) = auth_header.to_str()
            && auth_str == format!("Bearer {api_key}")
        {
            return Ok(next.run(request).await);
        }
        return Err(StatusCode::UNAUTHORIZED);
    }

    if state.trusted_identity.enabled {
        let headers = request.headers();
        if !TenantContext::has_trusted_identity_headers(headers, &state.trusted_identity) {
            return Err(StatusCode::UNAUTHORIZED);
        }

        if !TenantContext::trusted_proxy_verified(headers, &state.trusted_identity) {
            return Err(StatusCode::UNAUTHORIZED);
        }

        if TenantContext::from_trusted_identity_headers(headers, &state.trusted_identity).is_none()
        {
            return Err(StatusCode::UNAUTHORIZED);
        }

        return Ok(next.run(request).await);
    }

    // Auth is enabled but no api_key configured → JWT mode, which is not yet implemented.
    // Reject all requests rather than allowing them through silently.
    Err(StatusCode::UNAUTHORIZED)
}

/// The single identity extractor of the A2A agent. With authentication on,
/// the tenant comes only from a trusted identity the proxy marked
/// ([`TenantContext::trusted_proxy_verified`]); an API key names no tenant,
/// so none is set. Only with authentication off (development) do the plain
/// `x-tenant-id` / `x-user-id` headers name it.
pub async fn tenant_context_middleware(mut request: Request, next: Next) -> Response {
    let auth_state = request.extensions().get::<Arc<AuthState>>().cloned();
    let tenant_context = match auth_state {
        Some(auth) if auth.enabled => {
            if auth.trusted_identity.enabled
                && TenantContext::trusted_proxy_verified(request.headers(), &auth.trusted_identity)
            {
                TenantContext::from_trusted_identity_headers(
                    request.headers(),
                    &auth.trusted_identity,
                )
            } else {
                None
            }
        }
        // No auth state configured, or authentication off: development.
        _ => TenantContext::from_headers(&request),
    };
    if let Some(tenant_context) = tenant_context {
        request.extensions_mut().insert(tenant_context);
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::AuthState;
    use crate::config::{RoleMapping, TrustedIdentityConfig};

    #[test]
    fn test_auth_state_validate_disabled_auth() {
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: false,
            trusted_identity: TrustedIdentityConfig::default(),
        };

        assert!(state.validate().is_ok());
        assert!(state.is_ready());
    }

    #[test]
    fn test_auth_state_validate_api_key_auth() {
        let state = AuthState {
            api_key: Some("secret".to_string()),
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig::default(),
        };

        assert!(state.validate().is_ok());
        assert!(state.is_ready());
    }

    #[test]
    fn test_auth_state_validate_rejects_unimplemented_jwt_mode() {
        let state = AuthState {
            api_key: None,
            jwt_secret: Some("jwt-secret".to_string()),
            enabled: true,
            trusted_identity: TrustedIdentityConfig::default(),
        };

        let err = state
            .validate()
            .expect_err("jwt-only auth must be rejected");
        assert!(
            err.to_string()
                .contains("JWT auth is configured but not yet implemented")
        );
        assert!(!state.is_ready());
    }

    #[test]
    fn test_auth_state_validate_rejects_missing_backend() {
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig::default(),
        };

        let err = state
            .validate()
            .expect_err("enabled auth without backend must be rejected");
        assert!(
            err.to_string()
                .contains("no supported auth backend is configured")
        );
        assert!(!state.is_ready());
    }

    #[test]
    fn test_auth_state_validate_trusted_identity_auth() {
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig {
                enabled: true,
                proxy_header_value: "proxy-secret".to_string(),
                role_mappings: vec![RoleMapping {
                    group: "aeterna-users".to_string(),
                    roles: vec!["viewer".to_string()],
                }],
                ..TrustedIdentityConfig::default()
            },
        };

        assert!(state.validate().is_ok());
        assert!(state.is_ready());
    }

    #[test]
    fn test_auth_state_validate_rejects_missing_role_mappings() {
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig {
                enabled: true,
                proxy_header_value: "proxy-secret".to_string(),
                ..TrustedIdentityConfig::default()
            },
        };

        let err = state
            .validate()
            .expect_err("missing role mappings must fail closed");
        assert!(err.to_string().contains("group-to-role mappings"));
    }

    /// A proxy marker any client can send is no proof the trusted proxy
    /// set the identity headers: the wildcard is refused.
    #[test]
    fn test_auth_state_validate_refuses_a_wildcard_proxy_marker() {
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig {
                enabled: true,
                proxy_header_value: "*".to_string(),
                role_mappings: vec![RoleMapping {
                    group: "aeterna-users".to_string(),
                    roles: vec!["viewer".to_string()],
                }],
                ..TrustedIdentityConfig::default()
            },
        };
        let err = state
            .validate()
            .expect_err("a wildcard proxy marker must fail closed");
        assert!(err.to_string().contains("proxy marker"), "{err}");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-auth-request-email",
            "anyone@example.com".parse().unwrap(),
        );
        assert!(!super::TenantContext::trusted_proxy_verified(
            &headers,
            &state.trusted_identity
        ));
    }

    async fn tenant_seen(auth_state: AuthState, headers: &[(&str, &str)]) -> String {
        use axum::{Extension, Router, body::Body, http::Request, routing::get};
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/t",
                get(|ctx: Option<Extension<super::TenantContext>>| async move {
                    ctx.map(|Extension(c)| c.tenant_id).unwrap_or_default()
                }),
            )
            .layer(axum::middleware::from_fn(super::tenant_context_middleware))
            .layer(Extension(std::sync::Arc::new(auth_state)));
        let mut req = Request::builder().uri("/t");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// With authentication on, the tenant is never what a request header
    /// says: an API key names no tenant, and only the verified trusted
    /// identity resolves one.
    #[tokio::test]
    async fn test_authenticated_requests_never_take_the_tenant_from_headers() {
        let api_key = AuthState {
            api_key: Some("k".to_string()),
            jwt_secret: None,
            enabled: true,
            trusted_identity: TrustedIdentityConfig::default(),
        };
        assert_eq!(
            tenant_seen(api_key, &[("x-tenant-id", "tenant-1"), ("x-user-id", "u")]).await,
            "",
            "an API-key request chose its tenant by header"
        );

        let trusted = TrustedIdentityConfig {
            enabled: true,
            proxy_header: "x-aeterna-authenticated".to_string(),
            proxy_header_value: "proxy-secret".to_string(),
            role_mappings: vec![RoleMapping {
                group: "aeterna-users".to_string(),
                roles: vec!["viewer".to_string()],
            }],
            ..TrustedIdentityConfig::default()
        };
        let state = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: true,
            trusted_identity: trusted,
        };
        let identity = [
            ("x-auth-request-email", "alice@example.com"),
            ("x-auth-request-user", "okta|alice"),
            ("x-auth-request-groups", "aeterna-users"),
            ("x-tenant-id", "tenant-1"),
        ];
        assert_eq!(
            tenant_seen(state.clone(), &identity).await,
            "",
            "an unverified trusted identity resolved a tenant"
        );
        let mut verified = identity.to_vec();
        verified.push(("x-aeterna-authenticated", "proxy-secret"));
        assert_eq!(tenant_seen(state, &verified).await, "tenant-1");

        // Development only (authentication off): the headers name the tenant.
        let dev = AuthState {
            api_key: None,
            jwt_secret: None,
            enabled: false,
            trusted_identity: TrustedIdentityConfig::default(),
        };
        assert_eq!(
            tenant_seen(dev, &[("x-tenant-id", "tenant-1")]).await,
            "tenant-1"
        );
    }
}
