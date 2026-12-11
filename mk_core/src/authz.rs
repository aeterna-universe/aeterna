//! Authorisation of privileged operations on the caller's stored roles.
//!
//! Every privileged operation (granting or revoking a role, creating a unit,
//! changing a policy or governance configuration, reading audit logs or
//! instance-wide data) is decided here, in code, on the roles the server has
//! stored for the caller. A policy engine (Cedar, Permit) may add further
//! restrictions on top, but it is never the only gate.
//!
//! # Model
//!
//! * A **PlatformAdmin** is recognised only from a role row in the instance
//!   scope (`tenant_id = '__root__'`, [`INSTANCE_SCOPE_TENANT_ID`]). A
//!   `PlatformAdmin` row in a tenant confers nothing.
//! * A **TenantAdmin** of tenant `T` holds a `TenantAdmin` row in `T`.
//!   PlatformAdmin counts as TenantAdmin of every tenant.
//! * An **Admin of a unit** holds `Admin` on that unit or on one of its
//!   ancestors (project -> team -> organization -> tenant). TenantAdmin is
//!   accepted wherever a unit Admin is. Roles are never flattened across
//!   units: `Admin` on one project says nothing about a sibling project.
//!
//! # Grants
//!
//! [`Caller::authorize_grant`] allows granting role `R` on unit `U` only when
//! `U` exists in the caller's tenant, the caller is TenantAdmin (or Admin on
//! `U` or an ancestor), and `R` ranks no higher than what the caller holds
//! there. PlatformAdmin is granted only by a PlatformAdmin and only in the
//! instance scope; TenantAdmin only on the tenant itself.
//!
//! # Knowledge curation
//!
//! [`Caller::may_curate_knowledge`] (see [`curates`]) allows creating,
//! changing, approving or rejecting knowledge on a layer only with a stored
//! role at or above it: TenantAdmin (or Admin on the tenant) for every layer,
//! Admin on a unit for its level and below, Architect for Org/Team/Project,
//! TechLead for Team/Project, Developer for Project. Viewer and Agent curate
//! nothing.
//!
//! ```
//! use mk_core::authz::{rank, Caller};
//! use mk_core::types::Role;
//!
//! let caller = Caller::from_parts("u1", "t1", false, vec![("p1".into(), Role::Admin.into())]);
//! assert!(caller.is_admin_on(&["p1".to_string(), "team1".to_string(), "t1".to_string()]));
//! assert!(!caller.is_admin_on(&["p2".to_string(), "team1".to_string(), "t1".to_string()]));
//! assert!(rank(&Role::TenantAdmin.into()) > rank(&Role::Admin.into()));
//! ```

use async_trait::async_trait;
use thiserror::Error;

use crate::types::{INSTANCE_SCOPE_TENANT_ID, KnowledgeLayer, Role, RoleIdentifier};

/// Why an authorisation decision did not allow the operation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthzError {
    /// The caller lacks the required role.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// The target (unit, tenant, grant) does not exist where the caller may
    /// see it.
    #[error("not found: {0}")]
    NotFound(String),
    /// The request is malformed (e.g. a role on the wrong kind of scope).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The operation would leave the tenant without a TenantAdmin.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The role store could not be read; the decision fails closed.
    #[error("authorisation store error: {0}")]
    Store(String),
}

impl AuthzError {
    /// A stable machine-readable code for API error bodies.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Forbidden(_) => "forbidden",
            Self::NotFound(_) => "not_found",
            Self::Invalid(_) => "invalid_role_scope",
            Self::Conflict(_) => "last_tenant_admin",
            Self::Store(_) => "authz_store_error",
        }
    }
}

/// Read access to the stored role assignments and the unit hierarchy.
///
/// Implemented by the Postgres backends. Every method reads the shared
/// store, so a decision made on one replica is the decision every replica
/// makes.
#[async_trait]
pub trait GrantStore: Send + Sync {
    /// The user's role rows in `tenant_id` as `(unit_id, role)`; never the
    /// instance-scope rows.
    async fn grants_in_tenant(
        &self,
        user_id: &str,
        tenant_id: &str,
    ) -> Result<Vec<(String, RoleIdentifier)>, AuthzError>;

    /// Whether the user holds `PlatformAdmin` in the instance scope
    /// (`tenant_id = '__root__'`).
    async fn is_instance_platform_admin(&self, user_id: &str) -> Result<bool, AuthzError>;

    /// `unit_id` followed by its ancestors, nearest first, ending with the
    /// tenant id. `Some(vec![tenant_id])` when `unit_id` is the tenant
    /// itself; `None` when `unit_id` is not a unit of `tenant_id`.
    async fn unit_chain(
        &self,
        tenant_id: &str,
        unit_id: &str,
    ) -> Result<Option<Vec<String>>, AuthzError>;

    /// Number of distinct users holding `TenantAdmin` in `tenant_id`.
    async fn tenant_admin_count(&self, tenant_id: &str) -> Result<usize, AuthzError>;
}

/// Metadata key of a knowledge item naming the unit that owns it (the
/// tenant id for Tenant-layer items); curation is decided on it
/// ([`Caller::require_knowledge_curation`]). Set by the server only.
pub const KNOWLEDGE_OWNER_UNIT_KEY: &str = "owner_unit";

/// Privilege rank used for "nobody grants a role above their own".
///
/// `Viewer`/`Agent` < `Developer` < `TechLead` < `Architect` < `Admin` <
/// `TenantAdmin` < `PlatformAdmin`. A custom role ranks with `Developer`.
#[must_use]
pub fn rank(role: &RoleIdentifier) -> u8 {
    match role {
        RoleIdentifier::Known(r) => match r {
            Role::Viewer | Role::Agent => 0,
            Role::Developer => 1,
            Role::TechLead => 2,
            Role::Architect => 3,
            Role::Admin => 4,
            Role::TenantAdmin => 5,
            Role::PlatformAdmin => 6,
        },
        RoleIdentifier::Custom(_) => 1,
    }
}

const RANK_ADMIN: u8 = 4;
const RANK_TENANT_ADMIN: u8 = 5;
const RANK_PLATFORM_ADMIN: u8 = 6;

fn is_role(role: &RoleIdentifier, wanted: &Role) -> bool {
    matches!(role, RoleIdentifier::Known(r) if r == wanted)
}

/// Depth of the units of a knowledge layer: tenant 0, organization 1,
/// team 2, project 3 (the length of a unit's chain minus one).
fn layer_level(layer: KnowledgeLayer) -> usize {
    match layer {
        KnowledgeLayer::Tenant => 0,
        KnowledgeLayer::Org => 1,
        KnowledgeLayer::Team => 2,
        KnowledgeLayer::Project => 3,
    }
}

/// Whether `role` (held on a unit at or above the layer) curates `layer`.
#[must_use]
pub fn curates(role: &RoleIdentifier, layer: KnowledgeLayer) -> bool {
    let RoleIdentifier::Known(role) = role else {
        return false;
    };
    match role {
        Role::Admin | Role::TenantAdmin | Role::PlatformAdmin => true,
        Role::Architect => !matches!(layer, KnowledgeLayer::Tenant),
        Role::TechLead => matches!(layer, KnowledgeLayer::Team | KnowledgeLayer::Project),
        Role::Developer => matches!(layer, KnowledgeLayer::Project),
        Role::Viewer | Role::Agent => false,
    }
}

/// The caller's stored roles in one tenant, loaded from a [`GrantStore`].
#[derive(Debug, Clone)]
pub struct Caller {
    user_id: String,
    tenant_id: String,
    platform_admin: bool,
    /// `(unit_id, role)` rows in the tenant. `PlatformAdmin` rows held in
    /// the tenant are dropped: PlatformAdmin is an instance-scope role.
    grants: Vec<(String, RoleIdentifier)>,
}

impl Caller {
    /// Load the caller's roles in `tenant_id` from `store`.
    ///
    /// # Errors
    /// [`AuthzError::Store`] when the store cannot be read.
    pub async fn load(
        store: &dyn GrantStore,
        user_id: &str,
        tenant_id: &str,
    ) -> Result<Self, AuthzError> {
        let platform_admin = store.is_instance_platform_admin(user_id).await?;
        let grants = if tenant_id == INSTANCE_SCOPE_TENANT_ID {
            Vec::new()
        } else {
            store.grants_in_tenant(user_id, tenant_id).await?
        };
        Ok(Self::from_parts(user_id, tenant_id, platform_admin, grants))
    }

    /// Build a caller from already-loaded parts (tests, callers that hold
    /// the rows).
    #[must_use]
    pub fn from_parts(
        user_id: &str,
        tenant_id: &str,
        platform_admin: bool,
        grants: Vec<(String, RoleIdentifier)>,
    ) -> Self {
        // PlatformAdmin comes from `platform_admin` only, and TenantAdmin
        // counts only on the tenant itself (where a grant can place it).
        let grants = grants
            .into_iter()
            .filter(|(u, r)| {
                !is_role(r, &Role::PlatformAdmin)
                    && (u == tenant_id || !is_role(r, &Role::TenantAdmin))
            })
            .collect();
        Self {
            user_id: user_id.to_string(),
            tenant_id: tenant_id.to_string(),
            platform_admin,
            grants,
        }
    }

    #[must_use]
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    #[must_use]
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// PlatformAdmin, from an instance-scope row only.
    #[must_use]
    pub fn is_platform_admin(&self) -> bool {
        self.platform_admin
    }

    /// The roles the caller holds in the tenant as they count for
    /// decisions (a TenantAdmin row on a sub-unit is not among them), plus
    /// PlatformAdmin when held: for role floors that need a role list.
    #[must_use]
    pub fn effective_roles(&self) -> Vec<RoleIdentifier> {
        let mut roles: Vec<RoleIdentifier> = self.grants.iter().map(|(_, r)| r.clone()).collect();
        if self.platform_admin {
            roles.push(Role::PlatformAdmin.into());
        }
        roles.dedup();
        roles
    }

    /// TenantAdmin of this tenant (or PlatformAdmin).
    #[must_use]
    pub fn is_tenant_admin(&self) -> bool {
        self.platform_admin
            || self
                .grants
                .iter()
                .any(|(u, r)| *u == self.tenant_id && is_role(r, &Role::TenantAdmin))
    }

    /// Highest rank the caller holds on any unit of `chain` (a unit and its
    /// ancestors). TenantAdmin and PlatformAdmin hold their rank everywhere
    /// in the tenant.
    #[must_use]
    pub fn rank_on(&self, chain: &[String]) -> Option<u8> {
        if self.platform_admin {
            return Some(RANK_PLATFORM_ADMIN);
        }
        if self.is_tenant_admin() {
            return Some(RANK_TENANT_ADMIN);
        }
        self.grants
            .iter()
            .filter(|(unit, _)| chain.iter().any(|c| c == unit))
            .map(|(_, r)| rank(r))
            .max()
    }

    /// Admin on a unit of `chain`, or TenantAdmin/PlatformAdmin.
    #[must_use]
    pub fn is_admin_on(&self, chain: &[String]) -> bool {
        self.rank_on(chain).is_some_and(|r| r >= RANK_ADMIN)
    }

    /// Admin of at least one unit of the tenant, or TenantAdmin.
    #[must_use]
    pub fn administers_anything(&self) -> bool {
        self.is_tenant_admin() || self.grants.iter().any(|(_, r)| rank(r) >= RANK_ADMIN)
    }

    /// Any role in the tenant (or PlatformAdmin).
    #[must_use]
    pub fn is_tenant_member(&self) -> bool {
        self.platform_admin || !self.grants.is_empty()
    }

    /// Require [`Self::is_tenant_member`].
    ///
    /// # Errors
    /// [`AuthzError::Forbidden`] for an identity without a role in the
    /// tenant.
    pub fn require_tenant_member(&self) -> Result<(), AuthzError> {
        if self.is_tenant_member() {
            Ok(())
        } else {
            Err(AuthzError::Forbidden(
                "a role in this tenant is required".into(),
            ))
        }
    }

    /// Require a role on `unit_id` or one of its ancestors (TenantAdmin
    /// accepted); returns the unit's chain.
    ///
    /// # Errors
    /// [`AuthzError::NotFound`] when the unit is not in the tenant,
    /// [`AuthzError::Forbidden`] when the caller holds no role on it.
    pub async fn require_unit_member(
        &self,
        store: &dyn GrantStore,
        unit_id: &str,
    ) -> Result<Vec<String>, AuthzError> {
        let chain = self.chain_of(store, unit_id).await?;
        if self.is_member_of(&chain) {
            Ok(chain)
        } else {
            Err(AuthzError::Forbidden(format!(
                "a role on unit {unit_id} or an ancestor is required"
            )))
        }
    }

    /// Any role on a unit of `chain` (membership), or TenantAdmin.
    #[must_use]
    pub fn is_member_of(&self, chain: &[String]) -> bool {
        self.rank_on(chain).is_some()
    }

    /// Whether the caller may curate knowledge at `layer`: write items of
    /// the layer directly, and approve, reject or retarget promotions into
    /// it. Knowledge items carry a layer but no unit, so the role must be
    /// held on a unit at or above the layer's level (tenant, organization,
    /// team, project), never flattened from a lower unit:
    ///
    /// * TenantAdmin (or PlatformAdmin), or `Admin` at tenant scope: every
    ///   layer.
    /// * `Admin` on a unit: the unit's level and below.
    /// * `Architect`: Org, Team and Project, from an organization (or
    ///   tenant) grant for Org.
    /// * `TechLead`: Team and Project.
    /// * `Developer`: Project only.
    ///
    /// # Errors
    /// [`AuthzError::Store`] when the hierarchy cannot be read.
    pub async fn may_curate_knowledge(
        &self,
        store: &dyn GrantStore,
        layer: KnowledgeLayer,
    ) -> Result<bool, AuthzError> {
        if self.is_tenant_admin() {
            return Ok(true);
        }
        let wanted = layer_level(layer);
        for (unit, role) in &self.grants {
            if !curates(role, layer) {
                continue;
            }
            let Some(chain) = store.unit_chain(&self.tenant_id, unit).await? else {
                continue;
            };
            if chain.len().saturating_sub(1) <= wanted {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Require that the caller may curate the knowledge item of `layer`
    /// owned by `unit_id` (create, change, delete or review it): a role
    /// that curates the layer ([`curates`]) held on the unit or one of its
    /// ancestors, or TenantAdmin. The unit must be of the layer's level
    /// (the tenant itself for the Tenant layer, an organization for Org, a
    /// team for Team, a project for Project).
    ///
    /// # Errors
    /// [`AuthzError::NotFound`] when the unit is not in the tenant,
    /// [`AuthzError::Invalid`] when it is not of the layer's level,
    /// [`AuthzError::Forbidden`] when the caller holds no such role.
    pub async fn require_knowledge_curation(
        &self,
        store: &dyn GrantStore,
        layer: KnowledgeLayer,
        unit_id: &str,
    ) -> Result<(), AuthzError> {
        let chain = self.chain_of(store, unit_id).await?;
        if chain.len().saturating_sub(1) != layer_level(layer) {
            return Err(AuthzError::Invalid(format!(
                "unit {unit_id} is not a unit of the {layer:?} layer"
            )));
        }
        if self.is_tenant_admin()
            || self
                .grants
                .iter()
                .any(|(u, r)| curates(r, layer) && chain.iter().any(|c| c == u))
        {
            Ok(())
        } else {
            Err(AuthzError::Forbidden(format!(
                "no role on {unit_id} or an ancestor allows curating its {layer:?} knowledge"
            )))
        }
    }

    /// Require PlatformAdmin (instance scope).
    ///
    /// # Errors
    /// [`AuthzError::Forbidden`] otherwise.
    pub fn require_platform_admin(&self) -> Result<(), AuthzError> {
        if self.platform_admin {
            Ok(())
        } else {
            Err(AuthzError::Forbidden("PlatformAdmin role required".into()))
        }
    }

    /// Require TenantAdmin of the caller's tenant (or PlatformAdmin).
    ///
    /// # Errors
    /// [`AuthzError::Forbidden`] otherwise.
    pub fn require_tenant_admin(&self) -> Result<(), AuthzError> {
        if self.is_tenant_admin() {
            Ok(())
        } else {
            Err(AuthzError::Forbidden(
                "TenantAdmin role required for this tenant".into(),
            ))
        }
    }

    /// Resolve `unit_id` in the caller's tenant and return its chain.
    ///
    /// # Errors
    /// [`AuthzError::NotFound`] when the unit is not in the tenant.
    pub async fn chain_of(
        &self,
        store: &dyn GrantStore,
        unit_id: &str,
    ) -> Result<Vec<String>, AuthzError> {
        store
            .unit_chain(&self.tenant_id, unit_id)
            .await?
            .ok_or_else(|| AuthzError::NotFound(format!("unit {unit_id} in this tenant")))
    }

    /// Require Admin on `unit_id` or an ancestor (TenantAdmin accepted);
    /// returns the unit's chain.
    ///
    /// # Errors
    /// [`AuthzError::NotFound`] when the unit is not in the tenant,
    /// [`AuthzError::Forbidden`] when the caller is not an admin of it.
    pub async fn require_unit_admin(
        &self,
        store: &dyn GrantStore,
        unit_id: &str,
    ) -> Result<Vec<String>, AuthzError> {
        let chain = self.chain_of(store, unit_id).await?;
        if self.is_admin_on(&chain) {
            Ok(chain)
        } else {
            Err(AuthzError::Forbidden(format!(
                "Admin role on unit {unit_id} or an ancestor required"
            )))
        }
    }

    /// Decide whether the caller may grant (or revoke) `role` on
    /// `unit_id`. `unit_id` is the instance scope (`__root__`), the tenant
    /// id, or a unit of the tenant.
    ///
    /// # Errors
    /// See the module documentation.
    pub async fn authorize_grant(
        &self,
        store: &dyn GrantStore,
        unit_id: &str,
        role: &RoleIdentifier,
    ) -> Result<GrantScope, AuthzError> {
        let wants_platform_admin = is_role(role, &Role::PlatformAdmin);
        if unit_id == INSTANCE_SCOPE_TENANT_ID || wants_platform_admin {
            if !wants_platform_admin || unit_id != INSTANCE_SCOPE_TENANT_ID {
                return Err(AuthzError::Invalid(
                    "only PlatformAdmin is held in the instance scope, and only there".into(),
                ));
            }
            self.require_platform_admin()?;
            return Ok(GrantScope::Instance);
        }
        if is_role(role, &Role::TenantAdmin) {
            if unit_id != self.tenant_id {
                return Err(AuthzError::Invalid(
                    "TenantAdmin can only be granted on the tenant itself".into(),
                ));
            }
            self.require_tenant_admin()?;
            return Ok(GrantScope::Tenant);
        }
        let chain = self.chain_of(store, unit_id).await?;
        if !self.is_admin_on(&chain) {
            return Err(AuthzError::Forbidden(format!(
                "Admin role on unit {unit_id} or an ancestor, or TenantAdmin, required"
            )));
        }
        let held = self.rank_on(&chain).unwrap_or(0);
        if rank(role) > held {
            return Err(AuthzError::Forbidden(format!(
                "cannot grant {role}: it ranks above the caller's own role"
            )));
        }
        Ok(if chain.len() == 1 {
            GrantScope::Tenant
        } else {
            GrantScope::Unit(chain)
        })
    }

    /// Like [`Self::authorize_grant`] for removing `role` from `subject`,
    /// and refuses to remove the last TenantAdmin of the tenant.
    ///
    /// # Errors
    /// See [`Self::authorize_grant`]; [`AuthzError::Conflict`] for the last
    /// TenantAdmin.
    pub async fn authorize_revoke(
        &self,
        store: &dyn GrantStore,
        subject: &str,
        unit_id: &str,
        role: &RoleIdentifier,
    ) -> Result<GrantScope, AuthzError> {
        let scope = self.authorize_grant(store, unit_id, role).await?;
        // Only a TenantAdmin row on the tenant itself grants anything; the
        // store counts only active users holding one (migration 065).
        if is_role(role, &Role::TenantAdmin) && unit_id == self.tenant_id {
            let subject_holds_it = store
                .grants_in_tenant(subject, &self.tenant_id)
                .await?
                .iter()
                .any(|(u, r)| is_role(r, &Role::TenantAdmin) && u == unit_id);
            if subject_holds_it && store.tenant_admin_count(&self.tenant_id).await? <= 1 {
                return Err(AuthzError::Conflict(
                    "refusing to revoke the last TenantAdmin of the tenant".into(),
                ));
            }
        }
        Ok(scope)
    }

    /// Whether the caller may see a grant held by `subject` on `unit_id`:
    /// the subject themselves, a TenantAdmin, or an Admin of the unit.
    ///
    /// # Errors
    /// [`AuthzError::Store`] when the hierarchy cannot be read.
    pub async fn may_view_grant(
        &self,
        store: &dyn GrantStore,
        subject: &str,
        unit_id: &str,
    ) -> Result<bool, AuthzError> {
        if subject == self.user_id || self.is_tenant_admin() {
            return Ok(true);
        }
        Ok(match store.unit_chain(&self.tenant_id, unit_id).await? {
            Some(chain) => self.is_admin_on(&chain),
            None => false,
        })
    }
}

/// Where an authorised grant is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantScope {
    /// The instance scope (`tenant_id = unit_id = '__root__'`).
    Instance,
    /// The tenant itself (`unit_id = tenant_id`).
    Tenant,
    /// A unit; the chain from the unit up to the tenant.
    Unit(Vec<String>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Curating a knowledge item needs the role on the item's own unit or
    /// an ancestor: a Developer of p1 does not curate p3's items.
    #[tokio::test]
    async fn knowledge_curation_is_bound_to_the_owning_unit() {
        let s = Mem::world();
        s.grant("dev", "t1", "p1", Role::Developer);
        s.grant("lead", "t1", "team1", Role::TechLead);
        let dev = caller(&s, "dev").await;
        let lead = caller(&s, "lead").await;
        let p = KnowledgeLayer::Project;
        assert!(dev.require_knowledge_curation(&s, p, "p1").await.is_ok());
        assert!(matches!(
            dev.require_knowledge_curation(&s, p, "p3").await,
            Err(AuthzError::Forbidden(_))
        ));
        assert!(lead.require_knowledge_curation(&s, p, "p2").await.is_ok());
        assert!(
            lead.require_knowledge_curation(&s, KnowledgeLayer::Team, "team1")
                .await
                .is_ok()
        );
        assert!(
            lead.require_knowledge_curation(&s, KnowledgeLayer::Team, "team2")
                .await
                .is_err()
        );
        assert!(matches!(
            dev.require_knowledge_curation(&s, p, "team1").await,
            Err(AuthzError::Invalid(_))
        ));
        assert!(matches!(
            dev.require_knowledge_curation(&s, p, "orgb").await,
            Err(AuthzError::NotFound(_))
        ));
    }

    /// TenantAdmin counts only where it can be granted: on the tenant
    /// itself. A TenantAdmin row on a sub-unit (an archive or a direct
    /// write) is not tenant-wide admin.
    #[test]
    fn tenant_admin_counts_only_on_the_tenant_unit() {
        let on_tenant = Caller::from_parts(
            "u",
            "t1",
            false,
            vec![("t1".into(), Role::TenantAdmin.into())],
        );
        assert!(on_tenant.is_tenant_admin());
        let on_project = Caller::from_parts(
            "u",
            "t1",
            false,
            vec![("p1".into(), Role::TenantAdmin.into())],
        );
        assert!(!on_project.is_tenant_admin());
        assert!(!on_project.is_admin_on(&["p1".to_string(), "team1".to_string()]));
    }

    /// tenant t1: org1 > team1 > {p1, p2}; org2 > team2 > p3. tenant t2: orgb.
    #[derive(Default)]
    struct Mem {
        rows: Mutex<Vec<(String, String, String, RoleIdentifier)>>, // user, tenant, unit, role
        parents: HashMap<String, (String, Option<String>)>,         // unit -> (tenant, parent)
    }

    impl Mem {
        fn world() -> Self {
            let mut parents = HashMap::new();
            for (u, t, p) in [
                ("org1", "t1", None),
                ("team1", "t1", Some("org1")),
                ("p1", "t1", Some("team1")),
                ("p2", "t1", Some("team1")),
                ("org2", "t1", None),
                ("team2", "t1", Some("org2")),
                ("p3", "t1", Some("team2")),
                ("orgb", "t2", None),
            ] {
                parents.insert(u.to_string(), (t.to_string(), p.map(str::to_string)));
            }
            Self {
                rows: Mutex::new(Vec::new()),
                parents,
            }
        }
        fn grant(&self, user: &str, tenant: &str, unit: &str, role: Role) {
            self.rows
                .lock()
                .unwrap()
                .push((user.into(), tenant.into(), unit.into(), role.into()));
        }
    }

    #[async_trait]
    impl GrantStore for Mem {
        async fn grants_in_tenant(
            &self,
            user_id: &str,
            tenant_id: &str,
        ) -> Result<Vec<(String, RoleIdentifier)>, AuthzError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(u, t, _, _)| u == user_id && t == tenant_id)
                .map(|(_, _, unit, r)| (unit.clone(), r.clone()))
                .collect())
        }
        async fn is_instance_platform_admin(&self, user_id: &str) -> Result<bool, AuthzError> {
            Ok(self.rows.lock().unwrap().iter().any(|(u, t, _, r)| {
                u == user_id && t == INSTANCE_SCOPE_TENANT_ID && is_role(r, &Role::PlatformAdmin)
            }))
        }
        async fn unit_chain(
            &self,
            tenant_id: &str,
            unit_id: &str,
        ) -> Result<Option<Vec<String>>, AuthzError> {
            if unit_id == tenant_id {
                return Ok(Some(vec![tenant_id.to_string()]));
            }
            let mut chain = Vec::new();
            let mut cur = Some(unit_id.to_string());
            while let Some(u) = cur {
                match self.parents.get(&u) {
                    Some((t, p)) if t == tenant_id => {
                        chain.push(u);
                        cur = p.clone();
                    }
                    _ => return Ok(None),
                }
            }
            chain.push(tenant_id.to_string());
            Ok(Some(chain))
        }
        async fn tenant_admin_count(&self, tenant_id: &str) -> Result<usize, AuthzError> {
            let mut users: Vec<String> = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, t, _, r)| t == tenant_id && is_role(r, &Role::TenantAdmin))
                .map(|(u, _, _, _)| u.clone())
                .collect();
            users.sort();
            users.dedup();
            Ok(users.len())
        }
    }

    async fn caller(store: &Mem, user: &str) -> Caller {
        Caller::load(store, user, "t1").await.unwrap()
    }

    #[tokio::test]
    async fn developer_cannot_grant_anything() {
        let s = Mem::world();
        s.grant("bob", "t1", "p2", Role::Developer);
        let bob = caller(&s, "bob").await;
        for (unit, role) in [
            ("__root__", Role::PlatformAdmin),
            ("t1", Role::TenantAdmin),
            ("p2", Role::Developer),
            ("p2", Role::Admin),
        ] {
            assert!(
                bob.authorize_grant(&s, unit, &role.clone().into())
                    .await
                    .is_err(),
                "bob granted {role:?} on {unit}"
            );
        }
    }

    #[tokio::test]
    async fn platform_admin_row_in_a_tenant_confers_nothing() {
        let s = Mem::world();
        s.grant("eve", "t1", "__root__", Role::PlatformAdmin);
        let eve = caller(&s, "eve").await;
        assert!(!eve.is_platform_admin());
        assert!(!eve.is_tenant_admin());
        assert!(eve.require_platform_admin().is_err());
    }

    #[tokio::test]
    async fn only_platform_admin_grants_platform_admin_and_only_at_instance() {
        let s = Mem::world();
        s.grant("ta", "t1", "t1", Role::TenantAdmin);
        s.grant("root", "__root__", "__root__", Role::PlatformAdmin);
        let ta = caller(&s, "ta").await;
        let root = caller(&s, "root").await;
        let pa: RoleIdentifier = Role::PlatformAdmin.into();
        assert!(matches!(
            ta.authorize_grant(&s, "__root__", &pa).await,
            Err(AuthzError::Forbidden(_))
        ));
        assert_eq!(
            root.authorize_grant(&s, "__root__", &pa).await,
            Ok(GrantScope::Instance)
        );
        assert!(matches!(
            root.authorize_grant(&s, "t1", &pa).await,
            Err(AuthzError::Invalid(_))
        ));
        assert!(matches!(
            root.authorize_grant(&s, "__root__", &Role::Admin.into())
                .await,
            Err(AuthzError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn unit_admin_is_admin_only_below_its_unit() {
        let s = Mem::world();
        s.grant("carol", "t1", "p3", Role::Admin);
        let carol = caller(&s, "carol").await;
        assert!(carol.require_unit_admin(&s, "p3").await.is_ok());
        assert!(matches!(
            carol.require_unit_admin(&s, "p1").await,
            Err(AuthzError::Forbidden(_))
        ));
        assert!(carol.require_unit_admin(&s, "team2").await.is_err());
        assert!(carol.require_tenant_admin().is_err());
        assert!(
            carol
                .authorize_grant(&s, "p3", &Role::Developer.into())
                .await
                .is_ok()
        );
        assert!(
            carol
                .authorize_grant(&s, "p1", &Role::Developer.into())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn team_admin_reaches_its_projects() {
        let s = Mem::world();
        s.grant("tl", "t1", "team1", Role::Admin);
        let tl = caller(&s, "tl").await;
        assert!(tl.require_unit_admin(&s, "p1").await.is_ok());
        assert!(tl.require_unit_admin(&s, "p2").await.is_ok());
        assert!(tl.require_unit_admin(&s, "p3").await.is_err());
        assert!(tl.require_unit_admin(&s, "org1").await.is_err());
    }

    #[tokio::test]
    async fn tenant_admin_is_admin_everywhere_in_its_tenant_only() {
        let s = Mem::world();
        s.grant("ta", "t1", "t1", Role::TenantAdmin);
        let ta = caller(&s, "ta").await;
        assert!(ta.require_unit_admin(&s, "p1").await.is_ok());
        assert!(ta.require_unit_admin(&s, "org2").await.is_ok());
        assert!(matches!(
            ta.require_unit_admin(&s, "orgb").await,
            Err(AuthzError::NotFound(_))
        ));
        assert!(
            ta.authorize_grant(&s, "t1", &Role::TenantAdmin.into())
                .await
                .is_ok()
        );
        assert!(
            ta.authorize_grant(&s, "orgb", &Role::Developer.into())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn nobody_grants_above_their_own_role() {
        let s = Mem::world();
        s.grant("arch", "t1", "team1", Role::Architect);
        s.grant("adm", "t1", "team1", Role::Admin);
        let adm = caller(&s, "adm").await;
        assert!(
            adm.authorize_grant(&s, "p1", &Role::Admin.into())
                .await
                .is_ok()
        );
        assert!(
            adm.authorize_grant(&s, "t1", &Role::TenantAdmin.into())
                .await
                .is_err()
        );
        let arch = caller(&s, "arch").await;
        assert!(
            arch.authorize_grant(&s, "p1", &Role::Developer.into())
                .await
                .is_err(),
            "an Architect is not an admin"
        );
    }

    #[tokio::test]
    async fn last_tenant_admin_cannot_be_revoked() {
        let s = Mem::world();
        s.grant("ta", "t1", "t1", Role::TenantAdmin);
        let ta = caller(&s, "ta").await;
        let role: RoleIdentifier = Role::TenantAdmin.into();
        assert!(matches!(
            ta.authorize_revoke(&s, "ta", "t1", &role).await,
            Err(AuthzError::Conflict(_))
        ));
        s.grant("ta2", "t1", "t1", Role::TenantAdmin);
        assert!(ta.authorize_revoke(&s, "ta", "t1", &role).await.is_ok());
    }

    #[tokio::test]
    async fn grants_are_visible_to_subject_tenant_admin_and_unit_admin() {
        let s = Mem::world();
        s.grant("alice", "t1", "p1", Role::Developer);
        s.grant("bob", "t1", "p2", Role::Developer);
        s.grant("tl", "t1", "team1", Role::Admin);
        let bob = caller(&s, "bob").await;
        assert!(!bob.may_view_grant(&s, "alice", "p1").await.unwrap());
        assert!(bob.may_view_grant(&s, "bob", "p2").await.unwrap());
        let tl = caller(&s, "tl").await;
        assert!(tl.may_view_grant(&s, "alice", "p1").await.unwrap());
        assert!(!tl.may_view_grant(&s, "alice", "p3").await.unwrap());
    }

    #[tokio::test]
    async fn knowledge_curation_needs_a_role_at_or_above_the_layer() {
        use crate::types::KnowledgeLayer::{Org, Project, Team, Tenant};
        let s = Mem::world();
        s.grant("carol", "t1", "p3", Role::Admin);
        s.grant("arch", "t1", "team1", Role::Architect);
        s.grant("orgarch", "t1", "org1", Role::Architect);
        s.grant("lead", "t1", "team2", Role::TechLead);
        s.grant("dev", "t1", "p1", Role::Developer);
        s.grant("viewer", "t1", "p1", Role::Viewer);
        s.grant("tadmin", "t1", "t1", Role::TenantAdmin);
        s.grant("tscope", "t1", "t1", Role::Admin);
        s.grant("pa", "__root__", "__root__", Role::PlatformAdmin);
        let cases: [(&str, [bool; 4]); 9] = [
            // user: [Tenant, Org, Team, Project]
            ("carol", [false, false, false, true]),
            ("arch", [false, false, true, true]),
            ("orgarch", [false, true, true, true]),
            ("lead", [false, false, true, true]),
            ("dev", [false, false, false, true]),
            ("viewer", [false, false, false, false]),
            ("tadmin", [true, true, true, true]),
            ("tscope", [true, true, true, true]),
            ("pa", [true, true, true, true]),
        ];
        for (user, expected) in cases {
            let c = Caller::load(&s, user, "t1").await.unwrap();
            for (layer, want) in [Tenant, Org, Team, Project].into_iter().zip(expected) {
                assert_eq!(
                    c.may_curate_knowledge(&s, layer).await.unwrap(),
                    want,
                    "{user} on {layer:?}"
                );
            }
        }
    }
}
