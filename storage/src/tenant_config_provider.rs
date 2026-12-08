//! Tenant config document provider with secret storage delegated to a
//! [`SecretBackend`].
//!
//! - `TenantConfigDocument`s are shared state: with a pool
//!   ([`KubernetesTenantConfigProvider::with_postgres`], the server's
//!   wiring) they live in `tenant_config_documents` (migration 061) and every
//!   replica reads them through a short-lived cache ([`CACHE_TTL`]), so a
//!   change made on one replica applies on all of them within that time and
//!   survives restarts. Without a pool (embedded use, tests) they live in
//!   process memory.
//! - Secret **material** flows through the injected [`SecretBackend`] (in
//!   production [`crate::secret_backend::PostgresSecretBackend`], envelope
//!   encrypted), and is read back only for the tenant that stored it.
//! - A tenant-owned secret reference may only name a secret the tenant
//!   stored (`postgres` kind, a row of that tenant). References that resolve
//!   on the server's side (`env`, `file`, `k8s`, `vault`) read the
//!   platform's secrets and are accepted only when platform-owned, which only
//!   the platform can write.
//!
//! The struct keeps its historical name; it never talked to Kubernetes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mk_core::SecretBytes;
use mk_core::SecretReference;
use mk_core::traits::TenantConfigProvider;
use mk_core::types::{
    TenantConfigDocument, TenantConfigOwnership, TenantId, TenantSecretEntry, TenantSecretReference,
};
use sqlx::PgPool;
use thiserror::Error;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::secret_backend::{SecretBackend, SecretBackendError};

#[cfg(test)]
const DEFAULT_K8S_NAMESPACE: &str = "default";

/// How long a replica serves a tenant's config document from its cache
/// before reading it again from Postgres.
pub const CACHE_TTL: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum TenantConfigProviderError {
    #[error("invalid tenant id for tenant config provider: {0}")]
    InvalidTenantId(String),

    #[error("tenant config validation failed: {0}")]
    Validation(String),

    #[error("secret backend error: {0}")]
    Secret(#[from] SecretBackendError),

    #[error("tenant config store error: {0}")]
    Store(String),
}

impl From<sqlx::Error> for TenantConfigProviderError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.to_string())
    }
}

impl From<serde_json::Error> for TenantConfigProviderError {
    fn from(err: serde_json::Error) -> Self {
        Self::Store(err.to_string())
    }
}

/// Where the documents live.
#[derive(Clone)]
enum DocumentStore {
    Memory(Arc<RwLock<HashMap<String, TenantConfigDocument>>>),
    Postgres(PgPool),
}

type Cache = Arc<RwLock<HashMap<String, (Instant, Option<TenantConfigDocument>)>>>;

/// Tenant config document provider.
#[derive(Clone)]
pub struct KubernetesTenantConfigProvider {
    namespace: String,
    store: DocumentStore,
    cache: Cache,
    secret_backend: Arc<dyn SecretBackend>,
}

impl KubernetesTenantConfigProvider {
    /// A provider keeping documents in process memory (embedded use,
    /// tests). The server uses [`Self::with_postgres`].
    #[must_use]
    pub fn new(namespace: String, secret_backend: Arc<dyn SecretBackend>) -> Self {
        Self {
            namespace,
            store: DocumentStore::Memory(Arc::default()),
            cache: Arc::default(),
            secret_backend,
        }
    }

    /// Keep the documents in Postgres (`tenant_config_documents`), shared by
    /// every replica.
    #[must_use]
    pub fn with_postgres(mut self, pool: PgPool) -> Self {
        self.store = DocumentStore::Postgres(pool);
        self
    }

    /// Test-only constructor that wires up an
    /// [`crate::secret_backend::InMemorySecretBackend`]. NOT intended for
    /// production wiring.
    #[must_use]
    pub fn new_in_memory_for_tests(namespace: String) -> Self {
        Self::new(
            namespace,
            Arc::new(crate::secret_backend::InMemorySecretBackend::new()),
        )
    }

    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    #[must_use]
    pub fn config_map_name_for_tenant(tenant_id: &TenantId) -> String {
        format!("aeterna-tenant-{}", tenant_id.as_str())
    }

    /// The tenant's id as the UUID its secrets are stored under.
    fn tenant_uuid(tenant_id: &TenantId) -> Result<Uuid, TenantConfigProviderError> {
        Uuid::parse_str(tenant_id.as_str())
            .map_err(|_| TenantConfigProviderError::InvalidTenantId(tenant_id.as_str().to_string()))
    }

    async fn load(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantConfigDocument>, TenantConfigProviderError> {
        let key = tenant_id.as_str().to_string();
        if let Some((at, doc)) = self.cache.read().await.get(&key)
            && at.elapsed() < CACHE_TTL
        {
            return Ok(doc.clone());
        }
        let doc = match &self.store {
            DocumentStore::Memory(map) => map.read().await.get(&key).cloned(),
            DocumentStore::Postgres(pool) => {
                let row: Option<serde_json::Value> = sqlx::query_scalar(
                    "SELECT document FROM tenant_config_documents WHERE tenant_id = $1",
                )
                .bind(&key)
                .fetch_optional(pool)
                .await?;
                row.map(serde_json::from_value).transpose()?
            }
        };
        self.cache
            .write()
            .await
            .insert(key, (Instant::now(), doc.clone()));
        Ok(doc)
    }

    async fn save(&self, doc: &TenantConfigDocument) -> Result<(), TenantConfigProviderError> {
        let key = doc.tenant_id.as_str().to_string();
        match &self.store {
            DocumentStore::Memory(map) => {
                map.write().await.insert(key.clone(), doc.clone());
            }
            DocumentStore::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO tenant_config_documents (tenant_id, document, updated_at) \
                     VALUES ($1, $2, NOW()) \
                     ON CONFLICT (tenant_id) DO UPDATE \
                     SET document = EXCLUDED.document, updated_at = NOW()",
                )
                .bind(&key)
                .bind(serde_json::to_value(doc)?)
                .execute(pool)
                .await?;
            }
        }
        self.cache
            .write()
            .await
            .insert(key, (Instant::now(), Some(doc.clone())));
        Ok(())
    }

    /// Change the tenant's document with `change`, reading the stored one
    /// (not the cache) and writing it back in one transaction, so changes
    /// made by two replicas at once do not overwrite each other.
    async fn modify<T>(
        &self,
        tenant_id: &TenantId,
        change: impl FnOnce(&mut TenantConfigDocument) -> T + Send,
    ) -> Result<T, TenantConfigProviderError> {
        let key = tenant_id.as_str().to_string();
        let empty = || TenantConfigDocument {
            tenant_id: tenant_id.clone(),
            fields: BTreeMap::new(),
            secret_references: BTreeMap::new(),
        };
        let (out, doc) = match &self.store {
            DocumentStore::Memory(map) => {
                let mut map = map.write().await;
                let doc = map.entry(key.clone()).or_insert_with(empty);
                let out = change(doc);
                (out, doc.clone())
            }
            DocumentStore::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(format!("aeterna:tenant-config:{key}"))
                    .execute(&mut *tx)
                    .await?;
                let row: Option<serde_json::Value> = sqlx::query_scalar(
                    "SELECT document FROM tenant_config_documents WHERE tenant_id = $1",
                )
                .bind(&key)
                .fetch_optional(&mut *tx)
                .await?;
                let mut doc = match row {
                    Some(value) => serde_json::from_value(value)?,
                    None => empty(),
                };
                let out = change(&mut doc);
                sqlx::query(
                    "INSERT INTO tenant_config_documents (tenant_id, document, updated_at) \
                     VALUES ($1, $2, NOW()) \
                     ON CONFLICT (tenant_id) DO UPDATE \
                     SET document = EXCLUDED.document, updated_at = NOW()",
                )
                .bind(&key)
                .bind(serde_json::to_value(&doc)?)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                (out, doc)
            }
        };
        self.cache
            .write()
            .await
            .insert(key, (Instant::now(), Some(doc)));
        Ok(out)
    }

    /// Whether `secret_id` is a secret the tenant stored.
    async fn tenant_owns_secret(
        &self,
        tenant: Uuid,
        secret_id: &Uuid,
    ) -> Result<bool, TenantConfigProviderError> {
        Ok(self.secret_backend.list(tenant).await?.iter().any(
            |(_, r)| matches!(r, SecretReference::Postgres { secret_id: id } if id == secret_id),
        ))
    }
}

#[async_trait]
impl TenantConfigProvider for KubernetesTenantConfigProvider {
    type Error = TenantConfigProviderError;

    async fn get_config(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantConfigDocument>, Self::Error> {
        Self::tenant_uuid(tenant_id)?;
        self.load(tenant_id).await
    }

    async fn list_configs(&self) -> Result<Vec<TenantConfigDocument>, Self::Error> {
        let mut values: Vec<TenantConfigDocument> = match &self.store {
            DocumentStore::Memory(map) => map.read().await.values().cloned().collect(),
            DocumentStore::Postgres(pool) => {
                let rows: Vec<serde_json::Value> =
                    sqlx::query_scalar("SELECT document FROM tenant_config_documents")
                        .fetch_all(pool)
                        .await?;
                rows.into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()?
            }
        };
        values.sort_by(|left, right| left.tenant_id.as_str().cmp(right.tenant_id.as_str()));
        Ok(values)
    }

    async fn upsert_config(
        &self,
        config: TenantConfigDocument,
    ) -> Result<TenantConfigDocument, Self::Error> {
        self.validate(&config).await?;
        self.save(&config).await?;
        Ok(config)
    }

    async fn set_secret_entry(
        &self,
        tenant_id: &TenantId,
        secret: TenantSecretEntry,
    ) -> Result<TenantSecretReference, Self::Error> {
        let tenant_uuid = Self::tenant_uuid(tenant_id)?;
        if secret.logical_name.trim().is_empty() {
            return Err(TenantConfigProviderError::Validation(
                "secret logical_name must not be empty".to_string(),
            ));
        }
        if secret.secret_value.expose().is_empty() {
            return Err(TenantConfigProviderError::Validation(
                "secret secret_value must not be empty".to_string(),
            ));
        }

        // Delegate the actual ciphertext storage to the secret backend.
        let reference = self
            .secret_backend
            .put(tenant_uuid, &secret.logical_name, secret.secret_value)
            .await?;

        let tsr = TenantSecretReference {
            logical_name: secret.logical_name.clone(),
            ownership: secret.ownership,
            reference,
        };

        // Record the reference in the tenant's config document so that
        // subsequent `get_config` calls surface it.
        let stored = tsr.clone();
        self.modify(tenant_id, move |doc| {
            doc.secret_references
                .insert(stored.logical_name.clone(), stored);
        })
        .await?;
        Ok(tsr)
    }

    async fn delete_secret_entry(
        &self,
        tenant_id: &TenantId,
        logical_name: &str,
    ) -> Result<bool, Self::Error> {
        let tenant_uuid = Self::tenant_uuid(tenant_id)?;
        let name = logical_name.to_string();
        let reference = self
            .modify(tenant_id, move |doc| {
                doc.secret_references.remove(&name).map(|tsr| tsr.reference)
            })
            .await?;
        if let Some(reference) = reference {
            // Only a secret the tenant stored is deleted; a platform
            // reference (env, file, ...) has no row of the tenant.
            if matches!(reference, SecretReference::Postgres { .. }) {
                self.secret_backend.delete(tenant_uuid, &reference).await?;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn get_secret_bytes(
        &self,
        tenant_id: &TenantId,
        logical_name: &str,
    ) -> Result<Option<SecretBytes>, Self::Error> {
        let tenant_uuid = Self::tenant_uuid(tenant_id)?;
        let reference = self
            .load(tenant_id)
            .await?
            .and_then(|doc| doc.secret_references.get(logical_name).cloned());

        let Some(tsr) = reference else {
            return Ok(None);
        };

        match self.secret_backend.get(tenant_uuid, &tsr.reference).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(SecretBackendError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn validate(&self, config: &TenantConfigDocument) -> Result<(), Self::Error> {
        let tenant_uuid = Self::tenant_uuid(&config.tenant_id)?;

        if config.contains_raw_secret_material() {
            return Err(TenantConfigProviderError::Validation(
                "config payload contains raw secret material in non-secret fields".to_string(),
            ));
        }

        for (logical_name, reference) in &config.secret_references {
            if logical_name != &reference.logical_name {
                return Err(TenantConfigProviderError::Validation(format!(
                    "secret reference key '{logical_name}' must match logical_name '{}'",
                    reference.logical_name
                )));
            }
            if reference.logical_name.trim().is_empty() {
                return Err(TenantConfigProviderError::Validation(
                    "secret reference logical_name must not be empty".to_string(),
                ));
            }
            if reference.ownership == TenantConfigOwnership::Tenant {
                match &reference.reference {
                    SecretReference::Postgres { secret_id } => {
                        if !self.tenant_owns_secret(tenant_uuid, secret_id).await? {
                            return Err(TenantConfigProviderError::Validation(format!(
                                "secret reference '{logical_name}' names no secret of this tenant"
                            )));
                        }
                    }
                    other => {
                        return Err(TenantConfigProviderError::Validation(format!(
                            "tenant-owned secret reference '{logical_name}' must name a secret \
                             the tenant stored (kind postgres), not kind {}",
                            other.kind()
                        )));
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mk_core::SecretReference;
    use mk_core::types::{TenantConfigField, TenantConfigOwnership};
    use serde_json::json;
    use std::sync::Mutex;

    /// In-process fake `SecretBackend` — keyed by `(tenant_uuid, logical_name)`.
    /// Adequate for the provider's orchestration tests; the real encryption
    /// path is exercised by `storage::secret_backend` integration tests.
    #[derive(Default)]
    struct FakeSecretBackend {
        store: Mutex<HashMap<Uuid, SecretBytes>>,
        by_key: Mutex<HashMap<(Uuid, String), Uuid>>,
    }

    #[async_trait]
    impl SecretBackend for FakeSecretBackend {
        async fn put(
            &self,
            tenant_db_id: Uuid,
            logical_name: &str,
            value: SecretBytes,
        ) -> Result<SecretReference, SecretBackendError> {
            let key = (tenant_db_id, logical_name.to_string());
            let id = {
                let mut by_key = self.by_key.lock().unwrap();
                *by_key.entry(key).or_insert_with(Uuid::new_v4)
            };
            self.store.lock().unwrap().insert(id, value);
            Ok(SecretReference::Postgres { secret_id: id })
        }

        async fn get(
            &self,
            _tenant: Uuid,
            reference: &SecretReference,
        ) -> Result<SecretBytes, SecretBackendError> {
            let secret_id = match reference {
                SecretReference::Postgres { secret_id } => secret_id,
                other => return Err(SecretBackendError::UnsupportedReference(other.kind())),
            };
            self.store
                .lock()
                .unwrap()
                .get(secret_id)
                .cloned()
                .ok_or_else(|| SecretBackendError::NotFound(secret_id.to_string()))
        }

        async fn delete(
            &self,
            _tenant: Uuid,
            reference: &SecretReference,
        ) -> Result<(), SecretBackendError> {
            let secret_id = match reference {
                SecretReference::Postgres { secret_id } => secret_id,
                other => return Err(SecretBackendError::UnsupportedReference(other.kind())),
            };
            self.store.lock().unwrap().remove(secret_id);
            Ok(())
        }

        async fn list(
            &self,
            tenant_db_id: Uuid,
        ) -> Result<Vec<(String, SecretReference)>, SecretBackendError> {
            let by_key = self.by_key.lock().unwrap();
            let mut out: Vec<_> = by_key
                .iter()
                .filter(|((t, _), _)| *t == tenant_db_id)
                .map(|((_, name), id)| (name.clone(), SecretReference::Postgres { secret_id: *id }))
                .collect();
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        }
    }

    fn tenant_id() -> TenantId {
        TenantId::new("11111111-1111-1111-1111-111111111111".to_string()).unwrap()
    }

    fn provider() -> KubernetesTenantConfigProvider {
        KubernetesTenantConfigProvider::new(
            DEFAULT_K8S_NAMESPACE.to_string(),
            Arc::new(FakeSecretBackend::default()),
        )
    }

    #[tokio::test]
    async fn validates_and_persists_basic_crud_flow() {
        let provider = provider();
        let tenant_id = tenant_id();
        let mut fields = BTreeMap::new();
        fields.insert(
            "runtime.logLevel".to_string(),
            TenantConfigField {
                ownership: TenantConfigOwnership::Tenant,
                value: json!("info"),
            },
        );

        let doc = TenantConfigDocument {
            tenant_id: tenant_id.clone(),
            fields,
            secret_references: BTreeMap::new(),
        };
        let saved = provider.upsert_config(doc).await.unwrap();
        assert_eq!(saved.tenant_id, tenant_id);

        let found = provider.get_config(&tenant_id).await.unwrap().unwrap();
        assert_eq!(found.fields.len(), 1);

        let list = provider.list_configs().await.unwrap();
        assert_eq!(list.len(), 1);

        let reference = provider
            .set_secret_entry(
                &tenant_id,
                TenantSecretEntry {
                    logical_name: "repo.token".to_string(),
                    ownership: TenantConfigOwnership::Tenant,
                    secret_value: SecretBytes::from(b"super-secret-value".to_vec()),
                },
            )
            .await
            .unwrap();
        // Returned reference carries a Postgres SecretReference, not k8s strings.
        assert!(matches!(
            reference.reference,
            SecretReference::Postgres { .. }
        ));

        let after_secret = provider.get_config(&tenant_id).await.unwrap().unwrap();
        assert!(after_secret.secret_references.contains_key("repo.token"));

        // Serialization must never leak plaintext — neither the raw value
        // (it's not in the document at all) nor via SecretBytes (redacted).
        let serialized = serde_json::to_string(&after_secret).unwrap();
        assert!(!serialized.contains("super-secret-value"));

        // Roundtrip through the backend.
        let bytes = provider
            .get_secret_bytes(&tenant_id, "repo.token")
            .await
            .unwrap()
            .expect("secret must be retrievable");
        assert_eq!(bytes.expose(), b"super-secret-value");

        let deleted = provider
            .delete_secret_entry(&tenant_id, "repo.token")
            .await
            .unwrap();
        assert!(deleted);
        let after_delete = provider.get_config(&tenant_id).await.unwrap().unwrap();
        assert!(!after_delete.secret_references.contains_key("repo.token"));
        assert!(
            provider
                .get_secret_bytes(&tenant_id, "repo.token")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rejects_raw_secret_material_in_config_payload() {
        let provider = provider();
        let tenant_id = tenant_id();
        let mut fields = BTreeMap::new();
        fields.insert(
            "database.password".to_string(),
            TenantConfigField {
                ownership: TenantConfigOwnership::Tenant,
                value: json!("plain-text-secret"),
            },
        );

        let doc = TenantConfigDocument {
            tenant_id,
            fields,
            secret_references: BTreeMap::new(),
        };
        let err = provider.upsert_config(doc).await.unwrap_err();
        assert!(matches!(err, TenantConfigProviderError::Validation(_)));
        assert!(err.to_string().contains("raw secret material"));
    }

    #[tokio::test]
    async fn rejects_non_uuid_tenant_ids() {
        let provider = provider();
        let tenant_id = TenantId::new("acme".to_string()).unwrap();
        let err = provider.get_config(&tenant_id).await.unwrap_err();
        assert!(matches!(err, TenantConfigProviderError::InvalidTenantId(_)));
    }

    fn with_reference(
        logical: &str,
        ownership: TenantConfigOwnership,
        reference: SecretReference,
    ) -> TenantConfigDocument {
        let mut secret_references = BTreeMap::new();
        secret_references.insert(
            logical.to_string(),
            TenantSecretReference {
                logical_name: logical.to_string(),
                ownership,
                reference,
            },
        );
        TenantConfigDocument {
            tenant_id: tenant_id(),
            fields: BTreeMap::new(),
            secret_references,
        }
    }

    /// F4: a tenant-owned reference may only name a secret the tenant
    /// stored; server-side references (env, file, k8s, vault) only in
    /// platform-owned config.
    #[tokio::test]
    async fn tenant_owned_references_name_only_the_tenants_own_secrets() {
        let provider = provider();
        for reference in [
            SecretReference::Env {
                var: "AETERNA_PLUGIN_AUTH_JWT_SECRET".into(),
            },
            SecretReference::File {
                path: "/etc/passwd".into(),
            },
            SecretReference::K8s {
                name: "db".into(),
                key: "password".into(),
                namespace: None,
            },
            SecretReference::Postgres {
                secret_id: Uuid::new_v4(),
            },
        ] {
            let kind = reference.kind();
            let err = provider
                .upsert_config(with_reference(
                    "embedding_api_key",
                    TenantConfigOwnership::Tenant,
                    reference,
                ))
                .await
                .expect_err(kind);
            assert!(
                matches!(err, TenantConfigProviderError::Validation(_)),
                "{kind}: {err}"
            );
        }
        // Another tenant's stored secret is not this tenant's.
        let other = TenantId::new("22222222-2222-2222-2222-222222222222".to_string()).unwrap();
        let foreign = provider
            .set_secret_entry(
                &other,
                TenantSecretEntry {
                    logical_name: "k".into(),
                    ownership: TenantConfigOwnership::Tenant,
                    secret_value: SecretBytes::from(b"other".to_vec()),
                },
            )
            .await
            .unwrap();
        assert!(
            provider
                .upsert_config(with_reference(
                    "embedding_api_key",
                    TenantConfigOwnership::Tenant,
                    foreign.reference,
                ))
                .await
                .is_err()
        );
        // The tenant's own stored secret, and a platform-owned env
        // reference, are accepted.
        let own = provider
            .set_secret_entry(
                &tenant_id(),
                TenantSecretEntry {
                    logical_name: "own".into(),
                    ownership: TenantConfigOwnership::Tenant,
                    secret_value: SecretBytes::from(b"mine".to_vec()),
                },
            )
            .await
            .unwrap();
        provider
            .upsert_config(with_reference(
                "embedding_api_key",
                TenantConfigOwnership::Tenant,
                own.reference,
            ))
            .await
            .expect("own secret");
        provider
            .upsert_config(with_reference(
                "embedding_api_key",
                TenantConfigOwnership::Platform,
                SecretReference::Env {
                    var: "OPENAI_API_KEY".into(),
                },
            ))
            .await
            .expect("platform env reference");
    }
}
