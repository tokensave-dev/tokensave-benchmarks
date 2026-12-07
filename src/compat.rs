//! Minimal CLI compatibility interface for existing benchmark scripts.
//!
//! Allows migrated shell/Python scripts (`retrieval/run.sh`, `mcp_footprint.py`,
//! `run_benchmarks.py`, `resolver_precision.py`, `graphify/run.py`, etc.) to run
//! directly against `tokensave-bench` via `TOKENSAVE_BIN` without depending on
//! the production `tokensave` CLI crate.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use tokensave_core::cpu::CpuUsage;
use tokensave_core::graphify;
use tokensave_core::tokensave::TokenSave;
use tokensave_mcp::mcp::handle_tool_call;
use tokensave_mcp::serve::{self, ServeOptions};

use crate::host::BenchServeHost;
use crate::report::render_bench_markdown;
use crate::retrieval::{run_bench, run_bench_with_toml, BenchFormat, BenchOptions, DEFAULT_QUERIES_TOML};

pub fn parse_cpu_usage(value: Option<&str>) -> Option<CpuUsage> {
    match value {
        Some("low") => Some(CpuUsage::Low),
        Some("balanced") => Some(CpuUsage::Balanced),
        Some("performance") => Some(CpuUsage::Performance),
        _ => None,
    }
}

pub async fn cmd_init(
    path: Option<PathBuf>,
    cpu_usage: Option<String>,
) -> std::result::Result<(), String> {
    let dir = resolve_dir(path)?;
    let cpu = parse_cpu_usage(cpu_usage.as_deref());
    let cg = TokenSave::init_with_cpu_usage(&dir, cpu)
        .await
        .map_err(|e| format!("init {}: {e}", dir.display()))?;
    let res = cg
        .index_all()
        .await
        .map_err(|e| format!("index_all {}: {e}", dir.display()))?;
    println!(
        "Indexed {} files ({} nodes, {} edges) in {}ms",
        res.file_count, res.node_count, res.edge_count, res.duration_ms
    );
    Ok(())
}

pub async fn cmd_sync(path: Option<PathBuf>, force: bool) -> std::result::Result<(), String> {
    let dir = resolve_dir(path)?;
    let cg = TokenSave::open(&dir)
        .await
        .map_err(|e| format!("open {}: {e}", dir.display()))?;
    if force {
        let res = cg
            .index_all()
            .await
            .map_err(|e| format!("index_all {}: {e}", dir.display()))?;
        println!(
            "Reindexed {} files ({} nodes, {} edges) in {}ms",
            res.file_count, res.node_count, res.edge_count, res.duration_ms
        );
    } else {
        let res = cg
            .sync()
            .await
            .map_err(|e| format!("sync {}: {e}", dir.display()))?;
        println!(
            "Synced (+{} ~{} -{}) in {}ms",
            res.files_added, res.files_modified, res.files_removed, res.duration_ms
        );
    }
    Ok(())
}

pub async fn cmd_status(path: Option<PathBuf>, as_json: bool) -> std::result::Result<(), String> {
    let dir = resolve_dir(path)?;
    let cg = TokenSave::open(&dir)
        .await
        .map_err(|e| format!("open {}: {e}", dir.display()))?;
    let stats = cg
        .get_stats()
        .await
        .map_err(|e| format!("stats {}: {e}", dir.display()))?;
    if as_json {
        let payload = json!({
            "root_dir": dir.display().to_string(),
            "file_count": stats.file_count,
            "node_count": stats.node_count,
            "edge_count": stats.edge_count,
            "db_size_bytes": stats.db_size_bytes,
            "files_by_language": stats.files_by_language,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
        );
    } else {
        println!(
            "Project: {} | files={} nodes={} edges={} db_bytes={}",
            dir.display(),
            stats.file_count,
            stats.node_count,
            stats.edge_count,
            stats.db_size_bytes
        );
    }
    Ok(())
}

pub async fn cmd_bench(
    path: Option<PathBuf>,
    queries: Option<PathBuf>,
    max_nodes: usize,
    as_json: bool,
) -> std::result::Result<(), String> {
    let dir = resolve_dir(path)?;
    let cg = TokenSave::open(&dir)
        .await
        .map_err(|e| format!("open {}: {e}", dir.display()))?;
    let opts = BenchOptions {
        format: if as_json {
            BenchFormat::Json
        } else {
            BenchFormat::Markdown
        },
        max_nodes,
    };
    let report = match queries {
        Some(qpath) => run_bench(&cg, &qpath, opts)
            .await
            .map_err(|e| format!("bench: {e}"))?,
        None => run_bench_with_toml(&cg, DEFAULT_QUERIES_TOML, opts)
            .await
            .map_err(|e| format!("bench: {e}"))?,
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
        );
    } else {
        print!("{}", render_bench_markdown(&report));
    }
    Ok(())
}

pub async fn cmd_serve(
    path: Option<String>,
    timings: bool,
    idle_timeout_secs: Option<u64>,
    watch: bool,
) -> std::result::Result<(), String> {
    let opts = ServeOptions {
        path,
        timings,
        idle_timeout: idle_timeout_secs.map(Duration::from_secs),
        watch,
    };
    let host = BenchServeHost;
    serve::run(opts, &host)
        .await
        .map_err(|e| format!("serve: {e}"))?;
    // Match `tokensave_mcp::serve::run` contract: exit immediately so tokio's
    // blocking stdin reader does not hang process shutdown.
    std::process::exit(0);
}

pub async fn cmd_tool_search(
    project: Option<PathBuf>,
    query: String,
    limit: usize,
) -> std::result::Result<(), String> {
    let dir = resolve_dir(project)?;
    let cg = TokenSave::open(&dir)
        .await
        .map_err(|e| format!("open {}: {e}", dir.display()))?;
    let res = handle_tool_call(
        &cg,
        "tokensave_search",
        json!({ "query": query, "limit": limit }),
        None,
        None,
    )
    .await
    .map_err(|e| format!("tokensave_search: {e}"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res.value).unwrap_or_else(|_| "null".into())
    );
    Ok(())
}

pub async fn cmd_tool_rename(
    project: Option<PathBuf>,
    symbol: String,
    new_name: Option<String>,
    dry_run: bool,
) -> std::result::Result<(), String> {
    let dir = resolve_dir(project)?;
    let cg = TokenSave::open(&dir)
        .await
        .map_err(|e| format!("open {}: {e}", dir.display()))?;
    let mut args = json!({
        "symbol": symbol,
        "dry_run": dry_run,
    });
    if let Some(nn) = new_name {
        args["new_name"] = json!(nn);
    }
    let res = handle_tool_call(&cg, "tokensave_rename", args, None, None)
        .await
        .map_err(|e| format!("tokensave_rename: {e}"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res.value).unwrap_or_else(|_| "null".into())
    );
    Ok(())
}

pub async fn cmd_graphify_export(
    project: Option<PathBuf>,
    file: String,
    output: PathBuf,
    max_nodes: usize,
    max_edges: usize,
) -> std::result::Result<(), String> {
    let dir = resolve_dir(project)?;
    graphify::export_file(&dir, &file, &output, max_nodes, max_edges)
        .await
        .map_err(|e| format!("graphify-export: {e}"))?;
    Ok(())
}

pub fn cmd_disable_upload_counter() -> std::result::Result<(), String> {
    let home = tokensave_core::host::home_dir()
        .ok_or_else(|| "could not resolve home directory".to_string())?;
    let dir = home.join(".tokensave");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let cfg = dir.join("config.toml");
    let content = if cfg.exists() {
        let existing = std::fs::read_to_string(&cfg).unwrap_or_default();
        if existing.contains("upload_enabled") {
            existing
        } else {
            format!("{existing}\nupload_enabled = false\n")
        }
    } else {
        "upload_enabled = false\n".to_string()
    };
    std::fs::write(&cfg, content).map_err(|e| format!("write {}: {e}", cfg.display()))?;
    Ok(())
}

fn resolve_dir(path: Option<PathBuf>) -> std::result::Result<PathBuf, String> {
    match path {
        Some(p) => Ok(p),
        None => std::env::current_dir().map_err(|e| format!("current_dir: {e}")),
    }
}

pub fn check_project_exists(path: &Path) -> bool {
    path.is_dir()
}
