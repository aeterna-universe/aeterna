//! Postgres implementation of [`mk_core::authz::GrantStore`].
//!
//! Reads `user_roles` and the unit hierarchy (`organizational_units`, and the
//! `organizations`/`teams`/`projects` tables that identity-provider sync
//! fills) from the shared database, so every replica decides alike. Neither
//! table is RLS-gated; the queries filter on `tenant_id` explicitly.

use async_trait::async_trait;
use mk_core::authz::{AuthzError, GrantStore};
use mk_core::types::{INSTANCE_SCOPE_TENANT_ID, RoleIdentifier};
use sqlx::{PgConnection, Row};

use crate::governance::GovernanceStorage;
use crate::postgres::{PostgresBackend, PostgresError};

fn store_err(e: impl std::fmt::Display) -> AuthzError {
    AuthzError::Store(e.to_string())
}

/// `(unit_id, role)` rows of `user_id` in `tenant_id`.
pub async fn grants_in_tenant(
    conn: &mut PgConnection,
    user_id: &str,
    tenant_id: &str,
) -> Result<Vec<(String, RoleIdentifier)>, sqlx::Error> {
    let rows =
        sqlx::query("SELECT unit_id, role FROM user_roles WHERE user_id = $1 AND tenant_id = $2")
            .bind(user_id)
            .bind(tenant_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("unit_id"),
                RoleIdentifier::from_str_flexible(&r.get::<String, _>("role")),
            )
        })
        .collect())
}

/// Whether `user_id` holds PlatformAdmin in the instance scope.
pub async fn is_instance_platform_admin(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM user_roles
          WHERE user_id = $1 AND tenant_id = $2 AND lower(role) = 'platformadmin'
          LIMIT 1",
    )
    .bind(user_id)
    .bind(INSTANCE_SCOPE_TENANT_ID)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The unit and its ancestors, nearest first, ending with the tenant id.
pub async fn unit_chain(
    conn: &mut PgConnection,
    tenant_id: &str,
    unit_id: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    if unit_id == tenant_id {
        return Ok(Some(vec![tenant_id.to_string()]));
    }
    if unit_id == INSTANCE_SCOPE_TENANT_ID || tenant_id == INSTANCE_SCOPE_TENANT_ID {
        return Ok(None);
    }
    let rows = sqlx::query(
        "WITH RECURSIVE chain AS (
             SELECT id, parent_id, 0 AS depth
               FROM organizational_units
              WHERE id = $1 AND tenant_id = $2
             UNION ALL
             SELECT u.id, u.parent_id, c.depth + 1
               FROM organizational_units u
               JOIN chain c ON u.id = c.parent_id
              WHERE u.tenant_id = $2 AND c.depth < 16
         )
         SELECT id FROM chain ORDER BY depth",
    )
    .bind(unit_id)
    .bind(tenant_id)
    .fetch_all(&mut *conn)
    .await?;
    if !rows.is_empty() {
        let mut chain: Vec<String> = rows.iter().map(|r| r.get::<String, _>("id")).collect();
        chain.push(tenant_id.to_string());
        return Ok(Some(chain));
    }
    legacy_chain(conn, tenant_id, unit_id).await
}

/// Chain through the `organizations`/`teams`/`projects` tables.
async fn legacy_chain(
    conn: &mut PgConnection,
    tenant_id: &str,
    unit_id: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let (Ok(tenant), Ok(unit)) = (
        uuid::Uuid::parse_str(tenant_id),
        uuid::Uuid::parse_str(unit_id),
    ) else {
        return Ok(None);
    };
    let row = sqlx::query(
        "SELECT ARRAY[p.id::text, t.id::text, o.id::text] AS chain
           FROM projects p JOIN teams t ON t.id = p.team_id JOIN organizations o ON o.id = t.org_id
          WHERE p.id = $2 AND o.tenant_id = $1
            AND p.deleted_at IS NULL AND t.deleted_at IS NULL AND o.deleted_at IS NULL
         UNION ALL
         SELECT ARRAY[t.id::text, o.id::text]
           FROM teams t JOIN organizations o ON o.id = t.org_id
          WHERE t.id = $2 AND o.tenant_id = $1 AND t.deleted_at IS NULL AND o.deleted_at IS NULL
         UNION ALL
         SELECT ARRAY[o.id::text]
           FROM organizations o
          WHERE o.id = $2 AND o.tenant_id = $1 AND o.deleted_at IS NULL
         LIMIT 1",
    )
    .bind(tenant)
    .bind(unit)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| {
        let mut chain: Vec<String> = r.get("chain");
        chain.push(tenant_id.to_string());
        chain
    }))
}

/// Distinct effective holders of TenantAdmin in `tenant_id`: a row on the
/// tenant itself, held by a user who can log in: active, not deactivated by
/// the identity provider, not deleted (as migration 067 counts them).
pub async fn tenant_admin_count(
    conn: &mut PgConnection,
    tenant_id: &str,
) -> Result<usize, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT r.user_id) FROM user_roles r
           JOIN users u ON u.id::text = r.user_id
          WHERE r.tenant_id = $1 AND r.unit_id = r.tenant_id
            AND lower(r.role) = 'tenantadmin'
            AND u.status = 'active' AND u.is_active AND u.deleted_at IS NULL",
    )
    .bind(tenant_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(usize::try_from(n).unwrap_or(0))
}

macro_rules! via_bootstrap {
    ($backend:expr, |$conn:ident| $body:expr) => {
        $backend
            .with_bootstrap_context(move |tx| {
                Box::pin(async move {
                    let $conn: &mut PgConnection = &mut **tx;
                    $body.await.map_err(PostgresError::from)
                })
            })
            .await
            .map_err(store_err)
    };
}

#[async_trait]
impl GrantStore for PostgresBackend {
    async fn grants_in_tenant(
        &self,
        user_id: &str,
        tenant_id: &str,
    ) -> Result<Vec<(String, RoleIdentifier)>, AuthzError> {
        let (u, t) = (user_id.to_string(), tenant_id.to_string());
        via_bootstrap!(self, |conn| grants_in_tenant(conn, &u, &t))
    }

    async fn is_instance_platform_admin(&self, user_id: &str) -> Result<bool, AuthzError> {
        let u = user_id.to_string();
        via_bootstrap!(self, |conn| is_instance_platform_admin(conn, &u))
    }

    async fn unit_chain(
        &self,
        tenant_id: &str,
        unit_id: &str,
    ) -> Result<Option<Vec<String>>, AuthzError> {
        let (t, u) = (tenant_id.to_string(), unit_id.to_string());
        via_bootstrap!(self, |conn| unit_chain(conn, &t, &u))
    }

    async fn tenant_admin_count(&self, tenant_id: &str) -> Result<usize, AuthzError> {
        let t = tenant_id.to_string();
        via_bootstrap!(self, |conn| tenant_admin_count(conn, &t))
    }
}

#[async_trait]
impl GrantStore for GovernanceStorage {
    async fn grants_in_tenant(
        &self,
        user_id: &str,
        tenant_id: &str,
    ) -> Result<Vec<(String, RoleIdentifier)>, AuthzError> {
        let mut conn = self.pool().acquire().await.map_err(store_err)?;
        grants_in_tenant(&mut conn, user_id, tenant_id)
            .await
            .map_err(store_err)
    }

    async fn is_instance_platform_admin(&self, user_id: &str) -> Result<bool, AuthzError> {
        let mut conn = self.pool().acquire().await.map_err(store_err)?;
        is_instance_platform_admin(&mut conn, user_id)
            .await
            .map_err(store_err)
    }

    async fn unit_chain(
        &self,
        tenant_id: &str,
        unit_id: &str,
    ) -> Result<Option<Vec<String>>, AuthzError> {
        let mut conn = self.pool().acquire().await.map_err(store_err)?;
        unit_chain(&mut conn, tenant_id, unit_id)
            .await
            .map_err(store_err)
    }

    async fn tenant_admin_count(&self, tenant_id: &str) -> Result<usize, AuthzError> {
        let mut conn = self.pool().acquire().await.map_err(store_err)?;
        tenant_admin_count(&mut conn, tenant_id)
            .await
            .map_err(store_err)
    }
}
