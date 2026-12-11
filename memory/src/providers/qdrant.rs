use async_trait::async_trait;
use mk_core::traits::MemoryProviderAdapter;
use mk_core::types::{MemoryEntry, MemoryLayer, MemoryPatch, RestoreMode, RestoreOutcome};
use qdrant_client::{
    Qdrant,
    qdrant::{
        Distance, PointId, PointStruct, ScoredPoint, Value as QdrantValue, VectorParams,
        VectorsConfig, point_id::PointIdOptions, vectors_config::Config,
    },
};
use serde_json::{Value, json};

use std::collections::HashMap;
use std::sync::Arc;

/// Namespace of the UUIDv5 point ids derived from non-UUID memory ids.
const POINT_ID_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x5f1c_2b8e_9a40_4c6d_8e3f_a7d2_41b0_9c13);

/// Qdrant point id of memory `id`.
///
/// Qdrant accepts only UUIDs and unsigned integers as point ids, while
/// memory ids may be any string (compaction summaries are `cmp_<hex>`,
/// corrective memories `corrective:<hash>`). An id that parses as a UUID is
/// sent unchanged; any other id is mapped to `UUIDv5(namespace, id)`, which is
/// deterministic, so `get` and `delete` find the point `add` wrote. The
/// logical id is stored in the payload field `id` and is what reads return.
pub(crate) fn point_id_for(id: &str) -> PointId {
    PointId::from(storage_uuid_for(id))
}

/// `id` itself when it is a UUID, else `UUIDv5(namespace, id)`: the id under
/// which stores that accept only UUIDs (Qdrant, Weaviate) keep record `id`.
pub(crate) fn storage_uuid_for(id: &str) -> String {
    if uuid::Uuid::parse_str(id).is_ok() {
        id.to_string()
    } else {
        uuid::Uuid::new_v5(&POINT_ID_NAMESPACE, id.as_bytes()).to_string()
    }
}

/// Filter selecting the point of memory `id` of `tenant_id`, optionally
/// only while the patch condition holds.
fn patch_filter(
    tenant_id: &str,
    id: &str,
    condition: Option<&(String, Option<Value>)>,
) -> Result<qdrant_client::qdrant::Filter, Box<dyn std::error::Error + Send + Sync>> {
    use qdrant_client::qdrant::{Condition, Filter};
    let mut must = vec![
        Condition::has_id([point_id_for(id)]),
        Condition::matches("tenant_id", tenant_id.to_string()),
    ];
    match condition {
        None => {}
        Some((key, None)) => must.push(Condition::is_empty(key.clone())),
        Some((key, Some(Value::String(v)))) => {
            must.push(Condition::matches(key.clone(), v.clone()))
        }
        Some((key, Some(_))) => {
            return Err(format!("patch condition on {key} must be a string or absent").into());
        }
    }
    Ok(Filter::all(must))
}

/// `list` filter: the tenant and the layer (stored as its JSON string, as
/// `entry_to_point` writes it).
pub(crate) fn list_filter(
    tenant_id: &str,
    layer: MemoryLayer,
) -> Result<qdrant_client::qdrant::Filter, serde_json::Error> {
    use qdrant_client::qdrant::{Condition, Filter};
    Ok(Filter::all(vec![
        Condition::matches("tenant_id", tenant_id.to_string()),
        Condition::matches("layer", serde_json::to_string(&layer)?),
    ]))
}

/// Rejects keys a patch cannot change in place.
fn check_patchable<'a>(
    keys: impl IntoIterator<Item = &'a String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for key in keys {
        if !super::PATCHABLE_METADATA_KEYS.contains(&key.as_str()) {
            return Err(format!("metadata key {key} cannot be patched").into());
        }
    }
    Ok(())
}

/// Search filter: the tenant must match and, unless
/// `filters["include_compacted"] == true`, the point must not have been
/// compacted into a summary (`compacted_into` empty). Other filter keys are
/// not interpreted by this provider.
pub(crate) fn search_filter(
    tenant_id: &str,
    filters: &HashMap<String, Value>,
) -> qdrant_client::qdrant::Filter {
    use qdrant_client::qdrant::{Condition, Filter};
    let mut must = vec![Condition::matches("tenant_id", tenant_id.to_string())];
    if !super::include_compacted(filters) {
        must.push(Condition::is_empty(super::COMPACTED_INTO_KEY));
    }
    Filter::all(must)
}

/// Owner conditions ([`crate::scope::layer_conditions`]) of `ctx` over
/// `layers`, as one condition to add to a filter's `must`: a memory must be
/// in one of `layers` and meet that layer's conditions. `Ok(None)`: no
/// memory of `layers` is visible to `ctx`. An all-owners context adds no
/// condition.
pub(crate) fn owner_condition(
    ctx: &mk_core::types::TenantContext,
    layers: &[MemoryLayer],
) -> Result<Option<Vec<qdrant_client::qdrant::Condition>>, serde_json::Error> {
    use crate::scope::{OwnerCondition, layer_conditions};
    use qdrant_client::qdrant::{Condition, Filter};
    if ctx.scope.all_owners {
        return Ok(Some(Vec::new()));
    }
    let mut per_layer = Vec::new();
    for &layer in layers {
        let Some(conditions) = layer_conditions(layer, ctx) else {
            continue;
        };
        let mut must = vec![Condition::matches("layer", serde_json::to_string(&layer)?)];
        must.extend(conditions.into_iter().map(|c| match c {
            OwnerCondition::Equals(key, value) => Condition::matches(key, value),
            OwnerCondition::Absent(key) => Condition::is_empty(key),
        }));
        per_layer.push(Condition::from(Filter::all(must)));
    }
    // Qdrant treats an empty `should` as "no constraint": nothing visible
    // must be reported, not turned into "everything".
    if per_layer.is_empty() {
        return Ok(None);
    }
    Ok(Some(vec![Condition::from(Filter::any(per_layer))]))
}

/// [`search_filter`] restricted to what `ctx` may see in any layer;
/// `Ok(None)` when it may see nothing.
pub(crate) fn scoped_search_filter(
    ctx: &mk_core::types::TenantContext,
    filters: &HashMap<String, Value>,
) -> Result<Option<qdrant_client::qdrant::Filter>, serde_json::Error> {
    let Some(owner) = owner_condition(ctx, &crate::scope::ALL_LAYERS)? else {
        return Ok(None);
    };
    let mut filter = search_filter(ctx.tenant_id.as_str(), filters);
    filter.must.extend(owner);
    Ok(Some(filter))
}

/// [`list_filter`] restricted to what `ctx` may see of `layer`; `Ok(None)`
/// when it may see nothing of it.
pub(crate) fn scoped_list_filter(
    ctx: &mk_core::types::TenantContext,
    layer: MemoryLayer,
) -> Result<Option<qdrant_client::qdrant::Filter>, serde_json::Error> {
    let Some(owner) = owner_condition(ctx, &[layer])? else {
        return Ok(None);
    };
    let mut filter = list_filter(ctx.tenant_id.as_str(), layer)?;
    filter.must.extend(owner);
    Ok(Some(filter))
}

/// Payload fields filtered on, created as keyword indexes with the
/// collection: the tenant, the layer and the owner identifiers.
const INDEXED_KEYWORD_FIELDS: [&str; 8] = [
    crate::scope::TENANT_KEY,
    "layer",
    crate::scope::USER_KEY,
    crate::scope::AGENT_KEY,
    crate::scope::SESSION_KEY,
    crate::scope::PROJECT_KEY,
    crate::scope::TEAM_KEY,
    crate::scope::ORG_KEY,
];

pub struct QdrantProvider {
    client: Arc<Qdrant>,
    collection_name: String,
    embedding_dimension: usize,
}

impl QdrantProvider {
    pub fn new(client: Qdrant, collection_name: String, embedding_dimension: usize) -> Self {
        Self {
            client: Arc::new(client),
            collection_name,
            embedding_dimension,
        }
    }

    /// Builds a provider from a Qdrant gRPC endpoint URL.
    ///
    /// The client connects lazily, so this succeeds while Qdrant is down; the
    /// collection is created on first use (`ensure_collection`).
    ///
    /// # Errors
    /// Returns an error if the URL is not a valid endpoint.
    pub fn from_url(
        url: &str,
        api_key: Option<String>,
        collection_name: String,
        embedding_dimension: usize,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let mut builder = Qdrant::from_url(url);
        if let Some(key) = api_key {
            builder = builder.api_key(key);
        }
        Ok(Self::new(
            builder.build()?,
            collection_name,
            embedding_dimension,
        ))
    }

    pub async fn ensure_collection(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let collections_list = self.client.list_collections().await?;
        let collection_exists = collections_list
            .collections
            .iter()
            .any(|c| c.name == self.collection_name);

        if !collection_exists {
            use qdrant_client::qdrant::CreateCollectionBuilder;
            let request = CreateCollectionBuilder::new(self.collection_name.clone())
                .vectors_config(VectorsConfig {
                    config: Some(Config::Params(VectorParams {
                        size: self.embedding_dimension as u64,
                        distance: Distance::Cosine.into(),
                        ..Default::default()
                    })),
                });

            // Another caller (a concurrent request on this pod, the linker
            // worker, or another replica) may create the collection between
            // the check above and this call. Losing that race is success.
            if let Err(e) = self.client.create_collection(request).await {
                if self
                    .client
                    .collection_exists(self.collection_name.clone())
                    .await
                    .unwrap_or(false)
                {
                    return Ok(());
                }
                return Err(e.into());
            }
            self.create_payload_indexes().await?;
        }

        Ok(())
    }

    /// Keyword indexes on the fields every read filters on
    /// ([`INDEXED_KEYWORD_FIELDS`]). Creating an index that exists is a
    /// no-op in Qdrant, so a replica that lost the creation race may repeat
    /// it.
    async fn create_payload_indexes(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use qdrant_client::qdrant::{CreateFieldIndexCollectionBuilder, FieldType};
        for field in INDEXED_KEYWORD_FIELDS {
            self.client
                .create_field_index(
                    CreateFieldIndexCollectionBuilder::new(
                        self.collection_name.clone(),
                        field,
                        FieldType::Keyword,
                    )
                    .wait(true),
                )
                .await?;
        }
        Ok(())
    }

    /// Write `entry` as it is (already stamped).
    async fn upsert(
        &self,
        entry: &MemoryEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let point = self.entry_to_point(entry)?;
        use qdrant_client::qdrant::UpsertPointsBuilder;
        // `wait`: without it Qdrant only acknowledges the request and applies
        // it later, so a rejected write (e.g. a vector of the wrong
        // dimension) still returns Ok and the memory is silently lost, and a
        // read right after the add may not see it.
        let request =
            UpsertPointsBuilder::new(self.collection_name.clone(), vec![point]).wait(true);
        self.client.upsert_points(request).await?;
        Ok(())
    }

    /// The memory stored at `id`'s point, whoever owns it. Callers apply
    /// the visibility rule.
    async fn stored_entry(
        &self,
        id: &str,
    ) -> Result<Option<MemoryEntry>, Box<dyn std::error::Error + Send + Sync>> {
        use qdrant_client::qdrant::GetPointsBuilder;
        let request = GetPointsBuilder::new(self.collection_name.clone(), vec![point_id_for(id)])
            .with_payload(true)
            .with_vectors(true);
        let result = self.client.get_points(request).await?;
        result
            .result
            .into_iter()
            .next()
            .map(|point| {
                self.point_to_entry(ScoredPoint {
                    id: point.id,
                    version: 0,
                    score: 1.0,
                    payload: point.payload,
                    vectors: point.vectors,
                    order_value: None,
                    shard_key: None,
                })
            })
            .transpose()
    }

    fn entry_to_point(
        &self,
        entry: &MemoryEntry,
    ) -> Result<PointStruct, Box<dyn std::error::Error + Send + Sync>> {
        let embedding = entry.embedding.as_ref().ok_or("Entry missing embedding")?;

        let mut payload: HashMap<String, QdrantValue> = HashMap::from([
            ("id".to_string(), entry.id.clone().into()),
            ("content".to_string(), entry.content.clone().into()),
            (
                "layer".to_string(),
                serde_json::to_string(&entry.layer)?.into(),
            ),
            ("created_at".to_string(), entry.created_at.into()),
            ("updated_at".to_string(), entry.updated_at.into()),
        ]);

        if let Some(tenant_id) = entry.metadata.get("tenant_id")
            && let Some(tid) = tenant_id.as_str()
        {
            payload.insert("tenant_id".to_string(), tid.to_string().into());
        }
        // Owner identifiers (`crate::scope`) are top-level, indexed fields:
        // every read filters on them. They are authoritative on read.
        for key in crate::scope::OWNER_KEYS {
            if let Some(v) = entry
                .metadata
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                payload.insert(key.to_string(), v.to_string().into());
            }
        }

        // Patchable keys live as top-level fields, which are authoritative on
        // read: `patch` updates them in place (search also filters on
        // `compacted_into`). The serialised `metadata` does not carry them.
        let mut metadata = entry.metadata.clone();
        for key in super::PATCHABLE_METADATA_KEYS {
            if let Some(v) = metadata.remove(key)
                && !v.is_null()
                && v.as_str() != Some("")
            {
                payload.insert(key.to_string(), v.into());
            }
        }

        // Compaction selects on importance; without this field every entry
        // reads back as "unknown" and nothing is ever eligible.
        if let Some(importance) = entry.importance_score.filter(|v| v.is_finite()) {
            payload.insert("importance_score".to_string(), f64::from(importance).into());
        }

        payload.insert(
            "metadata".to_string(),
            serde_json::to_string(&metadata)?.into(),
        );

        Ok(PointStruct {
            id: Some(point_id_for(&entry.id)),
            vectors: Some(embedding.clone().into()),
            payload,
        })
    }

    fn point_to_entry(
        &self,
        point: ScoredPoint,
    ) -> Result<MemoryEntry, Box<dyn std::error::Error + Send + Sync>> {
        let payload = point.payload;

        let metadata_str = payload
            .get("metadata")
            .and_then(|v| {
                let v: Value = v.clone().into();
                if v.is_string() {
                    v.as_str().map(|s| s.to_string())
                } else {
                    None
                }
            })
            .ok_or("Missing metadata in payload")?;

        let mut metadata: HashMap<String, Value> = serde_json::from_str(&metadata_str)?;
        for key in super::PATCHABLE_METADATA_KEYS {
            metadata.remove(key);
            if let Some(v) = payload.get(key) {
                let v: Value = v.clone().into();
                if !v.is_null() {
                    metadata.insert(key.to_string(), v);
                }
            }
        }
        // The top-level owner fields are what reads are filtered on; the
        // copy in the serialised metadata is not trusted.
        for key in crate::scope::OWNER_KEYS {
            metadata.remove(key);
            if let Some(v) = payload.get(key) {
                let v: Value = v.clone().into();
                if v.as_str().is_some_and(|s| !s.is_empty()) {
                    metadata.insert(key.to_string(), v);
                }
            }
        }
        metadata.insert("score".to_string(), json!(point.score));

        let vector = match point.vectors {
            Some(v) => v
                .get_vector()
                .and_then(|vec| match vec {
                    qdrant_client::qdrant::vector_output::Vector::Dense(dense) => Some(dense.data),
                    _ => None,
                })
                .ok_or("Unsupported or missing vector format")?,
            None => return Err("Point missing vector".into()),
        };

        let layer_str = payload
            .get("layer")
            .and_then(|v| {
                let v: Value = v.clone().into();
                if v.is_string() {
                    v.as_str().map(|s| s.to_string())
                } else {
                    None
                }
            })
            .ok_or("Missing layer")?;
        let layer: MemoryLayer = serde_json::from_str(&layer_str)?;

        let id = payload
            .get("id")
            .and_then(|v| {
                let v: Value = v.clone().into();
                v.as_str().map(|s| s.to_string())
            })
            .ok_or("Missing id")?;

        let content = payload
            .get("content")
            .and_then(|v| {
                let v: Value = v.clone().into();
                v.as_str().map(|s| s.to_string())
            })
            .ok_or("Missing content")?;

        let created_at = payload
            .get("created_at")
            .and_then(|v| {
                let v: Value = v.clone().into();
                v.as_i64()
            })
            .ok_or("Missing created_at")?;

        let updated_at = payload
            .get("updated_at")
            .and_then(|v| {
                let v: Value = v.clone().into();
                v.as_i64()
            })
            .ok_or("Missing updated_at")?;

        let importance_score =
            importance_from_payload(payload.get("importance_score").map(|v| v.clone().into()));

        Ok(MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score,
            id,
            content,
            embedding: Some(vector),
            layer,
            metadata,
            created_at,
            updated_at,
        })
    }
}

/// `true` when `stored` and `incoming` are the same memory id of the same
/// tenant and owner (`crate::scope::owner_key`).
fn same_owner(stored: &MemoryEntry, incoming: &MemoryEntry) -> bool {
    let tenant = |e: &MemoryEntry| {
        e.metadata
            .get("tenant_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    stored.id == incoming.id
        && tenant(stored).is_some()
        && tenant(stored) == tenant(incoming)
        && crate::scope::owner_key(stored) == crate::scope::owner_key(incoming)
}

/// What restoring `incoming` for `tenant` does when `stored` is the point
/// its id maps to: another tenant's point (or another id mapping to the
/// same point) is never overwritten; a copy of the same tenant is kept or
/// replaced according to `mode`.
pub(crate) fn restore_decision(
    stored: Option<&MemoryEntry>,
    incoming: &MemoryEntry,
    tenant: &str,
    mode: RestoreMode,
) -> RestoreOutcome {
    let Some(stored) = stored else {
        return RestoreOutcome::Written { replaced: false };
    };
    let stored_tenant = stored.metadata.get("tenant_id").and_then(Value::as_str);
    if stored.id != incoming.id || stored_tenant != Some(tenant) {
        return RestoreOutcome::ForeignTenant;
    }
    match mode {
        RestoreMode::SkipExisting => RestoreOutcome::KeptExisting,
        RestoreMode::Merge if stored.updated_at >= incoming.updated_at => {
            RestoreOutcome::KeptExisting
        }
        RestoreMode::Merge | RestoreMode::Replace => RestoreOutcome::Written { replaced: true },
    }
}

/// Importance stored in a point payload: a finite number, else `None`
/// (entries written before the field existed have none).
fn importance_from_payload(value: Option<Value>) -> Option<f32> {
    let v = value?.as_f64()? as f32;
    v.is_finite().then_some(v)
}

#[async_trait]
impl MemoryProviderAdapter for QdrantProvider {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn add(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<String, Self::Error> {
        if ctx.scope.all_owners {
            return Err("a context reading every owner's memories cannot write".into());
        }
        self.ensure_collection().await?;
        let mut entry = entry;
        crate::scope::stamp(&mut entry, &ctx);
        // Collections are shared by every tenant and the point id is
        // derived from the memory id: an add must not replace a point that
        // belongs to another tenant or owner (or to another id that maps to
        // the same point). The owner's own re-add still replaces it.
        if let Some(existing) = self.stored_entry(&entry.id).await?
            && !same_owner(&existing, &entry)
        {
            return Err(format!("memory id {} is already taken", entry.id).into());
        }
        self.upsert(&entry).await?;
        Ok(entry.id)
    }

    async fn search(
        &self,
        ctx: mk_core::types::TenantContext,
        query_vector: Vec<f32>,
        limit: usize,
        filters: HashMap<String, Value>,
    ) -> Result<Vec<MemoryEntry>, Self::Error> {
        self.ensure_collection().await?;
        use qdrant_client::qdrant::SearchPointsBuilder;

        let Some(filter) = scoped_search_filter(&ctx, &filters)? else {
            return Ok(Vec::new());
        };

        let request =
            SearchPointsBuilder::new(self.collection_name.clone(), query_vector, limit as u64)
                .with_payload(true)
                .with_vectors(true)
                .filter(filter);

        let result = self.client.search_points(request).await?;
        result
            .result
            .into_iter()
            .map(|p| self.point_to_entry(p))
            .collect()
    }

    async fn get(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
    ) -> Result<Option<MemoryEntry>, Self::Error> {
        self.ensure_collection().await?;
        tracing::debug!(tenant_id = %ctx.tenant_id, "Qdrant get point");

        Ok(self
            .stored_entry(id)
            .await?
            .filter(|entry| crate::scope::is_visible(entry, &ctx) && entry.id == id))
    }

    /// Replaces a memory visible to `ctx`, keeping its tenant and owner.
    async fn update(
        &self,
        ctx: mk_core::types::TenantContext,
        entry: MemoryEntry,
    ) -> Result<(), Self::Error> {
        let Some(existing) = self.get(ctx, &entry.id).await? else {
            return Err("Entry not found or access denied".into());
        };
        let mut entry = entry;
        crate::scope::copy_owner(&existing, &mut entry);
        self.upsert(&entry).await
    }

    async fn delete(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
    ) -> Result<(), Self::Error> {
        self.ensure_collection().await?;

        if self.get(ctx.clone(), id).await?.is_none() {
            return Ok(());
        }

        tracing::debug!(tenant_id = %ctx.tenant_id, "Qdrant delete point");

        use qdrant_client::qdrant::DeletePointsBuilder;
        let request = DeletePointsBuilder::new(self.collection_name.clone())
            .points(vec![point_id_for(id)])
            .wait(true);
        self.client.delete_points(request).await?;
        Ok(())
    }

    async fn list(
        &self,
        ctx: mk_core::types::TenantContext,
        layer: MemoryLayer,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<(Vec<MemoryEntry>, Option<String>), Self::Error> {
        self.ensure_collection().await?;

        tracing::debug!(tenant_id = %ctx.tenant_id, "Qdrant list points");

        let Some(filter) = scoped_list_filter(&ctx, layer)? else {
            return Ok((Vec::new(), None));
        };

        let scroll_request = qdrant_client::qdrant::ScrollPoints {
            collection_name: self.collection_name.clone(),
            limit: Some(limit as u32),
            with_payload: Some(true.into()),
            with_vectors: Some(true.into()),
            offset: cursor.map(PointId::from),
            filter: Some(filter),
            ..Default::default()
        };

        let result = self.client.scroll(scroll_request).await?;
        let entries: Result<Vec<MemoryEntry>, _> = result
            .result
            .into_iter()
            .map(|p| {
                self.point_to_entry(ScoredPoint {
                    id: p.id,
                    version: 0,
                    score: 1.0,
                    payload: p.payload,
                    vectors: p.vectors,
                    order_value: None,
                    shard_key: None,
                })
            })
            .collect();

        let next_cursor = result.next_page_offset.map(|id| match id.point_id_options {
            Some(PointIdOptions::Uuid(u)) => u,
            Some(PointIdOptions::Num(n)) => n.to_string(),
            None => String::new(),
        });
        Ok((entries?, next_cursor))
    }

    /// Writes the archived `entry` for `tenant_id` with the owner stamps it
    /// carries (see [`restore_decision`]).
    async fn restore(
        &self,
        tenant_id: &mk_core::types::TenantId,
        entry: MemoryEntry,
        mode: RestoreMode,
        dry_run: bool,
    ) -> Result<RestoreOutcome, Self::Error> {
        self.ensure_collection().await?;
        let mut entry = entry;
        entry
            .metadata
            .insert("tenant_id".to_string(), json!(tenant_id.as_str()));
        // Read-side scores are not part of the memory.
        entry.metadata.remove("score");
        if entry.embedding.is_none() {
            return Err(format!("archived memory {} has no embedding", entry.id).into());
        }
        let stored = self.stored_entry(&entry.id).await?;
        let outcome = restore_decision(stored.as_ref(), &entry, tenant_id.as_str(), mode);
        if matches!(outcome, RestoreOutcome::Written { .. }) && !dry_run {
            self.upsert(&entry).await?;
        }
        Ok(outcome)
    }

    /// In-place payload update (`set_payload` / `delete_payload`), each
    /// atomic per point and leaving every other field untouched. Only
    /// [`super::PATCHABLE_METADATA_KEYS`] and the importance score can be
    /// patched; the condition must name one of those keys with a string
    /// value or `None`. A set and a removal in one patch are two operations,
    /// each checking the condition.
    async fn patch(
        &self,
        ctx: mk_core::types::TenantContext,
        id: &str,
        patch: MemoryPatch,
    ) -> Result<(), Self::Error> {
        if patch.is_empty() {
            return Ok(());
        }
        check_patchable(
            patch
                .set_metadata
                .keys()
                .chain(patch.remove_metadata.iter())
                .chain(patch.condition.iter().map(|(k, _)| k)),
        )?;
        self.ensure_collection().await?;
        let Some(owner) = owner_condition(&ctx, &crate::scope::ALL_LAYERS)? else {
            return Ok(());
        };
        let mut filter = patch_filter(ctx.tenant_id.as_str(), id, patch.condition.as_ref())?;
        filter.must.extend(owner);

        if !patch.remove_metadata.is_empty() {
            use qdrant_client::qdrant::DeletePayloadPointsBuilder;
            let request = DeletePayloadPointsBuilder::new(
                self.collection_name.clone(),
                patch.remove_metadata.clone(),
            )
            .points_selector(filter.clone())
            .wait(true);
            self.client.delete_payload(request).await?;
        }

        let mut set: HashMap<String, QdrantValue> = patch
            .set_metadata
            .iter()
            .map(|(k, v)| (k.clone(), QdrantValue::from(v.clone())))
            .collect();
        if let Some(score) = patch.importance_score.filter(|v| v.is_finite()) {
            set.insert("importance_score".to_string(), f64::from(score).into());
        }
        if !set.is_empty() {
            use qdrant_client::qdrant::SetPayloadPointsBuilder;
            let request = SetPayloadPointsBuilder::new(self.collection_name.clone(), set)
                .points_selector(filter)
                .wait(true);
            self.client.set_payload(request).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::MemoryLayer;

    use qdrant_client::qdrant::vectors_output::VectorsOptions;
    use qdrant_client::qdrant::{VectorOutput, VectorsOutput};

    #[test]
    fn from_url_builds_without_a_live_server() {
        assert!(
            QdrantProvider::from_url("http://127.0.0.1:6334", None, "c".to_string(), 3).is_ok()
        );
    }

    fn setup_provider() -> QdrantProvider {
        let client = Qdrant::from_url("http://localhost:6334").build().unwrap();
        QdrantProvider::new(client, "test_collection".to_string(), 3)
    }

    fn is_empty_keys(filter: &qdrant_client::qdrant::Filter) -> Vec<String> {
        use qdrant_client::qdrant::condition::ConditionOneOf;
        filter
            .must
            .iter()
            .filter_map(|c| match &c.condition_one_of {
                Some(ConditionOneOf::IsEmpty(e)) => Some(e.key.clone()),
                _ => None,
            })
            .collect()
    }

    fn tenant_keys(filter: &qdrant_client::qdrant::Filter) -> Vec<String> {
        use qdrant_client::qdrant::condition::ConditionOneOf;
        filter
            .must
            .iter()
            .filter_map(|c| match &c.condition_one_of {
                Some(ConditionOneOf::Field(f)) => Some(f.key.clone()),
                _ => None,
            })
            .collect()
    }

    fn uuid_of(id: &PointId) -> String {
        match &id.point_id_options {
            Some(PointIdOptions::Uuid(u)) => u.clone(),
            other => panic!("expected a uuid point id, got {other:?}"),
        }
    }

    #[test]
    fn non_uuid_memory_ids_map_to_a_deterministic_uuid_point_id() {
        let provider = setup_provider();
        for logical in [
            "cmp_0123456789abcdef0123456789abcdef",
            "corrective:abc",
            "42",
        ] {
            let entry = MemoryEntry {
                id: logical.to_string(),
                embedding: Some(vec![0.1, 0.2, 0.3]),
                ..MemoryEntry::default()
            };
            let point = provider.entry_to_point(&entry).unwrap();
            let pid = uuid_of(point.id.as_ref().unwrap());
            assert!(
                uuid::Uuid::parse_str(&pid).is_ok(),
                "{logical} must be sent as a valid uuid, got {pid}"
            );
            assert_ne!(pid, logical);
            // Deterministic: get/delete compute the same point id.
            assert_eq!(pid, uuid_of(&point_id_for(logical)));
            // The logical id travels in the payload and is what reads return.
            let v: Value = point.payload["id"].clone().into();
            assert_eq!(v, json!(logical));
        }
        assert_ne!(
            uuid_of(&point_id_for("cmp_a")),
            uuid_of(&point_id_for("cmp_b"))
        );
    }

    #[test]
    fn uuid_memory_ids_are_sent_unchanged() {
        let id = uuid::Uuid::new_v4().to_string();
        assert_eq!(uuid_of(&point_id_for(&id)), id);
        let provider = setup_provider();
        let entry = MemoryEntry {
            id: id.clone(),
            embedding: Some(vec![0.1, 0.2, 0.3]),
            ..MemoryEntry::default()
        };
        let point = provider.entry_to_point(&entry).unwrap();
        assert_eq!(uuid_of(point.id.as_ref().unwrap()), id);
    }

    #[test]
    fn list_filter_selects_the_tenant_and_the_layer() {
        use qdrant_client::qdrant::condition::ConditionOneOf;
        use qdrant_client::qdrant::r#match::MatchValue;
        let filter = list_filter("t1", MemoryLayer::User).unwrap();
        let fields: Vec<(String, Option<MatchValue>)> = filter
            .must
            .iter()
            .filter_map(|c| match &c.condition_one_of {
                Some(ConditionOneOf::Field(f)) => {
                    Some((f.key.clone(), f.r#match.clone().and_then(|m| m.match_value)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            fields,
            vec![
                (
                    "tenant_id".to_string(),
                    Some(MatchValue::Keyword("t1".to_string()))
                ),
                (
                    "layer".to_string(),
                    Some(MatchValue::Keyword(
                        serde_json::to_string(&MemoryLayer::User).unwrap()
                    ))
                ),
            ]
        );
    }

    fn user_ctx(user: &str) -> mk_core::types::TenantContext {
        mk_core::types::TenantContext::new(
            mk_core::types::TenantId::new("t1".to_string()).unwrap(),
            mk_core::types::UserId::new(user.to_string()).unwrap(),
        )
    }

    /// The `(layer, owner conditions)` of the owner clause of `filter`.
    fn owner_clause(filter: &qdrant_client::qdrant::Filter) -> Vec<(String, Vec<String>)> {
        use qdrant_client::qdrant::condition::ConditionOneOf;
        use qdrant_client::qdrant::r#match::MatchValue;
        let any = filter
            .must
            .iter()
            .find_map(|c| match &c.condition_one_of {
                Some(ConditionOneOf::Filter(f)) => Some(f.clone()),
                _ => None,
            })
            .expect("owner clause");
        any.should
            .iter()
            .map(|c| match &c.condition_one_of {
                Some(ConditionOneOf::Filter(f)) => {
                    let mut layer = String::new();
                    let mut conds = Vec::new();
                    for m in &f.must {
                        match &m.condition_one_of {
                            Some(ConditionOneOf::Field(fc)) => {
                                let v = match fc.r#match.clone().and_then(|m| m.match_value) {
                                    Some(MatchValue::Keyword(k)) => k,
                                    other => format!("{other:?}"),
                                };
                                if fc.key == "layer" {
                                    layer = v;
                                } else {
                                    conds.push(format!("{}={v}", fc.key));
                                }
                            }
                            Some(ConditionOneOf::IsEmpty(e)) => conds.push(format!("{}=∅", e.key)),
                            other => panic!("unexpected {other:?}"),
                        }
                    }
                    (layer, conds)
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn search_filter_restricts_each_layer_to_the_callers_scope() {
        let mut c = user_ctx("user-a");
        c.scope.project_id = Some("px".to_string());
        let filter = scoped_search_filter(&c, &HashMap::new()).unwrap().unwrap();
        assert_eq!(
            owner_clause(&filter),
            vec![
                (
                    "\"Agent\"".to_string(),
                    vec!["user_id=user-a".to_string(), "agent_id=∅".to_string()]
                ),
                ("\"User\"".to_string(), vec!["user_id=user-a".to_string()]),
                ("\"Project\"".to_string(), vec!["project_id=px".to_string()]),
                ("\"Tenant\"".to_string(), vec![]),
            ],
            "no session, team or org: those layers are not searched"
        );
        assert_eq!(tenant_keys(&filter), vec!["tenant_id".to_string()]);
    }

    #[test]
    fn list_filter_of_an_invisible_layer_is_none() {
        let c = user_ctx("user-a");
        assert!(
            scoped_list_filter(&c, MemoryLayer::Project)
                .unwrap()
                .is_none()
        );
        assert!(scoped_list_filter(&c, MemoryLayer::User).unwrap().is_some());
        let mut system = user_ctx("system");
        system.scope = mk_core::types::MemoryScope::all_owners();
        let f = scoped_list_filter(&system, MemoryLayer::Project)
            .unwrap()
            .unwrap();
        assert_eq!(f.must.len(), 2, "tenant and layer only");
    }

    #[test]
    fn owner_fields_are_top_level_and_authoritative_on_read() {
        let provider = setup_provider();
        let mut entry = MemoryEntry {
            id: "u1".to_string(),
            layer: MemoryLayer::User,
            embedding: Some(vec![0.1, 0.2, 0.3]),
            ..MemoryEntry::default()
        };
        crate::scope::stamp(&mut entry, &user_ctx("user-a"));
        let point = provider.entry_to_point(&entry).unwrap();
        let v: Value = point.payload["user_id"].clone().into();
        assert_eq!(v, json!("user-a"));
        // A forged copy inside the serialised metadata is ignored.
        let mut payload = point.payload.clone();
        payload.insert(
            "metadata".to_string(),
            r#"{"user_id":"user-b","project_id":"px"}"#.to_string().into(),
        );
        let read = provider
            .point_to_entry(ScoredPoint {
                id: point.id.clone(),
                version: 0,
                score: 1.0,
                payload,
                vectors: Some(VectorsOutput {
                    vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                        vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                            qdrant_client::qdrant::DenseVector {
                                data: vec![0.1, 0.2, 0.3],
                            },
                        )),
                        ..Default::default()
                    })),
                }),
                order_value: None,
                shard_key: None,
            })
            .unwrap();
        assert_eq!(read.metadata["user_id"], json!("user-a"));
        assert!(!read.metadata.contains_key("project_id"));
    }

    #[test]
    fn default_search_filter_excludes_compacted_entries() {
        let filter = search_filter("t1", &HashMap::new());
        assert_eq!(tenant_keys(&filter), vec!["tenant_id".to_string()]);
        assert_eq!(is_empty_keys(&filter), vec!["compacted_into".to_string()]);
    }

    #[test]
    fn include_compacted_true_drops_the_compaction_condition() {
        let filters = HashMap::from([("include_compacted".to_string(), json!(true))]);
        let filter = search_filter("t1", &filters);
        assert_eq!(tenant_keys(&filter), vec!["tenant_id".to_string()]);
        assert!(is_empty_keys(&filter).is_empty());
    }

    #[test]
    fn include_compacted_must_be_boolean_true() {
        for v in [json!(false), json!("true"), json!(1)] {
            let filters = HashMap::from([("include_compacted".to_string(), v)]);
            assert_eq!(
                is_empty_keys(&search_filter("t1", &filters)),
                vec!["compacted_into".to_string()]
            );
        }
    }

    #[test]
    fn compacted_into_is_copied_to_a_top_level_payload_field() {
        let provider = setup_provider();
        let mut entry = MemoryEntry {
            id: "s1".to_string(),
            embedding: Some(vec![0.1, 0.2, 0.3]),
            ..MemoryEntry::default()
        };
        let plain = provider.entry_to_point(&entry).unwrap();
        assert!(!plain.payload.contains_key("compacted_into"));

        entry
            .metadata
            .insert("compacted_into".to_string(), json!("cmp_abc"));
        let point = provider.entry_to_point(&entry).unwrap();
        let v: Value = point.payload["compacted_into"].clone().into();
        assert_eq!(v, json!("cmp_abc"));
    }

    #[test]
    fn importance_score_is_persisted_in_the_payload() {
        let provider = setup_provider();
        let mut entry = MemoryEntry {
            id: "s1".to_string(),
            embedding: Some(vec![0.1, 0.2, 0.3]),
            importance_score: Some(0.25),
            ..MemoryEntry::default()
        };
        let point = provider.entry_to_point(&entry).unwrap();
        let v: Value = point.payload["importance_score"].clone().into();
        assert_eq!(v.as_f64(), Some(0.25));

        // No score: no field (absent means "unknown", not zero).
        entry.importance_score = None;
        let point = provider.entry_to_point(&entry).unwrap();
        assert!(!point.payload.contains_key("importance_score"));

        // A non-finite score is never written.
        entry.importance_score = Some(f32::NAN);
        let point = provider.entry_to_point(&entry).unwrap();
        assert!(!point.payload.contains_key("importance_score"));
    }

    #[test]
    fn importance_score_round_trips_through_a_point() {
        let provider = setup_provider();
        let entry = MemoryEntry {
            id: "s1".to_string(),
            content: "c".to_string(),
            embedding: Some(vec![0.1, 0.2, 0.3]),
            importance_score: Some(0.3),
            created_at: 5,
            updated_at: 6,
            ..MemoryEntry::default()
        };
        let stored = provider.entry_to_point(&entry).unwrap();
        let scored = ScoredPoint {
            id: stored.id,
            payload: stored.payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.9,
            version: 0,
            order_value: None,
            shard_key: None,
        };
        let back = provider.point_to_entry(scored).unwrap();
        assert_eq!(back.importance_score, Some(0.3));
    }

    #[test]
    fn missing_or_invalid_importance_payload_reads_as_none() {
        assert_eq!(importance_from_payload(None), None);
        assert_eq!(importance_from_payload(Some(json!("high"))), None);
        assert_eq!(importance_from_payload(Some(json!(f64::MAX))), None);
        assert_eq!(importance_from_payload(Some(json!(0.5))), Some(0.5));
        assert_eq!(importance_from_payload(Some(json!(1))), Some(1.0));
    }

    #[test]
    fn test_point_to_entry_conversion() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert(
            "metadata".to_string(),
            serde_json::to_string(&HashMap::<String, Value>::new())
                .unwrap()
                .into(),
        );
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let entry = provider.point_to_entry(point).unwrap();

        assert_eq!(entry.id, "test-id");
        assert_eq!(entry.content, "test content");
        assert_eq!(entry.layer, MemoryLayer::Agent);
        assert_eq!(entry.created_at, 1000);
        assert_eq!(entry.updated_at, 2000);
        assert_eq!(entry.embedding, Some(vec![0.1, 0.2, 0.3]));
    }

    #[test]
    fn test_point_to_entry_with_metadata() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert(
            "metadata".to_string(),
            serde_json::to_string(&HashMap::from([("key".to_string(), json!("value"))]))
                .unwrap()
                .into(),
        );
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let entry = provider.point_to_entry(point).unwrap();

        assert_eq!(entry.id, "test-id");
        assert_eq!(entry.content, "test content");
        assert_eq!(entry.embedding.unwrap(), vec![0.1, 0.2, 0.3]);
        assert_eq!(entry.layer, MemoryLayer::Agent);
        assert_eq!(entry.metadata.get("key").unwrap(), &json!("value"));
        // Use approx comparison for floating point
        let score_value = entry.metadata.get("score").unwrap().as_f64().unwrap();
        assert!((score_value - 0.95).abs() < 0.0001);
        assert_eq!(entry.created_at, 1000);
        assert_eq!(entry.updated_at, 2000);
    }

    #[test]
    fn test_entry_to_point_missing_embedding() {
        let provider = setup_provider();
        let entry = MemoryEntry {
            summaries: std::collections::HashMap::new(),
            context_vector: None,
            importance_score: None,
            id: "test-id".to_string(),
            content: "test content".to_string(),
            embedding: None,
            layer: MemoryLayer::Agent,
            metadata: std::collections::HashMap::new(),
            created_at: 1000,
            updated_at: 2000,
        };

        let result = provider.entry_to_point(&entry);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "Entry missing embedding");
    }

    #[test]
    fn test_point_to_entry_missing_payload_fields() {
        let provider = setup_provider();
        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload: std::collections::HashMap::new(),
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
    }

    #[test]
    fn test_point_to_entry_invalid_layer() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert("layer".to_string(), "\"InvalidLayer\"".to_string().into());
        payload.insert("metadata".to_string(), "{}".to_string().into());
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
    }

    #[test]
    fn test_point_to_entry_missing_metadata() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Missing metadata in payload"
        );
    }

    #[test]
    fn test_point_to_entry_unsupported_vector() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert("metadata".to_string(), "{}".to_string().into());
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: None,
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Unsupported or missing vector format"
        );
    }

    #[test]
    fn test_point_to_entry_invalid_metadata_json() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert("metadata".to_string(), "invalid-json".to_string().into());
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: Some(VectorsOutput {
                vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                    vector: Some(qdrant_client::qdrant::vector_output::Vector::Dense(
                        qdrant_client::qdrant::DenseVector {
                            data: vec![0.1, 0.2, 0.3],
                        },
                    )),
                    ..Default::default()
                })),
            }),
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
    }

    #[test]
    fn test_point_to_entry_missing_vector() {
        let provider = setup_provider();
        let mut payload = HashMap::new();
        payload.insert("id".to_string(), "test-id".to_string().into());
        payload.insert("content".to_string(), "test content".to_string().into());
        payload.insert(
            "layer".to_string(),
            serde_json::to_string(&MemoryLayer::Agent).unwrap().into(),
        );
        payload.insert("metadata".to_string(), "{}".to_string().into());
        payload.insert("created_at".to_string(), 1000.into());
        payload.insert("updated_at".to_string(), 2000.into());

        let point = ScoredPoint {
            id: Some(PointId::from("test-id".to_string())),
            payload,
            vectors: None,
            score: 0.95,
            version: 1,
            order_value: None,
            shard_key: None,
        };

        let result = provider.point_to_entry(point);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "Point missing vector");
    }

    fn restorable(id: &str, tenant: &str, updated_at: i64) -> MemoryEntry {
        let mut e = MemoryEntry {
            id: id.to_string(),
            updated_at,
            ..Default::default()
        };
        e.metadata.insert("tenant_id".to_string(), json!(tenant));
        e
    }

    #[test]
    fn restore_never_overwrites_another_tenants_point() {
        let stored = restorable("m1", "tenant-a", 1);
        let incoming = restorable("m1", "tenant-b", 5);
        for mode in [
            RestoreMode::Merge,
            RestoreMode::Replace,
            RestoreMode::SkipExisting,
        ] {
            assert_eq!(
                restore_decision(Some(&stored), &incoming, "tenant-b", mode),
                RestoreOutcome::ForeignTenant
            );
        }
        // Another id mapping to the same point is not this memory either.
        let other_id = restorable("m2", "tenant-b", 1);
        assert_eq!(
            restore_decision(Some(&other_id), &incoming, "tenant-b", RestoreMode::Replace),
            RestoreOutcome::ForeignTenant
        );
    }

    #[test]
    fn restore_modes_decide_over_the_same_tenants_copy() {
        let stored = restorable("m1", "t", 10);
        let older = restorable("m1", "t", 5);
        let newer = restorable("m1", "t", 20);
        assert_eq!(
            restore_decision(None, &older, "t", RestoreMode::SkipExisting),
            RestoreOutcome::Written { replaced: false }
        );
        assert_eq!(
            restore_decision(Some(&stored), &newer, "t", RestoreMode::SkipExisting),
            RestoreOutcome::KeptExisting
        );
        assert_eq!(
            restore_decision(Some(&stored), &older, "t", RestoreMode::Merge),
            RestoreOutcome::KeptExisting
        );
        assert_eq!(
            restore_decision(Some(&stored), &newer, "t", RestoreMode::Merge),
            RestoreOutcome::Written { replaced: true }
        );
        assert_eq!(
            restore_decision(Some(&stored), &older, "t", RestoreMode::Replace),
            RestoreOutcome::Written { replaced: true }
        );
    }
}
