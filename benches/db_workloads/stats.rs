//! Re-exports the shared latency summary recorder for `benches/db_workloads`.

#[allow(unused_imports)]
pub use tokensave_benchmarks::stats::{percentile, Recorder, Summary, MIN_SAMPLES_FOR_P99};
