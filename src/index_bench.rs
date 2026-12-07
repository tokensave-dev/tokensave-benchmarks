//! Indexing benchmark: cold full index, warm no-op sync, incremental edit sync,
//! graph determinism verification, and consistent RSS/PSS memory measurement.

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokensave_core::cpu::CpuUsage;
use tokensave_core::memstats::current_rss_bytes;
use tokensave_core::tokensave::TokenSave;

use crate::isolation::IsolatedEnv;
use crate::manifest::{
    build_manifest, git_stdout, native_execution, query_db_info, DatasetRevision, RunManifest,
};
use crate::retrieval::{compute_graph_sha256, copy_project_clean};
use crate::stats::{Recorder, Summary};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySample {
    pub rss_bytes: u64,
    pub pss_bytes: Option<u64>,
    pub method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexBenchResult {
    pub manifest: RunManifest,
    pub project_name: String,
    pub files: usize,
    pub nodes: usize,
    pub edges: usize,
    pub db_size_bytes: u64,
    pub deterministic_graph: bool,
    pub graph_sha256_values: Vec<String>,
    pub cold_full_index: Summary,
    pub warm_noop_sync: Summary,
    pub incremental_edit_sync: Summary,
    pub memory_after_index: MemorySample,
    pub errors: Vec<String>,
    pub passed: bool,
}

/// Consistent process memory snapshot: always reports `current_rss_bytes()` from
/// `tokensave-core`, and on Linux also reads PSS from `/proc/self/smaps_rollup`
/// to avoid double-counting shared pages.
pub fn sample_process_memory() -> MemorySample {
    let rss_bytes = current_rss_bytes();
    let pss_bytes = read_linux_pss_bytes();
    let method = if pss_bytes.is_some() {
        "tokensave_core::memstats::current_rss_bytes + /proc/self/smaps_rollup Pss"
    } else {
        "tokensave_core::memstats::current_rss_bytes"
    };
    MemorySample {
        rss_bytes,
        pss_bytes,
        method: method.to_string(),
    }
}

fn read_linux_pss_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

pub async fn run_index_benchmark(
    project_dir: &Path,
    project_name: &str,
    runs: usize,
    sync_iterations: usize,
    cpu_usage_str: &str,
) -> std::result::Result<IndexBenchResult, String> {
    let iso = IsolatedEnv::new(cpu_usage_str).map_err(|e| format!("isolated env: {e}"))?;
    iso.apply_to_current_process();

    let work_project = iso.root().join("project");
    let copied = copy_project_clean(project_dir, &work_project)
        .map_err(|e| format!("copy project: {e}"))?;

    let cpu_usage = match cpu_usage_str {
        "low" => CpuUsage::Low,
        "performance" => CpuUsage::Performance,
        _ => CpuUsage::Balanced,
    };

    let mut cold_rec = Recorder::with_capacity(runs.max(1));
    let mut hashes = Vec::new();
    let mut last_cg: Option<TokenSave> = None;
    let mut files = 0usize;
    let mut nodes = 0usize;
    let mut edges = 0usize;
    let mut db_size_bytes = 0u64;

    for run in 0..runs.max(1) {
        drop(last_cg.take());
        let ts_dir = work_project.join(".tokensave");
        if ts_dir.exists() {
            std::fs::remove_dir_all(&ts_dir).map_err(|e| format!("remove .tokensave: {e}"))?;
        }
        let started = Instant::now();
        match TokenSave::init_with_cpu_usage(&work_project, Some(cpu_usage)).await {
            Ok(cg) => match cg.index_all().await {
                Ok(res) => {
                    cold_rec.record(started.elapsed());
                    files = res.file_count;
                    nodes = res.node_count;
                    edges = res.edge_count;
                    if let Ok(stats) = cg.get_stats().await {
                        db_size_bytes = stats.db_size_bytes;
                    }
                    if let Ok(h) = compute_graph_sha256(&cg).await {
                        hashes.push(h);
                    }
                    last_cg = Some(cg);
                }
                Err(e) => cold_rec.fail(format!("run {run}: index_all: {e}")),
            },
            Err(e) => cold_rec.fail(format!("run {run}: init: {e}")),
        }
    }

    let cg = last_cg.ok_or_else(|| format!("indexing failed: {:?}", cold_rec.errors()))?;
    let memory_after_index = sample_process_memory();
    let (sqlite_version, schema_version) = query_db_info(&cg).await;

    // Warm no-op sync
    let mut noop_rec = Recorder::with_capacity(sync_iterations.max(1));
    // Establish initial metadata before measuring no-op syncs
    let _ = cg.sync().await;
    for i in 0..sync_iterations.max(1) {
        let started = Instant::now();
        match cg.sync().await {
            Ok(r) if r.files_added + r.files_modified + r.files_removed == 0 => {
                noop_rec.record(started.elapsed());
            }
            Ok(r) => noop_rec.fail(format!(
                "iter {i}: expected 0 changes, got +{} ~{} -{}",
                r.files_added, r.files_modified, r.files_removed
            )),
            Err(e) => noop_rec.fail(format!("iter {i}: {e}")),
        }
    }

    // Incremental single-file edit sync (uses dedicated synthetic scratch file inside isolated copy)
    let mut inc_rec = Recorder::with_capacity(sync_iterations.max(1));
    let scratch_file = work_project.join("__tokensave_bench_incremental.rs");
    for i in 0..sync_iterations.max(1) {
        let body = format!("pub fn bench_inc_{i}(x: i32) -> i32 {{ x + {i} }}\n");
        if let Err(e) = std::fs::write(&scratch_file, body) {
            inc_rec.fail(format!("iter {i}: write scratch: {e}"));
            continue;
        }
        let started = Instant::now();
        match cg.sync().await {
            Ok(r) if r.files_added + r.files_modified >= 1 => {
                inc_rec.record(started.elapsed());
            }
            Ok(_) => inc_rec.fail(format!("iter {i}: incremental sync did not detect edit")),
            Err(e) => inc_rec.fail(format!("iter {i}: {e}")),
        }
    }
    let _ = std::fs::remove_file(&scratch_file);

    let deterministic_graph = hashes.len() <= 1 || hashes.windows(2).all(|w| w[0] == w[1]);
    let mut errors = Vec::new();
    errors.extend(cold_rec.errors().iter().cloned());
    errors.extend(noop_rec.errors().iter().cloned());
    errors.extend(inc_rec.errors().iter().cloned());
    if !deterministic_graph {
        errors.push(format!(
            "non-deterministic graph hashes across {} builds: {:?}",
            hashes.len(),
            hashes
        ));
    }

    let dataset = DatasetRevision {
        name: project_name.to_string(),
        source: project_dir.display().to_string(),
        git_ref: git_stdout(project_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        commit: git_stdout(project_dir, &["rev-parse", "HEAD"]),
        tracked_files: Some(copied),
    };
    let manifest = build_manifest(
        "index",
        native_execution(),
        sqlite_version,
        schema_version,
        cpu_usage_str,
        "warm-os-cold-index",
        None,
        0,
        runs.max(1),
        vec![dataset],
        vec![
            "Cold full index clears .tokensave before each run inside an isolated project copy; OS page cache is not dropped between runs.".to_string(),
            "Incremental sync writes a dedicated synthetic scratch file inside the isolated copy and never touches the source checkout.".to_string(),
        ],
    );

    let passed = errors.is_empty();
    Ok(IndexBenchResult {
        manifest,
        project_name: project_name.to_string(),
        files,
        nodes,
        edges,
        db_size_bytes,
        deterministic_graph,
        graph_sha256_values: hashes,
        cold_full_index: cold_rec.summary(),
        warm_noop_sync: noop_rec.summary(),
        incremental_edit_sync: inc_rec.summary(),
        memory_after_index,
        errors,
        passed,
    })
}
