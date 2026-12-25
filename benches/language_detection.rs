//! Run with `cargo bench --bench language_detection -- recognized-off` (or
//! recognized-on, unknown-off, unknown-on). Wrap the executable in `/usr/bin/time`
//! for CPU time and peak RSS; each case runs in its own process.

use std::io;
use std::path::Path;
use std::time::Instant;

use tokensave_benchmarks::host::init_bench_host;
use tokensave_benchmarks::isolation::IsolatedEnv;
use tokensave_benchmarks::manifest::{self, DatasetRevision, Tested};
use tokensave_core::config::{load_config, save_config};
use tokensave_core::language_detection::{statistics, Statistics};
use tokensave_core::tokensave::TokenSave;

const CASES: [&str; 4] = [
    "recognized-off",
    "recognized-on",
    "unknown-off",
    "unknown-on",
];

/// Criterion 0.5 options that consume a separate value argument when not passed
/// as `--flag=value`.
const VALUE_FLAGS: &[&str] = &[
    "-b",
    "-c",
    "-s",
    "--baseline",
    "--baseline-lenient",
    "--color",
    "--colour",
    "--confidence-level",
    "--format",
    "--load-baseline",
    "--measurement-time",
    "--noise-threshold",
    "--nresamples",
    "--output-format",
    "--plotting-backend",
    "--profile-time",
    "--sample-size",
    "--save-baseline",
    "--significance-level",
    "--warm-up-time",
];

struct BenchArgs {
    case: Option<String>,
    list: bool,
    ignored: bool,
}

fn parse_args(arguments: &[String]) -> BenchArgs {
    let mut parsed = BenchArgs {
        case: None,
        list: false,
        ignored: false,
    };
    let mut iter = arguments.iter();
    let mut after_double_dash = false;
    while let Some(arg) = iter.next() {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                continue;
            }
            if arg == "--list" {
                parsed.list = true;
                continue;
            }
            if arg == "--ignored" {
                parsed.ignored = true;
                continue;
            }
            if VALUE_FLAGS.contains(&arg.as_str()) {
                // Skip the flag's value so it is not mistaken for a case filter.
                let _ = iter.next();
                continue;
            }
            if arg.starts_with('-') {
                continue;
            }
        }
        if parsed.case.is_none() {
            parsed.case = Some(arg.clone());
        }
    }
    parsed
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let parsed = parse_args(&arguments);
    if parsed.ignored {
        return Ok(());
    }
    if parsed.list {
        for case in CASES {
            if parsed.case.as_deref().is_none_or(|filter| filter == case) {
                println!("{case}: benchmark");
            }
        }
        return Ok(());
    }
    let case = parsed.case.unwrap_or_else(|| "unknown-on".into());
    if !CASES.contains(&case.as_str()) {
        // `cargo bench -- <filter>` passes the filter for Criterion here, too.
        eprintln!("language_detection: skipped, `{case}` is none of {CASES:?}");
        return Ok(());
    }
    let stores_results = manifest::criterion_stores_results(&arguments);
    if let Some(notice) = manifest::published_notice(Tested::CargoBench) {
        eprintln!("{notice}");
    }
    init_bench_host();
    let iso = IsolatedEnv::new("balanced")?;
    iso.apply_to_current_process();

    let enabled = case.ends_with("-on");
    let recognized = case.starts_with("recognized-");
    let count = if recognized { 10_000 } else { 500 };
    let extension = if recognized { "rs" } else { "custom" };
    let dir = tempfile::tempdir()?;
    for i in 0..count {
        let source = if recognized || i % 5 != 0 {
            format!("use std::fmt;\npub fn symbol_{i}() {{ println!(\"hello\"); }}\n")
        } else {
            "ordinary text with no programming syntax\n".into()
        };
        std::fs::write(dir.path().join(format!("file_{i}.{extension}")), source)?;
    }
    drop(TokenSave::init(dir.path()).await?);
    let mut config = load_config(dir.path())?;
    config.language_detection.enabled = enabled;
    save_config(dir.path(), &config)?;
    let graph = TokenSave::open(dir.path()).await?;
    let before = statistics();
    let start = Instant::now();
    graph.index_all().await?;
    report(&case, "cold", start, before);
    // Establish settings metadata before measuring the no-op incremental path.
    graph.sync().await?;
    for _ in 0..3 {
        let before = statistics();
        let start = Instant::now();
        graph.sync().await?;
        report(&case, "warm", start, before);
    }
    for i in 1..=10 {
        std::fs::write(
            dir.path().join(format!("file_{i}.{extension}")),
            format!("use std::fmt;\npub fn changed_symbol_{i}() {{ println!(\"changed\"); }}\n"),
        )?;
    }
    let before = statistics();
    let start = Instant::now();
    graph.sync().await?;
    report(&case, "modified", start, before);
    let files = graph.get_all_files().await?;
    let false_positives = if recognized || !enabled {
        0
    } else {
        files
            .iter()
            .filter(|f| {
                f.path
                    .strip_prefix("file_")
                    .and_then(|s| s.strip_suffix(".custom"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .is_some_and(|i| i % 5 == 0 && i > 10)
            })
            .count()
    };
    println!(
        "indexed_files={} false_positives={false_positives}/98_negative_fixtures backend={}",
        files.len(),
        env!("TOKENSAVE_BENCH_LIBSQL_BACKEND"),
    );
    if stores_results {
        let results = manifest::criterion_directory();
        write_manifest(&graph, &results, &case, count).await?;
    }
    drop(graph);
    dir.close()?;
    Ok(())
}

/// Records what is measured, because the printed lines do not name it.
async fn write_manifest(
    graph: &TokenSave,
    directory: &Path,
    case: &str,
    files: usize,
) -> io::Result<()> {
    let (sqlite_version, schema_version) = manifest::query_db_info(graph).await;
    let path = manifest::build_manifest(
        "language-detection",
        manifest::native_execution(),
        sqlite_version,
        schema_version,
        "balanced",
        "warm-os-cold-index",
        None,
        0,
        1,
        vec![DatasetRevision {
            name: case.to_string(),
            source: "generated".to_string(),
            git_ref: None,
            commit: None,
            tracked_files: Some(files),
        }],
        vec!["One cold index, three syncs without changes and one with ten changed files.".into()],
    )
    .write(directory, &format!("language-detection-{case}"))?;
    println!("{}: {}", manifest::VERSION, path.display());
    Ok(())
}

fn report(case: &str, phase: &str, start: Instant, before: Statistics) {
    let d = statistics() - before;
    let rss_bytes = tokensave_core::memstats::current_rss_bytes();
    println!(
        "case={case} phase={phase} sync_ms={:.3} detection_ms={:.3} examined={} cache_hits={} shebang={} content={} unsupported={} rss_bytes={rss_bytes}",
        start.elapsed().as_secs_f64() * 1000.0,
        d.micros as f64 / 1000.0,
        d.examined,
        d.cache_hits,
        d.shebang,
        d.content,
        d.unsupported,
    );
}
