//! Compare CPU or memory profiles of two external binaries under contention.
//!
//! CPU covers the sync process and its reaped subprocesses, and 100% is one CPU.
//! Peaks are sampled about every 100 ms, so short peaks can be missed. RSS counts
//! shared pages once per process. PSS divides them between their users.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::corpus_bench::graph;
use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::{checked_output, checkout, milliseconds};
use crate::mcp_startup::{graph_counts, parse_affinity};
use crate::proc_tree::{ProcUnits, Snapshot};
use crate::process;
use crate::stats::median;
use crate::stdio_mcp::{response_error, StdioMcp};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const PROBE_DEADLINE: Duration = Duration::from_secs(30);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const SYNC_DEADLINE: Duration = Duration::from_secs(1800);
const OPERATIONS: [(&str, bool); 3] = [
    ("full", true),
    ("incremental", false),
    ("unchanged_sync", false),
];
const EXCLUDED: [&str; 8] = [
    ".git",
    ".tokensave",
    "target",
    "node_modules",
    "__pycache__",
    "local-only",
    ".worktrees",
    "vendor",
];

#[derive(Clone, Copy, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
enum ProfileField {
    CpuUsage,
    MemoryUsage,
}

impl ProfileField {
    fn key(self) -> &'static str {
        match self {
            Self::CpuUsage => "cpu_usage",
            Self::MemoryUsage => "memory_usage",
        }
    }

    fn fixed_key(self) -> &'static str {
        match self {
            Self::CpuUsage => Self::MemoryUsage.key(),
            Self::MemoryUsage => Self::CpuUsage.key(),
        }
    }
}

#[derive(Args)]
pub struct CpuProfileArgs {
    #[arg(long)]
    baseline: PathBuf,
    #[arg(long)]
    candidate: PathBuf,
    /// Results file. The disposable workload is created beside it.
    #[arg(long)]
    output: PathBuf,
    /// Local Git repository to index instead of the generated workload.
    #[arg(long, requires = "rev")]
    repo: Option<PathBuf>,
    /// Exact commit SHA or a local tag of --repo.
    #[arg(long, requires = "repo")]
    rev: Option<String>,
    /// Source files changed per incremental sync. 0 changes all sources.
    #[arg(long, default_value_t = 16)]
    changed_files: usize,
    /// Threads that hash data while each operation runs.
    #[arg(long, default_value_t = 2)]
    contenders: u32,
    #[arg(long, default_value_t = 240, value_parser = clap::value_parser!(u32).range(1..))]
    files: u32,
    #[arg(long, default_value_t = 80, value_parser = clap::value_parser!(u32).range(1..))]
    functions: u32,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    repeats: u32,
    /// Project resource policy to compare. The other is fixed at performance.
    #[arg(long, value_enum, default_value = "cpu_usage")]
    profile_field: ProfileField,
    /// Baseline profile, for comparing two implementations of one policy.
    #[arg(long, value_parser = ["low", "balanced", "performance"])]
    baseline_profile: Option<String>,
    /// Accept binaries not named tokensave, which extract in-process.
    #[arg(long)]
    allow_inprocess: bool,
    /// External build metadata JSON, keyed by baseline and candidate.
    #[arg(long)]
    build_metadata: PathBuf,
}

pub async fn run(args: CpuProfileArgs) -> std::result::Result<(), String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: CpuProfileArgs) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Err("process sampling requires Linux /proc".into());
    }
    let binaries = [
        ("baseline", args.baseline.canonicalize()?),
        ("candidate", args.candidate.canonicalize()?),
    ];
    let mut extraction_modes = Map::new();
    let mut hashes = Map::new();
    let metadata: Value = serde_json::from_slice(&fs::read(&args.build_metadata)?)?;
    for (label, binary) in &binaries {
        let subprocess = binary.file_stem() == Some("tokensave".as_ref());
        if !subprocess && !args.allow_inprocess {
            return Err("use binaries named tokensave or pass --allow-inprocess".into());
        }
        let mode = if subprocess {
            "subprocess"
        } else {
            "in-process"
        };
        extraction_modes.insert((*label).into(), json!(mode));
        hashes.insert(
            (*label).into(),
            json!(file_sha256(binary).ok_or("could not hash external binary")?),
        );
        for field in ["build_features", "db_backend", "lock_sha256", "rustc"] {
            if metadata[label][field].as_str().is_none_or(str::is_empty) {
                return Err(format!("build metadata requires {label}.{field}").into());
            }
        }
    }

    let output = std::path::absolute(&args.output)?;
    let parent = output.parent().ok_or("output has no parent directory")?;
    fs::create_dir_all(parent)?;
    let scratch = tempfile::Builder::new()
        .prefix("tokensave-cpu-")
        .tempdir_in(parent)?;
    let iso = IsolatedEnv::new("balanced")?;
    // The measured policy comes from the project config, so the global config
    // leaves both resource policies unset.
    fs::write(
        iso.home.join(".tokensave/config.toml"),
        "upload_enabled = false\n\n[benchmark]\nenabled = false\nauto_run = false\n",
    )?;
    let units = ProcUnits::read(&iso).await?;

    let interactive = scratch.path().join("interactive");
    fs::create_dir(&interactive)?;
    fs::write(
        interactive.join("main.rs"),
        "fn helper() {}\nfn main() { helper(); }\n",
    )?;
    let project = scratch.path().join("workload");
    let commit = match (&args.repo, &args.rev) {
        (Some(repo), Some(rev)) => {
            let commit = checkout(&repo.canonicalize()?, rev, &project, &iso).await?;
            prune(&project)?;
            Some(commit)
        }
        _ => {
            generate(&project, args.files, args.functions)?;
            None
        }
    };
    let mut versions = Map::new();
    for (label, binary) in &binaries {
        let version = checked_output(external(binary, &iso).arg("--version")).await?;
        versions.insert((*label).into(), json!(version.trim()));
    }
    for path in [&interactive, &project] {
        let mut command = external(&binaries[0].1, &iso);
        checked_output(command.arg("init").arg(path).arg("--no-git-hook")).await?;
    }

    let config_path = ["beta/config.json", "config.json"]
        .into_iter()
        .map(|name| project.join(".tokensave").join(name))
        .find(|path| path.is_file())
        .ok_or("missing project config.json")?;
    let mut config: Map<String, Value> = serde_json::from_slice(&fs::read(&config_path)?)?;
    config.insert(args.profile_field.fixed_key().into(), json!("performance"));

    let counts = graph_counts(&project).await?;
    let file_count = counts["files"].as_u64().ok_or("missing file count")?;
    let mut sources = Vec::new();
    editable_sources(&project, &mut sources)?;
    sources.sort();
    if args.changed_files > 0 {
        sources.truncate(args.changed_files);
    }
    let sources = sources
        .into_iter()
        .map(|path| Ok((fs::read(&path)?, path)))
        .collect::<Result<Vec<_>>>()?;

    let hardware = HardwareInfo::collect();
    let mut results = json!({
        "host": hardware.os,
        "available_cpus": available_cpus()?,
        "workload": {
            "repo": args.repo, "rev": args.rev, "commit": commit, "changed_files": args.changed_files,
            "contenders": args.contenders, "files": args.files, "functions": args.functions,
            "repeats": args.repeats, "profile_field": args.profile_field.key(),
            "baseline_profile": args.baseline_profile, "allow_inprocess": args.allow_inprocess,
        },
        "extraction_modes": extraction_modes,
        "binary_sha256": hashes,
        "binary_versions": versions,
        "external_builds": metadata,
        "runner_build": BuildInfo::current(),
        "hardware": hardware,
        "seed": null,
        "warmup": 0,
        "contender": "Rust sha2 threads in the runner process, 64 KiB per hash",
        "load_average_at_start": load_average()?,
        "graph_signature": graph_signature(&project).await?,
        "operation_signatures": {},
        "changed_source_files": sources.len(),
        "indexed_files": file_count,
        "graph_counts": [counts["nodes"], counts["edges"]],
        "runs": [],
    });

    let mut cases = vec![("baseline", args.baseline_profile.as_deref())];
    cases.extend(["low", "balanced", "performance"].map(|profile| ("candidate", Some(profile))));
    let mut runs = Vec::new();
    let mut expected = BTreeMap::<&str, Value>::new();
    for repeat in 0..args.repeats {
        for &(build, profile) in &cases {
            match profile {
                Some(profile) => config.insert(args.profile_field.key().into(), json!(profile)),
                None => config.remove(args.profile_field.key()),
            };
            fs::write(&config_path, serde_json::to_vec(&config)?)?;
            let binary = if build == "baseline" {
                &binaries[0].1
            } else {
                &binaries[1].1
            };
            let mut server = ProbeServer::start(binary, &interactive, &iso).await?;
            for (operation, force) in OPERATIONS {
                if operation == "incremental" {
                    for (original, path) in &sources {
                        let rust = path.extension() == Some("rs".as_ref());
                        let comment = if rust {
                            "\n// benchmark edit\n"
                        } else {
                            "\n# benchmark edit\n"
                        };
                        fs::write(path, [original, comment.as_bytes()].concat())?;
                    }
                }
                let mut command = external(binary, &iso);
                command.arg("sync").arg(&project);
                if force {
                    command.arg("--force");
                }
                let mut row = measure(command, &mut server, units, args.contenders).await?;
                let observed = graph_counts(&project).await?;
                if observed != counts {
                    return Err(format!("graph counts changed: {observed} != {counts}").into());
                }
                let signature = graph_signature(&project).await?;
                if *expected
                    .entry(operation)
                    .or_insert_with(|| signature.clone())
                    != signature
                {
                    return Err(format!("graph differs from the first {operation} run").into());
                }
                let elapsed = row["elapsed_s"].as_f64().ok_or("missing elapsed time")?;
                row["files_per_s"] = json!(force.then(|| file_count as f64 / elapsed));
                row["build"] = json!(build);
                row["profile"] = json!(profile.unwrap_or("original"));
                row["repeat"] = json!(repeat);
                row["operation"] = json!(operation);
                println!("{row}");
                runs.push(row);
            }
            server.client.close().await;
            for (original, path) in &sources {
                fs::write(path, original)?;
            }
            results["runs"] = json!(runs);
            results["operation_signatures"] = json!(expected);
            fs::write(&output, serde_json::to_string_pretty(&results)? + "\n")?;
        }
        cases.reverse();
    }
    Ok(())
}

/// Isolated command whose resource policies come from the project config.
fn external(binary: &Path, iso: &IsolatedEnv) -> Command {
    let mut command = Command::new(binary);
    iso.configure_command(&mut command);
    command
        .env_remove("TOKENSAVE_CPU_USAGE")
        .current_dir(iso.root());
    command
}

struct ProbeServer {
    client: StdioMcp,
}

impl ProbeServer {
    async fn start(binary: &Path, project: &Path, iso: &IsolatedEnv) -> Result<Self> {
        let mut command = external(binary, iso);
        command.stderr(Stdio::null());
        let mut client = StdioMcp::spawn(command, project, false)?;
        client
            .initialize("2024-11-05", "cpu-benchmark", "1", PROBE_DEADLINE)
            .await?;
        let mut server = Self { client };
        server.probe().await?;
        Ok(server)
    }

    async fn probe(&mut self) -> Result<f64> {
        let started = Instant::now();
        let response = self
            .client
            .request_with_timeout(
                "tools/call",
                json!({"name": "tokensave_search", "arguments": {"query": "helper", "limit": 5}}),
                PROBE_DEADLINE,
            )
            .await?;
        let elapsed = milliseconds(started.elapsed());
        if let Some(error) = response_error(&response) {
            return Err(format!("tokensave_search: {error}").into());
        }
        Ok(elapsed)
    }
}

/// Hashing threads that compete for CPU until they are finished or dropped.
struct Contenders {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<f64>>,
}

impl Contenders {
    fn start(count: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    let data = vec![b'x'; 65536];
                    let started = Instant::now();
                    let mut hashes = 0_u64;
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::black_box(Sha256::digest(&data));
                        hashes += 1;
                    }
                    hashes as f64 / started.elapsed().as_secs_f64()
                })
            })
            .collect();
        Self { stop, threads }
    }

    fn finish(mut self) -> Result<f64> {
        self.stop.store(true, Ordering::Relaxed);
        let mut rate = 0.0;
        for thread in self.threads.drain(..) {
            rate += thread.join().map_err(|_| "contender thread panicked")?;
        }
        Ok(rate)
    }
}

impl Drop for Contenders {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

async fn measure(
    mut command: Command,
    server: &mut ProbeServer,
    units: ProcUnits,
    contenders: u32,
) -> Result<Value> {
    let mut log = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    let contenders = Contenders::start(contenders);
    let cpu_before = reaped_children_cpu()?;
    let started = Instant::now();
    // The task below owns the child, so only this guard stops it on interruption.
    let (mut child, _group) = process::spawn(command)?;
    let pid = child.id().ok_or("missing sync process ID")?;
    let mut finished = tokio::spawn(async move {
        let status = child.wait().await;
        (status, started.elapsed(), reaped_children_cpu())
    });

    let mut peak_cpu = 0.0_f64;
    let mut peak_rss = 0.0_f64;
    let mut peak_pss = None;
    let mut latencies = Vec::new();
    let mut previous = BTreeMap::new();
    let mut previous_time = started;
    let outcome = loop {
        let sample = TreeSample::read(units.snapshot(pid), pid);
        let now = Instant::now();
        peak_cpu = peak_cpu.max(sample.cpu_percent(&previous, now - previous_time));
        peak_rss = peak_rss.max(sample.rss_mib);
        peak_pss = sample.pss_mib.into_iter().chain(peak_pss).reduce(f64::max);
        previous = sample.cpu_s;
        previous_time = now;
        let probed = if started.elapsed() > SYNC_DEADLINE {
            Err("sync timed out".into())
        } else {
            server.probe().await
        };
        match probed {
            Ok(latency) => latencies.push(latency),
            Err(error) => {
                // Aborting the task drops the child, which kills it.
                finished.abort();
                let _ = finished.await;
                return Err(error);
            }
        }
        if let Ok(outcome) = tokio::time::timeout(SAMPLE_INTERVAL, &mut finished).await {
            break outcome?;
        }
    };
    let peer_rate = contenders.finish()?;
    let (status, elapsed, cpu_after) = outcome;
    let status = status?;
    if !status.success() {
        let mut text = String::new();
        log.rewind()?;
        log.read_to_string(&mut text)?;
        return Err(format!("sync exited {status}: {}", text.trim()).into());
    }
    let elapsed = elapsed.as_secs_f64();
    latencies.sort_by(f64::total_cmp);
    let p95 = (latencies.len() as f64 * 0.95) as usize;
    Ok(json!({
        "peer_hashes_per_second": peer_rate,
        "elapsed_s": elapsed,
        "files_per_s": null,
        "average_cpu_percent": (cpu_after? - cpu_before) / elapsed * 100.0,
        "peak_sampled_cpu_percent": peak_cpu,
        "peak_aggregate_rss_mib": peak_rss,
        "peak_aggregate_pss_mib": peak_pss,
        "mcp_requests": latencies.len(),
        "mcp_median_ms": median(&latencies),
        "mcp_p95_ms": latencies.get(p95.min(latencies.len() - 1)),
    }))
}

struct TreeSample {
    cpu_s: BTreeMap<u32, f64>,
    rss_mib: f64,
    pss_mib: Option<f64>,
}

impl TreeSample {
    fn read(snapshot: Snapshot, pid: u32) -> Self {
        let children = snapshot
            .children
            .into_iter()
            .map(|(id, child)| (id, child.process));
        let mut sample = Self {
            cpu_s: BTreeMap::new(),
            rss_mib: 0.0,
            pss_mib: None,
        };
        for (id, process) in snapshot
            .parent
            .map(|parent| (pid, parent))
            .into_iter()
            .chain(children)
        {
            sample.cpu_s.insert(id, process.cpu_s);
            sample.rss_mib += process.rss_mib;
            if let Some(pss) = pss_mib(id) {
                *sample.pss_mib.get_or_insert(0.0) += pss;
            }
        }
        sample
    }

    /// CPU used since the previous sample, comparing each live process with itself.
    fn cpu_percent(&self, previous: &BTreeMap<u32, f64>, elapsed: Duration) -> f64 {
        let used: f64 = self
            .cpu_s
            .iter()
            .map(|(pid, cpu)| (cpu - previous.get(pid).unwrap_or(&0.0)).max(0.0))
            .sum();
        used / elapsed.as_secs_f64().max(1e-9) * 100.0
    }
}

fn pss_mib(pid: u32) -> Option<f64> {
    let rollup = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let pss = rollup.lines().find_map(|line| line.strip_prefix("Pss:"))?;
    let kib: f64 = pss.split_whitespace().next()?.parse().ok()?;
    Some(kib / 1024.0)
}

/// CPU seconds of all children reaped so far. Only the sync process is reaped
/// between the two readings around a measurement.
#[cfg(target_os = "linux")]
fn reaped_children_cpu() -> std::result::Result<f64, String> {
    use nix::sys::resource::{getrusage, UsageWho};
    use nix::sys::time::TimeVal;

    let seconds = |time: TimeVal| time.tv_sec() as f64 + time.tv_usec() as f64 / 1e6;
    let usage = getrusage(UsageWho::RUSAGE_CHILDREN).map_err(|error| error.to_string())?;
    Ok(seconds(usage.user_time()) + seconds(usage.system_time()))
}

#[cfg(not(target_os = "linux"))]
fn reaped_children_cpu() -> std::result::Result<f64, String> {
    Err("child CPU accounting requires Linux".into())
}

async fn graph_signature(project: &Path) -> Result<Value> {
    let db = graph::open(&graph::database(project)?).await?;
    let mut signature = Map::new();
    for (table, query, columns) in [
        (
            "nodes",
            "SELECT id,name,kind,file_path,start_line,end_line FROM nodes ORDER BY id",
            6,
        ),
        (
            "edges",
            "SELECT source,target,kind,line FROM edges ORDER BY source,target,kind,line",
            4,
        ),
        (
            "files",
            "SELECT path,content_hash FROM files ORDER BY path",
            2,
        ),
    ] {
        let mut rows = db.query(query, ()).await?;
        let mut hasher = Sha256::new();
        while let Some(row) = rows.next().await? {
            for column in 0..columns {
                // Debug output quotes and escapes text, so fields cannot run together.
                hasher.update(format!("{:?}\0", row.get_value(column)?));
            }
            hasher.update(b"\n");
        }
        signature.insert(table.into(), json!(hex::encode(hasher.finalize())));
    }
    Ok(Value::Object(signature))
}

fn generate(project: &Path, files: u32, functions: u32) -> Result<()> {
    fs::create_dir(project)?;
    for i in 0..files {
        let (name, mut lines) = if i % 2 == 0 {
            (
                format!("m{i}.rs"),
                vec!["fn helper() -> u32 { 1 }".to_owned()],
            )
        } else {
            (
                format!("m{i}.py"),
                vec!["def helper():\n    return 1".to_owned()],
            )
        };
        for j in 0..functions {
            lines.push(if i % 2 == 0 {
                format!("pub fn f{i}_{j}() -> u32 {{ helper() + {j} }}")
            } else {
                format!("def f{i}_{j}():\n    return helper() + {j}")
            });
        }
        fs::write(project.join(name), lines.join("\n"))?;
    }
    Ok(())
}

/// Removes excluded directories and files from the disposable checkout.
fn prune(directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        if EXCLUDED.iter().any(|name| entry.file_name() == *name) {
            if is_dir {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        } else if is_dir {
            prune(&entry.path())?;
        }
    }
    Ok(())
}

fn editable_sources(directory: &Path, sources: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() && entry.file_name() != ".tokensave" {
            editable_sources(&path, sources)?;
        } else if kind.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext == "rs" || ext == "py")
        {
            sources.push(path);
        }
    }
    Ok(())
}

fn available_cpus() -> Result<usize> {
    let status = fs::read_to_string("/proc/self/status")?;
    let list = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .ok_or("missing CPU affinity")?;
    Ok(parse_affinity(list)?.len())
}

fn load_average() -> Result<Vec<f64>> {
    let mut text = String::new();
    File::open("/proc/loadavg")?.read_to_string(&mut text)?;
    let averages = text.split_whitespace().take(3).map(str::parse);
    Ok(averages.collect::<std::result::Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_compares_each_live_process_with_itself() {
        let sample = TreeSample {
            cpu_s: BTreeMap::from([(1, 2.0), (2, 0.5), (3, 0.25)]),
            rss_mib: 0.0,
            pss_mib: None,
        };
        // Process 9 exited and 2 was reused with a lower total.
        let previous = BTreeMap::from([(1, 1.5), (2, 0.75), (9, 40.0)]);
        assert_eq!(
            sample.cpu_percent(&previous, Duration::from_millis(500)),
            150.0
        );
    }

    #[test]
    fn generated_workload_mixes_languages_and_lists_editable_sources() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let project = scratch.path().join("workload");
        generate(&project, 3, 2)?;
        for name in [
            ".tokensave/hidden.rs",
            "vendor/dep.rs",
            "nested/target/out.rs",
            "nested/keep.py",
        ] {
            let path = project.join(name);
            fs::create_dir_all(path.parent().ok_or("missing parent")?)?;
            fs::write(path, "")?;
        }
        prune(&project)?;
        let mut sources = Vec::new();
        editable_sources(&project, &mut sources)?;
        sources.sort();
        let expected = ["m0.rs", "m1.py", "m2.rs", "nested/keep.py"];
        assert_eq!(sources, expected.map(|name| project.join(name)));
        assert_eq!(
            fs::read_to_string(project.join("m1.py"))?,
            "def helper():\n    return 1\ndef f1_0():\n    return helper() + 0\ndef f1_1():\n    return helper() + 1"
        );
        Ok(())
    }
}
