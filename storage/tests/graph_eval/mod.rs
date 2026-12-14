//! Deterministic retrieval-quality eval harness for the DuckDB graph store.
//!
//! * `fixture`  - seeded synthetic knowledge graph plus ground-truth queries.
//! * `metrics`  - pure metric functions and aggregation (retriever independent).
//! * `retriever`- the small `Retriever` trait and the `find_related` baseline.
//! * `runner`   - loads a fixture into a store and runs retrievers over queries.
//! * `report`   - markdown and JSON rendering.

pub mod fixture;
pub mod metrics;
pub mod report;
pub mod retriever;
pub mod runner;
