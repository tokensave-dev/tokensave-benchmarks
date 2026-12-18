//! Paired Linux measurements for external MCP servers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clap::Args;
use serde::Serialize;
use serde_json::{json, Value};

use crate::corpus_bench::graph;
use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::{checked_output, isolated_git, milliseconds};
use crate::stats::median;
use crate::stdio_mcp::{response_error, StdioMcp};

const DEADLINE: Duration = Duration::from_secs(180);
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct StartupArgs {
    #[arg(long)]
    before: PathBuf,
    #[arg(long)]
    after: PathBuf,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(2..))]
    runs: u32,
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..))]
    idle_seconds: u64,
    #[arg(long, default_value = "unknown")]
    base_label: String,
    #[arg(long)]
    allow_inprocess: bool,
    /// External build metadata JSON, keyed by before and after.
    #[arg(long)]
    build_metadata: PathBuf,
}

#[derive(Clone, Copy)]
struct ProcUnits {
    ticks: f64,
    page_mib: f64,
}

impl ProcUnits {
    async fn read(iso: &IsolatedEnv) -> Result<Self> {
        let mut command = Command::new("getconf");
        iso.configure_command(&mut command);
        let ticks = checked_output(command.arg("CLK_TCK"))
            .await?
            .trim()
            .parse::<f64>()?;
        let mut command = Command::new("getconf");
        iso.configure_command(&mut command);
        let page_size = checked_output(command.arg("PAGESIZE"))
            .await?
            .trim()
            .parse::<f64>()?;
        Ok(Self {
            ticks,
            page_mib: page_size / 1048576.0,
        })
    }

    fn process(self, pid: u32) -> Option<Process> {
        let path = PathBuf::from(format!("/proc/{pid}/stat"));
        let stat = fs::read_to_string(path).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let mut fields = fields.split_whitespace();
        let ppid = fields.nth(1)?.parse().ok()?;
        let user = fields.nth(9)?.parse::<f64>().ok()?;
        let system = fields.next()?.parse::<f64>().ok()?;
        let start = fields.nth(6)?.parse().ok()?;
        let rss = fields.nth(1)?.parse::<f64>().ok()?;
        Some(Process {
            ppid,
            start,
            cpu_s: (user + system) / self.ticks,
            rss_mib: rss * self.page_mib,
        })
    }

    fn snapshot(self, pid: u32) -> Snapshot {
        let mut rows = BTreeMap::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() {
                    if let Some(process) = self.process(pid) {
                        rows.insert(pid, process);
                    }
                }
            }
        }
        let mut descendants = BTreeSet::from([pid]);
        loop {
            let count = descendants.len();
            for (&id, process) in &rows {
                if descendants.contains(&process.ppid) {
                    descendants.insert(id);
                }
            }
            if descendants.len() == count {
                break;
            }
        }
        descendants.remove(&pid);
        let children = descendants
            .into_iter()
            .filter_map(|id| {
                let argv = fs::read(format!("/proc/{id}/cmdline")).ok()?;
                let role = if argv
                    .split(|&byte| byte == 0)
                    .any(|arg| arg == b"extract-worker")
                {
                    "worker"
                } else {
                    "other"
                };
                Some((
                    id,
                    ChildProcess {
                        process: rows.remove(&id)?,
                        role,
                    },
                ))
            })
            .collect();
        Snapshot {
            parent: rows.remove(&pid),
            children,
        }
    }
}

#[derive(Serialize)]
struct Process {
    ppid: u32,
    start: u64,
    cpu_s: f64,
    rss_mib: f64,
}

#[derive(Serialize)]
struct ChildProcess {
    #[serde(flatten)]
    process: Process,
    role: &'static str,
}

#[derive(Serialize)]
struct Snapshot {
    parent: Option<Process>,
    children: BTreeMap<u32, ChildProcess>,
}

struct Sampler {
    stop: Sender<()>,
    thread: Option<JoinHandle<Samples>>,
}

#[derive(Default, Serialize)]
struct Peaks {
    parent: f64,
    worker: f64,
    other: f64,
    tree: f64,
}

#[derive(Default)]
struct Samples {
    peaks: Peaks,
    observed_children: BTreeMap<u32, u64>,
}

impl Sampler {
    fn start(units: ProcUnits, pid: u32) -> Self {
        let (stop, signal) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut samples = Samples::default();
            loop {
                let snapshot = units.snapshot(pid);
                let mut worker = 0.0;
                let mut other = 0.0;
                for (id, child) in snapshot.children {
                    if child.role == "worker" {
                        worker += child.process.rss_mib;
                    } else {
                        other += child.process.rss_mib;
                    }
                    samples.observed_children.insert(id, child.process.start);
                }
                samples.peaks.worker = samples.peaks.worker.max(worker);
                samples.peaks.other = samples.peaks.other.max(other);
                if let Some(parent) = snapshot.parent {
                    samples.peaks.parent = samples.peaks.parent.max(parent.rss_mib);
                    samples.peaks.tree = samples.peaks.tree.max(parent.rss_mib + worker + other);
                }
                if !matches!(
                    signal.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            samples
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    fn finish(&mut self) -> std::thread::Result<Samples> {
        let _ = self.stop.send(());
        self.thread
            .take()
            .map(|thread| thread.join())
            .unwrap_or_else(|| Ok(Samples::default()))
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

struct Server {
    client: StdioMcp,
    sampler: Sampler,
    pid: u32,
    startup_ms: f64,
}

impl Server {
    async fn start(
        binary: &Path,
        project: &Path,
        iso: &IsolatedEnv,
        units: ProcUnits,
        log: File,
    ) -> Result<Self> {
        let mut command = Command::new(binary);
        iso.configure_command(&mut command);
        command.current_dir(project).stderr(Stdio::from(log));
        let started = Instant::now();
        let mut client = StdioMcp::spawn(command, project, false)?;
        let pid = client.pid().ok_or("missing MCP process ID")?;
        let sampler = Sampler::start(units, pid);
        let initialized = client
            .initialize("2024-11-05", "startup-probe", "1", DEADLINE)
            .await;
        let server = Self {
            client,
            sampler,
            pid,
            startup_ms: 0.0,
        };
        match initialized {
            Ok((initialized, _)) => Ok(Self {
                startup_ms: milliseconds(initialized.duration_since(started)),
                ..server
            }),
            Err(error) => {
                let _ = server.close(units, iso).await;
                Err(error.into())
            }
        }
    }

    async fn query(&mut self, no_index: bool) -> Result<f64> {
        let (method, params) = if no_index {
            ("tools/list", json!({}))
        } else {
            (
                "tools/call",
                json!({"name": "tokensave_search", "arguments": {"query": "helper", "limit": 5}}),
            )
        };
        let started = Instant::now();
        let response = self
            .client
            .request_with_timeout(method, params, DEADLINE)
            .await?;
        let elapsed = milliseconds(started.elapsed());
        if let Some(error) = response_error(&response) {
            return Err(format!("{method}: {error}").into());
        }
        Ok(elapsed)
    }

    async fn close(self, units: ProcUnits, iso: &IsolatedEnv) -> Result<Peaks> {
        let Self {
            client,
            mut sampler,
            ..
        } = self;
        let stopped = client.shutdown(Duration::from_secs(15)).await;
        let samples = sampler
            .finish()
            .map_err(|_| "MCP resource sampler panicked")?;
        let mut survivors = Vec::new();
        for (pid, start) in samples.observed_children {
            if units
                .process(pid)
                .is_some_and(|process| process.start == start)
            {
                let mut command = Command::new("kill");
                iso.configure_command(&mut command);
                let _ = checked_output(command.args(["-KILL", "--", &pid.to_string()])).await;
                survivors.push(pid);
            }
        }
        stopped?;
        if !survivors.is_empty() {
            return Err(format!("sampled children survived EOF shutdown: {survivors:?}").into());
        }
        Ok(samples.peaks)
    }
}

pub async fn run(args: StartupArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: StartupArgs) -> Result<bool> {
    if !cfg!(target_os = "linux") {
        return Err("MCP process sampling requires Linux /proc".into());
    }
    let before = args.before.canonicalize()?;
    let after = args.after.canonicalize()?;
    let builds = [("before", before), ("after", after)];
    if !args.allow_inprocess
        && builds
            .iter()
            .any(|(_, bin)| bin.file_stem() != Some("tokensave".as_ref()))
    {
        return Err("use binaries named tokensave or pass --allow-inprocess".into());
    }
    let metadata: Value = serde_json::from_slice(&fs::read(&args.build_metadata)?)?;
    for (label, _) in &builds {
        for field in ["build_features", "db_backend", "lock_sha256", "rustc"] {
            if metadata[label][field].as_str().is_none_or(str::is_empty) {
                return Err(format!("build metadata requires {label}.{field}").into());
            }
        }
    }

    fs::create_dir_all(&args.output)?;
    let mut report = File::create_new(args.output.join("measurements.jsonl"))?;
    let setup = IsolatedEnv::new("balanced")?;
    let homes = [IsolatedEnv::new("balanced")?, IsolatedEnv::new("balanced")?];
    let units = ProcUnits::read(&setup).await?;
    let hardware = HardwareInfo::collect();
    let mut versions = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    let mut modes = BTreeMap::new();
    for (index, (label, bin)) in builds.iter().enumerate() {
        let mut command = Command::new(bin);
        homes[index].configure_command(&mut command);
        versions.insert(
            label,
            checked_output(command.arg("--version"))
                .await?
                .trim()
                .to_owned(),
        );
        hashes.insert(
            label,
            file_sha256(bin).ok_or("could not hash external binary")?,
        );
        modes.insert(
            label,
            if bin.file_stem() == Some("tokensave".as_ref()) {
                "subprocess"
            } else {
                "in-process"
            },
        );
        disable_counter(bin, &homes[index]).await?;
    }
    disable_counter(&builds[0].1, &setup).await?;
    let affinity = fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .map(parse_affinity)
        .transpose()?
        .unwrap_or_default();
    save(
        &mut report,
        json!({
            "type": "metadata", "cpus": hardware.logical_cpus, "base": args.base_label,
            "versions": versions, "extraction_modes": modes, "affinity": affinity,
            "platform": hardware.os, "binary_sha256": hashes, "hardware": hardware,
            "runner_build": BuildInfo::current(), "external_builds": metadata,
            "seed": null, "warmup_pairs": 1, "pairs": args.runs, "queries_per_trial": 11,
            "reindex_pairs": 10, "idle_seconds": args.idle_seconds,
        }),
    )?;

    let mut fixtures = BTreeMap::new();
    for (scenario, count) in [("warm", 300), ("large", 3000), ("no-index", 0)] {
        let project = setup.root().join(scenario);
        fixture(&project, count, &builds[0].1, &setup).await?;
        if count > 0 {
            let counts = graph_counts(&project).await?;
            if counts["nodes"] != count * 21 {
                return Err(format!("unexpected {scenario} graph: {counts}").into());
            }
            save(
                &mut report,
                json!({
                    "type": "workload", "scenario": scenario,
                    "files": counts["files"], "nodes": counts["nodes"], "edges": counts["edges"],
                }),
            )?;
        }
        fixtures.insert(scenario, project);
    }
    for scenario in ["warm", "large", "no-index"] {
        let project = &fixtures[scenario];
        for pair in 0..args.runs {
            for index in order(pair) {
                let (label, binary) = &builds[index];
                let mut server =
                    Server::start(binary, project, &homes[index], units, tempfile::tempfile()?)
                        .await?;
                let measured: Result<_> = async {
                    let first = server.query(scenario == "no-index").await?;
                    let mut repeated = Vec::new();
                    for _ in 0..10 {
                        repeated.push(server.query(scenario == "no-index").await?);
                    }
                    Ok((
                        first,
                        median(&repeated),
                        units.snapshot(server.pid),
                        server.startup_ms,
                    ))
                }
                .await;
                let peaks = server.close(units, &homes[index]).await;
                let (first, repeated, resources, startup_ms) = measured?;
                save(
                    &mut report,
                    json!({
                        "type": "paired", "scenario": scenario, "build": label, "pair": pair,
                        "startup_ms": startup_ms, "first_ms": first, "repeated_ms": repeated,
                        "resources": resources, "peak_mib": peaks?,
                    }),
                )?;
            }
        }
    }

    let mut passed = true;
    for trial in 0..10 {
        for index in order(trial) {
            let (label, binary) = &builds[index];
            let scratch = tempfile::tempdir_in(setup.root())?;
            let project = scratch.path().join("outdated");
            copy_tree(&fixtures["warm"], &project)?;
            let config = ["beta/config.json", "config.json"]
                .into_iter()
                .map(|name| project.join(".tokensave").join(name))
                .find(|path| path.is_file())
                .ok_or("missing config.json for version reindex")?;
            let mut value: Value = serde_json::from_slice(&fs::read(&config)?)?;
            value["root_dir"] = json!(project);
            value["last_indexed_version"] = json!("6.0.0");
            fs::write(&config, serde_json::to_vec(&value)?)?;

            let log_path = scratch.path().join("stderr");
            let mut server = Server::start(
                binary,
                &project,
                &homes[index],
                units,
                File::create_new(&log_path)?,
            )
            .await?;
            let started = Instant::now();
            let measured: Result<_> = async {
                let first = server.query(false).await?;
                let error = await_reindex(&config, &log_path, started).await?;
                if error.is_none() && graph_counts(&project).await?["nodes"] != 6300 {
                    return Err("version rebuild changed fixture node count".into());
                }
                Ok((
                    first,
                    error,
                    milliseconds(started.elapsed()),
                    server.startup_ms,
                ))
            }
            .await;
            let peaks = server.close(units, &homes[index]).await;
            let (first, error, settled, startup_ms) = measured?;
            passed &= error.is_none();
            save(
                &mut report,
                json!({
                    "type": "reindex", "build": label, "trial": trial,
                    "startup_ms": startup_ms, "first_ms": first,
                    "settled_ms": error.is_none().then_some(settled), "error": error, "peak_mib": peaks?,
                }),
            )?;
        }
    }
    idle_servers(
        &mut report,
        &builds,
        &homes,
        &fixtures["warm"],
        units,
        args.idle_seconds,
    )
    .await?;
    for (index, (label, _)) in builds.iter().enumerate() {
        let mut registry_entries = 0;
        for base in [".tokensave/servers", ".tokensave/beta/servers"] {
            match fs::read_dir(homes[index].home.join(base)) {
                Ok(entries) => {
                    for entry in entries {
                        if entry?.path().extension() == Some("json".as_ref()) {
                            registry_entries += 1;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        save(
            &mut report,
            json!({"type": "cleanup", "build": label, "registry_entries": registry_entries}),
        )?;
        passed &= registry_entries == 0;
    }
    Ok(passed)
}

async fn idle_servers(
    report: &mut File,
    builds: &[(&str, PathBuf); 2],
    homes: &[IsolatedEnv; 2],
    project: &Path,
    units: ProcUnits,
    seconds: u64,
) -> Result<()> {
    let mut servers = Vec::new();
    let result: Result<()> = async {
        for (index, (_, binary)) in builds.iter().enumerate() {
            for instance in 0..4 {
                let server = Server::start(binary, project, &homes[index], units, tempfile::tempfile()?).await?;
                servers.push((index, instance, server));
                servers.last_mut().ok_or("missing idle server")?.2.query(false).await?;
            }
        }
        let start = tokio::time::Instant::now();
        let targets = BTreeSet::from_iter([0, seconds].into_iter().chain((60..=seconds).step_by(60)));
        for target in targets {
            tokio::time::sleep_until(start + Duration::from_secs(target)).await;
            for (index, instance, server) in &servers {
                let resources = units.snapshot(server.pid);
                if resources.parent.is_none() {
                    return Err(format!("{} idle MCP server stopped", builds[*index].0).into());
                }
                save(report, json!({
                    "type": "idle", "build": builds[*index].0, "instance": instance,
                    "target_s": target, "elapsed_s": start.elapsed().as_secs_f64(), "resources": resources,
                }))?;
            }
        }
        Ok(())
    }.await;
    let mut shutdown_errors = Vec::new();
    for (index, _, server) in servers {
        if let Err(error) = server.close(units, &homes[index]).await {
            shutdown_errors.push(error.to_string());
        }
    }
    result?;
    if !shutdown_errors.is_empty() {
        return Err(shutdown_errors.join("; ").into());
    }
    Ok(())
}

async fn await_reindex(config: &Path, log: &Path, started: Instant) -> Result<Option<String>> {
    loop {
        if let Ok(bytes) = fs::read(config) {
            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                if value["last_indexed_version"]
                    .as_str()
                    .is_some_and(|version| version != "6.0.0")
                {
                    return Ok(None);
                }
            }
        }
        let diagnostic = BufReader::new(File::open(log)?)
            .lines()
            .map_while(std::result::Result::ok)
            .find(|line| line.contains("version reindex failed:"));
        if diagnostic.is_some() {
            return Ok(diagnostic);
        }
        if started.elapsed() > DEADLINE {
            return Ok(Some("version reindex timed out".into()));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn fixture(project: &Path, count: u32, binary: &Path, iso: &IsolatedEnv) -> Result<()> {
    fs::create_dir(project)?;
    for index in 0..count {
        let content = (0..20)
            .map(|j| {
                format!(
            "pub fn helper_{index}_{j}(x: i32) -> i32 {{ if x > 0 {{ x + {j} }} else {{ {j} }} }}"
        )
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(project.join(format!("module_{index}.rs")), content)?;
    }
    checked_output(isolated_git(iso, project).args(["init", "--quiet", "--initial-branch=main"]))
        .await?;
    checked_output(isolated_git(iso, project).args(["add", "--", "."])).await?;
    checked_output(isolated_git(iso, project).args([
        "-c",
        "user.name=Benchmark",
        "-c",
        "user.email=benchmark@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "fixture",
    ]))
    .await?;
    if count > 0 {
        let mut command = Command::new(binary);
        iso.configure_command(&mut command);
        command.current_dir(project).arg("init").arg(project).args([
            "--no-git-hook",
            "--cpu-usage",
            "balanced",
        ]);
        checked_output(&mut command).await?;
    }
    Ok(())
}

async fn disable_counter(binary: &Path, iso: &IsolatedEnv) -> Result<()> {
    let mut command = Command::new(binary);
    iso.configure_command(&mut command);
    checked_output(command.arg("disable-upload-counter")).await?;
    Ok(())
}

async fn graph_counts(project: &Path) -> Result<Value> {
    let db = graph::open(&graph::database(project)?).await?;
    let mut values = BTreeMap::new();
    for table in ["files", "nodes", "edges"] {
        let mut rows = db
            .query(&format!("SELECT count(*) FROM {table}"), ())
            .await?;
        values.insert(
            table,
            rows.next()
                .await?
                .ok_or("missing count row")?
                .get::<i64>(0)?,
        );
    }
    Ok(json!(values))
}

fn save(report: &mut File, record: Value) -> Result<()> {
    serde_json::to_writer(&mut *report, &record)?;
    writeln!(report)?;
    report.flush()?;
    Ok(())
}

fn order(pair: u32) -> [usize; 2] {
    if pair % 2 == 0 {
        [0, 1]
    } else {
        [1, 0]
    }
}

fn parse_affinity(list: &str) -> Result<Vec<u32>> {
    let mut cpus = Vec::new();
    for range in list.trim().split(',') {
        if let Some((start, end)) = range.split_once('-') {
            cpus.extend(start.parse::<u32>()?..=end.parse::<u32>()?);
        } else {
            cpus.push(range.parse()?);
        }
    }
    Ok(cpus)
}

fn copy_tree(source: &Path, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(format!("unexpected fixture entry {}", entry.path().display()).into());
        }
    }
    Ok(())
}
