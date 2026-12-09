//! Task 3.6: subgraph load + PPR on a 5k-node / 50k-edge tenant (D12).
//!
//! Besides the criterion groups, prints a non-gating report comparing the
//! median of `load + iterate` with the 40 ms target.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use mk_core::types::{TenantContext, TenantId, UserId};
use std::time::{Duration, Instant};
use storage::graph::{SubgraphBounds, TemporalFilter};
use storage::graph_duckdb::{DuckDbGraphConfig, DuckDbGraphStore};
use storage::graph_ppr::{PprParams, personalized_pagerank};

const TENANT: &str = "ppr-bench";
const NODES: u64 = 5_000;
const EDGES: u64 = 50_000;
const TARGET_MEDIAN: Duration = Duration::from_millis(40);

fn ctx() -> TenantContext {
    TenantContext::new(
        TenantId::new(TENANT.to_string()).unwrap(),
        UserId::new("bench".to_string()).unwrap(),
    )
}

/// Deterministic fixture written with set-based SQL (the write path would
/// take minutes for 50k edges). Every node is the source of 10 edges whose
/// targets come from a fixed multiplicative hash; weights cycle through (0, 1].
fn fixture() -> DuckDbGraphStore {
    let store = DuckDbGraphStore::new(DuckDbGraphConfig::default()).unwrap();
    {
        let handle = store.db_handle();
        let conn = handle.lock();
        conn.execute_batch(&format!(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id, seq)
             SELECT printf('n%05d', i), 'n', '{{}}', '{TENANT}', i FROM range({NODES}) t(i);
             INSERT INTO memory_edges (id, source_id, target_id, relation, properties, tenant_id,
                                       weight, created_at, valid_from, seq)
             SELECT printf('e%06d', i),
                    printf('n%05d', i % {NODES}),
                    printf('n%05d', (i * 7919 + (i // {NODES}) * 104729 + 13) % {NODES}),
                    CASE i % 4 WHEN 0 THEN 'related_to' WHEN 1 THEN 'depends_on'
                               WHEN 2 THEN 'references' ELSE 'supersedes' END,
                    '{{}}', '{TENANT}', ((i % 10) + 1) / 10.0,
                    TIMESTAMP '2025-01-01', TIMESTAMP '2025-01-01', i
             FROM range({EDGES}) t(i);"
        ))
        .unwrap();
    }
    store
}

fn seeds() -> Vec<String> {
    (0..10).map(|i| format!("n{:05}", i * 397)).collect()
}

fn load_and_iterate(store: &DuckDbGraphStore, ctx: &TenantContext, seeds: &[String]) -> usize {
    let g = store
        .load_subgraph_sync(
            ctx,
            seeds,
            SubgraphBounds::default(),
            TemporalFilter::current(),
        )
        .unwrap();
    let seed_idx: Vec<(u32, f64)> = seeds
        .iter()
        .filter_map(|s| g.index_of(s).map(|i| (i, 1.0)))
        .collect();
    let r = personalized_pagerank(&g, &seed_idx, &PprParams::default()).unwrap();
    black_box(r.scores.len() + g.edges.len())
}

fn report(store: &DuckDbGraphStore, ctx: &TenantContext, seeds: &[String]) {
    let g = store
        .load_subgraph_sync(
            ctx,
            seeds,
            SubgraphBounds::default(),
            TemporalFilter::current(),
        )
        .unwrap();
    let mut samples: Vec<Duration> = (0..31)
        .map(|_| {
            let t = Instant::now();
            load_and_iterate(store, ctx, seeds);
            t.elapsed()
        })
        .collect();
    samples.sort();
    let median = samples[samples.len() / 2];
    let verdict = if median <= TARGET_MEDIAN {
        "PASS"
    } else {
        "OVER"
    };
    println!(
        "graph_ppr_bench report (non-gating): subgraph {} nodes / {} edges (truncated: {}), \
         load+iterate median {:.2} ms, p95 {:.2} ms, target {} ms: {verdict}",
        g.node_ids.len(),
        g.edges.len(),
        g.truncated,
        median.as_secs_f64() * 1e3,
        samples[(samples.len() * 95) / 100].as_secs_f64() * 1e3,
        TARGET_MEDIAN.as_millis(),
    );
}

fn benches(c: &mut Criterion) {
    let store = fixture();
    let ctx = ctx();
    let seeds = seeds();
    report(&store, &ctx, &seeds);

    let g = store
        .load_subgraph_sync(
            &ctx,
            &seeds,
            SubgraphBounds::default(),
            TemporalFilter::current(),
        )
        .unwrap();
    let seed_idx: Vec<(u32, f64)> = seeds
        .iter()
        .filter_map(|s| g.index_of(s).map(|i| (i, 1.0)))
        .collect();

    let mut group = c.benchmark_group("graph_ppr");
    group.sample_size(20);
    group.bench_function("load_subgraph_5k_50k", |b| {
        b.iter(|| {
            black_box(
                store
                    .load_subgraph_sync(
                        &ctx,
                        &seeds,
                        SubgraphBounds::default(),
                        TemporalFilter::current(),
                    )
                    .unwrap(),
            )
        })
    });
    group.bench_function("iterate_5k_50k", |b| {
        b.iter(|| black_box(personalized_pagerank(&g, &seed_idx, &PprParams::default()).unwrap()))
    });
    group.bench_function("load_and_iterate_5k_50k", |b| {
        b.iter(|| load_and_iterate(&store, &ctx, &seeds))
    });
    group.finish();
}

criterion_group!(graph_ppr_benches, benches);
criterion_main!(graph_ppr_benches);
