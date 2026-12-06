pub fn record_node_count(tenant_id: &str, count: usize) {
    metrics::gauge!("graph_nodes_total", "tenant_id" => tenant_id.to_string()).set(count as f64);
}

pub fn record_edge_count(tenant_id: &str, count: usize) {
    metrics::gauge!("graph_edges_total", "tenant_id" => tenant_id.to_string()).set(count as f64);
}

pub fn record_traversal_depth(depth: usize) {
    metrics::histogram!("graph_traversal_depth").record(depth as f64);
}

pub fn record_lock_wait_ms(ms: f64) {
    metrics::histogram!("graph_duckdb_lock_wait_ms").record(ms);
}

pub fn record_partition_load_ms(ms: f64) {
    metrics::histogram!("graph_partition_load_ms").record(ms);
}

pub fn record_snapshot_bytes(bytes: u64) {
    metrics::histogram!("graph_snapshot_bytes").record(bytes as f64);
}

/// `graph_projector_apply_skipped_total{reason}` (D15). `reason` is one of
/// `stale_seq`, `unknown_kind`, `invalid_relation`, `tenant_mismatch`,
/// `malformed`. No tenant label (cardinality).
pub fn record_projector_apply_skipped(reason: &'static str) {
    metrics::counter!("graph_projector_apply_skipped_total", "reason" => reason).increment(1);
}

/// `graph_ppr_latency_ms{phase}` (D15); `phase` is `load`, `iterate` or `total`.
pub fn record_ppr_latency_ms(phase: &'static str, ms: f64) {
    metrics::histogram!("graph_ppr_latency_ms", "phase" => phase).record(ms);
}

/// `graph_ppr_subgraph_nodes` and `graph_ppr_subgraph_edges` (D15).
pub fn record_ppr_subgraph_size(nodes: usize, edges: usize) {
    metrics::histogram!("graph_ppr_subgraph_nodes").record(nodes as f64);
    metrics::histogram!("graph_ppr_subgraph_edges").record(edges as f64);
}

/// `graph_ppr_truncated_total` (D15): a subgraph load hit a node or edge bound.
pub fn record_ppr_truncated() {
    metrics::counter!("graph_ppr_truncated_total").increment(1);
}

/// `graph_ppr_fallbacks_total{reason}` (D15), e.g. `timeout`, `error`, `no_seeds`.
pub fn record_ppr_fallback(reason: &'static str) {
    metrics::counter!("graph_ppr_fallbacks_total", "reason" => reason).increment(1);
}

/// `graph_ppr_iterations` (D15).
pub fn record_ppr_iterations(iterations: u32) {
    metrics::histogram!("graph_ppr_iterations").record(f64::from(iterations));
}

/// Outcome of the bounded wait of a tenant's first graph read on a pod for
/// its projector: `caught_up`, `timeout` or `error`.
pub fn record_first_read_catch_up(outcome: &'static str) {
    metrics::counter!("graph_first_read_catch_up_total", "outcome" => outcome).increment(1);
}
