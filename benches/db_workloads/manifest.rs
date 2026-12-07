//! Environment manifest recorded with every `db_workloads` result file.

use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};
use tokensave_benchmarks::manifest::query_db_info;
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
    let sys = sysinfo::System::new_with_specifics(
        sysinfo::RefreshKind::new()
            .with_memory(sysinfo::MemoryRefreshKind::new().with_ram())
            .with_cpu(sysinfo::CpuRefreshKind::new()),
    );
    let cpu = sys.cpus().first().map(|c| c.brand().trim().to_string());
    let dirty = command_line("git", &["status", "--porcelain"], repo_root).map(|s| !s.is_empty());
    let (sqlite_version, schema_version) = query_db_info(cg).await;
    json!({
        "bench_version": env!("CARGO_PKG_VERSION"),
        "core_version": tokensave_core::host::CORE_VERSION,
        "mcp_version": tokensave_mcp::VERSION,
        "git_commit": command_line("git", &["rev-parse", "HEAD"], repo_root),
        "git_dirty": dirty,
        "rustc": command_line("rustc", &["--version"], repo_root),
        "cargo_lock_sha256": env!("TOKENSAVE_BENCH_CARGO_LOCK_SHA256"),
        "feature_tier": env!("TOKENSAVE_BENCH_FEATURE_TIER"),
        "engine": env!("TOKENSAVE_BENCH_LIBSQL_BACKEND"),
        "db_backend_kind": env!("TOKENSAVE_BENCH_LIBSQL_BACKEND_KIND"),
        "sqlite_version": sqlite_version,
        "db_schema_version": schema_version,
        "extraction_mode": tokensave_benchmarks::host::extraction_mode(),
        "os": sysinfo::System::long_os_version(),
        "kernel": sysinfo::System::kernel_version(),
        "cpu": cpu,
        "logical_cpus": sys.cpus().len(),
        "total_memory_bytes": sys.total_memory(),
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
    })
}
