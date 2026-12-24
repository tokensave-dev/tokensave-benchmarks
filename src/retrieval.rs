//! Retrieval benchmark harness: native (`tokensave-core`) and external binary modes.
//!
//! Reproduces the December 6, 2026 retrieval benchmark methodology while
//! fixing its methodological weaknesses:
//! - Explicitly checks and records determinism across repeated index builds.
//! - Tracks retrieval quality indicators (nodes returned, files referenced,
//!   empty-context queries) so savings gains cannot silently mask recall drops.
//! - Uses isolated home/config/cache/global-DB directories.
//! - Supports both native library execution and external binary (`TOKENSAVE_BIN`).

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokensave_core::context::format_context_as_markdown;
use tokensave_core::cpu::CpuUsage;
use tokensave_core::errors::{Result, TokenSaveError};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{BuildContextOptions, OutputFormat as ContextFormat};

use crate::isolation::IsolatedEnv;
use crate::manifest::{
    build_manifest, detect_external_execution, git_stdout, native_execution, query_db_info,
    DatasetRevision, RunManifest,
};
use crate::process;

/// Embedded default retrieval query set (identical to `benchmarks/queries/default.toml`).
pub const DEFAULT_QUERIES_TOML: &str = include_str!("../benchmarks/queries/default.toml");

#[derive(Debug, Deserialize)]
struct QueryFile {
    query: Vec<Query>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Query {
    pub task: String,
}

/// Per-query retrieval measurement, compatible with `tokensave bench --json`
/// while adding explicit latency and quality tracking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResult {
    pub task: String,
    pub baseline_tokens: u64,
    pub context_tokens: u64,
    pub savings_pct: f64,
    pub files_referenced: usize,
    pub nodes_returned: usize,
    #[serde(default)]
    pub related_files: Vec<String>,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub empty_context: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateReport {
    pub queries: usize,
    pub total_baseline_tokens: u64,
    pub total_context_tokens: u64,
    pub mean_savings_pct: f64,
    #[serde(default)]
    pub weighted_savings_pct: f64,
    #[serde(default)]
    pub empty_queries: usize,
    #[serde(default)]
    pub total_nodes_returned: usize,
    #[serde(default)]
    pub total_files_referenced: usize,
}

/// Compatibility report shape matching `tokensave bench --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub results: Vec<QueryResult>,
    pub aggregate: AggregateReport,
}

#[derive(Debug, Clone, Copy)]
pub enum BenchFormat {
    Markdown,
    Json,
}

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub format: BenchFormat,
    pub max_nodes: usize,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            format: BenchFormat::Markdown,
            max_nodes: 20,
        }
    }
}

/// One independent build + retrieval evaluation run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalRunSample {
    pub run_index: usize,
    pub index_seconds: f64,
    pub graph_sha256: Option<String>,
    pub report: BenchReport,
    pub error: Option<String>,
}

/// Full reproducible retrieval suite output (with manifest + determinism check).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalSuiteResult {
    pub manifest: RunManifest,
    pub project_name: String,
    pub max_nodes: usize,
    pub runs: Vec<RetrievalRunSample>,
    pub deterministic_tokens: bool,
    pub deterministic_graph: bool,
    pub median_index_seconds: f64,
    pub median_total_without: u64,
    pub total_without_range: [u64; 2],
    pub median_total_with: u64,
    pub total_with_range: [u64; 2],
    pub median_mean_savings_pct: f64,
    pub mean_savings_range: [f64; 2],
    pub median_weighted_savings_pct: f64,
    pub failures: usize,
    pub passed: bool,
}

/// Runs retrieval queries from a TOML file on disk against an open `TokenSave`.
pub async fn run_bench(
    cg: &TokenSave,
    queries_path: &Path,
    opts: BenchOptions,
) -> Result<BenchReport> {
    let raw = std::fs::read_to_string(queries_path).map_err(|e| TokenSaveError::Config {
        message: format!("failed to read query file {}: {e}", queries_path.display()),
    })?;
    run_bench_with_toml(cg, &raw, opts).await
}

/// Runs retrieval queries from an in-memory TOML string against an open `TokenSave`.
pub async fn run_bench_with_toml(
    cg: &TokenSave,
    toml_str: &str,
    opts: BenchOptions,
) -> Result<BenchReport> {
    let parsed: QueryFile = toml::from_str(toml_str).map_err(|e| TokenSaveError::Config {
        message: format!("failed to parse query file as TOML: {e}"),
    })?;

    let mut results = Vec::with_capacity(parsed.query.len());
    for q in &parsed.query {
        let options = BuildContextOptions {
            max_nodes: opts.max_nodes,
            format: ContextFormat::Markdown,
            ..Default::default()
        };
        let started = Instant::now();
        let ctx = cg.build_context(&q.task, &options).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let markdown = format_context_as_markdown(&ctx);
        let context_tokens = (markdown.len() / 4) as u64;

        let referenced_files = &ctx.related_files;
        let mut baseline = 0u64;
        for path in referenced_files {
            let full = cg.project_root().join(path);
            if let Ok(bytes) = std::fs::read(&full) {
                baseline += (bytes.len() / 4) as u64;
            }
        }
        if baseline < context_tokens {
            baseline = context_tokens;
        }

        let savings_pct = if baseline == 0 {
            0.0
        } else {
            (baseline.saturating_sub(context_tokens) as f64 / baseline as f64) * 100.0
        };

        let nodes_returned = ctx.subgraph.nodes.len();
        let mut sorted_files = referenced_files.clone();
        sorted_files.sort();

        results.push(QueryResult {
            task: q.task.clone(),
            baseline_tokens: baseline,
            context_tokens,
            savings_pct,
            files_referenced: referenced_files.len(),
            nodes_returned,
            related_files: sorted_files,
            duration_ms: Some((elapsed_ms * 1000.0).round() / 1000.0),
            empty_context: nodes_returned == 0,
        });
    }

    Ok(aggregate_bench_report(results))
}

pub fn aggregate_bench_report(results: Vec<QueryResult>) -> BenchReport {
    let total_baseline: u64 = results.iter().map(|r| r.baseline_tokens).sum();
    let total_context: u64 = results.iter().map(|r| r.context_tokens).sum();
    let mean_savings_pct = if results.is_empty() {
        0.0
    } else {
        results.iter().map(|r| r.savings_pct).sum::<f64>() / results.len() as f64
    };
    let weighted_savings_pct = if total_baseline == 0 {
        0.0
    } else {
        (total_baseline.saturating_sub(total_context) as f64 / total_baseline as f64) * 100.0
    };
    let empty_queries = results.iter().filter(|r| r.nodes_returned == 0).count();
    let total_nodes_returned: usize = results.iter().map(|r| r.nodes_returned).sum();
    let total_files_referenced: usize = results.iter().map(|r| r.files_referenced).sum();

    BenchReport {
        aggregate: AggregateReport {
            queries: results.len(),
            total_baseline_tokens: total_baseline,
            total_context_tokens: total_context,
            mean_savings_pct,
            weighted_savings_pct,
            empty_queries,
            total_nodes_returned,
            total_files_referenced,
        },
        results,
    }
}

/// Computes a deterministic SHA-256 over the indexed graph (sorted files, nodes, edges).
pub async fn compute_graph_sha256(cg: &TokenSave) -> Result<String> {
    let mut files = cg.get_all_files().await?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut nodes = cg.get_all_nodes().await?;
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let mut edges = cg.get_all_edges().await?;
    edges.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then_with(|| a.target.cmp(&b.target))
            .then_with(|| format!("{:?}", a.kind).cmp(&format!("{:?}", b.kind)))
            .then_with(|| a.line.cmp(&b.line))
    });

    let mut hasher = Sha256::new();
    for f in &files {
        hasher.update(format!("F:{}:{}\n", f.path, f.content_hash));
    }
    for n in &nodes {
        hasher.update(format!(
            "N:{}:{}:{:?}:{}:{}:{}\n",
            n.id, n.name, n.kind, n.file_path, n.start_line, n.end_line
        ));
    }
    for e in &edges {
        hasher.update(format!(
            "E:{}:{}:{:?}:{:?}\n",
            e.source, e.target, e.kind, e.line
        ));
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Copies source files of a project into a clean isolated temp copy (excluding
/// `.git`, `.tokensave`, `target`, `node_modules`) so benchmarks never mutate
/// the source checkout.
pub fn copy_project_clean(src: &Path, dst: &Path) -> std::io::Result<usize> {
    const SKIP: &[&str] = &[
        ".git",
        ".tokensave",
        "target",
        "node_modules",
        "__pycache__",
        ".worktrees",
    ];
    std::fs::create_dir_all(dst)?;
    let mut count = 0usize;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if !SKIP.iter().any(|s| name == *s) {
                count += copy_project_clean(&entry.path(), &dst.join(&name))?;
            }
        } else if ty.is_file() {
            std::fs::copy(entry.path(), dst.join(&name))?;
            count += 1;
        }
    }
    Ok(count)
}

/// Runs a multi-build retrieval benchmark suite on `project_dir`, either
/// natively via `tokensave-core` or via an external binary (`external_bin`).
pub async fn run_retrieval_suite(
    project_dir: &Path,
    project_name: &str,
    queries_path: Option<&Path>,
    runs: usize,
    max_nodes: usize,
    cpu_usage_str: &str,
    external_bin: Option<&Path>,
) -> std::result::Result<RetrievalSuiteResult, String> {
    let iso = IsolatedEnv::new(cpu_usage_str).map_err(|e| format!("isolated env: {e}"))?;
    let work_project = iso.root().join("project");
    let copied_files = copy_project_clean(project_dir, &work_project)
        .map_err(|e| format!("copy project {}: {e}", project_dir.display()))?;

    let commit = git_stdout(project_dir, &["rev-parse", "HEAD"]);
    let git_ref = git_stdout(project_dir, &["describe", "--tags", "--exact-match"])
        .or_else(|| git_stdout(project_dir, &["rev-parse", "--abbrev-ref", "HEAD"]));
    let dataset = DatasetRevision {
        name: project_name.to_string(),
        source: project_dir.display().to_string(),
        git_ref,
        commit,
        tracked_files: Some(copied_files),
    };

    let queries_toml = match queries_path {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| format!("read queries {}: {e}", p.display()))?,
        None => DEFAULT_QUERIES_TOML.to_string(),
    };

    let cpu_usage = match cpu_usage_str {
        "low" => CpuUsage::Low,
        "performance" => CpuUsage::Performance,
        _ => CpuUsage::Balanced,
    };

    let mut samples = Vec::with_capacity(runs);
    let mut sqlite_version = None;
    let mut schema_version = None;

    for run_idx in 1..=runs.max(1) {
        let ts_dir = work_project.join(".tokensave");
        if ts_dir.exists() {
            std::fs::remove_dir_all(&ts_dir).map_err(|e| format!("clear .tokensave: {e}"))?;
        }

        if let Some(bin) = external_bin {
            let start = Instant::now();
            let mut init_cmd = Command::new(bin);
            iso.configure_command(&mut init_cmd);
            init_cmd
                .arg("init")
                // Without a path, an index in a parent directory is reused.
                .arg(&work_project)
                .arg("--no-git-hook")
                .arg("--cpu-usage")
                .arg(cpu_usage_str)
                .current_dir(&work_project);
            let init_out = process::output(init_cmd, process::STEP_DEADLINE)
                .await
                .map_err(|e| format!("spawn {} init: {e}", bin.display()))?;
            let index_s = start.elapsed().as_secs_f64();
            if !init_out.status.success() {
                samples.push(RetrievalRunSample {
                    run_index: run_idx,
                    index_seconds: index_s,
                    graph_sha256: None,
                    report: aggregate_bench_report(Vec::new()),
                    error: Some(format!(
                        "init failed ({}): {}",
                        init_out.status,
                        String::from_utf8_lossy(&init_out.stderr)
                    )),
                });
                continue;
            }

            let mut bench_cmd = Command::new(bin);
            iso.configure_command(&mut bench_cmd);
            bench_cmd
                .arg("bench")
                .arg("--json")
                .arg("--max-nodes")
                .arg(max_nodes.to_string())
                .current_dir(&work_project);
            if let Some(qp) = queries_path {
                bench_cmd.arg("--queries").arg(qp);
            }
            let bench_out = process::output(bench_cmd, process::STEP_DEADLINE)
                .await
                .map_err(|e| format!("spawn {} bench: {e}", bin.display()))?;
            if !bench_out.status.success() {
                samples.push(RetrievalRunSample {
                    run_index: run_idx,
                    index_seconds: index_s,
                    graph_sha256: None,
                    report: aggregate_bench_report(Vec::new()),
                    error: Some(format!(
                        "bench failed ({}): {}",
                        bench_out.status,
                        String::from_utf8_lossy(&bench_out.stderr)
                    )),
                });
                continue;
            }
            let parsed: BenchReport = serde_json::from_slice(&bench_out.stdout)
                .map_err(|e| format!("parse external bench json: {e}"))?;
            // Recompute derived aggregate fields (weighted savings, empty queries, etc.)
            let report = aggregate_bench_report(parsed.results);
            samples.push(RetrievalRunSample {
                run_index: run_idx,
                index_seconds: (index_s * 1000.0).round() / 1000.0,
                graph_sha256: None,
                report,
                error: None,
            });
        } else {
            iso.apply_to_current_process();
            let start = Instant::now();
            let init_res = TokenSave::init_with_cpu_usage(&work_project, Some(cpu_usage)).await;
            let cg = match init_res {
                Ok(cg) => cg,
                Err(e) => {
                    samples.push(RetrievalRunSample {
                        run_index: run_idx,
                        index_seconds: start.elapsed().as_secs_f64(),
                        graph_sha256: None,
                        report: aggregate_bench_report(Vec::new()),
                        error: Some(format!("init failed: {e}")),
                    });
                    continue;
                }
            };
            if let Err(e) = cg.index_all().await {
                samples.push(RetrievalRunSample {
                    run_index: run_idx,
                    index_seconds: start.elapsed().as_secs_f64(),
                    graph_sha256: None,
                    report: aggregate_bench_report(Vec::new()),
                    error: Some(format!("index_all failed: {e}")),
                });
                continue;
            }
            let index_s = start.elapsed().as_secs_f64();
            if sqlite_version.is_none() {
                let (sv, sch) = query_db_info(&cg).await;
                sqlite_version = sv;
                schema_version = sch;
            }
            let graph_hash = compute_graph_sha256(&cg).await.ok();
            match run_bench_with_toml(
                &cg,
                &queries_toml,
                BenchOptions {
                    format: BenchFormat::Json,
                    max_nodes,
                },
            )
            .await
            {
                Ok(report) => samples.push(RetrievalRunSample {
                    run_index: run_idx,
                    index_seconds: (index_s * 1000.0).round() / 1000.0,
                    graph_sha256: graph_hash,
                    report,
                    error: None,
                }),
                Err(e) => samples.push(RetrievalRunSample {
                    run_index: run_idx,
                    index_seconds: (index_s * 1000.0).round() / 1000.0,
                    graph_sha256: graph_hash,
                    report: aggregate_bench_report(Vec::new()),
                    error: Some(format!("bench failed: {e}")),
                }),
            }
        }
    }

    let ok_samples: Vec<&RetrievalRunSample> =
        samples.iter().filter(|s| s.error.is_none()).collect();
    let ok_count = ok_samples.len();
    let failures = samples.len() - ok_count;

    let mut index_secs: Vec<f64> = ok_samples.iter().map(|s| s.index_seconds).collect();
    let mut totals_without: Vec<u64> = ok_samples
        .iter()
        .map(|s| s.report.aggregate.total_baseline_tokens)
        .collect();
    let mut totals_with: Vec<u64> = ok_samples
        .iter()
        .map(|s| s.report.aggregate.total_context_tokens)
        .collect();
    let mut mean_savings: Vec<f64> = ok_samples
        .iter()
        .map(|s| s.report.aggregate.mean_savings_pct)
        .collect();
    let mut weighted_savings: Vec<f64> = ok_samples
        .iter()
        .map(|s| s.report.aggregate.weighted_savings_pct)
        .collect();

    index_secs.sort_by(f64::total_cmp);
    totals_without.sort();
    totals_with.sort();
    mean_savings.sort_by(f64::total_cmp);
    weighted_savings.sort_by(f64::total_cmp);

    let deterministic_tokens = totals_without.first() == totals_without.last()
        && totals_with.first() == totals_with.last();
    let graph_hashes: Vec<&str> = ok_samples
        .iter()
        .filter_map(|s| s.graph_sha256.as_deref())
        .collect();
    let deterministic_graph =
        graph_hashes.is_empty() || graph_hashes.windows(2).all(|w| w[0] == w[1]);

    let execution = match external_bin {
        Some(bin) => detect_external_execution(bin).await,
        None => native_execution(),
    };
    let disclosures = vec![
        "Baseline ('without') sums full contents of files referenced by returned context; \
         tokens are estimated as UTF-8 bytes / 4."
            .to_string(),
        "Each run rebuilds .tokensave from scratch in a clean isolated copy; OS page cache \
         is not dropped between runs (warm OS page cache after run 1)."
            .to_string(),
        "Retrieval benchmark does not execute an LLM or verify answer correctness; pair with \
         quality metrics (nodes_returned, empty_queries) and agent workflow evaluations."
            .to_string(),
    ];

    let manifest = build_manifest(
        "retrieval",
        execution,
        sqlite_version,
        schema_version,
        cpu_usage_str,
        "warm-os-cold-index",
        None,
        0,
        runs.max(1),
        vec![dataset],
        disclosures,
    );

    Ok(RetrievalSuiteResult {
        manifest,
        project_name: project_name.to_string(),
        max_nodes,
        runs: samples,
        deterministic_tokens,
        deterministic_graph,
        median_index_seconds: median_f64(&index_secs),
        median_total_without: median_u64(&totals_without),
        total_without_range: [
            totals_without.first().copied().unwrap_or(0),
            totals_without.last().copied().unwrap_or(0),
        ],
        median_total_with: median_u64(&totals_with),
        total_with_range: [
            totals_with.first().copied().unwrap_or(0),
            totals_with.last().copied().unwrap_or(0),
        ],
        median_mean_savings_pct: (median_f64(&mean_savings) * 10.0).round() / 10.0,
        mean_savings_range: [
            (mean_savings.first().copied().unwrap_or(0.0) * 10.0).round() / 10.0,
            (mean_savings.last().copied().unwrap_or(0.0) * 10.0).round() / 10.0,
        ],
        median_weighted_savings_pct: (median_f64(&weighted_savings) * 10.0).round() / 10.0,
        failures,
        passed: failures == 0 && ok_count > 0,
    })
}

fn median_f64(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

fn median_u64(sorted: &[u64]) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2
    }
}
