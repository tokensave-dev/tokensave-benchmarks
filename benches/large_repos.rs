//! Criterion benchmark: TokenSave MCP tools against large, pinned real-world repos.
//!
//! Improvements over the legacy CLI benchmark:
//! - Consumes `tokensave-core` and `tokensave-mcp` directly (no CLI dependency).
//! - Pre-validates every query before timing and panics loudly if a tool call
//!   fails during measurement, so failed tool calls are NEVER counted as
//!   successful timing samples.
//! - Explicitly discloses that `handle_tool_call` measures direct handler
//!   latency (excluding JSON-RPC / stdio transport overhead). For complete MCP
//!   round-trip latency, run `tokensave-bench mcp`.
//! - Uses isolated home/config/cache dirs and RAII `ScratchDir` cleanup.

mod queries;
mod repos;

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokensave_benchmarks::host::init_bench_host;
use tokensave_benchmarks::isolation::IsolatedEnv;
use tokensave_benchmarks::manifest::{self, DatasetRevision, Tested};
use tokensave_core::tokensave::TokenSave;
use tokensave_mcp::mcp::handle_tool_call;

use queries::{build_context, build_queries, Query, QueryKind, ToolGroup, SCRATCH_DIR};
use repos::{ensure_cloned, repos_root, selected_repos, Repo, ScratchDir};

/// Default number of samples. `--sample-size` on the command line overrides it.
const SAMPLES: usize = 10;

struct RepoBench {
    cg: TokenSave,
    dataset: DatasetRevision,
    name: &'static str,
    groups: Vec<ToolGroup>,
    _scratch: ScratchDir,
}

async fn prepare_repo(rt_root: &std::path::Path, repo: Repo) -> Result<RepoBench, String> {
    let dir = ensure_cloned(rt_root, repo)?;
    let scratch = ScratchDir::create(&dir, SCRATCH_DIR)?;

    let cg = if TokenSave::is_initialized(&dir) {
        TokenSave::open(&dir)
            .await
            .map_err(|e| format!("open {}: {e}", repo.name))?
    } else {
        TokenSave::init(&dir)
            .await
            .map_err(|e| format!("init {}: {e}", repo.name))?
    };

    eprintln!(
        "[bench] force-indexing {} (backend={}, extraction={})...",
        repo.name,
        env!("TOKENSAVE_BENCH_LIBSQL_BACKEND"),
        tokensave_benchmarks::host::extraction_mode(),
    );
    cg.index_all()
        .await
        .map_err(|e| format!("index {}: {e}", repo.name))?;

    let ctx = build_context(&cg).await;
    let groups = build_queries(&ctx);
    let dataset = DatasetRevision {
        name: repo.name.to_string(),
        source: repo.url.to_string(),
        git_ref: Some(repo.git_ref.to_string()),
        commit: manifest::git_stdout(&dir, &["rev-parse", "HEAD"]),
        tracked_files: None,
    };
    Ok(RepoBench {
        cg,
        dataset,
        name: repo.name,
        groups,
        _scratch: scratch,
    })
}

/// Executes one direct handler call; panics on error so failed tool calls are
/// NEVER recorded as fast timing samples.
fn run_query_checked(rt: &Runtime, cg: &TokenSave, q: &Query) -> Value {
    rt.block_on(async {
        match handle_tool_call(cg, q.tool, q.args.clone(), None, None).await {
            Ok(res) => res.value,
            Err(e) => panic!(
                "tool {} (label={}) failed during benchmark; refusing to count error as timing sample: {e}",
                q.tool, q.label
            ),
        }
    })
}

fn reset_scratch(project_root: &std::path::Path, scratch_path: &str, init_content: &str) {
    let abs = project_root.join(scratch_path);
    if let Some(parent) = abs.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&abs, init_content).expect("write scratch fixture");
}

/// Records what was measured, because Criterion's own files do not name it.
fn write_manifest(rt: &Runtime, directory: &Path, repo: &RepoBench, arguments: &[String]) {
    let (sqlite_version, schema_version) = rt.block_on(manifest::query_db_info(&repo.cg));
    let name = format!("large-repos-{}", repo.name);
    let path = manifest::build_manifest(
        "large-repos",
        manifest::native_execution(),
        sqlite_version,
        schema_version,
        "balanced",
        "warm",
        None,
        0,
        manifest::criterion_sample_size(arguments, SAMPLES),
        vec![repo.dataset.clone()],
        vec![
            "Direct handler calls without JSON-RPC.".to_string(),
            "Each query runs once untimed, and Criterion then warms it up for a time and not \
             for a number of calls (3 seconds by default), so the warm-up count is 0."
                .to_string(),
            "The repetition count is the configured number of Criterion samples. Each sample can \
             have several calls."
                .to_string(),
            format!(
                "Command-line arguments, which can choose queries, samples and the baseline: {}",
                arguments.join(" ")
            ),
        ],
    )
    .write(directory, &name)
    .expect("write the manifest of the run");
    eprintln!("[bench] {}: {}", manifest::VERSION, path.display());
}

fn bench_all(c: &mut Criterion) {
    let directory = manifest::criterion_directory();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let stores_results = manifest::criterion_stores_results(&arguments);
    if let Some(notice) = manifest::published_notice(Tested::CargoBench) {
        eprintln!("{notice}");
    }
    init_bench_host();
    let _iso = IsolatedEnv::new("balanced").expect("create isolated benchmark env");
    _iso.apply_to_current_process();

    let Some(root) = repos_root() else {
        eprintln!(
            "[bench] TOKENSAVE_BENCH_REPOS_DIR is unset — skipping large-repo benchmarks. \
             Set it to a writable directory to enable them."
        );
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&root) {
        eprintln!("[bench] cannot create {}: {e}", root.display());
        return;
    }

    eprintln!(
        "[bench] note: large_repos measures DIRECT handler latency (handle_tool_call), \
         not MCP JSON-RPC round-trip latency. Use `tokensave-bench mcp` for round-trip measurements."
    );

    let rt = Runtime::new().expect("create tokio runtime");
    let repos = selected_repos();
    if repos.is_empty() {
        eprintln!("[bench] no repos selected (TOKENSAVE_BENCH_REPOS filter excluded everything)");
        return;
    }

    let mut prepared: Vec<RepoBench> = Vec::new();
    for repo in &repos {
        match rt.block_on(prepare_repo(&root, *repo)) {
            Ok(rb) => prepared.push(rb),
            Err(e) => eprintln!("[bench] skipping {}: {e}", repo.name),
        }
    }

    for rb in &prepared {
        // A filter can leave out all queries of a repository.
        let measured = Cell::new(false);
        for group in &rb.groups {
            let mut g = c.benchmark_group(format!("{}/{}", rb.name, group.tool));
            g.throughput(Throughput::Elements(1));
            for (i, q) in group.queries.iter().enumerate() {
                // Pre-flight validation: skip queries whose arguments are genuinely
                // inapplicable to this repo rather than timing error paths.
                if let QueryKind::Write {
                    scratch_path,
                    init_content,
                } = &q.kind
                {
                    reset_scratch(rb.cg.project_root(), scratch_path, init_content);
                }
                let preflight = rt.block_on(handle_tool_call(
                    &rb.cg,
                    q.tool,
                    q.args.clone(),
                    None,
                    None,
                ));
                if let Err(e) = preflight {
                    eprintln!(
                        "[bench] EXCLUDED {}/{}/{}#{}: preflight failed ({e})",
                        rb.name, group.tool, q.label, i
                    );
                    continue;
                }

                let id = BenchmarkId::new(q.label, i);
                match &q.kind {
                    QueryKind::Read => {
                        g.bench_with_input(id, q, |b, q| {
                            measured.set(true);
                            b.iter(|| run_query_checked(&rt, &rb.cg, q));
                        });
                    }
                    QueryKind::Write {
                        scratch_path,
                        init_content,
                    } => {
                        let root = rb.cg.project_root().to_path_buf();
                        let scratch = scratch_path.clone();
                        let init = init_content.clone();
                        g.bench_with_input(id, q, |b, q| {
                            measured.set(true);
                            b.iter_batched(
                                || reset_scratch(&root, &scratch, &init),
                                |()| run_query_checked(&rt, &rb.cg, q),
                                BatchSize::SmallInput,
                            );
                        });
                    }
                }
            }
            g.finish();
        }
        if stores_results && measured.get() {
            write_manifest(&rt, &directory, rb, &arguments);
        }
    }
}

fn criterion_config() -> Criterion {
    Criterion::default()
        .sample_size(SAMPLES)
        .measurement_time(Duration::from_secs(30))
}

criterion_group! {
    name = benches;
    config = criterion_config();
    targets = bench_all
}
criterion_main!(benches);
