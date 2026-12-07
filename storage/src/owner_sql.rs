//! SQL form of the memory visibility rule (`mk_core::visibility`) for
//! tables that carry a memory's layer and owner columns: `memory_layer`,
//! `user_id`, `agent_id`, `session_id`, `project_id`, `team_id`, `org_id`
//! (`memory_entries`, `graph_link_jobs`).

use mk_core::types::{MemoryLayer, TenantContext};
use mk_core::visibility::{OwnerCondition, layer_conditions};

/// The stored name of `layer` (the `memory_layer` column, compared lower-case).
pub fn layer_name(layer: MemoryLayer) -> &'static str {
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
/// the owner columns. A layer with no visible entries
/// for `ctx` contributes nothing; no layer at all matches no row.
pub fn push_visible(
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
