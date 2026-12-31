//! Environment manifest recorded with every `db_workloads` result file.

use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};
use tokensave_benchmarks::manifest::{query_db_info, BuildInfo, HardwareInfo};
use tokensave_core::tokensave::TokenSave;

fn command_line(program: &str, args: &[&str], dir: &Path) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn collect(repo_root: &Path, cg: &TokenSave) -> Value {
    let hardware = HardwareInfo::collect();
    let build = BuildInfo::current();
    let (sqlite_version, schema_version) = query_db_info(cg).await;
    json!({
        "build": build,
        "bench_version": env!("CARGO_PKG_VERSION"),
        "core_version": tokensave_core::host::CORE_VERSION,
        "mcp_version": tokensave_mcp::VERSION,
        "git_commit": build.bench_repo_commit,
        "git_dirty": build.bench_repo_dirty,
        "rustc": command_line("rustc", &["--version"], repo_root),
        "cargo_lock_sha256": env!("TOKENSAVE_BENCH_CARGO_LOCK_SHA256"),
        "feature_tier": env!("TOKENSAVE_BENCH_FEATURE_TIER"),
        "engine": env!("TOKENSAVE_BENCH_LIBSQL_BACKEND"),
        "db_backend_kind": env!("TOKENSAVE_BENCH_LIBSQL_BACKEND_KIND"),
        "sqlite_version": sqlite_version,
        "db_schema_version": schema_version,
        "extraction_mode": tokensave_benchmarks::host::extraction_mode(),
        "os": hardware.os,
        "kernel": hardware.kernel,
        "cpu": hardware.cpu_brand,
        "logical_cpus": hardware.logical_cpus,
        "total_memory_bytes": hardware.total_memory_bytes,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
    })
}
