//! Markdown and JSON rendering of eval results.

use serde_json::{Value, json};

use super::fixture::Category;
use super::metrics::{CategoryMetrics, QueryOutcome, summarize};

pub struct RetrieverReport {
    pub name: String,
    pub outcomes: Vec<QueryOutcome>,
    pub cross_tenant_hits: usize,
    pub errors: usize,
}

fn row(label: &str, m: &CategoryMetrics) -> String {
    format!(
        "| {label} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.1} | {:.1} |",
        m.queries,
        m.recall5,
        m.recall10,
        m.recall20,
        m.precision10,
        m.mrr,
        m.stale_hit_rate,
        m.p50_us as f64 / 1000.0,
        m.p95_us as f64 / 1000.0,
    )
}

pub fn to_markdown(reports: &[RetrieverReport]) -> String {
    let mut out = String::new();
    for r in reports {
        let (per, overall) = summarize(&r.outcomes);
        out.push_str(&format!(
            "### {}\n\ncross-tenant hits: {}, retrieval errors: {}\n\n",
            r.name, r.cross_tenant_hits, r.errors
        ));
        out.push_str(
            "| category | n | R@5 | R@10 | R@20 | P@10 | MRR | stale-rate | p50 ms | p95 ms |\n",
        );
        out.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
        for cat in Category::ALL {
            out.push_str(&row(cat.as_str(), &per[&cat]));
            out.push('\n');
        }
        out.push_str(&row("**overall**", &overall));
        out.push_str("\n\n");
    }
    out
}

fn metrics_json(m: &CategoryMetrics) -> Value {
    json!({
        "queries": m.queries,
        "recall@5": m.recall5,
        "recall@10": m.recall10,
        "recall@20": m.recall20,
        "precision@10": m.precision10,
        "mrr": m.mrr,
        "stale_hit_rate": m.stale_hit_rate,
        "latency_p50_us": m.p50_us,
        "latency_p95_us": m.p95_us,
    })
}

pub fn to_json(reports: &[RetrieverReport], extra: Value) -> Value {
    let rs: Vec<Value> = reports
        .iter()
        .map(|r| {
            let (per, overall) = summarize(&r.outcomes);
            let cats: serde_json::Map<String, Value> = Category::ALL
                .iter()
                .map(|c| (c.as_str().to_string(), metrics_json(&per[c])))
                .collect();
            json!({
                "retriever": r.name,
                "cross_tenant_hits": r.cross_tenant_hits,
                "errors": r.errors,
                "categories": cats,
                "overall": metrics_json(&overall),
            })
        })
        .collect();
    json!({ "retrievers": rs, "notes": extra })
}
