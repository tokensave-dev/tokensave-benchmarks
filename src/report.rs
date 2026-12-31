//! Human-readable Markdown report generation and stable website JSON export.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::compare::ComparisonReport;
use crate::index_bench::IndexBenchResult;
use crate::manifest::{BuildInfo, RunManifest};
use crate::mcp_bench::McpBenchResult;
use crate::resolution_bench::ResolutionBenchResult;
use crate::retrieval::{BenchReport, RetrievalSuiteResult};

/// Stable website consumer schema for retrieval benchmarks, compatible with
/// `tokensave-website` (`src/data/benchmarks/retrieval.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebsiteRetrievalExport {
    pub schema: String,
    pub meta: WebsiteRetrievalMeta,
    pub repos: Vec<WebsiteRepoEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebsiteRetrievalMeta {
    pub date: String,
    pub tokensave: String,
    pub core_version: String,
    pub mcp_version: String,
    /// The build fields are empty for an external program, and the revisions
    /// also for published crates.
    #[serde(default)]
    pub core_revision: String,
    #[serde(default)]
    pub mcp_revision: String,
    /// See [`BuildInfo::dependencies`].
    #[serde(default)]
    pub dependencies: String,
    #[serde(default)]
    pub cargo_lock_sha256: String,
    pub db_backend: String,
    pub host: String,
    pub runs: usize,
    pub cpu_usage: String,
    pub max_nodes: usize,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebsiteRepoEntry {
    pub id: String,
    pub name: String,
    pub language: String,
    pub url: String,
    pub r#ref: String,
    pub commit: String,
    pub tracked_files: usize,
    pub index_seconds: f64,
    pub runs: usize,
    pub results: Vec<WebsiteQueryEntry>,
    pub total_without: u64,
    pub total_with: u64,
    pub mean_savings_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebsiteQueryEntry {
    pub task: String,
    pub without: u64,
    pub with: u64,
}

pub fn render_bench_markdown(report: &BenchReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# TokenSave Retrieval Benchmark\n");
    let _ = writeln!(
        s,
        "| # | Query | Baseline | Context | Savings | Files | Nodes |"
    );
    let _ = writeln!(s, "|---:|---|---:|---:|---:|---:|---:|");
    for (i, r) in report.results.iter().enumerate() {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {:.1}% | {} | {} |",
            i + 1,
            r.task.replace('|', "\\|"),
            r.baseline_tokens,
            r.context_tokens,
            r.savings_pct,
            r.files_referenced,
            r.nodes_returned
        );
    }
    let _ = writeln!(
        s,
        "\n**Aggregate:** {:.1}% mean savings ({:.1}% weighted) — {} → {} tokens across {} queries ({} empty).\n",
        report.aggregate.mean_savings_pct,
        report.aggregate.weighted_savings_pct,
        report.aggregate.total_baseline_tokens,
        report.aggregate.total_context_tokens,
        report.aggregate.queries,
        report.aggregate.empty_queries,
    );
    s
}

/// Names the tested versions. An external program is not built with the Core
/// and MCP of the runner, so both are listed then.
fn version_lines(manifest: &RunManifest) -> String {
    let runner = dependencies(&manifest.build);
    let execution = &manifest.execution;
    if execution.mode != "external" {
        return format!("- **Core / MCP:** {runner}");
    }
    format!(
        "- **External program:** `{}` (SHA-256 `{}`)\n- **Runner Core / MCP:** {runner}",
        execution.external_version.as_deref().unwrap_or("unknown"),
        execution.external_sha256.as_deref().unwrap_or("unknown"),
    )
}

/// The Core and MCP of the runner. Published crates are labeled.
fn dependencies(build: &BuildInfo) -> String {
    let origin = |version: &str, source: &str, revision: &str| match (source, revision) {
        ("registry", _) => format!("`{version}` (published crate)"),
        (_, "") => format!("`{version}` ({source}, unknown commit)"),
        _ => format!("`{version}` ({source} @ `{revision}`)"),
    };
    format!(
        "{} / {}",
        origin(
            &build.core_version,
            &build.core_source,
            &build.core_revision
        ),
        origin(&build.mcp_version, &build.mcp_source, &build.mcp_revision)
    )
}

pub fn render_retrieval_suite_markdown(res: &RetrievalSuiteResult) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# Retrieval Benchmark Report — {}\n", res.project_name);
    let _ = writeln!(s, "- **Timestamp (UTC):** `{}`", res.manifest.timestamp_utc);
    let _ = writeln!(s, "{}", version_lines(&res.manifest));
    let external = res.manifest.execution.mode == "external";
    let runner = if external { "Runner " } else { "" };
    let _ = writeln!(
        s,
        "- **Execution mode:** `{}` ({runner}extraction: `{}`)",
        res.manifest.execution.mode, res.manifest.build.extraction_mode
    );
    let _ = writeln!(
        s,
        "- **{runner}Database backend:** `{}` (SQLite `{}`, schema `{}`)",
        res.manifest.build.db_backend,
        res.manifest.sqlite_version.as_deref().unwrap_or("unknown"),
        res.manifest
            .db_schema_version
            .map_or_else(|| "unknown".into(), |v| v.to_string())
    );
    let _ = writeln!(
        s,
        "- **{runner}Build:** tier=`{}`, profile=`{}`, opt_level=`{}`, rustc=`{}`",
        res.manifest.build.feature_tier,
        res.manifest.build.build_profile,
        res.manifest.build.opt_level,
        res.manifest.build.rustc_version
    );
    let _ = writeln!(
        s,
        "- **Determinism:** tokens=`{}`, graph=`{}` ({} runs, {} failures)\n",
        res.deterministic_tokens,
        res.deterministic_graph,
        res.runs.len(),
        res.failures
    );
    let _ = writeln!(
        s,
        "| Metric | Median | Range |"
    );
    let _ = writeln!(s, "|---|---:|---:|");
    let _ = writeln!(
        s,
        "| Without TokenSave (tokens) | {} | {}–{} |",
        res.median_total_without, res.total_without_range[0], res.total_without_range[1]
    );
    let _ = writeln!(
        s,
        "| With TokenSave (tokens) | {} | {}–{} |",
        res.median_total_with, res.total_with_range[0], res.total_with_range[1]
    );
    let _ = writeln!(
        s,
        "| Mean saving per question | {:.1}% | {:.1}%–{:.1}% |",
        res.median_mean_savings_pct, res.mean_savings_range[0], res.mean_savings_range[1]
    );
    let _ = writeln!(
        s,
        "| Weighted saving (totals) | {:.1}% | — |",
        res.median_weighted_savings_pct
    );
    let _ = writeln!(
        s,
        "| Initial index time | {:.2} s | — |\n",
        res.median_index_seconds
    );

    if let Some(first_ok) = res.runs.iter().find(|r| r.error.is_none()) {
        let _ = writeln!(s, "## Per-question breakdown (Run {})\n", first_ok.run_index);
        let _ = writeln!(s, "{}", render_bench_markdown(&first_ok.report));
    }

    if !res.manifest.methodology_disclosures.is_empty() {
        let _ = writeln!(s, "## Methodological disclosures\n");
        for d in &res.manifest.methodology_disclosures {
            let _ = writeln!(s, "- {d}");
        }
    }
    s
}

pub fn render_mcp_markdown(res: &McpBenchResult) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# MCP Latency Report — {}\n", res.project_name);
    let _ = writeln!(s, "{}", version_lines(&res.manifest));
    let external = res.manifest.execution.mode == "external";
    let backend = if external { "Runner backend" } else { "Backend" };
    let _ = writeln!(
        s,
        "- **{backend}:** `{}` | **Status:** `{}`\n",
        res.manifest.build.db_backend,
        if res.passed { "PASSED" } else { "FAILED" }
    );
    if external {
        let _ = writeln!(
            s,
            "`mcp_stdio_roundtrip` rows measure the external program. All other rows and the \
             protocol overhead measure the Core and MCP of the runner.\n"
        );
    }
    let _ = writeln!(
        s,
        "| Path | Tool | Samples | Errors | p50 (µs) | p95 (µs) | p99 (µs) | ops/s |"
    );
    let _ = writeln!(s, "|---|---|---:|---:|---:|---:|---:|---:|");
    for w in res
        .direct_handler
        .iter()
        .chain(res.mcp_inprocess_roundtrip.iter())
        .chain(res.mcp_stdio_roundtrip.iter())
    {
        let _ = writeln!(
            s,
            "| {} | `{}` | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} |",
            w.path,
            w.tool,
            w.summary.samples,
            w.summary.errors,
            w.summary.p50_us,
            w.summary.p95_us,
            w.summary.p99_us,
            w.summary.ops_per_sec
        );
    }
    if !res.protocol_overhead_us.is_empty() {
        let _ = writeln!(s, "\n## Protocol overhead (In-Process MCP − Direct Handler)\n");
        let _ = writeln!(
            s,
            "| Tool | Direct p50 (µs) | Round-trip p50 (µs) | Overhead (µs) |"
        );
        let _ = writeln!(s, "|---|---:|---:|---:|");
        for row in &res.protocol_overhead_us {
            let _ = writeln!(
                s,
                "| `{}` | {:.1} | {:.1} | {:+.1} |",
                row.tool, row.direct_p50_us, row.roundtrip_p50_us, row.overhead_p50_us
            );
        }
    }
    s
}

pub fn render_index_markdown(res: &IndexBenchResult) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# Indexing Benchmark Report — {}\n", res.project_name);
    let _ = writeln!(s, "{}", version_lines(&res.manifest));
    let _ = writeln!(
        s,
        "- **Graph:** {} files, {} nodes, {} edges, {} bytes DB",
        res.files, res.nodes, res.edges, res.db_size_bytes
    );
    let _ = writeln!(
        s,
        "- **Determinism:** `{}` | **Backend:** `{}` | **Extraction:** `{}`",
        res.deterministic_graph,
        res.manifest.build.db_backend,
        res.manifest.build.extraction_mode
    );
    let _ = writeln!(
        s,
        "- **Memory after index:** RSS = {:.1} MiB{} (`{}`)\n",
        res.memory_after_index.rss_bytes as f64 / (1024.0 * 1024.0),
        res.memory_after_index
            .pss_bytes
            .map(|p| format!(", PSS = {:.1} MiB", p as f64 / (1024.0 * 1024.0)))
            .unwrap_or_default(),
        res.memory_after_index.method
    );
    let _ = writeln!(
        s,
        "| Workload | Samples | Errors | p50 (µs) | p95 (µs) | max (µs) | ops/s |"
    );
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|");
    for (name, sum) in [
        ("cold_full_index", &res.cold_full_index),
        ("warm_noop_sync", &res.warm_noop_sync),
        ("incremental_edit_sync", &res.incremental_edit_sync),
    ] {
        let _ = writeln!(
            s,
            "| `{name}` | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} |",
            sum.samples, sum.errors, sum.p50_us, sum.p95_us, sum.max_us, sum.ops_per_sec
        );
    }
    s
}

/// Rows shown per scenario in the phase table, by exclusive p50.
const PHASE_ROWS: usize = 20;

pub fn render_resolution_markdown(res: &ResolutionBenchResult) -> String {
    let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
    let ms = |us: f64| us / 1000.0;
    let mut s = String::new();
    let _ = writeln!(s, "# Resolution Benchmark Report — {}\n", res.project_name);
    let b = &res.manifest.build;
    let _ = writeln!(
        s,
        "- **Graph:** {} files, {} nodes, {} edges",
        res.files, res.nodes, res.edges
    );
    let _ = writeln!(s, "{}", version_lines(&res.manifest));
    let _ = writeln!(
        s,
        "- **Build:** `{}` tier, `{}` profile, `{}`",
        b.feature_tier, b.build_profile, b.db_backend
    );
    let _ = writeln!(
        s,
        "- **Runs:** {} measured after {} warm-up | **Profiling:** `{}` | **Edit targets:** {}\n",
        res.manifest.repetition_count,
        res.manifest.warmup_count,
        res.profile_mode,
        res.edit_targets
            .iter()
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(
        s,
        "| Scenario | Samples | Errors | p50 (ms) | p95 (ms) | max (ms) | peak RSS p50 (MiB) |"
    );
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|");
    for sc in &res.scenarios {
        let _ = writeln!(
            s,
            "| `{}` | {} | {} | {:.1} | {:.1} | {:.1} | {} |",
            sc.name,
            sc.wall.samples,
            sc.wall.errors,
            ms(sc.wall.p50_us),
            ms(sc.wall.p95_us),
            ms(sc.wall.max_us),
            sc.peak_rss_p50_bytes
                .map(|b| format!("{:.1}", mib(b)))
                .unwrap_or_else(|| "n/a".to_string())
        );
    }
    for sc in &res.scenarios {
        if sc.phases.is_empty() {
            continue;
        }
        let _ = writeln!(s, "\n## `{}`\n\n{}\n", sc.name, sc.description);
        let _ = writeln!(
            s,
            "| Series | Calls p50 | Exclusive p50 (ms) | Exclusive p95 (ms) | Inclusive p50 (ms) | Rows returned p50 | Rows affected p50 |"
        );
        let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|");
        let mut phases: Vec<_> = sc.phases.iter().collect();
        phases.sort_by(|a, b| {
            b.exclusive_p50_us
                .total_cmp(&a.exclusive_p50_us)
                .then_with(|| a.name.cmp(&b.name))
        });
        for p in phases.iter().take(PHASE_ROWS) {
            let _ = writeln!(
                s,
                "| `{}` | {} | {:.2} | {:.2} | {:.2} | {} | {} |",
                p.name,
                p.calls_p50,
                ms(p.exclusive_p50_us),
                ms(p.exclusive_p95_us),
                ms(p.inclusive_p50_us),
                p.rows_returned_p50,
                p.rows_affected_p50
            );
        }
        if phases.len() > PHASE_ROWS {
            let _ = writeln!(
                s,
                "\n{} more series in the JSON output.",
                phases.len() - PHASE_ROWS
            );
        }
    }
    s
}

pub fn render_comparison_markdown(cmp: &ComparisonReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# Benchmark Comparison\n");
    let _ = writeln!(s, "- **Baseline:** {}", cmp.baseline_label);
    let _ = writeln!(s, "- **Candidate:** {}", cmp.candidate_label);
    let _ = writeln!(
        s,
        "- **Verdict:** {}\n",
        if cmp.passed { "PASS" } else { "REGRESSION DETECTED" }
    );
    let _ = writeln!(
        s,
        "| Metric | Baseline | Candidate | Delta | Delta % | Status |"
    );
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---|");
    for d in &cmp.deltas {
        let pct = d
            .delta_pct
            .map_or_else(|| "—".to_string(), |p| format!("{p:+.1}%"));
        let status = if d.regressed { "REGRESSED" } else { "ok" };
        let _ = writeln!(
            s,
            "| `{}` | {:.2} | {:.2} | {:+.2} | {} | {} |",
            d.metric, d.baseline, d.candidate, d.delta, pct, status
        );
    }
    if !cmp.disclosures.is_empty() {
        let _ = writeln!(s, "\n## Disclosures\n");
        for d in &cmp.disclosures {
            let _ = writeln!(s, "- {d}");
        }
    }
    s
}

/// Converts a [`RetrievalSuiteResult`] into the stable website JSON format.
pub fn to_website_retrieval_export(
    res: &RetrievalSuiteResult,
    language: &str,
    repo_url: &str,
) -> WebsiteRetrievalExport {
    let build = &res.manifest.build;
    // The runner's versions say nothing about an external program.
    let native = |value: &str| match res.manifest.execution.mode.as_str() {
        "external" => String::new(),
        _ => value.to_string(),
    };
    let dataset = res.manifest.datasets.first();
    let first_ok = res.runs.iter().find(|r| r.error.is_none());
    let results = first_ok
        .map(|run| {
            run.report
                .results
                .iter()
                .map(|q| WebsiteQueryEntry {
                    task: q.task.clone(),
                    without: q.baseline_tokens,
                    with: q.context_tokens,
                })
                .collect()
        })
        .unwrap_or_default();

    WebsiteRetrievalExport {
        schema: "tokensave-website-benchmarks/1".to_string(),
        meta: WebsiteRetrievalMeta {
            date: res.manifest.timestamp_utc.chars().take(10).collect(),
            tokensave: res
                .manifest
                .execution
                .external_version
                .clone()
                .unwrap_or_else(|| {
                    format!(
                        "core-{}/mcp-{}",
                        res.manifest.build.core_version, res.manifest.build.mcp_version
                    )
                }),
            core_version: native(&build.core_version),
            mcp_version: native(&build.mcp_version),
            core_revision: native(&build.core_revision),
            mcp_revision: native(&build.mcp_revision),
            dependencies: native(&build.dependencies),
            cargo_lock_sha256: native(&build.cargo_lock_sha256),
            db_backend: native(&build.db_backend),
            host: format!(
                "{} {}, {} CPUs",
                res.manifest.hardware.os,
                res.manifest.hardware.arch,
                res.manifest.hardware.logical_cpus_label()
            ),
            runs: res.runs.len(),
            cpu_usage: res.manifest.cpu_usage_profile.clone(),
            max_nodes: res.max_nodes,
            source: "https://github.com/tokensave-dev/tokensave-benchmarks".to_string(),
        },
        repos: vec![WebsiteRepoEntry {
            id: res.project_name.clone(),
            name: res.project_name.clone(),
            language: language.to_string(),
            url: repo_url.to_string(),
            r#ref: dataset
                .and_then(|d| d.git_ref.clone())
                .unwrap_or_else(|| "HEAD".to_string()),
            commit: dataset
                .and_then(|d| d.commit.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            tracked_files: dataset.and_then(|d| d.tracked_files).unwrap_or(0),
            index_seconds: (res.median_index_seconds * 10.0).round() / 10.0,
            runs: res.runs.len(),
            results,
            total_without: res.median_total_without,
            total_with: res.median_total_with,
            mean_savings_pct: res.median_mean_savings_pct,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{build_manifest, native_execution, ExecutionInfo};

    fn manifest(execution: ExecutionInfo) -> RunManifest {
        build_manifest(
            "retrieval",
            execution,
            None,
            None,
            "balanced",
            "warm",
            None,
            0,
            1,
            Vec::new(),
            Vec::new(),
        )
    }

    fn external() -> ExecutionInfo {
        ExecutionInfo {
            mode: "external".into(),
            external_binary: Some("tokensave".into()),
            external_version: Some("tokensave 8.0.0".into()),
            external_sha256: Some("cafe".into()),
        }
    }

    #[test]
    fn labels_published_crates_and_source_commits() {
        let mut manifest = manifest(native_execution());
        let build = &mut manifest.build;
        build.core_version = "0.1.9".into();
        build.core_source = "registry".into();
        build.core_revision.clear();
        build.mcp_version = "0.2.7".into();
        build.mcp_source = "path".into();
        build.mcp_revision = "abc123".into();
        assert_eq!(
            version_lines(&manifest),
            "- **Core / MCP:** `0.1.9` (published crate) / `0.2.7` (path @ `abc123`)"
        );
        manifest.build.mcp_revision.clear();
        assert!(version_lines(&manifest).ends_with("`0.2.7` (path, unknown commit)"));
    }

    #[test]
    fn an_external_program_is_not_given_the_versions_of_the_runner() {
        let lines = version_lines(&manifest(external()));
        assert!(lines.starts_with("- **External program:** `tokensave 8.0.0` (SHA-256 `cafe`)"));
        assert!(lines.contains("**Runner Core / MCP:**"), "{lines}");

        let export = |execution| {
            let result = RetrievalSuiteResult {
                manifest: manifest(execution),
                project_name: "project".into(),
                max_nodes: 20,
                runs: Vec::new(),
                deterministic_tokens: true,
                deterministic_graph: true,
                median_index_seconds: 1.0,
                median_total_without: 2,
                total_without_range: [2, 2],
                median_total_with: 1,
                total_with_range: [1, 1],
                median_mean_savings_pct: 50.0,
                mean_savings_range: [50.0, 50.0],
                median_weighted_savings_pct: 50.0,
                failures: 0,
                passed: true,
            };
            to_website_retrieval_export(&result, "Rust", "").meta
        };
        let meta = export(external());
        assert_eq!(meta.tokensave, "tokensave 8.0.0");
        for field in [
            &meta.core_version,
            &meta.mcp_version,
            &meta.core_revision,
            &meta.mcp_revision,
            &meta.dependencies,
            &meta.cargo_lock_sha256,
            &meta.db_backend,
        ] {
            assert!(field.is_empty(), "{field}");
        }
        assert!(!export(native_execution()).cargo_lock_sha256.is_empty());
    }
}
