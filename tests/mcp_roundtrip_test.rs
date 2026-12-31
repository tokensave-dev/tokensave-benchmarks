//! Integration tests for direct handler vs full MCP JSON-RPC round-trip
//! benchmarking and baseline comparison.

use tempfile::TempDir;
use tokensave_benchmarks::compare::{compare_files, RegressionConfig};
use tokensave_benchmarks::host::init_bench_host;
use tokensave_benchmarks::index_bench::run_index_benchmark;
use tokensave_benchmarks::mcp_bench::run_mcp_benchmark;
use tokensave_benchmarks::retrieval::run_retrieval_suite;

fn create_fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "pub struct Config { pub port: u16 }\n\
         pub fn load_config() -> Config { Config { port: 8080 } }\n\
         pub fn start_server() -> u16 { let c = load_config(); c.port }\n",
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn mcp_bench_measures_direct_and_roundtrip_without_errors() {
    init_bench_host();
    let fixture = create_fixture();
    let res = run_mcp_benchmark(fixture.path(), "fixture", 1, 5, "balanced", None, None)
        .await
        .expect("mcp benchmark");
    assert!(res.passed, "expected zero tool errors");
    assert!(!res.direct_handler.is_empty());
    assert_eq!(res.direct_handler.len(), res.mcp_inprocess_roundtrip.len());
    assert_eq!(res.protocol_overhead_us.len(), res.direct_handler.len());
    for w in res
        .direct_handler
        .iter()
        .chain(res.mcp_inprocess_roundtrip.iter())
    {
        assert_eq!(w.summary.samples, 5);
        assert_eq!(w.summary.errors, 0);
    }
}

#[tokio::test]
async fn index_and_retrieval_suites_are_deterministic_on_fixture() {
    init_bench_host();
    let fixture = create_fixture();
    let idx = run_index_benchmark(fixture.path(), "fixture", 2, 2, "balanced")
        .await
        .expect("index benchmark");
    assert!(idx.passed, "errors: {:?}", idx.errors);
    assert!(idx.deterministic_graph);
    assert_eq!(idx.graph_sha256_values.len(), 2);

    let ret = run_retrieval_suite(fixture.path(), "fixture", None, 2, 20, "balanced", None)
        .await
        .expect("retrieval suite");
    assert!(ret.passed);
    assert!(ret.deterministic_tokens);
    assert!(ret.deterministic_graph);

    // Self-comparison passes with zero regressions.
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("ret.json");
    std::fs::write(&p, serde_json::to_string_pretty(&ret).unwrap()).unwrap();
    let cmp = compare_files(&p, &p, None, &RegressionConfig::default()).expect("compare");
    assert!(cmp.passed);
}
