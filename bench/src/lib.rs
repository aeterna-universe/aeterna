//! `aeterna-bench`: does graph-aware retrieval (and consolidation) answer
//! questions about a long chat history better than plain vector search?
//!
//! The harness talks to a running Aeterna server through its public HTTP API
//! only, plus an Anthropic endpoint for answering and judging. It is built to
//! report "no" as plainly as "yes": the pass bar is fixed in code
//! ([`stats::PASS_BAR`]) and printed before any result, every arm is compared
//! against the `vector` baseline with a paired bootstrap, and the report
//! always carries a "what this does not show" section.
//!
//! See `docs/benchmarks/memory-value.md` for the method and how to run it.

pub mod api;
pub mod chunk;
pub mod dataset;
pub mod llm;
pub mod metrics;
pub mod prompts;
pub mod report;
pub mod run;
pub mod sample;
pub mod stats;

/// Errors of the benchmark library.
#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    /// The dataset file is missing, unreadable or malformed.
    #[error("dataset: {0}")]
    Dataset(String),
    /// Invalid command-line or run configuration.
    #[error("configuration: {0}")]
    Config(String),
    /// The Aeterna server answered with an error or could not be reached.
    #[error("server: {0}")]
    Server(String),
    /// The answer or judge model failed.
    #[error("llm: {0}")]
    Llm(String),
    /// A cost guard (`--max-llm-calls`, `--max-input-tokens`) was reached.
    #[error("cost guard reached: {0}")]
    Budget(String),
    /// Writing results failed.
    #[error("io: {0}")]
    Io(String),
}
